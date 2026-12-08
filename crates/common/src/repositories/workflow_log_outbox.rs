use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::models::artifact_version::ArtifactVersion;
use crate::models::log_stream::WorkflowLogOutboxRecord;
use crate::{Error, Result};

use super::runtime_authority::{ApprovalEffectFence, RuntimeOwner};
use super::{ExecutionRepository, FindById};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryRebase {
    Rebased {
        next_sequence: i64,
        attempt_count: i32,
    },
    Sealed,
    Incompatible,
}

/// State observed by the same statement that attempts the fenced claim.
#[derive(Debug)]
pub enum WorkflowLogClaim {
    Claimed(WorkflowLogOutboxRecord),
    /// A live head exists but is locked, leased, delayed, or otherwise unavailable.
    Pending,
    Empty,
}

pub const WORKFLOW_LOG_WAKEUP_CHANNEL: &str = "workflow_log_outbox_ready";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowLogProducer {
    pub execution: i64,
    pub workflow: i64,
    pub admission: i64,
    pub outbox: i64,
}

enum WorkflowLogOperation {
    Append {
        sequence: i64,
        size: i64,
        digest: String,
    },
    Seal,
}

pub struct WorkflowLogEffect {
    pub producer: WorkflowLogProducer,
    pub fence: ApprovalEffectFence,
    operation: WorkflowLogOperation,
}

fn delivery_denied() -> Error {
    Error::PermissionDenied("Recorded workflow log delivery is unavailable".into())
}

impl WorkflowLogEffect {
    pub fn require_append(&self, sequence: i64, size: i64, sha256: &str) -> Result<()> {
        if matches!(&self.operation, WorkflowLogOperation::Append {
            sequence: expected_sequence, size: expected_size, digest
        } if (*expected_sequence, *expected_size, digest.as_str()) == (sequence, size, sha256))
        {
            Ok(())
        } else {
            Err(delivery_denied())
        }
    }

    pub fn require_seal(&self, truncated: bool) -> Result<()> {
        if !truncated && matches!(self.operation, WorkflowLogOperation::Seal) {
            Ok(())
        } else {
            Err(delivery_denied())
        }
    }
}

pub struct WorkflowLogOutboxRepository;

impl WorkflowLogOutboxRepository {
    /// Lock the exact native producer and claimed outbox operation before any
    /// artifact write. The claim's attempt and lifetime fence retries without
    /// granting the dispatcher an execution token or general artifact access.
    pub async fn require_recorded_delivery(
        conn: &mut PgConnection,
        credential: &crate::log_delivery::WorkflowCredential,
        execution: i64,
    ) -> Result<WorkflowLogEffect> {
        use super::execution_admission::ExecutionAdmissionRepository as Admission;

        let workflow: (i64, i64) = sqlx::query_as(
            "SELECT w.id, w.workflow_def FROM workflow_execution w \
             JOIN workflow_log_outbox o ON o.workflow_execution=w.id \
             WHERE w.execution=$1 AND o.id=$2 FOR SHARE OF w",
        )
        .bind(execution)
        .bind(credential.outbox)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(delivery_denied)?;
        let (admission, authority) = Box::pin(Admission::require_with_fence(
            conn,
            RuntimeOwner::Execution(execution),
        ))
        .await?;
        Self::require_native_snapshot(conn, execution, workflow.1).await?;
        let retained: (String, Option<i64>, Option<Vec<u8>>, DateTime<Utc>) = sqlx::query_as(
            "SELECT o.kind,o.delivery_sequence,o.payload,o.claim_expires_at \
             FROM workflow_log_outbox o JOIN workflow_execution w ON o.workflow_execution=w.id \
             JOIN execution e ON e.id=w.execution \
             JOIN artifact_version v ON v.execution=e.id \
             JOIN artifact a ON a.id=v.artifact \
             WHERE o.id=$1 AND w.id=$2 AND v.id=$3 AND o.claimed_by=$4 AND o.attempt_count=$5 \
               AND o.is_head AND o.delivered_at IS NULL AND o.failed_at IS NULL \
               AND o.claim_expires_at > clock_timestamp() AND e.worker IS NULL \
               AND NOT EXISTS(SELECT 1 FROM worker_delivery_context c WHERE c.execution=e.id) \
               AND v.meta->>'kind'='workflow_log' AND a.ref=e.action_ref || '.workflow.log' \
               AND a.owner=e.action_ref AND a.scope='action' \
             FOR SHARE OF o,e",
        )
        .bind(credential.outbox)
        .bind(workflow.0)
        .bind(credential.version)
        .bind(credential.claim)
        .bind(credential.attempt)
        .fetch_optional(conn)
        .await?
        .ok_or_else(delivery_denied)?;
        let (kind, sequence, body, expires) = retained;
        let operation = match (kind.as_str(), sequence, body) {
            ("append", Some(sequence), Some(payload)) if sequence >= 0 && !payload.is_empty() => {
                WorkflowLogOperation::Append {
                    sequence,
                    size: i64::try_from(payload.len()).map_err(|_| delivery_denied())?,
                    digest: Sha256::digest(&payload)
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect(),
                }
            }
            ("seal", _, None) => WorkflowLogOperation::Seal,
            _ => return Err(delivery_denied()),
        };
        Ok(WorkflowLogEffect {
            producer: WorkflowLogProducer {
                execution,
                workflow: workflow.0,
                admission: admission.id,
                outbox: credential.outbox,
            },
            fence: authority.intersect(&ApprovalEffectFence::from_input_approval(Some(expires))?),
            operation,
        })
    }

