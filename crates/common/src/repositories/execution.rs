//! Execution repository for database operations

use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::models::{enums::ExecutionStatus, execution::*, Id, JsonDict};
use crate::scheduling::{parse_worker_affinity, parse_worker_selector, parse_worker_tolerations};
use crate::trace_tag::default_execution_trace_tag;
use crate::{Error, Result};
use sqlx::{Executor, PgConnection, PgPool, Postgres, QueryBuilder, Row};

use super::{ref_filter_like_pattern, Create, Delete, FindById, List, Repository, Update};

fn needs_enforcement_join(filters: &ExecutionSearchFilters) -> bool {
    filters.rule_ref.is_some() || filters.trigger_ref.is_some()
}

/// Filters for the [`ExecutionRepository::search`] query-builder method.
///
/// Every field is optional. When set, the corresponding `WHERE` clause is
/// appended to the query. Pagination (`limit`/`offset`) is always applied.
///
/// Filters that involve the `enforcement` table (`rule_ref`, `trigger_ref`)
/// cause a `LEFT JOIN enforcement` to be added automatically.
#[derive(Debug, Clone)]
pub struct ExecutionSearchFilters {
    pub status: Option<ExecutionStatus>,
    pub action_ref: Option<String>,
    pub pack_name: Option<String>,
    pub rule_ref: Option<String>,
    pub trigger_ref: Option<String>,
    pub trace_tag: Option<String>,
    pub executor: Option<Id>,
    pub result_contains: Option<String>,
    pub enforcement: Option<Id>,
    pub parent: Option<Id>,
    pub top_level_only: bool,
    pub include_total: bool,
    pub limit: u32,
    pub offset: u32,
}

impl Default for ExecutionSearchFilters {
    fn default() -> Self {
        Self {
            status: None,
            action_ref: None,
            pack_name: None,
            rule_ref: None,
            trigger_ref: None,
            trace_tag: None,
            executor: None,
            result_contains: None,
            enforcement: None,
            parent: None,
            top_level_only: false,
            include_total: true,
            limit: 0,
            offset: 0,
        }
    }
}

/// Result of [`ExecutionRepository::search`].
///
/// Includes the matching rows and pagination metadata derived from the query
/// strategy. Exact totals are only populated when explicitly requested.
#[derive(Debug)]
pub struct ExecutionSearchResult {
    pub rows: Vec<ExecutionWithRefs>,
    pub total: Option<u64>,
    pub has_next: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WorkerExecutionLoad {
    pub worker_id: Id,
    pub requested: i64,
    pub scheduling: i64,
    pub scheduled: i64,
    pub running: i64,
    pub canceling: i64,
    pub total_active: i64,
}

/// The executor's selected worker and exact scheduling attempt seen at dispatch.
pub struct WorkerExecutionAssignment {
    pub instance: uuid::Uuid,
    pub scheduled_at: DateTime<Utc>,
    pub pack_release: Option<Id>,
    pub pack_release_digest: Option<String>,
    pub recorded: bool,
}

#[derive(Debug, Clone)]
pub struct WorkflowTaskExecutionCreateOrGetResult {
    pub execution: Execution,
    pub created: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkflowTaskLatestAttemptSummary {
    pub in_flight: i64,
    pub has_failed: bool,
}

#[derive(Debug, Clone)]
pub struct EnforcementExecutionCreateOrGetResult {
    pub execution: Execution,
    pub created: bool,
}

/// An execution row with optional `rule_ref` / `trigger_ref` populated from
/// the joined `enforcement` table. This avoids a separate in-memory lookup.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ExecutionWithRefs {
    // — execution columns (same order as SELECT_COLUMNS) —
    pub id: Id,
    pub action: Option<Id>,
    pub action_ref: String,
    pub pack_release: Option<Id>,
    pub pack_release_digest: Option<String>,
    #[sqlx(json(nullable), default)]
    pub executable_snapshot: Option<ExecutionExecutableSnapshot>,
    pub config: Option<JsonDict>,
    pub env_vars: Option<JsonDict>,
    pub parent: Option<Id>,
    pub enforcement: Option<Id>,
    pub executor: Option<Id>,
    pub permission_set_refs: Vec<String>,
    pub artifact_retention_policy: Option<crate::models::enums::RetentionPolicyType>,
    pub artifact_retention_limit: Option<i32>,
    pub worker_selector: Option<JsonDict>,
    pub worker_tolerations: Option<JsonDict>,
    pub worker_affinity: Option<JsonDict>,
    pub worker: Option<Id>,
    pub status: ExecutionStatus,
    pub trace_tag: Option<String>,
    pub result: Option<JsonDict>,
    pub retry_count: i32,
    pub max_retries: Option<i32>,
    pub retry_reason: Option<String>,
    pub original_execution: Option<Id>,
    pub started_at: Option<DateTime<Utc>>,
    pub timeout_seconds: Option<i32>,
    #[sqlx(json(nullable), default)]
    pub workflow_task: Option<WorkflowTaskMetadata>,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    // — joined from enforcement —
    pub rule_ref: Option<String>,
    pub trigger_ref: Option<String>,
}

/// Execution fields used for visibility checks and authorized live list delivery.
#[derive(Debug, sqlx::FromRow, serde::Serialize)]
pub struct ExecutionNotificationRow {
    pub id: Id,
    #[serde(rename = "action_id")]
    pub action: Option<Id>,
    pub action_ref: String,
    pub status: ExecutionStatus,
    pub trace_tag: Option<String>,
    pub parent: Option<Id>,
    pub enforcement: Option<Id>,
    pub executor: Option<Id>,
    pub rule_ref: Option<String>,
    pub trigger_ref: Option<String>,
    pub workflow_def: Option<Id>,
    #[sqlx(json(nullable))]
    pub workflow_task: Option<WorkflowTaskMetadata>,
    pub started_at: Option<DateTime<Utc>>,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
}

/// Column list for SELECT queries on the execution table.
///
/// Defined once to avoid drift between queries and the `Execution` model.
/// The execution table has a DB-only `workflow_def` column that is NOT in the
/// Rust struct, so `SELECT *` must never be used.
pub const SELECT_COLUMNS: &str = "\
    id, action, action_ref, pack_release, pack_release_digest, executable_snapshot, config, env_vars, parent, enforcement, \
    executor, permission_set_refs, artifact_retention_policy, artifact_retention_limit, \
    worker_selector, worker_tolerations, worker_affinity, \
    worker, status, trace_tag, result, retry_count, max_retries, retry_reason, \
    original_execution, started_at, timeout_seconds, stdout_log_inline_max_bytes, workflow_task, created, updated";

/// An atomic transition with the status locked immediately before it.
#[derive(Debug, sqlx::FromRow)]
pub struct ExecutionTransition {
    #[sqlx(flatten)]
    pub execution: Execution,
    pub previous_status: ExecutionStatus,
}

/// A worker claim and its recovery fences established in the same transaction.
pub struct WorkerExecutionClaim {
    pub transition: ExecutionTransition,
    pub delegated_attempt: Option<uuid::Uuid>,
    pub recorded_queue_claim: bool,
}

pub struct ExecutionRepository;

/// The fields required by execution visibility and runtime-log authorization.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ExecutionAuthorizationRow {
    pub id: Id,
    pub action_ref: String,
    pub parent: Option<Id>,
    pub executor: Option<Id>,
}

/// Rooted visibility and the first 64 ancestor owners for one requested row.
/// A dangling parent stops the lineage at the last surviving execution.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ExecutionLineageRow {
    pub execution_id: Id,
    pub anchor_id: Id,
    pub anchor_action_ref: String,
    pub ancestor_identity_ids: Vec<Id>,
    pub cyclic: bool,
}

const AUTHORIZATION_LINEAGE_SELECT: &str = "WITH RECURSIVE lineage AS ( \
    SELECT id AS execution_id, id, parent, action_ref, executor, 0 AS depth \
    FROM execution WHERE id = ANY($1) \
    UNION ALL \
    SELECT l.execution_id, p.id, p.parent, p.action_ref, p.executor, l.depth + 1 \
    FROM execution p JOIN lineage l ON l.parent = p.id \
    ) CYCLE id SET cyclic USING visited, owners AS ( \
    SELECT execution_id, BOOL_OR(cyclic) AS cyclic, \
    COALESCE(ARRAY_AGG(DISTINCT executor ORDER BY executor) \
    FILTER (WHERE depth BETWEEN 1 AND 64 AND executor IS NOT NULL), ARRAY[]::BIGINT[]) AS ancestor_identity_ids \
    FROM lineage GROUP BY execution_id) \
    SELECT DISTINCT ON (l.execution_id) l.execution_id, l.id AS anchor_id, \
    l.action_ref AS anchor_action_ref, o.ancestor_identity_ids, o.cyclic, \
    (l.depth < 64 AND l.parent IS NOT NULL) AS missing_ancestor_within_owner_scope \
    FROM lineage l JOIN owners o USING (execution_id) ORDER BY l.execution_id, l.depth DESC";

impl From<&Execution> for ExecutionAuthorizationRow {
    fn from(execution: &Execution) -> Self {
        Self {
            id: execution.id,
            action_ref: execution.action_ref.clone(),
            parent: execution.parent,
            executor: execution.executor,
        }
    }
}

impl ExecutionRepository {
    pub async fn find_notification_row(
        connection: &mut PgConnection,
        id: Id,
    ) -> Result<Option<ExecutionNotificationRow>> {
        sqlx::query_as::<_, ExecutionNotificationRow>(
            "SELECT e.id, e.action, e.action_ref, e.status, e.trace_tag, e.parent,
                    e.enforcement, e.executor, enf.rule_ref, enf.trigger_ref,
                    e.workflow_def, e.workflow_task, e.started_at, e.created, e.updated
             FROM execution e
             LEFT JOIN enforcement enf ON enf.id = e.enforcement
             WHERE e.id = $1",
        )
        .bind(id)
        .fetch_optional(connection)
        .await
        .map_err(Into::into)
    }

