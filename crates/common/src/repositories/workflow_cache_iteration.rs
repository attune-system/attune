//! Durable cache iteration state for workflow tasks.

use crate::{
    models::{
        ExecutionStatus, Id, WorkflowCacheIteration, WorkflowCacheIterationState,
        WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS,
    },
    Error, Result,
};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Executor, FromRow, PgPool, Postgres};
use std::collections::BTreeMap;

use super::{FindById, Repository};

pub struct WorkflowCacheIterationRepository;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct CacheBatchMembership {
    execution: Id,
    start_after: Option<String>,
    end_at: String,
    record_count: i32,
    membership_digest: String,
}

impl CacheBatchMembership {
    pub(super) fn dispatch_execution(&self) -> Id {
        self.execution
    }

    pub(super) fn record_count(&self) -> i32 {
        self.record_count
    }
}

fn membership_digest(entries: &[Id]) -> String {
    let mut digest = Sha256::new();
    for entry in entries {
        digest.update(entry.to_be_bytes());
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Repository for WorkflowCacheIterationRepository {
    type Entity = WorkflowCacheIteration;

    fn table_name() -> &'static str {
        "workflow_cache_iteration"
    }
}

#[derive(Debug, Clone)]
pub struct CreateWorkflowCacheIterationInput {
    pub workflow_execution: Id,
    pub task_name: String,
    pub namespace: Id,
    pub generation: Id,
    pub page_size: i32,
    pub batch_size: i32,
    pub concurrency: i32,
}

#[derive(Debug, Clone)]
pub struct UpdateWorkflowCacheIterationProgressInput {
    pub last_external_id: String,
    pub next_batch_index: i64,
    pub scanned_count: i64,
    pub dispatched_count: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct StaleSyntheticCacheIterationCompletion {
    pub execution_id: Id,
    pub action_id: Option<Id>,
    pub action_ref: String,
    pub status: ExecutionStatus,
    pub result: Option<serde_json::Value>,
    pub completed_at: chrono::DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheIterationWorkflowRemediationResult {
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
}

impl CacheIterationWorkflowRemediationResult {
    pub fn total(&self) -> i64 {
        self.completed + self.failed + self.cancelled
    }
}

#[async_trait::async_trait]
impl FindById for WorkflowCacheIterationRepository {
    async fn find_by_id<'e, E>(executor: E, id: Id) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS} \
             FROM workflow_cache_iteration WHERE id = $1"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

impl WorkflowCacheIterationRepository {
    /// Bind a replay to the admitted public config and ordered cache membership.
    /// Hash the JSONB representation to retain exact integer values.
    pub(super) async fn recovery_batch_fingerprints(
        conn: &mut sqlx::PgConnection,
        iteration: Id,
        generation: Id,
        ordinals: &[i32],
        admitted: bool,
    ) -> Result<BTreeMap<i32, String>> {
        let batches: Vec<(i32, String)> = sqlx::query_as(
            "SELECT batch.ordinal::INTEGER,
                    encode(sha256(convert_to(jsonb_build_array($2::BIGINT, batch.membership_digest, child.config)::TEXT, 'UTF8')), 'hex')
             FROM workflow_cache_batch_witness batch
             LEFT JOIN workflow_cache_iteration scan ON scan.id=batch.iteration
             JOIN execution child ON child.id=batch.execution
             WHERE batch.iteration=$1 AND batch.ordinal=ANY($3::INTEGER[])
               AND (scan.generation=$2 OR (scan.id IS NULL AND $4))
               AND jsonb_typeof(child.config)='object'
               AND NOT EXISTS (
                    SELECT 1 FROM execution_secret_value secret
                    WHERE secret.entity_type='execution_config' AND secret.entity_id=child.id
               )
             FOR SHARE OF batch, child",
        )
        .bind(iteration)
        .bind(generation)
        .bind(ordinals)
        .bind(admitted)
        .fetch_all(conn)
        .await?;
        Ok(batches.into_iter().collect())
    }

    /// Finds terminal synthetic children whose completion message has not yet
    /// been reflected in the owning workflow's terminal task state.
    pub async fn find_stale_synthetic_completions(
        pool: &PgPool,
        grace_seconds: u64,
        limit: i64,
    ) -> Result<Vec<StaleSyntheticCacheIterationCompletion>> {
        let seconds = grace_seconds.min(i64::MAX as u64) as i64;
        let cutoff = Utc::now() - Duration::seconds(seconds);
        sqlx::query_as::<_, StaleSyntheticCacheIterationCompletion>(
            "SELECT e.id AS execution_id, e.action AS action_id, e.action_ref, e.status,
                    e.result, e.updated AS completed_at
             FROM execution e
             JOIN workflow_execution wf
               ON e.workflow_task->>'workflow_execution' = wf.id::TEXT
             WHERE e.status IN ('completed', 'failed', 'cancelled', 'timeout', 'abandoned')
               AND e.updated < $1
               AND e.workflow_task->>'task_name' IS NOT NULL
               AND e.workflow_task->>'task_index' IS NULL
               AND e.workflow_task->>'task_batch' = '0'
               AND wf.status NOT IN ('completed', 'failed', 'cancelled', 'timeout', 'abandoned')
               AND NOT (e.workflow_task->>'task_name' = ANY(COALESCE(wf.completed_tasks, '{}'::TEXT[])))
               AND NOT (e.workflow_task->>'task_name' = ANY(COALESCE(wf.failed_tasks, '{}'::TEXT[])))
               AND NOT (e.workflow_task->>'task_name' = ANY(COALESCE(wf.skipped_tasks, '{}'::TEXT[])))
             ORDER BY e.updated, e.id
             LIMIT $2",
        )
        .bind(cutoff)
        .bind(limit.max(1))
        .fetch_all(pool)
        .await
        .map_err(Into::into)
    }

    /// Releases scanning iteration pins after their owning workflow has
    /// already reached a terminal state.
    pub async fn remediate_scanning_for_terminal_workflows(
        pool: &PgPool,
        limit: i64,
    ) -> Result<CacheIterationWorkflowRemediationResult> {
        let states = sqlx::query_scalar::<_, WorkflowCacheIterationState>(
            "WITH candidate AS (
                 SELECT iteration.id, wf.status
                 FROM workflow_cache_iteration iteration
                 JOIN workflow_execution wf ON wf.id = iteration.workflow_execution
                 WHERE iteration.state = 'scanning'
                   AND wf.status IN ('completed', 'failed', 'cancelled', 'timeout', 'abandoned')
                 ORDER BY iteration.updated, iteration.id
                 LIMIT $1
                 FOR UPDATE OF iteration SKIP LOCKED
             )
             UPDATE workflow_cache_iteration iteration
             SET state = CASE
                     WHEN candidate.status = 'completed' THEN 'completed'::workflow_cache_iteration_state_enum
                     WHEN candidate.status = 'cancelled' THEN 'cancelled'::workflow_cache_iteration_state_enum
                     ELSE 'failed'::workflow_cache_iteration_state_enum
                 END,
                 completed_at = NOW(),
                 error_summary = CASE
                     WHEN candidate.status = 'completed' THEN NULL
                     ELSE 'Supervisor synchronized cache iteration from terminal workflow status: '
                          || candidate.status::TEXT
                 END
             FROM candidate
             WHERE iteration.id = candidate.id
               AND iteration.state = 'scanning'
             RETURNING iteration.state",
        )
        .bind(limit.max(1))
        .fetch_all(pool)
        .await?;

        let mut result = CacheIterationWorkflowRemediationResult::default();
        for state in states {
            match state {
                WorkflowCacheIterationState::Completed => result.completed += 1,
                WorkflowCacheIterationState::Failed => result.failed += 1,
                WorkflowCacheIterationState::Cancelled => result.cancelled += 1,
                WorkflowCacheIterationState::Scanning => {}
            }
        }
        Ok(result)
    }

    /// Lists durable cache iterations belonging to a top-level execution.
    pub async fn list_by_execution<'e, E>(
        executor: E,
        execution: Id,
    ) -> Result<Vec<WorkflowCacheIteration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS} \
             FROM workflow_cache_iteration \
             WHERE workflow_execution = (SELECT id FROM workflow_execution WHERE execution = $1) \
             ORDER BY created, id"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(execution)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Creates an iteration or returns and locks the existing task iteration.
    /// The unique workflow/task key makes scheduler replay and concurrent entry
    /// dispatch converge on one durable cursor.
    /// Acquire `CacheTransactionMode::PinMutation` at outer transaction entry,
    /// before workflow, iteration, or generation rows. Counter locks span calls.
    pub async fn create_or_find_for_update(
        conn: &mut sqlx::PgConnection,
        input: CreateWorkflowCacheIterationInput,
    ) -> Result<WorkflowCacheIteration> {
        sqlx::query(
            "INSERT INTO workflow_cache_iteration \
             (workflow_execution, task_name, namespace, generation, page_size, batch_size, concurrency) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (workflow_execution, task_name) DO NOTHING",
        )
        .bind(input.workflow_execution)
        .bind(&input.task_name)
        .bind(input.namespace)
        .bind(input.generation)
        .bind(input.page_size)
        .bind(input.batch_size)
        .bind(input.concurrency)
        .execute(&mut *conn)
        .await?;

        Self::find_by_workflow_task_for_update(conn, input.workflow_execution, &input.task_name)
            .await?
            .ok_or_else(|| {
                Error::invalid_state("workflow cache iteration disappeared after create")
            })
    }

    /// Caller-owned pin transactions must acquire `PinMutation` before row locks.
    pub async fn create<'e, E>(
        executor: E,
        input: CreateWorkflowCacheIterationInput,
    ) -> Result<WorkflowCacheIteration>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "INSERT INTO workflow_cache_iteration \
             (workflow_execution, task_name, namespace, generation, page_size, batch_size, concurrency) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             RETURNING {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS}"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(input.workflow_execution)
            .bind(input.task_name)
            .bind(input.namespace)
            .bind(input.generation)
            .bind(input.page_size)
            .bind(input.batch_size)
            .bind(input.concurrency)
            .fetch_one(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_by_workflow_task<'e, E>(
        executor: E,
        workflow_execution: Id,
        task_name: &str,
    ) -> Result<Option<WorkflowCacheIteration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS} \
             FROM workflow_cache_iteration \
             WHERE workflow_execution = $1 AND task_name = $2"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(workflow_execution)
            .bind(task_name)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_by_id_for_update<'e, E>(
        executor: E,
        id: Id,
    ) -> Result<Option<WorkflowCacheIteration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS} \
             FROM workflow_cache_iteration WHERE id = $1 FOR UPDATE"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_by_workflow_task_for_update<'e, E>(
        executor: E,
        workflow_execution: Id,
        task_name: &str,
    ) -> Result<Option<WorkflowCacheIteration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS} \
             FROM workflow_cache_iteration \
             WHERE workflow_execution = $1 AND task_name = $2 FOR UPDATE"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(workflow_execution)
            .bind(task_name)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    /// Bind the result that drove the successful transition in its own transaction.
    pub async fn record_recovery_transition_attempt(
        conn: &mut sqlx::PgConnection,
        iteration: Id,
        attempt: Id,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE workflow_cache_iteration SET transition_attempt=$2
                     WHERE id=$1 AND state='completed' AND transition_attempt IS NULL",
        )
        .bind(iteration)
        .bind(attempt)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Retain evidence of an exhaustive, completed scan without
    /// acquiring a scan pin. The iteration's generation FK keeps this metadata
    /// tied to the same sealed snapshot until the proof transaction ends.
    #[allow(clippy::too_many_arguments)]
    pub async fn completed_scan(
        conn: &mut sqlx::PgConnection,
        workflow: Id,
        task: &str,
        attempts: &[Id],
        counts: &[i32],
        records: i64,
        largest_batch: i32,
        base_ordinal: i64,
        start_after: Option<&str>,
    ) -> Result<Option<(Id, Id, Option<Id>)>> {
        Ok(sqlx::query_as(
            "SELECT iteration.id, iteration.generation, iteration.transition_attempt
             FROM workflow_cache_iteration iteration
             JOIN cache_generation generation ON generation.id=iteration.generation
               AND generation.namespace=iteration.namespace
             CROSS JOIN LATERAL (SELECT count(*) AS retained
                 FROM workflow_cache_batch_witness stored WHERE stored.iteration=iteration.id) witnesses
             WHERE iteration.workflow_execution=$1 AND iteration.task_name=$2
               AND iteration.state='completed' AND iteration.dispatched_count=$8+$3::BIGINT
               AND iteration.next_batch_index=iteration.dispatched_count AND iteration.last_external_id IS NOT NULL
               AND iteration.scanned_count=$4 AND iteration.batch_size >= $5::BIGINT
               AND generation.state IN ('active','retired') AND generation.sealed IS NOT NULL
               AND generation.record_count=iteration.scanned_count
               AND (($3=1 AND $8=0 AND witnesses.retained=0 AND iteration.transition_attempt IS NULL)
                    OR (witnesses.retained=$3 AND NOT EXISTS (
                   SELECT FROM unnest($6::BIGINT[], $7::INTEGER[]) WITH ORDINALITY expected(execution, records, ordinal)
                   LEFT JOIN workflow_cache_batch_witness batch
                     ON batch.iteration=iteration.id AND batch.ordinal=$8+expected.ordinal-1
                   LEFT JOIN workflow_cache_batch_witness predecessor
                     ON predecessor.iteration=iteration.id AND predecessor.ordinal=batch.ordinal-1
                   WHERE batch.execution IS DISTINCT FROM expected.execution
                      OR batch.record_count IS DISTINCT FROM expected.records
                      OR batch.start_after IS DISTINCT FROM CASE WHEN expected.ordinal=1 THEN $9 ELSE predecessor.end_at END
                      OR (expected.ordinal=$3 AND batch.end_at IS DISTINCT FROM iteration.last_external_id)
               )))
             FOR SHARE OF iteration",
        )
        .bind(workflow)
        .bind(task)
        .bind(attempts.len() as i64)
        .bind(records)
        .bind(largest_batch)
        .bind(attempts)
        .bind(counts)
        .bind(base_ordinal)
        .bind(start_after)
        .fetch_optional(conn)
        .await?)
    }

    /// Install the normal scan pin from an already admitted frontier. The
    /// scheduler owns the root claim and cache mutation fence through commit.
    pub async fn resume_admitted_scan(
        conn: &mut sqlx::PgConnection,
        input: CreateWorkflowCacheIterationInput,
        start: &super::workflow_recovery::RecoveryCacheStart,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO workflow_cache_iteration (workflow_execution, task_name, namespace, generation,
                page_size, batch_size, concurrency, last_external_id, next_batch_index, scanned_count, dispatched_count)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$9)",
        )
        .bind(input.workflow_execution).bind(input.task_name).bind(start.namespace).bind(start.generation)
        .bind(input.page_size).bind(input.batch_size).bind(input.concurrency)
        .bind(&start.last_external_id).bind(start.next_batch_index).bind(start.scanned_count)
        .execute(conn).await?;
        Ok(())
    }

    /// Match every original dispatch, and when taking a fresh pin reconstruct
    /// its ordered membership from the same sealed generation.
    #[allow(clippy::too_many_arguments)]
    pub async fn recovery_batches_match(
        conn: &mut sqlx::PgConnection,
        iteration: Id,
        generation: Id,
        base_ordinal: i64,
        start_after: Option<&str>,
        last_external_id: &str,
        attempts: &[Id],
        counts: &[i32],
        verify_entries: bool,
    ) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM workflow_cache_batch_witness WHERE iteration=$1)=cardinality($6)
              AND NOT EXISTS (
               SELECT FROM unnest($6::BIGINT[], $7::INTEGER[]) WITH ORDINALITY expected(execution, records, ordinal)
               LEFT JOIN workflow_cache_batch_witness batch
                 ON batch.iteration=$1 AND batch.ordinal=$3+expected.ordinal-1
               LEFT JOIN workflow_cache_batch_witness predecessor
                 ON predecessor.iteration=$1 AND predecessor.ordinal=batch.ordinal-1
               LEFT JOIN LATERAL (
                 SELECT count(*) AS records, max(entry.external_id) AS end_at,
                        encode(sha256(string_agg(int8send(entry.id), ''::BYTEA ORDER BY entry.external_id)), 'hex') AS digest
                 FROM (
                   SELECT id, external_id FROM cache_entry WHERE $8 AND generation=$2
                     AND external_id > COALESCE(batch.start_after, '') COLLATE \"C\"
                   ORDER BY external_id LIMIT expected.records
                 ) entry
               ) actual ON $8
               WHERE batch.execution IS DISTINCT FROM expected.execution
                  OR batch.record_count IS DISTINCT FROM expected.records
                  OR batch.start_after IS DISTINCT FROM CASE WHEN expected.ordinal=1 THEN $4 ELSE predecessor.end_at END
                  OR (expected.ordinal=cardinality($6) AND batch.end_at IS DISTINCT FROM $5)
                  OR ($8 AND (actual.records IS DISTINCT FROM expected.records
                          OR actual.end_at IS DISTINCT FROM batch.end_at
                          OR actual.digest IS DISTINCT FROM batch.membership_digest))
              )",
        )
        .bind(iteration).bind(generation).bind(base_ordinal).bind(start_after).bind(last_external_id)
        .bind(attempts).bind(counts).bind(verify_entries).fetch_one(conn).await?)
    }

    /// Commit the native batch membership and advance the scan together.
    pub async fn advance_admitted_batch(
        conn: &mut sqlx::PgConnection,
        iteration: &WorkflowCacheIteration,
        execution: Id,
        end_at: &str,
        entries: &[Id],
    ) -> Result<Option<WorkflowCacheIteration>> {
        let count = i32::try_from(entries.len())
            .map_err(|_| Error::validation("Invalid cache batch size"))?;
        let digest = membership_digest(entries);
        let query = format!(
            "WITH owner AS (
                SELECT dispatch.id FROM workflow_cache_iteration iteration
                JOIN workflow_task_dispatch dispatch ON dispatch.workflow_execution=iteration.workflow_execution
                   AND dispatch.task_name=iteration.task_name
                WHERE iteration.id=$1 AND dispatch.task_index=$4 AND dispatch.execution_id=$6
             ), frontier AS (
                UPDATE workflow_cache_iteration SET last_external_id=$2,
                    next_batch_index=next_batch_index+1, dispatched_count=dispatched_count+1,
                    scanned_count=scanned_count+$3
                WHERE id=$1 AND state='scanning' AND next_batch_index=$4
                  AND last_external_id IS NOT DISTINCT FROM $5
                  AND ($5 IS NULL OR $5 COLLATE \"C\" < $2 COLLATE \"C\")
                  AND EXISTS (SELECT FROM owner)
                RETURNING {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS}
             ), witness AS (
                INSERT INTO workflow_cache_batch_witness
                    (iteration, ordinal, execution, dispatch, start_after, end_at, record_count, membership_digest)
                SELECT frontier.id, $4, $6, owner.id, $5, $2, $3, $7
                FROM frontier CROSS JOIN owner WHERE $4 < $8
             ) SELECT {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS} FROM frontier"
        );
        Ok(sqlx::query_as(&query)
            .bind(iteration.id)
            .bind(end_at)
            .bind(count)
            .bind(iteration.next_batch_index)
            .bind(iteration.last_external_id.as_deref())
            .bind(execution)
            .bind(digest)
            .bind(super::workflow_recovery::MAX_ATTEMPTS as i64)
            .fetch_optional(conn)
            .await?)
    }

    pub(super) async fn recovery_batch_membership(
        conn: &mut sqlx::PgConnection,
        iteration: Id,
        ordinal: i32,
    ) -> Result<Option<CacheBatchMembership>> {
        Ok(sqlx::query_as(
            "SELECT execution, start_after, end_at, record_count, membership_digest
             FROM workflow_cache_batch_witness WHERE iteration=$1 AND ordinal=$2 FOR SHARE",
        )
        .bind(iteration)
        .bind(i64::from(ordinal))
        .fetch_optional(conn)
        .await?)
    }

    /// Consume an admitted, successful batch without creating another child.
    /// The held scan must reproduce the exact original ordered membership.
    pub async fn advance_reused_batch(
        conn: &mut sqlx::PgConnection,
        iteration: &WorkflowCacheIteration,
        recovery: Id,
        expected: &CacheBatchMembership,
    ) -> Result<Option<WorkflowCacheIteration>> {
        if iteration.last_external_id != expected.start_after {
            return Err(Error::validation("Retained cache batch membership changed"));
        }
        let query = format!(
            "WITH members AS (
                SELECT count(*) AS records, max(external_id) AS end_at,
                       encode(sha256(string_agg(int8send(id), ''::BYTEA ORDER BY external_id)), 'hex') AS digest
                FROM (
                    SELECT id, external_id FROM cache_entry
                    WHERE generation=$10 AND external_id > COALESCE($5, '') COLLATE \"C\"
                    ORDER BY external_id LIMIT $3
                ) entries
             ), frontier AS (
                UPDATE workflow_cache_iteration SET last_external_id=$2,
                    next_batch_index=next_batch_index+1, dispatched_count=dispatched_count+1,
                    scanned_count=scanned_count+$3
                WHERE id=$1 AND state='scanning' AND next_batch_index=$4
                  AND last_external_id IS NOT DISTINCT FROM $5
                  AND EXISTS (SELECT FROM members WHERE records=$3 AND end_at=$2 AND digest=$9)
                  AND EXISTS (
                      SELECT FROM workflow_recovery r JOIN workflow_execution w ON w.execution=r.execution
                      WHERE r.execution=$6 AND r.recovery_retained AND w.id=workflow_cache_iteration.workflow_execution
                        AND r.selected_task=workflow_cache_iteration.task_name
                        AND (r.cache_start->>'generation')::BIGINT=workflow_cache_iteration.generation
                        AND r.cache_start->'reused_batches'->$4::TEXT->'membership'=$7::JSONB
                  )
                RETURNING {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS}
             ), witness AS (
                INSERT INTO workflow_cache_batch_witness
                    (iteration, ordinal, execution, recovery, start_after, end_at, record_count, membership_digest)
                SELECT id, $4, $8, $6, $5, $2, $3, $9 FROM frontier
             ) SELECT {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS} FROM frontier"
        );
        Ok(sqlx::query_as(&query)
            .bind(iteration.id)
            .bind(&expected.end_at)
            .bind(expected.record_count)
            .bind(iteration.next_batch_index)
            .bind(iteration.last_external_id.as_deref())
            .bind(recovery)
            .bind(sqlx::types::Json(expected))
            .bind(expected.execution)
            .bind(&expected.membership_digest)
            .bind(iteration.generation)
            .fetch_optional(conn)
            .await?)
    }

    /// Advances a scan monotonically. A stale retry or terminal iteration is not updated.
    pub async fn update_scan_progress<'e, E>(
        executor: E,
        id: Id,
        input: UpdateWorkflowCacheIterationProgressInput,
    ) -> Result<Option<WorkflowCacheIteration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "UPDATE workflow_cache_iteration \
             SET last_external_id = $2, next_batch_index = $3, scanned_count = $4, \
                 dispatched_count = $5 \
             WHERE id = $1 AND state = 'scanning' \
               AND (last_external_id IS NULL OR last_external_id <= $2 COLLATE \"C\") \
               AND next_batch_index <= $3 AND scanned_count <= $4 AND dispatched_count <= $5 \
             RETURNING {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS}"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(id)
            .bind(input.last_external_id)
            .bind(input.next_batch_index)
            .bind(input.scanned_count)
            .bind(input.dispatched_count)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn mark_terminal<'e, E>(
        executor: E,
        id: Id,
        state: WorkflowCacheIterationState,
        error_summary: Option<&str>,
    ) -> Result<Option<WorkflowCacheIteration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if !state.is_terminal() {
            return Err(Error::invalid_state(
                "workflow cache iteration terminal state is required",
            ));
        }
        if state == WorkflowCacheIterationState::Completed && error_summary.is_some() {
            return Err(Error::invalid_state(
                "completed workflow cache iterations cannot have an error summary",
            ));
        }

        let query = format!(
            "UPDATE workflow_cache_iteration \
             SET state = $2, completed_at = NOW(), error_summary = $3 \
             WHERE id = $1 AND state = 'scanning' \
             RETURNING {WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS}"
        );
        sqlx::query_as::<_, WorkflowCacheIteration>(&query)
            .bind(id)
            .bind(state)
            .bind(error_summary)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use crate::models::WorkflowCacheIterationState;

    #[test]
    fn only_scanning_is_nonterminal() {
        assert!(!WorkflowCacheIterationState::Scanning.is_terminal());
        assert!(WorkflowCacheIterationState::Completed.is_terminal());
        assert!(WorkflowCacheIterationState::Failed.is_terminal());
        assert!(WorkflowCacheIterationState::Cancelled.is_terminal());
    }
}