    /// A closed activity log carries the server's exact native outbox producer
    /// in the immutable close selection. Mutable log metadata is not proof.
    pub async fn require_published_recorded_delivery(
        conn: &mut PgConnection,
        selected: &ArtifactVersion,
    ) -> Result<ApprovalEffectFence> {
        use super::execution_admission::ExecutionAdmissionRepository as Admission;

        let execution = selected.execution.ok_or_else(delivery_denied)?;
        let (workflow, definition): (i64, i64) = sqlx::query_as(
            "SELECT id,workflow_def FROM workflow_execution WHERE execution=$1 FOR SHARE",
        )
        .bind(execution)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(delivery_denied)?;
        let (admission, fence) = Box::pin(Admission::require_with_fence(
            conn,
            RuntimeOwner::Execution(execution),
        ))
        .await?;
        let (action, pack) = Self::require_native_snapshot(conn, execution, definition).await?;
        let binding: serde_json::Value = sqlx::query_scalar(
            r#"SELECT s.close_input#>'{producer,binding}'
               FROM log_stream s JOIN artifact_version v ON v.id=s.artifact_version
               JOIN artifact a ON a.id=v.artifact JOIN execution e ON e.id=v.execution
               JOIN artifact_runtime_owner_binding b ON b.artifact=a.id
               WHERE v.id=$1 AND e.id=$2 AND v.artifact=$3
                 AND v.object_key IS NOT DISTINCT FROM $4 AND v.provider_version IS NOT DISTINCT FROM $5
                 AND v.sha256 IS NOT DISTINCT FROM $6 AND v.size_bytes IS NOT DISTINCT FROM $7
                 AND v.file_path IS NOT DISTINCT FROM $8 AND v.version=$9
                 AND e.worker IS NULL AND e.action=$10
                 AND b.owner_type='action' AND b.owner_id=$10 AND b.managing_pack=$11
                 AND NOT EXISTS(SELECT 1 FROM worker_delivery_context c WHERE c.execution=e.id)
                 AND a.scope='action' AND a.owner=e.action_ref AND a.ref=e.action_ref || '.workflow.log'
                 AND a.type='file_text' AND a.classification='general'
                 AND v.meta->>'kind'='workflow_log'
                 AND NOT (COALESCE(v.meta, '{}'::JSONB) ?| ARRAY['log_encoding','encrypted_log_manifest'])
                 AND v.body_state='ready' AND s.backend='object_segments' AND s.sealed
                 AND s.close_phase='published' AND NOT s.truncated AND s.total_bytes=v.size_bytes
                 AND s.close_input->'producer'->>'kind'='native_workflow'
                 AND s.close_input->'proof'='{"kind":"plain"}'::JSONB
               FOR SHARE OF e"#,
        )
        .bind(selected.id).bind(execution).bind(selected.artifact)
        .bind(&selected.object_key).bind(&selected.provider_version).bind(&selected.sha256)
        .bind(selected.size_bytes).bind(&selected.file_path).bind(selected.version)
        .bind(action).bind(pack).fetch_optional(&mut *conn).await?.ok_or_else(delivery_denied)?;
        let source: WorkflowLogProducer =
            serde_json::from_value(binding).map_err(|_| delivery_denied())?;
        if (source.execution, source.workflow, source.admission)
            != (execution, workflow, admission.id)
            || source.outbox <= 0
        {
            return Err(delivery_denied());
        }
        fence.ensure_fresh_on(conn).await?;
        Ok(fence)
    }