    /// Claim an executor-scheduled execution under the same transaction as its
    /// attempt authority. Callers authenticate the worker instance separately.
    pub async fn claim_worker_execution(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        id: Id,
        worker: Id,
        assignment: Option<&WorkerExecutionAssignment>,
    ) -> Result<ExecutionTransition> {
        Ok(Self::claim_worker(tx, id, worker, assignment, false)
            .await?
            .transition)
    }

    /// Claim from a direct worker that consumes the returned launch fence.
    pub async fn claim_worker_execution_with_attempt(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        id: Id,
        worker: Id,
        assignment: Option<&WorkerExecutionAssignment>,
    ) -> Result<WorkerExecutionClaim> {
        Self::claim_worker(tx, id, worker, assignment, true).await
    }

    async fn claim_worker(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        id: Id,
        worker: Id,
        assignment: Option<&WorkerExecutionAssignment>,
        direct_worker: bool,
    ) -> Result<WorkerExecutionClaim> {
        use super::execution_runtime_admission::{
            ExecutionAdmissionRepository, ExistingExecutionAuthority,
        };
        let recorded = ExecutionAdmissionRepository::existing_authority(tx, id).await?
            == ExistingExecutionAuthority::Recorded;
        let stale = || {
            Error::PermissionDenied("Worker execution assignment is stale or unavailable".into())
        };
        if recorded != assignment.is_some_and(|assignment| assignment.recorded) {
            return Err(stale());
        }

        let execution = Self::find_by_id_for_update(tx, id)
            .await?
            .ok_or_else(stale)?;
        let delivery_instance = if let Some(assignment) = assignment {
            if execution.worker != Some(worker)
                || execution.status != ExecutionStatus::Scheduled
                || execution.updated != assignment.scheduled_at
                || execution.pack_release != assignment.pack_release
                || execution.pack_release_digest != assignment.pack_release_digest
            {
                return Err(stale());
            }
            let instance = assignment.instance.to_string();
            let registration =
                super::runtime::WorkerRepository::find_registration_for_share(tx, worker).await?;
            let registration = registration
                .filter(|worker| {
                    worker.worker_role == crate::models::WorkerRole::Action
                        && worker.status == Some(crate::models::WorkerStatus::Active)
                        && (!recorded || !worker.cordoned)
                        && worker
                            .meta
                            .as_ref()
                            .and_then(|meta| meta["registration_incarnation"].as_str())
                            == Some(instance.as_str())
                })
                .ok_or_else(stale)?;
            // The registration boot guards the assignment. The delivery
            // instance is a separate identity advertised by direct workers.
            registration
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.get("log_delivery_instance"))
                .and_then(serde_json::Value::as_str)
                .and_then(|value| uuid::Uuid::parse_str(value).ok())
                .filter(|instance| direct_worker && recorded && !instance.is_nil())
        } else {
            None
        };
        let delegated_attempt = if recorded {
            None
        } else {
            Some(
                super::delegated_execution::DelegatedExecutionRepository::start(tx, id, worker)
                    .await?,
            )
        };
        let transition = Self::transition_worker(
            &mut **tx,
            id,
            Some(worker).filter(|id| *id > 0),
            ExecutionStatus::Running,
            None,
        )
        .await?;
        let recorded_queue_claim = if let Some(instance) = delivery_instance {
            super::worker_delivery::WorkerDeliveryRepository::record_queue_recovery_claim(
                tx,
                &transition.execution,
                worker,
                instance,
            )
            .await?
        } else {
            false
        };
        Ok(WorkerExecutionClaim {
            transition,
            delegated_attempt,
            recorded_queue_claim,
        })
    }

    /// Return the locked predecessor and updated row in one round trip. Stale
    /// deliveries cannot resurrect a terminal or canceling execution at startup.
    /// An absent worker is reserved for direct, unassigned executor callers.
    pub async fn transition_worker<'e, E>(
        executor: E,
        id: Id,
        worker: Option<Id>,
        status: ExecutionStatus,
        result: Option<JsonDict>,
    ) -> Result<ExecutionTransition>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let allowed = if status == ExecutionStatus::Running {
            let mut allowed = vec![ExecutionStatus::Scheduled];
            if worker.is_none() {
                allowed.extend([ExecutionStatus::Requested, ExecutionStatus::Running]);
            }
            allowed
        } else if matches!(
            status,
            ExecutionStatus::Completed
                | ExecutionStatus::Failed
                | ExecutionStatus::Timeout
                | ExecutionStatus::Cancelled
        ) {
            vec![ExecutionStatus::Running, ExecutionStatus::Canceling]
        } else {
            return Err(Error::validation("Unsupported worker transition"));
        };
        let columns = SELECT_COLUMNS
            .split(',')
            .map(|column| format!("changed.{}", column.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "WITH prior AS MATERIALIZED (
                SELECT id, status FROM execution
                WHERE id=$1 AND ($2::BIGINT IS NULL OR worker=$2) AND status=ANY($3)
                FOR UPDATE
             ), changed AS (
                UPDATE execution SET status=$4,
                    result=CASE WHEN $5 THEN $6 ELSE result END,
                    started_at=CASE WHEN $4='running' THEN COALESCE(started_at,NOW()) ELSE started_at END,
                    updated=NOW()
                WHERE id=(SELECT id FROM prior)
                RETURNING {SELECT_COLUMNS}
             ) SELECT {columns}, prior.status AS previous_status FROM changed JOIN prior USING(id)"
        );
        sqlx::query_as(&query)
            .bind(id)
            .bind(worker)
            .bind(allowed)
            .bind(status)
            .bind(result.is_some())
            .bind(result)
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| {
                Error::PermissionDenied(
                    "Worker execution transition is stale or unavailable".into(),
                )
            })
    }

    /// One-shot initialization of a value-free execution inserted by this
    /// transaction. This is deliberately NOT a general config update operation.
    /// The caller renders/validates against its retained contract first; config
    /// and the complete encrypted projection become visible at the same commit.
    pub async fn initialize_config_with_conn(
        connection: &mut PgConnection,
        id: Id,
        expected_admission: Option<Id>,
        snapshot: &crate::models::ExecutionExecutableSnapshot,
        config: Option<JsonDict>,
        secrets: &[crate::secret_values::PreparedSecretValue],
    ) -> Result<Execution> {
        use super::runtime_authority::{RuntimeAuthorityRepository, RuntimeOwner};
        let actual = super::execution_runtime_admission::ExecutionAdmissionRepository::find(
            connection,
            RuntimeOwner::Execution(id),
        )
        .await?;
        let fence = match (expected_admission, actual) {
            (Some(expected), Some(actual)) if expected == actual.id => Some(
                RuntimeAuthorityRepository::retained_admission_fence(connection, actual.id).await?,
            ),
            (None, None) => {
                super::delegated_execution::DelegatedExecutionRepository::validate(connection, id)
                    .await?;
                None
            }
            _ => {
                return Err(Error::PermissionDenied(
                    "Initial input admission does not match the new execution".into(),
                ))
            }
        };
        let binding = super::schema_contract::SchemaContractRepository::find(
            connection,
            super::schema_contract::BindingOwner::Execution,
            id,
        )
        .await?
        .ok_or_else(|| Error::validation("Initial execution schema binding unavailable"))?;
        binding.validate()?;
        // Even an empty input consumes the one-shot NULL -> object transition.
        // Leaving it NULL would permit a second initialization in this tx.
        let config = config.unwrap_or_else(|| serde_json::json!({}));
        if !config.is_object() {
            return Err(Error::validation(
                "Initial execution config must be a flat object",
            ));
        }
        let markers = crate::secret_values::redacted_paths(&config)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let paths = secrets
            .iter()
            .map(|secret| secret.json_path.clone())
            .collect::<std::collections::BTreeSet<_>>();
        if markers != paths || paths.len() != secrets.len() {
            return Err(Error::validation(
                "Initial execution secret projection does not match its config",
            ));
        }
        let initialized = sqlx::query_as::<_, Execution>(&format!(
            "UPDATE execution SET config = $2, updated = clock_timestamp() WHERE id = $1 \
             AND initial_input_transaction = pg_current_xact_id() \
             AND status = 'requested' AND config IS NULL AND result IS NULL AND worker IS NULL \
             AND original_execution IS NULL AND started_at IS NULL AND executable_snapshot = $3 \
             AND NOT EXISTS (SELECT 1 FROM execution_secret_value WHERE entity_type = 'execution_config' AND entity_id = $1) \
             RETURNING {SELECT_COLUMNS}"
        )).bind(id).bind(&config).bind(sqlx::types::Json(snapshot)).fetch_optional(&mut *connection).await?
            .ok_or_else(|| Error::PermissionDenied("Execution inputs may only be initialized once, in their creation transaction, before dispatch".into()))?;
        if !secrets.is_empty() {
            // No prior ciphertext exists, the new row is ours, and its mutation
            // lock stays held. This cannot replace an accepted secret snapshot.
            super::execution_secret_value::ExecutionSecretValueRepository::upsert_many_with_conn(
                connection,
                crate::secret_values::ENTITY_EXECUTION_CONFIG,
                id,
                secrets,
            )
            .await?;
        }
        if let Some(fence) = fence {
            fence.ensure_fresh_on(connection).await?;
        }
        Ok(initialized)
    }
    /// Mutation scopes use at most 64 parents and do not resolve a read anchor.
    /// Deduplicate cyclic owners as the original bounded parent walk did.
    pub async fn find_ancestor_identity_ids<'e, E>(executor: E, parent: Id) -> Result<Vec<Id>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_scalar(
            "WITH RECURSIVE ancestors AS ( \
                SELECT id, parent, executor, 1 AS depth FROM execution WHERE id = $1 \
                UNION ALL \
                SELECT p.id, p.parent, p.executor, a.depth + 1 \
                FROM execution p JOIN ancestors a ON a.parent = p.id WHERE a.depth < 64 \
             ) SELECT DISTINCT executor FROM ancestors WHERE executor IS NOT NULL ORDER BY executor",
        )
        .bind(parent).fetch_all(executor).await.map_err(Into::into)
    }

    pub async fn find_authorization_lineages<'e, E>(
        executor: E,
        ids: &[Id],
    ) -> Result<Vec<ExecutionLineageRow>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        // The visibility anchor has no depth cutoff in the existing contract.
        // Only owner/descendant scoping stops after 64 parents. CYCLE terminates
        // malformed ancestry instead of letting the recursive anchor query hang.
        sqlx::query_as(AUTHORIZATION_LINEAGE_SELECT)
            .bind(ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Notifications deny when their bounded ancestor-owner walk would
    /// encounter a missing parent. An anchor beyond that walk may be the
    /// last surviving ancestor, as with ordinary historical visibility.
    pub async fn find_notification_authorization_lineage(
        connection: &mut PgConnection,
        id: Id,
    ) -> Result<Option<ExecutionLineageRow>> {
        let query = format!(
            "SELECT execution_id, anchor_id, anchor_action_ref, ancestor_identity_ids, cyclic \
             FROM ({AUTHORIZATION_LINEAGE_SELECT}) lineage \
             WHERE NOT cyclic AND NOT missing_ancestor_within_owner_scope"
        );
        Ok(sqlx::query_as(&query)
            .bind([id])
            .fetch_optional(connection)
            .await?)
    }

    /// Approval requires complete ancestry, unlike historical visibility, which
    /// deliberately stops at dangling parents after independent retention.
    pub async fn find_response_lineages(
        connection: &mut sqlx::PgConnection,
        ids: &[Id],
    ) -> Result<Vec<ExecutionLineageRow>> {
        let rows = Self::find_authorization_lineages(&mut *connection, ids).await?;
        let anchors = Self::find_authorization_rows(
            &mut *connection,
            &rows.iter().map(|row| row.anchor_id).collect::<Vec<_>>(),
        )
        .await?;
        if ids
            .iter()
            .any(|id| !rows.iter().any(|row| row.execution_id == *id))
            || rows.iter().any(|row| {
                row.cyclic
                    || !anchors
                        .iter()
                        .any(|anchor| anchor.id == row.anchor_id && anchor.parent.is_none())
            })
        {
            return Err(Error::PermissionDenied(
                "Inquiry response requires complete, acyclic execution lineage".into(),
            ));
        }
        Ok(rows)
    }

    /// Retain surviving ancestry through an inquiry response transaction. Parent
    /// links are insertion-time lineage; row locks fence concurrent retention.
    pub async fn lock_response_lineages(
        connection: &mut sqlx::PgConnection,
        ids: &[Id],
    ) -> Result<Vec<ExecutionLineageRow>> {
        let _: Vec<Id> = sqlx::query_scalar(
            "WITH RECURSIVE ancestors AS ( \
             SELECT id, parent FROM execution WHERE id = ANY($1) \
             UNION SELECT p.id, p.parent FROM execution p JOIN ancestors a ON a.parent = p.id) \
             SELECT e.id FROM execution e WHERE e.id IN (SELECT id FROM ancestors) \
             ORDER BY e.id FOR SHARE",
        )
        .bind(ids)
        .fetch_all(&mut *connection)
        .await?;
        Self::find_response_lineages(connection, ids).await
    }

    /// Diagnostic over the same SELECT and binds as the authorization reader.
    pub async fn explain_authorization_lineages<'e, E>(
        executor: E,
        ids: &[Id],
    ) -> Result<serde_json::Value>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_scalar(&format!(
            "EXPLAIN (ANALYZE, BUFFERS, VERBOSE, FORMAT JSON) {AUTHORIZATION_LINEAGE_SELECT}"
        ))
        .bind(ids)
        .fetch_one(executor)
        .await
        .map_err(Into::into)
    }

    /// Retain creator attribution while committing an inquiry response.
    pub async fn find_response_creator_for_share(
        connection: &mut sqlx::PgConnection,
        id: Id,
    ) -> Result<Option<ExecutionAuthorizationRow>> {
        sqlx::query_as(
            "SELECT id, action_ref, parent, executor FROM execution WHERE id = $1 FOR SHARE",
        )
        .bind(id)
        .fetch_optional(connection)
        .await
        .map_err(Into::into)
    }

    pub async fn find_authorization_rows<'e, E>(
        executor: E,
        ids: &[Id],
    ) -> Result<Vec<ExecutionAuthorizationRow>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_as("SELECT id, action_ref, parent, executor FROM execution WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Order child completions by the root workflow. Finishing a nested
    /// workflow changes the status of its execution in the parent workflow.
    /// Wait targets, dispatches, and policy slot releases can affect other
    /// workflows, so those deliveries run alone.
    pub async fn completion_workflow_key(pool: &PgPool, id: Id) -> Result<Option<Id>> {
        let key = sqlx::query_scalar::<_, Id>(
            "WITH RECURSIVE ancestry(id) AS (
                 SELECT (e.workflow_task->>'workflow_execution')::bigint
                 FROM execution e
                 WHERE e.id = $1 AND e.workflow_task->>'workflow_execution' IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM workflow_task_wait w WHERE w.target_execution = e.id)
                 AND NOT EXISTS (SELECT 1 FROM work_queue_dispatch d WHERE d.execution = e.id)
                 AND NOT EXISTS (SELECT 1 FROM execution_admission_entry a
                                 WHERE a.execution_id = e.id AND a.status = 'active')
                 UNION
                 SELECT (owner.workflow_task->>'workflow_execution')::bigint
                 FROM ancestry a JOIN workflow_execution w ON w.id = a.id
                 JOIN execution owner ON owner.id = w.execution
                 WHERE owner.workflow_task->>'workflow_execution' IS NOT NULL
             )
             SELECT a.id FROM ancestry a JOIN workflow_execution w ON w.id = a.id
             JOIN execution owner ON owner.id = w.execution
             WHERE owner.workflow_task IS NULL OR owner.workflow_task = 'null'::jsonb",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        Ok(key)
    }
}

