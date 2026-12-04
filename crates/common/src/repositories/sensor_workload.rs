use chrono::{DateTime, Utc};
use sqlx::{Executor, PgConnection, PgPool, Postgres, Transaction};
use std::time::Instant;
use uuid::Uuid;

use crate::{
    models::{
        Id, OwnedSensorWorkload, SensorWorkload, SensorWorkloadAssignment, SensorWorkloadFence,
        SensorWorkloadLease,
    },
    Error, Result,
};

const WORKLOAD_SELECT_COLUMNS: &str = "id, sensor, workload_key, pack_release, pack_release_digest, executable_snapshot, created, updated";
const WORKLOAD_SELECT_COLUMNS_QUALIFIED: &str =
    "workload.id, workload.sensor, workload.workload_key, \
    workload.pack_release, workload.pack_release_digest, workload.executable_snapshot, \
    workload.created, workload.updated";
const ASSIGNMENT_SELECT_COLUMNS: &str = "workload, worker, worker_instance, generation, \
     lease_expires_at, assigned_at, renewed_at, created, updated";

pub const DEFAULT_SENSOR_WORKLOAD_KEY: &str = "default";
const MAX_LEASE_SECONDS: i64 = 86_400;

#[derive(Debug, Clone, Copy)]
pub struct AcquireSensorWorkloadInput {
    pub sensor_id: Id,
    pub worker_id: Id,
    pub worker_instance: Uuid,
    pub lease_seconds: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct SensorWorkloadLeaseInput {
    pub fence: SensorWorkloadFence,
    pub lease_seconds: i64,
}

#[derive(Debug, Clone)]
pub enum AcquireSensorWorkloadOutcome {
    Acquired(SensorWorkloadLease),
    HeldByOther(SensorWorkloadAssignment),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct SensorLaunchRevision {
    pub definition_updated: DateTime<Utc>,
    pub release: Id,
    pub metadata_revision: Option<Id>,
}

pub struct SensorWorkloadRepository;

impl SensorWorkloadRepository {
    pub async fn find_by_id<'e, E>(executor: E, id: Id) -> Result<Option<SensorWorkload>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!("SELECT {WORKLOAD_SELECT_COLUMNS} FROM sensor_workload WHERE id = $1");
        Ok(sqlx::query_as(&query)
            .bind(id)
            .fetch_optional(executor)
            .await?)
    }

    pub async fn refresh_default_for_sensor(
        pool: &PgPool,
        sensor_id: Id,
    ) -> Result<SensorWorkload> {
        let mut tx = pool.begin().await?;
        let workload = Self::refresh_default_with_conn(&mut tx, sensor_id).await?;
        tx.commit().await?;
        Ok(workload)
    }

    pub(super) async fn refresh_default_with_conn(
        conn: &mut PgConnection,
        sensor_id: Id,
    ) -> Result<SensorWorkload> {
        Self::ensure_default_with_conn(conn, sensor_id).await?;
        Ok(sqlx::query_as::<_, SensorWorkload>(
            "UPDATE sensor_workload AS workload SET \
                 pack_release = pr.id, pack_release_digest = pr.digest, \
                 executable_snapshot = jsonb_build_object( \
                     'release', jsonb_build_object('id', pr.id, 'digest', pr.digest, 'content_path', pr.content_path) \
                 ) || executable.snapshot, updated = NOW() \
             FROM sensor s JOIN pack_release pr ON pr.id = s.managed_release \
             JOIN pack_release_executable executable ON executable.release = pr.id \
                  AND executable.component_kind = 'sensor' AND executable.component_id = s.id \
             WHERE workload.sensor = s.id AND workload.sensor = $1 AND workload.workload_key = $2 \
             RETURNING workload.id, workload.sensor, workload.workload_key, workload.pack_release, \
                 workload.pack_release_digest, workload.executable_snapshot, workload.created, workload.updated",
        )
        .bind(sensor_id)
        .bind(DEFAULT_SENSOR_WORKLOAD_KEY)
        .fetch_one(conn)
        .await?)
    }

    pub async fn ensure_default_for_sensor(pool: &PgPool, sensor_id: Id) -> Result<SensorWorkload> {
        let mut tx = pool.begin().await?;
        let workload = Self::ensure_default_with_conn(&mut tx, sensor_id).await?;
        tx.commit().await?;
        Ok(workload)
    }