    async fn require_native_snapshot(
        conn: &mut PgConnection,
        execution: i64,
        definition: i64,
    ) -> Result<(i64, i64)> {
        let executable = ExecutionRepository::find_by_id(&mut *conn, execution)
            .await?
            .and_then(|row| row.executable_snapshot)
            .ok_or_else(delivery_denied)?
            .executable;
        if executable.action.workflow_def != Some(definition)
            || !executable
                .workflow_definition
                .is_some_and(|snapshot| snapshot.id == definition)
        {
            return Err(delivery_denied());
        }
        Ok((executable.action.id, executable.action.pack))
    }

    pub async fn effective_segment_max_bytes(
        connection: &mut PgConnection,
        workflow_execution: i64,
        configured_max_bytes: usize,
    ) -> Result<usize> {
        if configured_max_bytes == 0 {
            return Err(Error::validation(
                "workflow log segment size must be greater than zero",
            ));
        }
        let persisted: Option<i64> = sqlx::query_scalar(
            "SELECT stream.max_unflushed_bytes \
             FROM workflow_execution workflow \
             JOIN execution ON execution.id = workflow.execution \
             JOIN artifact ON artifact.ref = execution.action_ref || '.workflow.log' \
             JOIN artifact_version version \
               ON version.artifact = artifact.id AND version.execution = execution.id \
             JOIN log_stream stream ON stream.artifact_version = version.id \
             WHERE workflow.id = $1 \
             ORDER BY version.version DESC LIMIT 1",
        )
        .bind(workflow_execution)
        .fetch_optional(connection)
        .await?;
        let Some(persisted) = persisted else {
            return Ok(configured_max_bytes);
        };
        let persisted = usize::try_from(persisted)
            .map_err(|_| Error::invalid_state("persisted workflow log segment size is invalid"))?;
        if persisted == 0 {
            return Err(Error::invalid_state(
                "persisted workflow log segment size is zero",
            ));
        }
        Ok(configured_max_bytes.min(persisted))
    }

    pub async fn enqueue_append(
        connection: &mut PgConnection,
        workflow_execution: i64,
        payload: &[u8],
    ) -> Result<bool> {
        if payload.is_empty() {
            return Err(Error::validation("workflow log payload cannot be empty"));
        }
        Self::lock_stream(connection, workflow_execution).await?;
        if Self::has_seal(connection, workflow_execution).await? {
            return Ok(false);
        }
        let sequence = Self::next_sequence(connection, workflow_execution).await?;
        sqlx::query(
            "INSERT INTO workflow_log_outbox \
                 (workflow_execution, sequence, kind, payload, is_head) \
             SELECT $1, $2, 'append', $3, NOT EXISTS ( \
                 SELECT 1 FROM workflow_log_outbox \
                 WHERE workflow_execution = $1 AND delivered_at IS NULL \
             )",
        )
        .bind(workflow_execution)
        .bind(sequence)
        .bind(payload)
        .execute(connection)
        .await?;
        Ok(true)
    }

    pub async fn enqueue_seal(
        connection: &mut PgConnection,
        workflow_execution: i64,
    ) -> Result<bool> {
        Self::lock_stream(connection, workflow_execution).await?;
        if Self::has_seal(connection, workflow_execution).await? {
            return Ok(false);
        }
        let sequence = Self::next_sequence(connection, workflow_execution).await?;
        sqlx::query(
            "INSERT INTO workflow_log_outbox (workflow_execution, sequence, kind, is_head) \
             SELECT $1, $2, 'seal', NOT EXISTS ( \
                 SELECT 1 FROM workflow_log_outbox \
                 WHERE workflow_execution = $1 AND delivered_at IS NULL \
             )",
        )
        .bind(workflow_execution)
        .bind(sequence)
        .execute(connection)
        .await?;
        Ok(true)
    }

    async fn lock_stream(connection: &mut PgConnection, workflow_execution: i64) -> Result<()> {
        let locked: Option<i64> =
            sqlx::query_scalar("SELECT id FROM workflow_execution WHERE id = $1 FOR UPDATE")
                .bind(workflow_execution)
                .fetch_optional(connection)
                .await?;
        if locked.is_none() {
            return Err(Error::not_found(
                "workflow_execution",
                "id",
                workflow_execution.to_string(),
            ));
        }
        Ok(())
    }