impl Repository for ExecutionRepository {
    type Entity = Execution;
    fn table_name() -> &'static str {
        "executions"
    }
}

#[derive(Debug, Clone, Default)]
pub struct CreateExecutionInput {
    pub action: Option<Id>,
    pub action_ref: String,
    pub config: Option<JsonDict>,
    pub env_vars: Option<JsonDict>,
    pub parent: Option<Id>,
    pub enforcement: Option<Id>,
    pub executor: Option<Id>,
    pub permission_set_refs: Vec<String>,
    pub artifact_retention_policy: Option<crate::models::enums::RetentionPolicyType>,
    pub artifact_retention_limit: Option<i32>,
    pub worker_selector: Option<JsonDict>,
    pub worker_tolerations: Option<JsonDict>,
    pub worker_affinity: Option<JsonDict>,
    pub worker: Option<Id>,
    pub status: ExecutionStatus,
    pub result: Option<JsonDict>,
    /// Resolved execution timeout in seconds, snapshotted onto the execution row.
    pub timeout_seconds: Option<i32>,
    /// Immutable trace tag snapshotted onto the execution row at creation time.
    pub trace_tag: Option<String>,
    pub workflow_task: Option<WorkflowTaskMetadata>,
}

fn validate_execution_placement(input: &CreateExecutionInput) -> Result<()> {
    if let Some(worker_selector) = &input.worker_selector {
        parse_worker_selector(worker_selector)?;
    }
    if let Some(worker_tolerations) = &input.worker_tolerations {
        parse_worker_tolerations(worker_tolerations)?;
    }
    if let Some(worker_affinity) = &input.worker_affinity {
        parse_worker_affinity(worker_affinity)?;
    }
    Ok(())
}

fn pinned_stdout_log_inline_max_bytes(snapshot: &ExecutionExecutableSnapshot) -> i32 {
    snapshot
        .executable
        .action
        .stdout_log_inline_max_bytes
        .unwrap_or_else(crate::config::app_default_stdout_log_inline_max_bytes)
}

#[derive(Debug, Clone, Default)]
pub struct UpdateExecutionInput {
    pub status: Option<ExecutionStatus>,
    pub result: Option<JsonDict>,
    pub executor: Option<Id>,
    pub worker: Option<Id>,
    pub started_at: Option<DateTime<Utc>>,
    pub workflow_task: Option<WorkflowTaskMetadata>,
}

impl From<Execution> for UpdateExecutionInput {
    fn from(execution: Execution) -> Self {
        Self {
            status: Some(execution.status),
            result: execution.result,
            executor: execution.executor,
            worker: execution.worker,
            started_at: execution.started_at,
            workflow_task: execution.workflow_task,
        }
    }
}

#[async_trait::async_trait]
impl FindById for ExecutionRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!("SELECT {SELECT_COLUMNS} FROM execution WHERE id = $1");
        sqlx::query_as::<_, Execution>(&sql)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl List for ExecutionRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM execution ORDER BY created DESC, id DESC LIMIT 1000"
        );
        sqlx::query_as::<_, Execution>(&sql)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Create for ExecutionRepository {
    type CreateInput = CreateExecutionInput;
    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::create_with_snapshot(executor, input, None).await
    }
}