    /// The desired launch source comes from the live projection. The default
    /// workload can still hold the previous pin after a pack is republished.
    pub async fn current_launch_revision<'e, E>(
        executor: E,
        sensor: Id,
    ) -> Result<Option<SensorLaunchRevision>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Ok(sqlx::query_as(
            "SELECT s.updated AS definition_updated, s.managed_release AS release,
                    revision.id AS metadata_revision
             FROM sensor s
             LEFT JOIN managed_sensor_metadata_current current ON current.sensor = s.id
             LEFT JOIN managed_sensor_metadata_revision revision
               ON revision.id = current.revision AND revision.release = s.managed_release
             WHERE s.id = $1 AND s.retired_at IS NULL AND s.managed_release IS NOT NULL",
        )
        .bind(sensor)
        .fetch_optional(executor)
        .await?)
    }

    pub async fn find_assignment(
        pool: &PgPool,
        workload_id: Id,
    ) -> Result<Option<SensorWorkloadAssignment>> {
        let assignment = sqlx::query_as::<_, SensorWorkloadAssignment>(&format!(
            "SELECT {ASSIGNMENT_SELECT_COLUMNS} \
             FROM sensor_workload_assignment WHERE workload = $1"
        ))
        .bind(workload_id)
        .fetch_optional(pool)
        .await?;
        Ok(assignment)
    }

    pub async fn acquire_or_renew(
        pool: &PgPool,
        input: AcquireSensorWorkloadInput,
    ) -> Result<AcquireSensorWorkloadOutcome> {
        validate_lease_seconds(input.lease_seconds)?;

        let mut tx = pool.begin().await?;
        let outcome = Self::acquire_or_renew_with_conn(&mut tx, input).await?;
        tx.commit().await?;
        Ok(outcome)
    }

    pub(super) async fn acquire_or_renew_with_conn(
        connection: &mut PgConnection,
        input: AcquireSensorWorkloadInput,
    ) -> Result<AcquireSensorWorkloadOutcome> {
        validate_lease_seconds(input.lease_seconds)?;
        let workload = Self::ensure_default_with_conn(connection, input.sensor_id).await?;
        let assignment = Self::lock_assignment(connection, workload.id).await?;

        let now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *connection)
            .await?;
        let same_owner = assignment.worker == Some(input.worker_id)
            && assignment.worker_instance == Some(input.worker_instance);
        let available = assignment.worker.is_none()
            || assignment
                .lease_expires_at
                .is_some_and(|expiry| expiry <= now)
            || same_owner;

        if !available {
            return Ok(AcquireSensorWorkloadOutcome::HeldByOther(assignment));
        }

        let lease = sqlx::query_as::<_, SensorWorkloadLease>(
            "UPDATE sensor_workload_assignment AS assignment \
             SET worker = $2, worker_instance = $3, \
                 lease_expires_at = $4 + make_interval(secs => $5::double precision), \
                 assigned_at = CASE \
                     WHEN worker = $2 AND worker_instance = $3 THEN assigned_at \
                     ELSE $4 \
                 END, \
                 renewed_at = $4 \
             WHERE assignment.workload = $1 \
             RETURNING assignment.workload AS workload_id, $6::BIGINT AS sensor_id, \
                        worker AS worker_id, worker_instance, generation, lease_expires_at",
        )
        .bind(workload.id)
        .bind(input.worker_id)
        .bind(input.worker_instance)
        .bind(now)
        .bind(input.lease_seconds)
        .bind(input.sensor_id)
        .fetch_one(&mut *connection)
        .await?;
        Ok(AcquireSensorWorkloadOutcome::Acquired(lease))
    }

    pub(super) async fn lock_assignment(
        connection: &mut PgConnection,
        workload: Id,
    ) -> Result<SensorWorkloadAssignment> {
        sqlx::query(
            "INSERT INTO sensor_workload_assignment (workload) VALUES ($1) \
             ON CONFLICT (workload) DO NOTHING",
        )
        .bind(workload)
        .execute(&mut *connection)
        .await?;

        Ok(sqlx::query_as::<_, SensorWorkloadAssignment>(&format!(
            "SELECT {ASSIGNMENT_SELECT_COLUMNS} FROM sensor_workload_assignment \
             WHERE workload = $1 FOR UPDATE"
        ))
        .bind(workload)
        .fetch_one(&mut *connection)
        .await?)
    }

    pub async fn begin_process(
        pool: &PgPool,
        lease: SensorWorkloadLease,
    ) -> Result<Option<OwnedSensorWorkload>> {
        let mut tx = pool.begin().await?;
        let workload = Self::begin_process_with_conn(&mut tx, lease).await?;
        tx.commit().await?;
        Ok(workload)
    }

    pub(super) async fn begin_process_with_conn(
        connection: &mut PgConnection,
        lease: SensorWorkloadLease,
    ) -> Result<Option<OwnedSensorWorkload>> {
        super::schema_type::SchemaTypeRepository::lock_selection(connection).await?;
        // Generation changes need a stronger lock than ordinary lease changes
        // so terminal process writes can fence admission without blocking release.
        let retained = sqlx::query_scalar::<_, Id>(
            "SELECT workload FROM sensor_workload_assignment
             WHERE workload = $1 AND worker = $2 AND worker_instance = $3 AND generation = $4
             FOR UPDATE",
        )
        .bind(lease.workload_id)
        .bind(lease.worker_id)
        .bind(lease.worker_instance)
        .bind(lease.generation)
        .fetch_optional(&mut *connection)
        .await?;
        if retained.is_none() {
            return Ok(None);
        }
        let mut owned = sqlx::query_as::<_, OwnedSensorWorkload>(
            "UPDATE sensor_workload_assignment AS assignment \
              SET generation = generation + 1, renewed_at = clock_timestamp() \
             FROM sensor_workload AS workload JOIN sensor ON sensor.id = workload.sensor \
             WHERE assignment.workload = $1 \
               AND assignment.workload = workload.id \
               AND assignment.worker = $2 \
               AND assignment.worker_instance = $3 \
               AND assignment.generation = $4 \
               AND assignment.lease_expires_at > clock_timestamp() \
             RETURNING assignment.workload AS workload_id, workload.sensor AS sensor_id, \
                       assignment.worker AS worker_id, assignment.worker_instance, \
                        assignment.generation, assignment.lease_expires_at, sensor.updated AS definition_updated, workload.pack_release, \
                        workload.pack_release_digest, workload.executable_snapshot",
        )
        .bind(lease.workload_id)
        .bind(lease.worker_id)
        .bind(lease.worker_instance)
        .bind(lease.generation)
        .fetch_optional(&mut *connection)
        .await?;
        if let Some(workload) = &mut owned {
            super::managed_sensor_metadata::ManagedSensorMetadataRepository::select_generation(
                connection, workload,
            )
            .await?;
        }
        Ok(owned)
    }

    pub async fn renew(
        pool: &PgPool,
        input: SensorWorkloadLeaseInput,
    ) -> Result<Option<OwnedSensorWorkload>> {
        let mut tx = pool.begin().await?;
        let workload = Self::renew_with_conn(&mut tx, input).await?;
        tx.commit().await?;
        Ok(workload)
    }

    pub(super) async fn renew_with_conn(
        connection: &mut PgConnection,
        input: SensorWorkloadLeaseInput,
    ) -> Result<Option<OwnedSensorWorkload>> {
        validate_lease_seconds(input.lease_seconds)?;
        super::schema_type::SchemaTypeRepository::lock_selection(connection).await?;
        let mut owned = sqlx::query_as::<_, OwnedSensorWorkload>(
            "UPDATE sensor_workload_assignment AS assignment \
             SET lease_expires_at = clock_timestamp() + make_interval(secs => $5::double precision), \
                 renewed_at = clock_timestamp() \
             FROM sensor_workload AS workload JOIN sensor ON sensor.id = workload.sensor \
             WHERE assignment.workload = $1 \
               AND assignment.workload = workload.id \
               AND assignment.worker = $2 \
               AND assignment.worker_instance = $3 \
               AND assignment.generation = $4 \
               AND assignment.lease_expires_at > clock_timestamp() \
             RETURNING assignment.workload AS workload_id, workload.sensor AS sensor_id, \
                       assignment.worker AS worker_id, assignment.worker_instance, \
                        assignment.generation, assignment.lease_expires_at, sensor.updated AS definition_updated, workload.pack_release, \
                        workload.pack_release_digest, workload.executable_snapshot",
        )
        .bind(input.fence.workload_id)
        .bind(input.fence.worker_id)
        .bind(input.fence.worker_instance)
        .bind(input.fence.generation)
        .bind(input.lease_seconds)
        .fetch_optional(&mut *connection)
        .await?;
        if let Some(workload) = &mut owned {
            super::managed_sensor_metadata::ManagedSensorMetadataRepository::restore_generation(
                connection, workload,
            )
            .await?;
        }
        Ok(owned)
    }

    pub async fn release(pool: &PgPool, fence: SensorWorkloadFence) -> Result<bool> {
        let mut session = crate::db::SessionLease::acquire(pool).await?;
        let released = Self::release_with_conn(&mut *session, fence).await?;
        session.release_clean();
        Ok(released)
    }

    pub async fn release_with_lock_timeout(
        pool: &PgPool,
        fence: SensorWorkloadFence,
        lock_timeout: std::time::Duration,
    ) -> Result<bool> {
        let mut session = crate::db::SessionLease::acquire(pool).await?;
        session.begin_transaction().await?;
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(format!("{}ms", lock_timeout.as_millis().max(1)))
            .execute(&mut *session)
            .await?;
        let released = Self::release_with_conn(&mut *session, fence).await;
        match released {
            Ok(released) => {
                session.commit_transaction().await?;
                session.release_clean();
                Ok(released)
            }
            Err(error) => {
                session.rollback_transaction().await?;
                session.release_clean();
                Err(error)
            }
        }
    }

    pub(super) async fn release_with_conn<'e>(
        connection: impl Executor<'e, Database = Postgres>,
        fence: SensorWorkloadFence,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE sensor_workload_assignment \
             SET worker = NULL, worker_instance = NULL, lease_expires_at = NULL, \
                 assigned_at = NULL, renewed_at = NULL \
             WHERE workload = $1 AND worker = $2 AND worker_instance = $3 \
               AND generation = $4",
        )
        .bind(fence.workload_id)
        .bind(fence.worker_id)
        .bind(fence.worker_instance)
        .bind(fence.generation)
        .execute(connection)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn is_current_fence(pool: &PgPool, fence: SensorWorkloadFence) -> Result<bool> {
        let mut tx = pool.begin().await?;
        let current = Self::is_current_fence_in(&mut tx, fence).await?;
        tx.commit().await?;
        Ok(current)
    }

    pub async fn is_current_fence_in(
        tx: &mut Transaction<'_, Postgres>,
        fence: SensorWorkloadFence,
    ) -> Result<bool> {
        super::schema_type::SchemaTypeRepository::lock_selection(tx).await?;
        let current = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS ( \
                 SELECT 1 FROM sensor_workload_assignment \
                 WHERE workload = $1 AND worker = $2 AND worker_instance = $3 \
                   AND generation = $4 AND lease_expires_at > clock_timestamp() \
             )",
        )
        .bind(fence.workload_id)
        .bind(fence.worker_id)
        .bind(fence.worker_instance)
        .bind(fence.generation)
        .fetch_one(&mut **tx)
        .await?;
        if current {
            super::manager_sensor::ManagerSensorRepository::retain_owner(
                tx,
                fence.workload_id,
                fence.generation,
            )
            .await?;
            super::managed_sensor_metadata::ManagedSensorMetadataRepository::validate_generation(
                tx,
                fence.workload_id,
                fence.generation,
            )
            .await?;
        }
        Ok(current)
    }

    pub async fn is_current_fence_for_sensor_scope(
        pool: &PgPool,
        fence: SensorWorkloadFence,
        sensor_ref: &str,
        pack_ref: &str,
    ) -> Result<bool> {
        Ok(
            Self::current_fence_deadline_for_sensor_scope(pool, fence, sensor_ref, pack_ref)
                .await?
                .is_some_and(|deadline| Instant::now() < deadline),
        )
    }

    /// Check the live workload scope for a log append or seal. The route must
    /// still verify that the log belongs to this generation before mutating it.
    pub async fn is_current_fence_for_sensor_log(
        pool: &PgPool,
        fence: SensorWorkloadFence,
        sensor_ref: &str,
        pack_ref: &str,
    ) -> Result<bool> {
        Ok(
            Self::scoped_fence_deadline(pool, fence, sensor_ref, pack_ref, false)
                .await?
                .is_some_and(|deadline| Instant::now() < deadline),
        )
    }

    /// Return the database lease on the local monotonic clock for a launch that
    /// still needs to acquire its process-start guard.
    pub async fn current_fence_deadline_for_sensor_scope(
        pool: &PgPool,
        fence: SensorWorkloadFence,
        sensor_ref: &str,
        pack_ref: &str,
    ) -> Result<Option<Instant>> {
        Self::scoped_fence_deadline(pool, fence, sensor_ref, pack_ref, true).await
    }

    async fn scoped_fence_deadline(
        pool: &PgPool,
        fence: SensorWorkloadFence,
        sensor_ref: &str,
        pack_ref: &str,
        require_enabled: bool,
    ) -> Result<Option<Instant>> {
        let mut tx = pool.begin().await?;
        let deadline = Self::retain_scoped_fence_deadline(
            &mut tx,
            fence,
            sensor_ref,
            pack_ref,
            require_enabled,
        )
        .await?;
        tx.commit().await?;
        Ok(deadline)
    }

    /// Retain the exact workload and its admission through process spawn.
    pub async fn retain_launch_fence(
        tx: &mut Transaction<'_, Postgres>,
        fence: SensorWorkloadFence,
        sensor_ref: &str,
        pack_ref: &str,
    ) -> Result<Option<Instant>> {
        use crate::models::enums::WorkerStatus;

        super::schema_type::SchemaTypeRepository::lock_selection(tx).await?;
        super::sensor_admission::SensorAdmissionRepository::lock_workload_checks(tx).await?;
        // Match the admission lock order. Hold the worker row through spawn
        // so a concurrent cordon is ordered against the retained launch.
        let worker =
            super::runtime::WorkerRepository::find_registration_for_share(tx, fence.worker_id)
                .await?;
        if !worker.is_some_and(|worker| {
            !worker.cordoned
                && worker.status == Some(WorkerStatus::Active)
                && super::runtime::WorkerRepository::matches_registration_incarnation(
                    &worker,
                    fence.worker_instance,
                )
        }) {
            return Ok(None);
        }
        let sensor =
            sqlx::query_scalar::<_, Id>("SELECT sensor FROM sensor_workload WHERE id = $1")
                .bind(fence.workload_id)
                .fetch_optional(&mut **tx)
                .await?;
        let Some(sensor) = sensor else {
            return Ok(None);
        };
        if !super::sensor_admission::SensorAdmissionRepository::worker_is_eligible_for_active_workload(
            tx, sensor, fence.worker_id,
        )
        .await?
        {
            return Ok(None);
        }
        Self::retain_scoped_fence_deadline(tx, fence, sensor_ref, pack_ref, true).await
    }

    async fn retain_scoped_fence_deadline(
        tx: &mut Transaction<'_, Postgres>,
        fence: SensorWorkloadFence,
        sensor_ref: &str,
        pack_ref: &str,
        require_enabled: bool,
    ) -> Result<Option<Instant>> {
        super::schema_type::SchemaTypeRepository::lock_selection(tx).await?;
        let lease_deadline = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT assignment.lease_expires_at
             FROM sensor_workload_assignment AS assignment
             JOIN sensor_workload AS workload ON workload.id = assignment.workload
             JOIN sensor ON sensor.id = workload.sensor
             WHERE assignment.workload = $1
               AND assignment.worker = $2
               AND assignment.worker_instance = $3
               AND assignment.generation = $4
               AND assignment.lease_expires_at > clock_timestamp()
               AND sensor.ref = $5
               AND sensor.pack_ref = $6
               AND (NOT $7 OR sensor.effective_enabled)
               AND sensor.retired_at IS NULL
             FOR SHARE OF assignment, sensor",
        )
        .bind(fence.workload_id)
        .bind(fence.worker_id)
        .bind(fence.worker_instance)
        .bind(fence.generation)
        .bind(sensor_ref)
        .bind(pack_ref)
        .bind(require_enabled)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(lease_deadline) = lease_deadline else {
            return Ok(None);
        };
        let session_deadline = super::manager_sensor::ManagerSensorRepository::retain_owner(
            tx,
            fence.workload_id,
            fence.generation,
        )
        .await?;
        super::managed_sensor_metadata::ManagedSensorMetadataRepository::validate_generation(
            tx,
            fence.workload_id,
            fence.generation,
        )
        .await?;
        let deadline =
            session_deadline.map_or(lease_deadline, |session| session.min(lease_deadline));
        let deadline = sample_freshness_deadline(tx, deadline).await?;
        Ok(Some(deadline))
    }

    pub async fn pack_release_for_current_fence(
        pool: &PgPool,
        fence: SensorWorkloadFence,
    ) -> Result<Option<Id>> {
        let mut tx = pool.begin().await?;
        super::schema_type::SchemaTypeRepository::lock_selection(&mut tx).await?;
        let release=sqlx::query_scalar(
            "SELECT COALESCE(metadata.release,(binding.binding->'executable'->'release'->>'id')::BIGINT,workload.pack_release) \
             FROM sensor_workload_assignment AS assignment \
             JOIN sensor_workload AS workload ON workload.id = assignment.workload \
             LEFT JOIN managed_sensor_generation admitted ON admitted.workload=assignment.workload AND admitted.generation=assignment.generation \
             LEFT JOIN managed_sensor_metadata_revision metadata ON metadata.id=admitted.revision \
             LEFT JOIN sensor_generation_schema_binding binding ON binding.workload=assignment.workload AND binding.generation=assignment.generation \
             WHERE assignment.workload = $1 \
               AND assignment.worker = $2 \
               AND assignment.worker_instance = $3 \
               AND assignment.generation = $4 \
               AND assignment.lease_expires_at > clock_timestamp()",
        )
        .bind(fence.workload_id)
        .bind(fence.worker_id)
        .bind(fence.worker_instance)
        .bind(fence.generation)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        if release.is_some() {
            super::manager_sensor::ManagerSensorRepository::retain_owner(
                &mut tx,
                fence.workload_id,
                fence.generation,
            )
            .await?;
            super::managed_sensor_metadata::ManagedSensorMetadataRepository::validate_generation(
                &mut tx,
                fence.workload_id,
                fence.generation,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(release)
    }

    pub async fn lock_current_fence(
        tx: &mut Transaction<'_, Postgres>,
        sensor_id: Id,
        fence: SensorWorkloadFence,
    ) -> Result<bool> {
        Ok(Self::lock_current_fence_workload(tx, sensor_id, fence)
            .await?
            .is_some())
    }

    pub async fn lock_current_fence_workload(
        tx: &mut Transaction<'_, Postgres>,
        sensor_id: Id,
        fence: SensorWorkloadFence,
    ) -> Result<Option<SensorWorkload>> {
        let Some((mut workload, binding)) =
            Self::lock_current_fence_workload_with_binding(tx, sensor_id, fence).await?
        else {
            return Ok(None);
        };
        if let Some(binding) = binding {
            workload.pack_release = Some(binding.executable.release.id);
            workload.pack_release_digest = Some(binding.executable.release.digest.clone());
            workload.executable_snapshot = Some(serde_json::to_value(binding.executable)?);
        }
        Ok(Some(workload))
    }

    async fn lock_current_fence_workload_with_binding(
        tx: &mut Transaction<'_, Postgres>,
        sensor_id: Id,
        fence: SensorWorkloadFence,
    ) -> Result<
        Option<(
            SensorWorkload,
            Option<crate::sensor_schema::SensorGenerationBinding>,
        )>,
    > {
        super::schema_type::SchemaTypeRepository::lock_selection(tx).await?;
        let workload = sqlx::query_as::<_, SensorWorkload>(&format!(
            "SELECT {WORKLOAD_SELECT_COLUMNS_QUALIFIED} \
             FROM sensor_workload_assignment AS assignment \
             JOIN sensor_workload AS workload ON workload.id = assignment.workload \
             WHERE assignment.workload = $1 \
               AND workload.sensor = $2 \
               AND assignment.worker = $3 \
               AND assignment.worker_instance = $4 \
               AND assignment.generation = $5 \
               AND assignment.lease_expires_at > clock_timestamp() \
              FOR NO KEY UPDATE OF assignment"
        ))
        .bind(fence.workload_id)
        .bind(sensor_id)
        .bind(fence.worker_id)
        .bind(fence.worker_instance)
        .bind(fence.generation)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(workload) = workload else {
            return Ok(None);
        };
        super::manager_sensor::ManagerSensorRepository::retain_owner(
            tx,
            fence.workload_id,
            fence.generation,
        )
        .await?;
        super::managed_sensor_metadata::ManagedSensorMetadataRepository::validate_generation(
            tx,
            fence.workload_id,
            fence.generation,
        )
        .await?;
        let binding = super::sensor_schema::SensorSchemaRepository::find(
            &mut **tx,
            fence.workload_id,
            fence.generation,
        )
        .await?
        .map(|(_, binding, _)| binding);
        Ok(Some((workload, binding)))
    }

    /// Retain the registered local sensor process and its assignment while it
    /// publishes a staged file. A disabled sensor may still have a live assignment.
    pub async fn lock_local_file_delivery(
        tx: &mut Transaction<'_, Postgres>,
        delivery: &crate::sensor_file_delivery::SensorFileDelivery,
    ) -> Result<()> {
        super::schema_type::SchemaTypeRepository::lock_selection(tx).await?;
        let fence = delivery.fence;
        let registered: Option<bool> = sqlx::query_scalar(
            "SELECT TRUE FROM worker WHERE id = $1 AND worker_role = 'sensor'
             AND meta->>'registration_incarnation' = $2 FOR SHARE",
        )
        .bind(fence.worker_id)
        .bind(fence.worker_instance.to_string())
        .fetch_optional(&mut **tx)
        .await?;
        let denied = || Error::PermissionDenied("Sensor file delivery source unavailable".into());
        if registered.is_none() {
            return Err(denied());
        }
        let (_, binding) =
            Self::lock_current_fence_workload_with_binding(tx, delivery.sensor_id, fence)
                .await?
                .ok_or_else(denied)?;
        let binding = binding.ok_or_else(denied)?;
        if binding.executable.sensor.r#ref != delivery.sensor_ref {
            return Err(denied());
        }
        Ok(())
    }

    pub async fn retained_deadline(
        conn: &mut PgConnection,
        fence: SensorWorkloadFence,
    ) -> Result<DateTime<Utc>> {
        let deadline = Self::retained_assignment_deadline(conn, fence).await?;
        let session = super::manager_sensor::ManagerSensorRepository::retain_owner(
            conn,
            fence.workload_id,
            fence.generation,
        )
        .await?;
        Ok(session.map_or(deadline, |session| deadline.min(session)))
    }

    /// The admitted assignment deadline, independent of manager session renewal.
    pub async fn retained_assignment_deadline(
        conn: &mut PgConnection,
        fence: SensorWorkloadFence,
    ) -> Result<DateTime<Utc>> {
        sqlx::query_scalar(
            "SELECT lease_expires_at FROM sensor_workload_assignment
             WHERE workload=$1 AND generation=$2 AND worker=$3 AND worker_instance=$4
               AND lease_expires_at>clock_timestamp() FOR SHARE",
        )
        .bind(fence.workload_id)
        .bind(fence.generation)
        .bind(fence.worker_id)
        .bind(fence.worker_instance)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::PermissionDenied("Sensor lease unavailable".into()))
    }

    /// Sample a database deadline for a remote manager without relying on its
    /// wall clock. Floor fractional milliseconds so the wire value never rounds up.
    pub async fn remaining_lease_ms(
        conn: &mut PgConnection,
        deadline: DateTime<Utc>,
    ) -> Result<u64> {
        let database_now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(conn)
            .await?;
        Ok(u64::try_from((deadline - database_now).num_milliseconds()).unwrap_or(0))
    }

    /// Retain the assignment and express its limit on the caller's monotonic
    /// clock so subsequent I/O and commit waits need no wall-clock comparison.
    pub async fn retained_freshness_deadline(
        conn: &mut PgConnection,
        fence: SensorWorkloadFence,
    ) -> Result<Instant> {
        let deadline = Self::retained_deadline(conn, fence).await?;
        sample_freshness_deadline(conn, deadline).await
    }

    /// Repeat after any target wait while retaining lock_current_fence_workload's
    /// assignment and generation protection. No lease deadline is historical authority.
    pub async fn recheck_locked_fence(
        tx: &mut Transaction<'_, Postgres>,
        sensor_id: Id,
        fence: SensorWorkloadFence,
    ) -> Result<()> {
        super::manager_sensor::ManagerSensorRepository::retain_owner(
            tx,
            fence.workload_id,
            fence.generation,
        )
        .await?;
        super::managed_sensor_metadata::ManagedSensorMetadataRepository::validate_generation(
            tx,
            fence.workload_id,
            fence.generation,
        )
        .await?;
        // Sample the lease clock after metadata validation and all its waits.
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sensor_workload_assignment a JOIN sensor_workload w ON w.id=a.workload WHERE a.workload=$1 AND w.sensor=$2 AND a.worker=$3 AND a.worker_instance=$4 AND a.generation=$5 AND a.lease_expires_at>clock_timestamp())",
        ).bind(fence.workload_id).bind(sensor_id).bind(fence.worker_id)
            .bind(fence.worker_instance).bind(fence.generation).fetch_one(&mut **tx).await?;
        if !current {
            return Err(Error::PermissionDenied(
                "Sensor log source is no longer current".into(),
            ));
        }
        Ok(())
    }

    pub async fn rule_is_member(
        tx: &mut Transaction<'_, Postgres>,
        sensor_id: Id,
        workload_id: Id,
        rule_id: Id,
        trigger_id: Id,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS ( \
                 SELECT 1 \
                 FROM sensor_workload sw \
                 JOIN rule r ON r.id = $3 AND r.effective_enabled AND r.retired_at IS NULL \
                 JOIN trigger t ON t.id = r.trigger AND t.id = $4 AND t.effective_enabled AND t.retired_at IS NULL \
                 JOIN sensor s ON s.id = sw.sensor AND s.effective_enabled AND s.retired_at IS NULL \
                 WHERE sw.id = $2 AND sw.sensor = $1 AND t.sensor = sw.sensor \
             )",
        )
        .bind(sensor_id)
        .bind(workload_id)
        .bind(rule_id)
        .bind(trigger_id)
        .fetch_one(&mut **tx)
        .await?)
    }

    pub async fn trigger_is_member(
        tx: &mut Transaction<'_, Postgres>,
        sensor_id: Id,
        workload_id: Id,
        trigger_id: Id,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS ( \
                 SELECT 1 \
                 FROM sensor_workload sw \
                 JOIN trigger t ON t.id = $3 AND t.effective_enabled AND t.retired_at IS NULL \
                 JOIN sensor s ON s.id = sw.sensor AND s.effective_enabled AND s.retired_at IS NULL \
                 WHERE sw.id = $2 AND sw.sensor = $1 AND t.sensor = sw.sensor \
             )",
        )
        .bind(sensor_id)
        .bind(workload_id)
        .bind(trigger_id)
        .fetch_one(&mut **tx)
        .await?)
    }

    pub(super) async fn ensure_default_with_conn(
        conn: &mut PgConnection,
        sensor_id: Id,
    ) -> Result<SensorWorkload> {
        sqlx::query(
            "INSERT INTO sensor_workload (sensor, workload_key, pack_release, pack_release_digest, executable_snapshot) \
             SELECT s.id, $2, pr.id, pr.digest, jsonb_build_object( \
                  'release', jsonb_build_object('id', pr.id, 'digest', pr.digest, 'content_path', pr.content_path) \
              ) || executable.snapshot \
             FROM sensor s JOIN pack_release pr ON pr.id = s.managed_release \
             JOIN pack_release_executable executable ON executable.release = pr.id \
                  AND executable.component_kind = 'sensor' AND executable.component_id = s.id \
             WHERE s.id = $1 \
             ON CONFLICT (sensor, workload_key) DO NOTHING",
        )
        .bind(sensor_id)
        .bind(DEFAULT_SENSOR_WORKLOAD_KEY)
        .execute(&mut *conn)
        .await?;

        let workload = sqlx::query_as::<_, SensorWorkload>(&format!(
            "SELECT {WORKLOAD_SELECT_COLUMNS} FROM sensor_workload \
             WHERE sensor = $1 AND workload_key = $2"
        ))
        .bind(sensor_id)
        .bind(DEFAULT_SENSOR_WORKLOAD_KEY)
        .fetch_one(conn)
        .await?;
        Ok(workload)
    }
}

