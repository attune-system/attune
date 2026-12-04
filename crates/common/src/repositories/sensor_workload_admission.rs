use sqlx::{Connection, PgConnection, PgPool};

use crate::{
    models::{Id, OwnedSensorWorkload, SensorWorkloadAssignment, SensorWorkloadFence},
    repositories::{
        sensor_admission::SensorAdmissionRepository,
        sensor_workload::{
            AcquireSensorWorkloadInput, AcquireSensorWorkloadOutcome, SensorWorkloadLeaseInput,
            SensorWorkloadRepository,
        },
    },
    Result,
};

#[derive(Debug, Clone)]
pub enum AcquireEligibleSensorWorkloadOutcome {
    Acquired(OwnedSensorWorkload),
    Ineligible,
    HeldByOther(SensorWorkloadAssignment),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenewEligibleSensorWorkloadOutcome {
    Renewed(OwnedSensorWorkload),
    Ineligible,
    OwnershipLost,
}

pub struct SensorWorkloadAdmissionRepository;

impl SensorWorkloadAdmissionRepository {
    pub async fn acquire(
        pool: &PgPool,
        input: AcquireSensorWorkloadInput,
    ) -> Result<AcquireEligibleSensorWorkloadOutcome> {
        Self::acquire_with_encryption_key(pool, input, None).await
    }

    pub async fn acquire_with_encryption_key(
        pool: &PgPool,
        input: AcquireSensorWorkloadInput,
        encryption_key: Option<&str>,
    ) -> Result<AcquireEligibleSensorWorkloadOutcome> {
        let mut tx = pool.begin().await?;
        let outcome = Self::prepare_admission(&mut tx, input, encryption_key).await?;
        if matches!(outcome, AcquireEligibleSensorWorkloadOutcome::Ineligible) {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        Ok(outcome)
    }

    /// Prepare a sensor assignment within the caller's transaction. The caller
    /// must roll back an ineligible outcome and acknowledge any other commit.
    pub async fn prepare_admission(
        connection: &mut PgConnection,
        input: AcquireSensorWorkloadInput,
        encryption_key: Option<&str>,
    ) -> Result<AcquireEligibleSensorWorkloadOutcome> {
        super::schema_type::SchemaTypeRepository::lock_selection(connection).await?;
        SensorAdmissionRepository::lock_workload_checks(connection).await?;
        if !Self::lock_worker_capacity(connection, input).await? {
            return Ok(AcquireEligibleSensorWorkloadOutcome::Ineligible);
        }
        if !SensorAdmissionRepository::worker_is_eligible_for_active_workload(
            connection,
            input.sensor_id,
            input.worker_id,
        )
        .await?
        {
            return Ok(AcquireEligibleSensorWorkloadOutcome::Ineligible);
        }

        let outcome =
            SensorWorkloadRepository::acquire_or_renew_with_conn(connection, input).await?;
        let outcome = match outcome {
            AcquireSensorWorkloadOutcome::Acquired(lease) => {
                SensorWorkloadRepository::refresh_default_with_conn(connection, input.sensor_id)
                    .await?;
                match SensorWorkloadRepository::begin_process_with_conn(connection, lease).await? {
                    Some(workload) => {
                        super::sensor_schema::SensorSchemaRepository::admit(
                            connection,
                            &workload,
                            encryption_key,
                        )
                        .await?;
                        AcquireEligibleSensorWorkloadOutcome::Acquired(workload)
                    }
                    None => AcquireEligibleSensorWorkloadOutcome::Ineligible,
                }
            }
            AcquireSensorWorkloadOutcome::HeldByOther(assignment) => {
                AcquireEligibleSensorWorkloadOutcome::HeldByOther(assignment)
            }
        };
        Ok(outcome)
    }

    /// Wait for any unacknowledged admission transaction on this worker.
    /// It holds the worker row even if it inserted a new assignment row.
    pub async fn release_uncertain_admission(
        pool: &PgPool,
        fence: SensorWorkloadFence,
    ) -> Result<()> {
        let mut session = crate::db::SessionLease::acquire(pool).await?;
        let mut tx = session.begin().await?;
        super::runtime::WorkerRepository::find_registration_for_share(&mut tx, fence.worker_id)
            .await?;
        SensorWorkloadRepository::release_with_conn(&mut *tx, fence).await?;
        tx.commit().await?;
        session.release_clean();
        Ok(())
    }

    async fn lock_worker_capacity(
        connection: &mut PgConnection,
        input: AcquireSensorWorkloadInput,
    ) -> Result<bool> {
        let capabilities = sqlx::query_scalar::<_, Option<serde_json::Value>>(
            "SELECT capabilities FROM worker
             WHERE id = $1 AND meta->>'registration_incarnation' = $2 FOR UPDATE",
        )
        .bind(input.worker_id)
        .bind(input.worker_instance.to_string())
        .fetch_optional(&mut *connection)
        .await?
        .flatten();
        let Some(capabilities) = capabilities else {
            return Ok(false);
        };
        let max_concurrent = capabilities
            .get("max_concurrent_sensors")
            .and_then(|value| value.as_u64())
            .unwrap_or(10);
        let active_assignments = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sensor_workload_assignment AS assignment \
             JOIN sensor_workload AS workload ON workload.id = assignment.workload \
             WHERE assignment.worker = $1 \
               AND assignment.lease_expires_at > clock_timestamp() \
               AND workload.sensor <> $2",
        )
        .bind(input.worker_id)
        .bind(input.sensor_id)
        .fetch_one(connection)
        .await?;

        Ok(u64::try_from(active_assignments).unwrap_or(u64::MAX) < max_concurrent)
    }

    pub async fn renew(
        pool: &PgPool,
        sensor_id: Id,
        input: SensorWorkloadLeaseInput,
    ) -> Result<RenewEligibleSensorWorkloadOutcome> {
        // A cancelled renewal may still be blocked on a PostgreSQL row lock.
        // Dispose the connection unless transaction completion is acknowledged.
        let mut session = crate::db::SessionLease::acquire(pool).await?;
        let mut tx = session.begin().await?;
        super::schema_type::SchemaTypeRepository::lock_selection(&mut tx).await?;
        SensorAdmissionRepository::lock_workload_checks(&mut tx).await?;
        let worker = super::runtime::WorkerRepository::find_registration_for_share(
            &mut tx,
            input.fence.worker_id,
        )
        .await?;
        if !worker.is_some_and(|worker| {
            super::runtime::WorkerRepository::matches_registration_incarnation(
                &worker,
                input.fence.worker_instance,
            )
        }) {
            tx.commit().await?;
            session.release_clean();
            return Ok(RenewEligibleSensorWorkloadOutcome::OwnershipLost);
        }
        if !SensorAdmissionRepository::worker_is_eligible_for_active_workload(
            &mut tx,
            sensor_id,
            input.fence.worker_id,
        )
        .await?
        {
            tx.commit().await?;
            session.release_clean();
            return Ok(RenewEligibleSensorWorkloadOutcome::Ineligible);
        }

        let outcome = SensorWorkloadRepository::renew_with_conn(&mut tx, input)
            .await?
            .map(RenewEligibleSensorWorkloadOutcome::Renewed)
            .unwrap_or(RenewEligibleSensorWorkloadOutcome::OwnershipLost);
        tx.commit().await?;
        session.release_clean();
        Ok(outcome)
    }
}