impl ExecutionRepository {
    /// Return whether `execution_id` is in the tree rooted at `root_id`.
    ///
    /// The visited path prevents malformed parent cycles from recursing forever.
    pub async fn is_in_execution_tree<'e, E>(
        executor: E,
        root_id: Id,
        execution_id: Id,
        include_root: bool,
    ) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_scalar(
            "WITH RECURSIVE execution_tree AS ( \
                 SELECT id, ARRAY[id]::BIGINT[] AS path \
                 FROM execution WHERE id = $1 \
                 UNION ALL \
                 SELECT child.id, tree.path || child.id \
                 FROM execution_tree tree \
                 JOIN execution child ON child.parent = tree.id \
                 WHERE NOT child.id = ANY(tree.path) \
             ) \
             SELECT EXISTS ( \
                 SELECT 1 FROM execution_tree \
                 WHERE id = $2 AND ($3 OR id <> $1) \
             )",
        )
        .bind(root_id)
        .bind(execution_id)
        .bind(include_root)
        .fetch_one(executor)
        .await
        .map_err(Into::into)
    }

    pub async fn create_pinned<'e, E>(
        executor: E,
        input: CreateExecutionInput,
        snapshot: &ExecutionExecutableSnapshot,
    ) -> Result<Execution>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::create_with_snapshot(executor, input, Some(snapshot)).await
    }

    async fn create_with_snapshot<'e, E>(
        executor: E,
        input: CreateExecutionInput,
        snapshot: Option<&ExecutionExecutableSnapshot>,
    ) -> Result<Execution>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut input = input;
        if input.trace_tag.is_none() {
            input.trace_tag = Some(default_execution_trace_tag(
                &input.action_ref,
                Utc::now().timestamp_millis(),
            )?);
        }
        crate::execution_env::validate_snapshot_environment(snapshot, input.env_vars.as_ref())?;
        validate_execution_placement(&input)?;
        let sql = format!(
            "INSERT INTO execution \
             (action, action_ref, pack_release, pack_release_digest, executable_snapshot, config, env_vars, parent, enforcement, executor, permission_set_refs, \
              artifact_retention_policy, artifact_retention_limit, worker_selector, worker_tolerations, \
              worker_affinity, worker, status, trace_tag, result, timeout_seconds, workflow_task, stdout_log_inline_max_bytes) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, \
                 COALESCE($23, (SELECT stdout_log_inline_max_bytes FROM action WHERE id = $1), $24)) \
             RETURNING {SELECT_COLUMNS}"
        );
        sqlx::query_as::<_, Execution>(&sql)
            .bind(input.action)
            .bind(&input.action_ref)
            .bind(snapshot.map(|value| value.release.id))
            .bind(snapshot.map(|value| value.release.digest.as_str()))
            .bind(snapshot.map(sqlx::types::Json))
            .bind(&input.config)
            .bind(&input.env_vars)
            .bind(input.parent)
            .bind(input.enforcement)
            .bind(input.executor)
            .bind(&input.permission_set_refs)
            .bind(input.artifact_retention_policy)
            .bind(input.artifact_retention_limit)
            .bind(&input.worker_selector)
            .bind(&input.worker_tolerations)
            .bind(&input.worker_affinity)
            .bind(input.worker)
            .bind(input.status)
            .bind(&input.trace_tag)
            .bind(&input.result)
            .bind(input.timeout_seconds)
            .bind(sqlx::types::Json(&input.workflow_task))
            .bind(snapshot.map(pinned_stdout_log_inline_max_bytes))
            .bind(crate::config::app_default_stdout_log_inline_max_bytes())
            .fetch_one(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Update for ExecutionRepository {
    type UpdateInput = UpdateExecutionInput;
    async fn update<'e, E>(executor: E, id: i64, input: Self::UpdateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none()
            && input.result.is_none()
            && input.executor.is_none()
            && input.worker.is_none()
            && input.started_at.is_none()
            && input.workflow_task.is_none()
        {
            return Self::get_by_id(executor, id).await;
        }

        Self::update_with_locator(executor, input, |query| {
            query.push(" WHERE id = ").push_bind(id);
        })
        .await
    }
}