async fn sample_freshness_deadline(
    conn: &mut PgConnection,
    deadline: DateTime<Utc>,
) -> Result<Instant> {
    // Starting before the query charges its whole round trip to the lease.
    let sampling_started = Instant::now();
    let database_now = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await?;
    Ok(conservative_deadline(
        sampling_started,
        deadline,
        database_now,
    ))
}

fn conservative_deadline(
    sampling_started: Instant,
    deadline: DateTime<Utc>,
    database_now: DateTime<Utc>,
) -> Instant {
    (deadline - database_now)
        .to_std()
        .ok()
        .and_then(|remaining| sampling_started.checked_add(remaining))
        .unwrap_or(sampling_started)
}

fn validate_lease_seconds(lease_seconds: i64) -> Result<()> {
    if !(1..=MAX_LEASE_SECONDS).contains(&lease_seconds) {
        return Err(Error::validation(format!(
            "lease_seconds must be between 1 and {MAX_LEASE_SECONDS}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{conservative_deadline, validate_lease_seconds, MAX_LEASE_SECONDS};
    use chrono::{DateTime, TimeDelta};
    use std::time::{Duration, Instant};

    #[test]
    fn sensor_deadline_accounts_for_time_spent_waiting() {
        let database_now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let deadline = database_now + TimeDelta::milliseconds(900);
        let start = Instant::now();
        assert_eq!(
            conservative_deadline(start, deadline, database_now),
            start + Duration::from_millis(900)
        );
        assert_eq!(
            conservative_deadline(
                start,
                database_now - TimeDelta::milliseconds(1),
                database_now
            ),
            start
        );
    }

    #[test]
    fn lease_duration_must_be_positive() {
        assert!(validate_lease_seconds(1).is_ok());
        assert!(validate_lease_seconds(0).is_err());
        assert!(validate_lease_seconds(-1).is_err());
        assert!(validate_lease_seconds(MAX_LEASE_SECONDS + 1).is_err());
    }
}