    async fn has_seal(connection: &mut PgConnection, workflow_execution: i64) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM workflow_log_outbox \
             WHERE workflow_execution = $1 AND kind = 'seal')",
        )
        .bind(workflow_execution)
        .fetch_one(connection)
        .await
        .map_err(Into::into)
    }

    async fn next_sequence(connection: &mut PgConnection, workflow_execution: i64) -> Result<i64> {
        sqlx::query_scalar(
            "INSERT INTO workflow_log_outbox_cursor (workflow_execution, next_sequence)
             VALUES ($1, 1)
             ON CONFLICT (workflow_execution) DO UPDATE
             SET next_sequence = workflow_log_outbox_cursor.next_sequence + 1
             RETURNING next_sequence - 1",
        )
        .bind(workflow_execution)
        .fetch_one(connection)
        .await
        .map_err(Into::into)
    }

    pub async fn claim_next(
        pool: &PgPool,
        owner: Uuid,
        lease: Duration,
    ) -> Result<Option<WorkflowLogOutboxRecord>> {
        Ok(
            match Self::claim_next_with_state(pool, owner, lease).await? {
                WorkflowLogClaim::Claimed(record) => Some(record),
                WorkflowLogClaim::Pending | WorkflowLogClaim::Empty => None,
            },
        )
    }

    pub async fn claim_next_with_state(
        pool: &PgPool,
        owner: Uuid,
        lease: Duration,
    ) -> Result<WorkflowLogClaim> {
        let lease_milliseconds = i64::try_from(lease.as_millis())
            .map_err(|_| Error::validation("workflow log claim lease is too large"))?;
        let row = sqlx::query(
            "WITH candidate AS ( \
                 SELECT item.id \
                 FROM workflow_log_outbox item \
                 WHERE item.is_head \
                   AND item.delivered_at IS NULL \
                   AND item.failed_at IS NULL \
                   AND item.available_at <= clock_timestamp() \
                   AND (item.claim_expires_at IS NULL OR item.claim_expires_at <= clock_timestamp()) \
                 ORDER BY item.available_at, item.created, item.id \
                 FOR UPDATE OF item SKIP LOCKED \
                 LIMIT 1 \
             ), claimed AS ( \
                 UPDATE workflow_log_outbox item \
                 SET claimed_by = $1, \
                     claim_expires_at = clock_timestamp() + ($2 * INTERVAL '1 millisecond'), \
                     attempt_count = attempt_count + 1 \
                 FROM candidate \
                 WHERE item.id = candidate.id \
                  RETURNING item.id, item.workflow_execution, item.sequence, item.kind, \
                            item.payload, item.claimed_by, item.attempt_count \
              ), resolved AS ( \
              SELECT claimed.id, claimed.workflow_execution, claimed.sequence, claimed.kind, \
                     claimed.payload, workflow.execution AS parent_execution, \
                    execution.action_ref, claimed.claimed_by, claimed.attempt_count \
             FROM claimed \
             JOIN workflow_execution workflow ON workflow.id = claimed.workflow_execution \
             JOIN execution ON execution.id = workflow.execution \
             ) SELECT record.id, record.workflow_execution, record.sequence, record.kind, \
                      record.payload, record.parent_execution, record.action_ref, \
                      record.claimed_by, record.attempt_count, \
                      CASE WHEN record.id IS NOT NULL THEN FALSE ELSE EXISTS( \
                          SELECT 1 FROM workflow_log_outbox pending \
                          WHERE pending.is_head AND pending.delivered_at IS NULL \
                            AND pending.failed_at IS NULL \
                      ) END AS pending \
             FROM (VALUES (1)) AS singleton(dummy) LEFT JOIN resolved record ON TRUE",
        )
        .bind(owner)
        .bind(lease_milliseconds)
        .fetch_one(pool)
        .await?;
        if row.try_get::<Option<i64>, _>("id")?.is_some() {
            Ok(WorkflowLogClaim::Claimed(
                WorkflowLogOutboxRecord::from_row(&row)?,
            ))
        } else if row.try_get::<bool, _>("pending")? {
            Ok(WorkflowLogClaim::Pending)
        } else {
            Ok(WorkflowLogClaim::Empty)
        }
    }

    pub async fn assign_delivery_sequence(
        pool: &PgPool,
        id: i64,
        owner: Uuid,
        stream_next_sequence: i64,
    ) -> Result<i64> {
        let sequence: Option<i64> = sqlx::query_scalar(
            "UPDATE workflow_log_outbox \
             SET delivery_sequence = COALESCE(delivery_sequence, $3) \
             WHERE id = $1 AND claimed_by = $2 AND delivered_at IS NULL AND failed_at IS NULL \
             RETURNING delivery_sequence",
        )
        .bind(id)
        .bind(owner)
        .bind(stream_next_sequence)
        .fetch_optional(pool)
        .await?;
        sequence.ok_or_else(|| Error::invalid_state("workflow log claim is no longer active"))
    }

    pub async fn rebase_to_stream_next(
        pool: &PgPool,
        id: i64,
        owner: Uuid,
        artifact_version: i64,
    ) -> Result<DeliveryRebase> {
        let mut transaction = pool.begin().await?;
        let stream_id: i64 =
            sqlx::query_scalar("SELECT id FROM log_stream WHERE artifact_version = $1")
                .bind(artifact_version)
                .fetch_optional(&mut *transaction)
                .await?
                .ok_or_else(|| {
                    Error::not_found(
                        "log_stream",
                        "artifact_version",
                        artifact_version.to_string(),
                    )
                })?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('log_stream'), hashtext($1::text))")
            .bind(artifact_version)
            .execute(&mut *transaction)
            .await?;
        let (next_sequence, sealed, compatible): (i64, bool, bool) = sqlx::query_as(
            "SELECT next_sequence, sealed, backend = 'object_segments' \
             FROM log_stream WHERE id = $1 FOR UPDATE",
        )
        .bind(stream_id)
        .fetch_one(&mut *transaction)
        .await?;
        if sealed {
            transaction.rollback().await?;
            return Ok(DeliveryRebase::Sealed);
        }
        if !compatible {
            transaction.rollback().await?;
            return Ok(DeliveryRebase::Incompatible);
        }
        let attempt_count: Option<i32> = sqlx::query_scalar(
            "UPDATE workflow_log_outbox \
             SET delivery_sequence = $3, \
                 attempt_count = CASE \
                     WHEN last_error = 'append:sequence_rebased' THEN attempt_count \
                     ELSE 0 \
                 END \
             WHERE id = $1 AND claimed_by = $2 AND delivered_at IS NULL \
               AND failed_at IS NULL AND is_head \
             RETURNING attempt_count",
        )
        .bind(id)
        .bind(owner)
        .bind(next_sequence)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(attempt_count) = attempt_count else {
            transaction.rollback().await?;
            return Err(Error::invalid_state(
                "workflow log claim is no longer active",
            ));
        };
        transaction.commit().await?;
        Ok(DeliveryRebase::Rebased {
            next_sequence,
            attempt_count,
        })
    }

    pub async fn mark_delivered(pool: &PgPool, id: i64, owner: Uuid) -> Result<bool> {
        let mut transaction = pool.begin().await?;
        sqlx::query(
            "SELECT workflow.id \
             FROM workflow_log_outbox outbox \
             JOIN workflow_execution workflow ON workflow.id = outbox.workflow_execution \
             WHERE outbox.id = $1 FOR UPDATE OF workflow",
        )
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?;
        let delivered: bool = sqlx::query_scalar(
            "WITH delivered AS ( \
                 UPDATE workflow_log_outbox \
                 SET delivered_at = NOW(), payload = NULL, claimed_by = NULL, \
                     claim_expires_at = NULL, last_error = NULL, is_head = FALSE \
                 WHERE id = $1 AND claimed_by = $2 AND delivered_at IS NULL \
                   AND failed_at IS NULL AND is_head \
                 RETURNING workflow_execution \
             ), promoted AS ( \
                 UPDATE workflow_log_outbox next \
                 SET is_head = TRUE \
                 FROM delivered \
                 WHERE next.id = ( \
                     SELECT candidate.id FROM workflow_log_outbox candidate \
                     WHERE candidate.workflow_execution = delivered.workflow_execution \
                       AND candidate.id <> $1 \
                       AND candidate.delivered_at IS NULL \
                     ORDER BY candidate.sequence LIMIT 1 \
                 ) \
                 RETURNING next.id \
             ) \
             SELECT EXISTS(SELECT 1 FROM delivered) \
                    OR EXISTS(SELECT 1 FROM promoted)",
        )
        .bind(id)
        .bind(owner)
        .fetch_one(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(delivered)
    }

    pub async fn release_after_failure(
        pool: &PgPool,
        id: i64,
        owner: Uuid,
        retry_at: DateTime<Utc>,
        sanitized_error: &str,
    ) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE workflow_log_outbox \
             SET available_at = $3, claimed_by = NULL, claim_expires_at = NULL, last_error = $4 \
              WHERE id = $1 AND claimed_by = $2 AND delivered_at IS NULL AND failed_at IS NULL",
        )
        .bind(id)
        .bind(owner)
        .bind(retry_at)
        .bind(sanitized_error)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn mark_permanently_failed(
        pool: &PgPool,
        id: i64,
        owner: Uuid,
        failure_code: &str,
        failure_stage: &str,
    ) -> Result<bool> {
        if !matches!(failure_stage, "write" | "seal") {
            return Err(Error::validation("invalid workflow log failure stage"));
        }
        let failed = sqlx::query_scalar(
            "WITH failed AS ( \
                 UPDATE workflow_log_outbox \
                 SET failed_at = NOW(), claimed_by = NULL, claim_expires_at = NULL, last_error = $3 \
                 WHERE id = $1 AND claimed_by = $2 AND delivered_at IS NULL AND failed_at IS NULL \
                 RETURNING workflow_execution \
             ), degraded AS ( \
                 UPDATE artifact_version version \
                 SET meta = COALESCE(version.meta, '{}'::jsonb) \
                            || jsonb_build_object('log_state', 'degraded', 'log_failure', $4::text) \
                 FROM failed, workflow_execution workflow, execution, artifact \
                 WHERE workflow.id = failed.workflow_execution \
                   AND execution.id = workflow.execution \
                   AND artifact.ref = execution.action_ref || '.workflow.log' \
                   AND version.artifact = artifact.id \
                   AND version.execution = execution.id \
                 RETURNING version.id \
             ) \
             SELECT EXISTS(SELECT 1 FROM failed) \
                    OR EXISTS(SELECT 1 FROM degraded)",
        )
        .bind(id)
        .bind(owner)
        .bind(failure_code)
        .bind(failure_stage)
        .fetch_one(pool)
        .await?;
        Ok(failed)
    }

    /// Requeue a failed row and force its transport sequence to be reconciled again.
    pub async fn retry_failed(pool: &PgPool, id: i64) -> Result<bool> {
        let mut transaction = pool.begin().await?;
        let workflow_execution: Option<i64> = sqlx::query_scalar(
            "UPDATE workflow_log_outbox \
             SET failed_at = NULL, available_at = NOW(), attempt_count = 0, last_error = NULL \
                 , delivery_sequence = NULL \
             WHERE id = $1 AND failed_at IS NOT NULL AND delivered_at IS NULL \
             RETURNING workflow_execution",
        )
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(workflow_execution) = workflow_execution else {
            transaction.rollback().await?;
            return Ok(false);
        };
        sqlx::query(
            "UPDATE artifact_version version \
             SET meta = (COALESCE(version.meta, '{}'::jsonb) - 'log_failure') \
                        || jsonb_build_object('log_state', 'pending') \
             FROM artifact, execution, workflow_execution workflow \
             WHERE workflow.id = $1 \
               AND execution.id = workflow.execution \
               AND artifact.ref = execution.action_ref || '.workflow.log' \
               AND version.artifact = artifact.id \
               AND version.execution = execution.id \
               AND version.meta->>'log_state' = 'degraded'",
        )
        .bind(workflow_execution)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn failed_artifact_id(pool: &PgPool, id: i64) -> Result<Option<i64>> {
        sqlx::query_scalar(
            "SELECT artifact.id \
             FROM workflow_log_outbox outbox \
             JOIN workflow_execution workflow ON workflow.id = outbox.workflow_execution \
             JOIN execution ON execution.id = workflow.execution \
             JOIN artifact ON artifact.ref = execution.action_ref || '.workflow.log' \
             JOIN artifact_version version \
               ON version.artifact = artifact.id AND version.execution = execution.id \
             WHERE outbox.id = $1 AND outbox.failed_at IS NOT NULL \
             ORDER BY version.version DESC LIMIT 1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(Into::into)
    }
}