impl ExecutionRepository {
    pub async fn create_retry<'e, E>(
        executor: E,
        input: CreateExecutionInput,
        snapshot: &ExecutionExecutableSnapshot,
        retry_count: i32,
        max_retries: Option<i32>,
        retry_reason: Option<String>,
        source: &Execution,
    ) -> Result<Execution>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut input = input;
        if input.trace_tag.is_none() {
            input.trace_tag = Some(default_execution_trace_tag(
                &input.action_ref,
                Utc::now().timestamp_millis(),
            )?);
        }
        crate::execution_env::validate_snapshot_environment(
            Some(snapshot),
            input.env_vars.as_ref(),
        )?;
        validate_execution_placement(&input)?;
        let sql = format!(
            "INSERT INTO execution \
             (action, action_ref, pack_release, pack_release_digest, executable_snapshot, config, env_vars, parent, enforcement, executor, permission_set_refs, \
              artifact_retention_policy, artifact_retention_limit, worker_selector, worker_tolerations, \
              worker_affinity, worker, status, trace_tag, result, timeout_seconds, workflow_task, \
              retry_count, max_retries, retry_reason, original_execution, stdout_log_inline_max_bytes) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27) \
             RETURNING {SELECT_COLUMNS}"
        );
        sqlx::query_as::<_, Execution>(&sql)
            .bind(input.action)
            .bind(&input.action_ref)
            .bind(snapshot.release.id)
            .bind(&snapshot.release.digest)
            .bind(sqlx::types::Json(snapshot))
            .bind(&input.config)
            .bind(&input.env_vars)
            .bind(input.parent)
            .bind(input.enforcement)
            .bind(input.executor)
            .bind(&input.permission_set_refs)
            .bind(input.artifact_retention_policy)
            .bind(input.artifact_retention_limit)
            .bind(&input.worker_selector)
            .bind(&input.worker_tolerations)
            .bind(&input.worker_affinity)
            .bind(input.worker)
            .bind(input.status)
            .bind(&input.trace_tag)
            .bind(&input.result)
            .bind(input.timeout_seconds)
            .bind(sqlx::types::Json(&input.workflow_task))
            .bind(retry_count)
            .bind(max_retries)
            .bind(&retry_reason)
            .bind(source.original_execution.unwrap_or(source.id))
            .bind(source.stdout_log_inline_max_bytes)
            .fetch_one(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_top_level_by_enforcement<'e, E>(
        executor: E,
        enforcement_id: Id,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} \
             FROM execution \
             WHERE enforcement = $1
               AND parent IS NULL
               AND (config IS NULL OR NOT (config ? 'retry_of')) \
             ORDER BY created ASC, id ASC \
             LIMIT 1"
        );

        sqlx::query_as::<_, Execution>(&sql)
            .bind(enforcement_id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn create_top_level_for_enforcement_if_absent(
        conn: &mut PgConnection,
        input: CreateExecutionInput,
        enforcement_id: Id,
        snapshot: &ExecutionExecutableSnapshot,
    ) -> Result<EnforcementExecutionCreateOrGetResult> {
        let mut input = input;
        if input.trace_tag.is_none() {
            input.trace_tag = Some(default_execution_trace_tag(
                &input.action_ref,
                Utc::now().timestamp_millis(),
            )?);
        }
        crate::execution_env::validate_snapshot_environment(
            Some(snapshot),
            input.env_vars.as_ref(),
        )?;
        validate_execution_placement(&input)?;
        let inserted = sqlx::query_as::<_, Execution>(&format!(
            "INSERT INTO execution \
             (action, action_ref, pack_release, pack_release_digest, executable_snapshot, config, env_vars, parent, enforcement, executor, permission_set_refs, \
              worker_selector, worker_tolerations, worker_affinity, worker, status, trace_tag, result, timeout_seconds, workflow_task, stdout_log_inline_max_bytes) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21) \
             ON CONFLICT (enforcement)
             WHERE enforcement IS NOT NULL
               AND parent IS NULL
               AND (config IS NULL OR NOT (config ? 'retry_of'))
             DO NOTHING \
             RETURNING {SELECT_COLUMNS}"
        ))
        .bind(input.action)
        .bind(&input.action_ref)
        .bind(snapshot.release.id)
        .bind(&snapshot.release.digest)
        .bind(sqlx::types::Json(snapshot))
        .bind(&input.config)
        .bind(&input.env_vars)
        .bind(input.parent)
        .bind(input.enforcement)
        .bind(input.executor)
        .bind(&input.permission_set_refs)
        .bind(&input.worker_selector)
        .bind(&input.worker_tolerations)
        .bind(&input.worker_affinity)
        .bind(input.worker)
        .bind(input.status)
        .bind(&input.trace_tag)
        .bind(&input.result)
        .bind(input.timeout_seconds)
        .bind(sqlx::types::Json(&input.workflow_task))
        .bind(pinned_stdout_log_inline_max_bytes(snapshot))
        .fetch_optional(&mut *conn)
        .await?;

        if let Some(execution) = inserted {
            return Ok(EnforcementExecutionCreateOrGetResult {
                execution,
                created: true,
            });
        }

        let execution = Self::find_top_level_by_enforcement(&mut *conn, enforcement_id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "top-level execution for enforcement {} disappeared after dedupe conflict",
                    enforcement_id
                )
            })?;

        Ok(EnforcementExecutionCreateOrGetResult {
            execution,
            created: false,
        })
    }

    async fn claim_workflow_task_dispatch<'e, E>(
        executor: E,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let inserted: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO workflow_task_dispatch (workflow_execution, task_name, task_index)
             VALUES ($1, $2, $3)
             ON CONFLICT (workflow_execution, task_name, COALESCE(task_index, -1)) DO NOTHING
             RETURNING id",
        )
        .bind(workflow_execution_id)
        .bind(task_name)
        .bind(task_index)
        .fetch_optional(executor)
        .await?;

        Ok(inserted.is_some())
    }

    async fn assign_workflow_task_dispatch_execution<'e, E>(
        executor: E,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
        execution_id: Id,
    ) -> Result<()>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query(
            "UPDATE workflow_task_dispatch
             SET execution_id = COALESCE(execution_id, $4)
             WHERE workflow_execution = $1
               AND task_name = $2
               AND task_index IS NOT DISTINCT FROM $3",
        )
        .bind(workflow_execution_id)
        .bind(task_name)
        .bind(task_index)
        .bind(execution_id)
        .execute(executor)
        .await?;

        Ok(())
    }

    async fn lock_workflow_task_dispatch<'e, E>(
        executor: E,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<Option<Option<Id>>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let row: Option<(Option<i64>,)> = sqlx::query_as(
            "SELECT execution_id
             FROM workflow_task_dispatch
             WHERE workflow_execution = $1
               AND task_name = $2
               AND task_index IS NOT DISTINCT FROM $3
             FOR UPDATE",
        )
        .bind(workflow_execution_id)
        .bind(task_name)
        .bind(task_index)
        .fetch_optional(executor)
        .await?;

        // Map the outer Option to distinguish three cases:
        // - None            → no row exists
        // - Some(None)      → row exists but execution_id is still NULL (mid-creation)
        // - Some(Some(id))  → row exists with a completed execution_id
        Ok(row.map(|(execution_id,)| execution_id))
    }

    /// Reserve the immutable task identity before interpreting proposed inputs.
    /// The admission boundary and persistence boundary share this lock so a
    /// concurrent winner is returned without selecting the loser's permissions.
    pub(super) async fn reserve_workflow_task_with_conn(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        index: Option<i32>,
    ) -> Result<Option<Execution>> {
        Self::claim_workflow_task_dispatch(&mut *conn, workflow, task, index).await?;
        match Self::lock_workflow_task_dispatch(&mut *conn, workflow, task, index).await? {
            Some(Some(id)) => Ok(Some(Self::find_by_id(&mut *conn, id).await?.ok_or_else(
                || Error::validation("Workflow task dispatch references a missing execution"),
            )?)),
            Some(None) => Ok(None),
            None => Err(Error::validation("Workflow task reservation unavailable")),
        }
    }

    /// Bind a child inserted/admitted earlier in this transaction, after its
    /// source proofs are prepared. The dispatch FK must not lock workflow state
    /// during source preparation.
    pub(super) async fn bind_prepared_workflow_task(
        conn: &mut PgConnection,
        child: &Execution,
    ) -> Result<()> {
        let metadata = child
            .workflow_task
            .as_ref()
            .ok_or_else(|| Error::validation("Prepared task metadata missing"))?;
        let actual = Self::find_by_id(&mut *conn, child.id)
            .await?
            .ok_or_else(|| Error::validation("Prepared task disappeared"))?;
        let parent: Option<Id> =
            sqlx::query_scalar("SELECT execution FROM workflow_execution WHERE id=$1")
                .bind(metadata.workflow_execution)
                .fetch_optional(&mut *conn)
                .await?;
        if actual.status != ExecutionStatus::Requested
            || actual.config.is_some()
            || serde_json::to_value(&actual)? != serde_json::to_value(child)?
            || parent.is_none()
            || parent != child.parent
            || !Self::claim_workflow_task_dispatch(
                &mut *conn,
                metadata.workflow_execution,
                &metadata.task_name,
                metadata.task_index,
            )
            .await?
        {
            return Err(Error::PermissionDenied(
                "Prepared task dispatch changed".into(),
            ));
        }
        Self::assign_workflow_task_dispatch_execution(
            &mut *conn,
            metadata.workflow_execution,
            &metadata.task_name,
            metadata.task_index,
            child.id,
        )
        .await?;
        Ok(())
    }

    async fn create_workflow_task_if_absent_in_conn(
        conn: &mut PgConnection,
        input: CreateExecutionInput,
        snapshot: Option<&ExecutionExecutableSnapshot>,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<WorkflowTaskExecutionCreateOrGetResult> {
        let claimed = Self::claim_workflow_task_dispatch(
            &mut *conn,
            workflow_execution_id,
            task_name,
            task_index,
        )
        .await?;

        if claimed {
            let execution = Self::create_with_snapshot(&mut *conn, input, snapshot).await?;
            Self::assign_workflow_task_dispatch_execution(
                &mut *conn,
                workflow_execution_id,
                task_name,
                task_index,
                execution.id,
            )
            .await?;

            return Ok(WorkflowTaskExecutionCreateOrGetResult {
                execution,
                created: true,
            });
        }

        let dispatch_state = Self::lock_workflow_task_dispatch(
            &mut *conn,
            workflow_execution_id,
            task_name,
            task_index,
        )
        .await?;

        match dispatch_state {
            Some(Some(existing_execution_id)) => {
                // Row exists with execution_id — return the existing execution.
                let execution = Self::find_by_id(&mut *conn, existing_execution_id)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "workflow child execution {} missing for workflow_execution {} task '{}' index {:?}",
                            existing_execution_id,
                            workflow_execution_id,
                            task_name,
                            task_index
                        )
                    })?;

                Ok(WorkflowTaskExecutionCreateOrGetResult {
                    execution,
                    created: false,
                })
            }

            Some(None) => {
                // Admission may have reserved this row on this same connection.
                // FOR UPDATE owns the reservation now. A concurrent creator
                // cannot still be assigning it: the unique INSERT and row lock
                // wait for that transaction before returning. Finish the owned
                // reservation instead of waiting for our own transaction.
                let execution = Self::create_with_snapshot(&mut *conn, input, snapshot).await?;
                Self::assign_workflow_task_dispatch_execution(
                    &mut *conn,
                    workflow_execution_id,
                    task_name,
                    task_index,
                    execution.id,
                )
                .await?;
                Ok(WorkflowTaskExecutionCreateOrGetResult {
                    execution,
                    created: true,
                })
            }

            None => {
                // No row at all — the original INSERT was rolled back before we arrived.
                // Attempt to re-claim and create as if this were a fresh dispatch.
                let re_claimed = Self::claim_workflow_task_dispatch(
                    &mut *conn,
                    workflow_execution_id,
                    task_name,
                    task_index,
                )
                .await?;
                if !re_claimed {
                    return Err(anyhow::anyhow!(
                        "Workflow task dispatch for workflow_execution {} task '{}' index {:?} \
                         was claimed by another executor",
                        workflow_execution_id,
                        task_name,
                        task_index
                    )
                    .into());
                }
                let execution = Self::create_with_snapshot(&mut *conn, input, snapshot).await?;
                Self::assign_workflow_task_dispatch_execution(
                    &mut *conn,
                    workflow_execution_id,
                    task_name,
                    task_index,
                    execution.id,
                )
                .await?;
                Ok(WorkflowTaskExecutionCreateOrGetResult {
                    execution,
                    created: true,
                })
            }
        }
    }

    pub async fn create_workflow_task_if_absent(
        pool: &PgPool,
        input: CreateExecutionInput,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<WorkflowTaskExecutionCreateOrGetResult> {
        let mut conn = pool.begin().await?;

        let result = Self::create_workflow_task_if_absent_in_conn(
            &mut conn,
            input,
            None,
            workflow_execution_id,
            task_name,
            task_index,
        )
        .await;

        match result {
            Ok(result) => {
                conn.commit().await?;
                Ok(result)
            }
            Err(err) => {
                conn.rollback().await?;
                Err(err)
            }
        }
    }

    pub async fn create_workflow_task_if_absent_pinned(
        pool: &PgPool,
        input: CreateExecutionInput,
        snapshot: &ExecutionExecutableSnapshot,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<WorkflowTaskExecutionCreateOrGetResult> {
        let mut conn = pool.begin().await?;
        let result = Self::create_workflow_task_if_absent_in_conn(
            &mut conn,
            input,
            Some(snapshot),
            workflow_execution_id,
            task_name,
            task_index,
        )
        .await;
        match result {
            Ok(result) => {
                conn.commit().await?;
                Ok(result)
            }
            Err(err) => {
                conn.rollback().await?;
                Err(err)
            }
        }
    }

    pub async fn create_workflow_task_if_absent_with_conn(
        conn: &mut PgConnection,
        input: CreateExecutionInput,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<WorkflowTaskExecutionCreateOrGetResult> {
        Self::create_workflow_task_if_absent_in_conn(
            conn,
            input,
            None,
            workflow_execution_id,
            task_name,
            task_index,
        )
        .await
    }

    pub async fn create_workflow_task_if_absent_pinned_with_conn(
        conn: &mut PgConnection,
        input: CreateExecutionInput,
        snapshot: &ExecutionExecutableSnapshot,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<WorkflowTaskExecutionCreateOrGetResult> {
        Self::create_workflow_task_if_absent_in_conn(
            conn,
            input,
            Some(snapshot),
            workflow_execution_id,
            task_name,
            task_index,
        )
        .await
    }

    pub async fn claim_for_scheduling<'e, E>(
        executor: E,
        id: Id,
        claiming_executor: Option<Id>,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "UPDATE execution \
             SET status = $2, executor = COALESCE($3, executor), updated = NOW() \
             WHERE id = $1 AND status = $4 \
             RETURNING {SELECT_COLUMNS}"
        );

        sqlx::query_as::<_, Execution>(&sql)
            .bind(id)
            .bind(ExecutionStatus::Scheduling)
            .bind(claiming_executor)
            .bind(ExecutionStatus::Requested)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn reclaim_stale_scheduling<'e, E>(
        executor: E,
        id: Id,
        claiming_executor: Option<Id>,
        stale_before: DateTime<Utc>,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "UPDATE execution \
             SET executor = COALESCE($2, executor), updated = NOW() \
             WHERE id = $1 AND status = $3 AND updated <= $4 \
             RETURNING {SELECT_COLUMNS}"
        );

        sqlx::query_as::<_, Execution>(&sql)
            .bind(id)
            .bind(claiming_executor)
            .bind(ExecutionStatus::Scheduling)
            .bind(stale_before)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn update_if_status<'e, E>(
        executor: E,
        id: Id,
        expected_status: ExecutionStatus,
        input: UpdateExecutionInput,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none()
            && input.result.is_none()
            && input.executor.is_none()
            && input.worker.is_none()
            && input.started_at.is_none()
            && input.workflow_task.is_none()
        {
            return Self::find_by_id(executor, id).await;
        }

        Self::update_with_locator_optional(executor, input, |query| {
            query.push(" WHERE id = ").push_bind(id);
            query.push(" AND status = ").push_bind(expected_status);
        })
        .await
    }

    pub async fn update_if_status_and_updated_before<'e, E>(
        executor: E,
        id: Id,
        expected_status: ExecutionStatus,
        stale_before: DateTime<Utc>,
        input: UpdateExecutionInput,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none()
            && input.result.is_none()
            && input.executor.is_none()
            && input.worker.is_none()
            && input.started_at.is_none()
            && input.workflow_task.is_none()
        {
            return Self::find_by_id(executor, id).await;
        }

        Self::update_with_locator_optional(executor, input, |query| {
            query.push(" WHERE id = ").push_bind(id);
            query.push(" AND status = ").push_bind(expected_status);
            query.push(" AND updated < ").push_bind(stale_before);
        })
        .await
    }

    pub async fn update_if_status_and_updated_at<'e, E>(
        executor: E,
        id: Id,
        expected_status: ExecutionStatus,
        expected_updated: DateTime<Utc>,
        input: UpdateExecutionInput,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none()
            && input.result.is_none()
            && input.executor.is_none()
            && input.worker.is_none()
            && input.started_at.is_none()
            && input.workflow_task.is_none()
        {
            return Self::find_by_id(executor, id).await;
        }

        Self::update_with_locator_optional(executor, input, |query| {
            query.push(" WHERE id = ").push_bind(id);
            query.push(" AND status = ").push_bind(expected_status);
            query.push(" AND updated = ").push_bind(expected_updated);
        })
        .await
    }

    pub async fn revert_scheduled_to_requested<'e, E>(
        executor: E,
        id: Id,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "UPDATE execution \
             SET status = $2, worker = NULL, executor = NULL, updated = NOW() \
             WHERE id = $1 AND status = $3 \
             RETURNING {SELECT_COLUMNS}"
        );

        sqlx::query_as::<_, Execution>(&sql)
            .bind(id)
            .bind(ExecutionStatus::Requested)
            .bind(ExecutionStatus::Scheduled)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    async fn update_with_locator<'e, E, F>(
        executor: E,
        input: UpdateExecutionInput,
        where_clause: F,
    ) -> Result<Execution>
    where
        E: Executor<'e, Database = Postgres> + 'e,
        F: FnOnce(&mut QueryBuilder<'_, Postgres>),
    {
        let mut query = QueryBuilder::new("UPDATE execution SET ");
        let mut has_updates = false;

        if let Some(status) = input.status {
            query.push("status = ").push_bind(status);
            has_updates = true;
        }
        if let Some(result) = &input.result {
            if has_updates {
                query.push(", ");
            }
            query.push("result = ").push_bind(result);
            has_updates = true;
        }
        if let Some(executor_id) = input.executor {
            if has_updates {
                query.push(", ");
            }
            query.push("executor = ").push_bind(executor_id);
            has_updates = true;
        }
        if let Some(worker_id) = input.worker {
            if has_updates {
                query.push(", ");
            }
            query.push("worker = ").push_bind(worker_id);
            has_updates = true;
        }
        if let Some(started_at) = input.started_at {
            if has_updates {
                query.push(", ");
            }
            query.push("started_at = ").push_bind(started_at);
            has_updates = true;
        }
        if let Some(workflow_task) = &input.workflow_task {
            if has_updates {
                query.push(", ");
            }
            query
                .push("workflow_task = ")
                .push_bind(sqlx::types::Json(workflow_task));
        }

        query.push(", updated = NOW()");
        where_clause(&mut query);
        query.push(" RETURNING ");
        query.push(SELECT_COLUMNS);

        query
            .build_query_as::<Execution>()
            .fetch_one(executor)
            .await
            .map_err(Into::into)
    }

    async fn update_with_locator_optional<'e, E, F>(
        executor: E,
        input: UpdateExecutionInput,
        where_clause: F,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
        F: FnOnce(&mut QueryBuilder<'_, Postgres>),
    {
        let mut query = QueryBuilder::new("UPDATE execution SET ");
        let mut has_updates = false;

        if let Some(status) = input.status {
            query.push("status = ").push_bind(status);
            has_updates = true;
        }
        if let Some(result) = &input.result {
            if has_updates {
                query.push(", ");
            }
            query.push("result = ").push_bind(result);
            has_updates = true;
        }
        if let Some(executor_id) = input.executor {
            if has_updates {
                query.push(", ");
            }
            query.push("executor = ").push_bind(executor_id);
            has_updates = true;
        }
        if let Some(worker_id) = input.worker {
            if has_updates {
                query.push(", ");
            }
            query.push("worker = ").push_bind(worker_id);
            has_updates = true;
        }
        if let Some(started_at) = input.started_at {
            if has_updates {
                query.push(", ");
            }
            query.push("started_at = ").push_bind(started_at);
            has_updates = true;
        }
        if let Some(workflow_task) = &input.workflow_task {
            if has_updates {
                query.push(", ");
            }
            query
                .push("workflow_task = ")
                .push_bind(sqlx::types::Json(workflow_task));
        }

        query.push(", updated = NOW()");
        where_clause(&mut query);
        query.push(" RETURNING ");
        query.push(SELECT_COLUMNS);

        query
            .build_query_as::<Execution>()
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    /// Update an execution using the loaded row's primary key.
    pub async fn update_loaded<'e, E>(
        executor: E,
        execution: &Execution,
        input: UpdateExecutionInput,
    ) -> Result<Execution>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if input.status.is_none()
            && input.result.is_none()
            && input.executor.is_none()
            && input.worker.is_none()
            && input.started_at.is_none()
            && input.workflow_task.is_none()
        {
            return Ok(execution.clone());
        }

        Self::update_with_locator(executor, input, |query| {
            query.push(" WHERE id = ").push_bind(execution.id);
        })
        .await
    }
}

#[async_trait::async_trait]
impl Delete for ExecutionRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let result = sqlx::query(
            r#"
            WITH target AS (
                SELECT EXISTS (
                    SELECT 1 FROM workflow_task_wait
                    WHERE target_execution = $1 AND state = 'waiting'
                ) AS blocked
            ),
            deleted_execution AS (
                DELETE FROM execution
                WHERE id = $1 AND NOT (SELECT blocked FROM target) AND NOT file_evidence_pinned('execution',id)
                RETURNING id
            ),
            deleted_config_secrets AS (
                DELETE FROM execution_secret_value
                WHERE entity_type = 'execution_config'
                  AND entity_id IN (SELECT id FROM deleted_execution)
            ),
            deleted_result_secrets AS (
                DELETE FROM execution_secret_value
                WHERE entity_type IN ('execution_result', 'execution_output_channel', 'workflow_variables')
                  AND entity_id IN (SELECT id FROM deleted_execution)
            )
            SELECT
                (SELECT blocked FROM target) AS blocked,
                COUNT(*) AS deleted_count
            FROM deleted_execution
            "#,
        )
        .bind(id)
        .fetch_one(executor)
        .await?;
        let blocked: bool = result.get("blocked");
        if blocked {
            return Err(Error::invalid_state(format!(
                "execution {id} is targeted by an active workflow wait"
            )));
        }
        let deleted_count: i64 = result.get("deleted_count");
        Ok(deleted_count > 0)
    }
}

impl ExecutionRepository {
    pub async fn find_by_id_for_update(
        conn: &mut PgConnection,
        id: Id,
    ) -> Result<Option<Execution>> {
        let query = format!("SELECT {SELECT_COLUMNS} FROM execution WHERE id = $1 FOR UPDATE");
        sqlx::query_as::<_, Execution>(&query)
            .bind(id)
            .fetch_optional(conn)
            .await
            .map_err(Into::into)
    }

    /// Return a current execution load snapshot for the given worker IDs.
    pub async fn current_load_by_worker_ids(
        pool: &PgPool,
        worker_ids: &[Id],
    ) -> Result<Vec<WorkerExecutionLoad>> {
        if worker_ids.is_empty() {
            return Ok(Vec::new());
        }

        sqlx::query_as::<_, WorkerExecutionLoad>(
            r#"
            SELECT
                worker AS worker_id,
                COUNT(*) FILTER (WHERE status = 'requested')::BIGINT AS requested,
                COUNT(*) FILTER (WHERE status = 'scheduling')::BIGINT AS scheduling,
                COUNT(*) FILTER (WHERE status = 'scheduled')::BIGINT AS scheduled,
                COUNT(*) FILTER (WHERE status = 'running')::BIGINT AS running,
                COUNT(*) FILTER (WHERE status = 'canceling')::BIGINT AS canceling,
                COUNT(*) FILTER (
                    WHERE status IN ('requested', 'scheduling', 'scheduled', 'running', 'canceling')
                )::BIGINT AS total_active
            FROM execution
            WHERE worker = ANY($1)
              AND status IN ('requested', 'scheduling', 'scheduled', 'running', 'canceling')
            GROUP BY worker
            "#,
        )
        .bind(worker_ids)
        .fetch_all(pool)
        .await
        .map_err(Into::into)
    }

    pub async fn find_by_status<'e, E>(
        executor: E,
        status: ExecutionStatus,
    ) -> Result<Vec<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM execution WHERE status = $1 ORDER BY created DESC, id DESC"
        );
        sqlx::query_as::<_, Execution>(&sql)
            .bind(status)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_legacy_reconciliation_candidates(
        pool: &sqlx::PgPool,
        status: ExecutionStatus,
        stale_before: DateTime<Utc>,
        limit: Option<i64>,
    ) -> Result<Vec<Execution>> {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM execution
             WHERE status = $1 AND updated < $2 AND NOT EXISTS (
                 SELECT 1 FROM manager_execution_assignment a
                 WHERE a.execution = execution.id AND a.closed_at IS NULL
             ) ORDER BY updated, id LIMIT $3"
        );
        Ok(sqlx::query_as(&sql)
            .bind(status)
            .bind(stale_before)
            .bind(limit)
            .fetch_all(pool)
            .await?)
    }

    /// Legacy health checks may not settle API-managed attempts. Retain the
    /// execution lock while deciding which recovery mechanism owns the row.
    pub async fn reconcile_legacy_execution(
        pool: &sqlx::PgPool,
        id: Id,
        expected_status: ExecutionStatus,
        expected_updated: DateTime<Utc>,
        input: UpdateExecutionInput,
    ) -> Result<Option<Execution>> {
        let mut tx = pool.begin().await?;
        let current = Self::find_by_id_for_update(&mut tx, id).await?;
        let result = if current.is_some_and(|execution| {
            execution.status == expected_status && execution.updated == expected_updated
        })
            && !super::manager_assignment::ManagerAssignmentRepository::owns_remediation(
                &mut tx, id,
            )
            .await?
        {
            Self::update_if_status(&mut *tx, id, expected_status, input).await?
        } else {
            None
        };
        if result.as_ref().is_some_and(|execution| {
            execution.status == ExecutionStatus::Cancelled && execution.workflow_task.is_some()
        }) {
            super::worker_delivery::WorkerDeliveryRepository::close_reconciled_queue_claim(
                &mut tx, id,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(result)
    }

    pub async fn find_by_enforcement<'e, E>(
        executor: E,
        enforcement_id: Id,
    ) -> Result<Vec<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM execution WHERE enforcement = $1 ORDER BY created DESC, id DESC"
        );
        sqlx::query_as::<_, Execution>(&sql)
            .bind(enforcement_id)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn find_by_workflow_task<'e, E>(
        executor: E,
        workflow_execution_id: Id,
        task_name: &str,
        task_index: Option<i32>,
    ) -> Result<Option<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND workflow_task->>'task_name' = $2 \
               AND (workflow_task->>'task_index')::int IS NOT DISTINCT FROM $3 \
             ORDER BY created ASC, id ASC \
             LIMIT 1"
        );

        sqlx::query_as::<_, Execution>(&sql)
            .bind(workflow_execution_id.to_string())
            .bind(task_name)
            .bind(task_index)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    /// Bounded recovery read for cache checkpoints. Never scan/materialize the
    /// stream's terminal history just to retry a broker delivery.
    pub async fn find_requested_workflow_task<'e, E>(
        executor: E,
        workflow: Id,
        task: &str,
        limit: i64,
    ) -> Result<Vec<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if !(1..=65).contains(&limit) {
            return Err(Error::validation("Invalid native task recovery limit"));
        }
        let query = format!("SELECT {SELECT_COLUMNS} FROM execution WHERE workflow_task->>'workflow_execution'=$1::TEXT AND workflow_task->>'task_name'=$2 AND status='requested' ORDER BY id LIMIT $3");
        Ok(sqlx::query_as::<_, Execution>(&query)
            .bind(workflow.to_string())
            .bind(task)
            .bind(limit)
            .fetch_all(executor)
            .await?)
    }

    /// Find all child executions for a given parent execution ID.
    ///
    /// Returns child executions ordered by creation time (ascending),
    /// which is the natural task execution order for workflows.
    pub async fn find_by_parent<'e, E>(executor: E, parent_id: Id) -> Result<Vec<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM execution WHERE parent = $1 ORDER BY created ASC, id ASC"
        );
        sqlx::query_as::<_, Execution>(&sql)
            .bind(parent_id)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Loads workflow siblings while excluding one potentially high-cardinality
    /// iteration task from context reconstruction.
    pub async fn find_by_parent_excluding_workflow_task<'e, E>(
        executor: E,
        parent_id: Id,
        workflow_execution_id: Id,
        task_name: &str,
    ) -> Result<Vec<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM execution \
             WHERE parent = $1 \
               AND (workflow_task IS NULL \
                    OR NOT (workflow_task->>'workflow_execution' = $2::text \
                            AND workflow_task->>'task_name' = $3)) \
             ORDER BY created ASC, id ASC"
        );
        sqlx::query_as::<_, Execution>(&sql)
            .bind(parent_id)
            .bind(workflow_execution_id.to_string())
            .bind(task_name)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Complete bounded inventory for a native cache completion observation.
    /// The extra row detects overflow; callers must reject, never truncate it.
    /// Ordering exactly matches summarize_workflow_task_latest_attempts.
    pub async fn native_cache_attempt_inventory(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
    ) -> Result<Vec<Execution>> {
        let query = format!("SELECT {SELECT_COLUMNS} FROM execution WHERE workflow_task->>'workflow_execution'=$1::TEXT AND workflow_task->>'task_name'=$2 ORDER BY (workflow_task->>'task_index')::INT ASC NULLS FIRST, retry_count DESC, created DESC, id DESC LIMIT 257");
        Ok(sqlx::query_as::<_, Execution>(&query)
            .bind(workflow.to_string())
            .bind(task)
            .fetch_all(&mut *conn)
            .await?)
    }

    /// The named result of a scan recovered across a gap uses the highest
    /// ordinal, including batches that were retained without a local child.
    pub async fn last_workflow_batch_attempt(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
    ) -> Result<Option<Execution>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {SELECT_COLUMNS} FROM execution
             WHERE workflow_task->>'workflow_execution'=$1 AND workflow_task->>'task_name'=$2
               AND workflow_task->>'task_index' IS NOT NULL
             ORDER BY (workflow_task->>'task_index')::INT DESC, retry_count DESC, created DESC, id DESC
             LIMIT 1",
        ))
        .bind(workflow.to_string())
        .bind(task)
        .fetch_optional(conn)
        .await?)
    }

    /// Aggregates the newest attempt for each index. A retryable failure
    /// occupies its slot until retry admission or the tasks settle.
    pub async fn summarize_workflow_task_latest_attempts<'e, E>(
        executor: E,
        workflow_execution_id: Id,
        task_name: &str,
    ) -> Result<WorkflowTaskLatestAttemptSummary>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let (in_flight, has_failed): (i64, bool) = sqlx::query_as(
            "WITH ranked AS ( \
                 SELECT status, retry_count, COALESCE((workflow_task->>'max_retries')::INT, 0) AS max_retries, \
                        ROW_NUMBER() OVER ( \
                     PARTITION BY (workflow_task->>'task_index')::int \
                     ORDER BY retry_count DESC, created DESC, id DESC) AS attempt_rank \
                 FROM execution \
                 WHERE workflow_task->>'workflow_execution' = $1::text \
                   AND workflow_task->>'task_name' = $2 \
                   AND workflow_task->>'task_index' IS NOT NULL \
             ) \
             SELECT COUNT(*) FILTER (WHERE status NOT IN \
                        ('completed', 'failed', 'timeout', 'cancelled', 'abandoned') \
                        OR (status IN ('failed', 'timeout') AND retry_count < max_retries))::BIGINT, \
                    COALESCE(BOOL_OR(status IN ('cancelled', 'abandoned') \
                        OR (status IN ('failed', 'timeout') AND retry_count >= max_retries)), FALSE) \
             FROM ranked WHERE attempt_rank = 1",
        )
        .bind(workflow_execution_id.to_string())
        .bind(task_name)
        .fetch_one(executor)
        .await?;
        Ok(WorkflowTaskLatestAttemptSummary {
            in_flight,
            has_failed,
        })
    }

    /// Bulk-fetch executions by ID, in a single round trip.
    ///
    /// Used by callers that need to resolve several linked executions (e.g.
    /// for read-visibility redaction of a paginated list) without issuing
    /// one `find_by_id` query per row.
    pub async fn find_by_ids<'e, E>(executor: E, ids: &[Id]) -> Result<Vec<Execution>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!("SELECT {SELECT_COLUMNS} FROM execution WHERE id = ANY($1)");
        sqlx::query_as::<_, Execution>(&sql)
            .bind(ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Batch-resolve ancestor executor identity IDs for a set of execution IDs.
    ///
    /// For each ID in `execution_ids`, walks up the `parent` chain (excluding
    /// the execution itself) and collects the `executor` identity ID of
    /// every ancestor along the way. Returns a map from execution ID to the
    /// sorted, deduplicated list of ancestor executor IDs; execution IDs with
    /// no ancestors (or none with a non-null `executor`) are simply absent
    /// from the map.
    ///
    /// This resolves the whole set with a single recursive query instead of
    /// walking the parent chain one round trip per ancestor level per
    /// execution.
    pub async fn ancestor_executor_ids_by_ids<'e, E>(
        executor: E,
        execution_ids: &[Id],
    ) -> Result<HashMap<Id, Vec<Id>>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if execution_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows = sqlx::query(
            "WITH RECURSIVE ancestor_chain AS ( \
                 SELECT e.id AS leaf_id, p.executor AS ancestor_executor, p.parent AS next_parent \
                 FROM execution e \
                 INNER JOIN execution p ON p.id = e.parent \
                 WHERE e.id = ANY($1) \
                 UNION ALL \
                 SELECT ac.leaf_id, p.executor, p.parent \
                 FROM ancestor_chain ac \
                 INNER JOIN execution p ON p.id = ac.next_parent \
             ) \
             SELECT leaf_id, ancestor_executor FROM ancestor_chain WHERE ancestor_executor IS NOT NULL",
        )
        .bind(execution_ids)
        .fetch_all(executor)
        .await?;

        let mut result: HashMap<Id, Vec<Id>> = HashMap::new();
        for row in rows {
            let leaf_id: Id = row.try_get("leaf_id")?;
            let ancestor_executor: Id = row.try_get("ancestor_executor")?;
            result.entry(leaf_id).or_default().push(ancestor_executor);
        }
        for ids in result.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        Ok(result)
    }

    /// Search executions with all filters pushed into SQL.
    ///
    /// Builds a dynamic query with only the WHERE clauses that apply,
    /// a LEFT JOIN on `enforcement` when `rule_ref` or `trigger_ref` filters
    /// are present (or always, to populate those columns on the result),
    /// and proper LIMIT/OFFSET so pagination is server-side.
    ///
    /// Returns the matching page, plus either exact totals or an inferred
    /// `has_next` flag depending on the query mode.
    pub async fn search<'e, E>(
        db: E,
        filters: &ExecutionSearchFilters,
    ) -> Result<ExecutionSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let prefixed_select = SELECT_COLUMNS
            .split(", ")
            .map(|col| format!("e.{col}"))
            .collect::<Vec<_>>()
            .join(", ");

        let select_clause =
            format!("{prefixed_select}, enf.rule_ref AS rule_ref, enf.trigger_ref AS trigger_ref");

        let data_from_clause =
            "FROM execution e LEFT JOIN enforcement enf ON e.enforcement = enf.id";
        let count_from_clause = if needs_enforcement_join(filters) {
            "FROM execution e LEFT JOIN enforcement enf ON e.enforcement = enf.id"
        } else {
            "FROM execution e"
        };

        // ── Build WHERE clauses ──────────────────────────────────────────
        let mut conditions: Vec<String> = Vec::new();

        // We'll collect bind values to push into the QueryBuilder afterwards.
        // Because QueryBuilder doesn't let us interleave raw SQL and binds in
        // arbitrary order easily, we build the SQL string with numbered $N
        // placeholders and then bind in order.

        // Track the next placeholder index ($1, $2, …).
        // We can't use QueryBuilder's push_bind because we need the COUNT(*)
        // query to share the same WHERE clause text. Instead we build the
        // clause once and execute both queries with manual binds.

        // ── Use QueryBuilder for the data query ──────────────────────────
        let mut qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new(format!("SELECT {select_clause} {data_from_clause}"));
        let mut count_qb: QueryBuilder<'_, Postgres> =
            QueryBuilder::new(format!("SELECT COUNT(*) AS total {count_from_clause}"));

        // Helper: append the same condition to both builders.
        // We need a tiny state machine since push_bind moves the value.
        macro_rules! push_condition {
            ($cond_prefix:expr, $value:expr) => {{
                let needs_where = conditions.is_empty();
                conditions.push(String::new()); // just to track count
                if needs_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($cond_prefix);
                qb.push_bind($value.clone());
                count_qb.push($cond_prefix);
                count_qb.push_bind($value);
            }};
        }

        macro_rules! push_like_condition {
            ($cond_prefix:expr, $value:expr) => {{
                let needs_where = conditions.is_empty();
                conditions.push(String::new()); // just to track count
                if needs_where {
                    qb.push(" WHERE ");
                    count_qb.push(" WHERE ");
                } else {
                    qb.push(" AND ");
                    count_qb.push(" AND ");
                }
                qb.push($cond_prefix);
                qb.push_bind($value.clone());
                qb.push(r" ESCAPE '\'");
                count_qb.push($cond_prefix);
                count_qb.push_bind($value);
                count_qb.push(r" ESCAPE '\'");
            }};
        }

        macro_rules! push_raw_condition {
            ($cond:expr) => {{
                let needs_where = conditions.is_empty();
                conditions.push(String::new());
                if needs_where {
                    qb.push(concat!(" WHERE ", $cond));
                    count_qb.push(concat!(" WHERE ", $cond));
                } else {
                    qb.push(concat!(" AND ", $cond));
                    count_qb.push(concat!(" AND ", $cond));
                }
            }};
        }

        if let Some(status) = &filters.status {
            push_condition!("e.status = ", *status);
        }
        if let Some(action_ref) = &filters.action_ref {
            if let Some(pattern) = ref_filter_like_pattern(action_ref) {
                push_like_condition!("e.action_ref LIKE ", pattern);
            } else {
                push_condition!("e.action_ref = ", action_ref.clone());
            }
        }
        if let Some(pack_name) = &filters.pack_name {
            let pattern = ref_filter_like_pattern(&format!("{pack_name}.*"))
                .expect("pack wildcard pattern contains '*'");
            push_like_condition!("e.action_ref LIKE ", pattern);
        }
        if let Some(enforcement_id) = filters.enforcement {
            push_condition!("e.enforcement = ", enforcement_id);
        }
        if let Some(parent_id) = filters.parent {
            push_condition!("e.parent = ", parent_id);
        }
        if filters.top_level_only {
            push_raw_condition!("e.parent IS NULL");
        }
        if let Some(executor_id) = filters.executor {
            push_condition!("e.executor = ", executor_id);
        }
        if let Some(rule_ref) = &filters.rule_ref {
            if let Some(pattern) = ref_filter_like_pattern(rule_ref) {
                push_like_condition!("enf.rule_ref LIKE ", pattern);
            } else {
                push_condition!("enf.rule_ref = ", rule_ref.clone());
            }
        }
        if let Some(trigger_ref) = &filters.trigger_ref {
            if let Some(pattern) = ref_filter_like_pattern(trigger_ref) {
                push_like_condition!("enf.trigger_ref LIKE ", pattern);
            } else {
                push_condition!("enf.trigger_ref = ", trigger_ref.clone());
            }
        }
        if let Some(trace_tag) = &filters.trace_tag {
            push_condition!("e.trace_tag = ", trace_tag.clone());
        }
        if let Some(search) = &filters.result_contains {
            let pattern = format!("%{}%", search.to_lowercase());
            push_condition!("LOWER(e.result::text) LIKE ", pattern);
        }

        let total = if filters.include_total {
            let total: i64 = count_qb.build_query_scalar().fetch_one(db).await?;
            Some(total.max(0) as u64)
        } else {
            None
        };

        // ── Data query with ORDER BY + pagination ────────────────────────
        qb.push(" ORDER BY e.created DESC, e.id DESC");
        qb.push(" LIMIT ");
        let query_limit = if filters.include_total {
            filters.limit
        } else {
            filters.limit.saturating_add(1)
        };
        qb.push_bind(query_limit as i64);
        qb.push(" OFFSET ");
        qb.push_bind(filters.offset as i64);

        let mut rows: Vec<ExecutionWithRefs> = qb.build_query_as().fetch_all(db).await?;
        let has_next = if let Some(total) = total {
            filters.offset as u64 + (rows.len() as u64) < total
        } else if rows.len() > filters.limit as usize {
            rows.truncate(filters.limit as usize);
            true
        } else {
            false
        };

        Ok(ExecutionSearchResult {
            rows,
            total,
            has_next,
        })
    }

    pub async fn list_by_trace_tag<'e, E>(db: E, trace_tag: &str) -> Result<Vec<ExecutionWithRefs>>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let prefixed_select = SELECT_COLUMNS
            .split(", ")
            .map(|col| format!("e.{col}"))
            .collect::<Vec<_>>()
            .join(", ");
        let select_clause =
            format!("{prefixed_select}, enf.rule_ref AS rule_ref, enf.trigger_ref AS trigger_ref");
        let query = format!(
            "SELECT {select_clause} \
             FROM execution e \
             LEFT JOIN enforcement enf ON e.enforcement = enf.id \
             WHERE e.trace_tag = $1 \
             ORDER BY e.created ASC, e.id ASC"
        );
        sqlx::query_as::<_, ExecutionWithRefs>(&query)
            .bind(trace_tag)
            .fetch_all(db)
            .await
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::{needs_enforcement_join, ExecutionSearchFilters};

    #[test]
    fn enforcement_join_only_needed_for_rule_or_trigger_filters() {
        assert!(!needs_enforcement_join(&ExecutionSearchFilters::default()));
        assert!(needs_enforcement_join(&ExecutionSearchFilters {
            rule_ref: Some("core.rule".to_string()),
            ..Default::default()
        }));
        assert!(needs_enforcement_join(&ExecutionSearchFilters {
            trigger_ref: Some("core.trigger".to_string()),
            ..Default::default()
        }));
        assert!(!needs_enforcement_join(&ExecutionSearchFilters {
            enforcement: Some(42),
            top_level_only: true,
            ..Default::default()
        }));
    }
}
