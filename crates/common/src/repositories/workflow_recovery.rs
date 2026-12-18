//! Historical workflow recovery proof and owned public execution context.
use super::{
    delegated_execution::DelegatedExecutionRepository,
    execution::{CreateExecutionInput, ExecutionRepository, SELECT_COLUMNS},
    execution_admission::ExecutionAdmissionRepository,
    rule::RuleRepository,
    schema_contract::{
        ActionSchemaBinding, BindingOwner, SchemaContractRepository, StaticActionSchemaBinding,
    },
    worker_delivery::WorkerDeliveryRepository,
    workflow::WorkflowExecutionRepository,
    FindById,
};
use crate::{
    audit::AuditRepository,
    models::{
        Enforcement, Execution, ExecutionExecutableSnapshot, ExecutionStatus, Id, Rule,
        WorkflowExecution,
    },
    output_classification::{output_channel_projections, OutputChannel},
    output_policy::{OutputVisibility, StdoutPolicy},
    secret_values::{
        redacted_paths, RenderedJson, ENTITY_EXECUTION_CONFIG, ENTITY_EXECUTION_RESULT,
    },
    value_schema::{check_json, CompiledContract, Limits},
    workflow::{
        graph::{GraphTransition, TaskGraph, TransitionKind},
        workflow_result_view, TaskType, WorkflowDefinition,
    },
    Error, Result,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgConnection;
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

mod approval;
mod cache;
mod items;
mod nested;
mod queue;
mod reconciliation;
mod recorded;
pub use cache::RecoveryCacheStart;
pub use nested::NestedRecoveryStart;
pub use reconciliation::{
    ReconciledAttempt, ReconciliationChallenge, MAX_STATEMENTS, MAX_STATEMENT_BYTES,
};

const MAX_TASKS: usize = 64;
pub(super) const MAX_ATTEMPTS: usize = 256;
const MAX_NESTED_DEPTH: usize = 8;
const MAX_CONTEXT_BYTES: usize = 1024 * 1024;

pub struct WorkflowRecoveryRepository;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryUnavailable {
    NotFailed,
    Cancelled,
    CancellationPending,
    CancellationBoundaryUnproven,
    QueueLeaseUnavailable,
    AttemptStillUnsettled,
    ReconciliationRequired,
    InvalidReconciliation,
    NoRemainingTasks,
    UnsupportedSource,
    UnsupportedGraph,
    FailureBeforeDispatch,
    IncompleteAttempts,
    UnavailableBinding,
    UnavailableValues,
    AuthorityUnavailable,
    AlreadyAdmitted,
    WrongTask,
    EvidenceNotVisible,
}

#[derive(Debug)]
pub enum RecoveryProofError {
    Unavailable(RecoveryUnavailable),
    Repository(Error),
}

impl From<Error> for RecoveryProofError {
    fn from(error: Error) -> Self {
        Self::Repository(error)
    }
}

impl From<sqlx::Error> for RecoveryProofError {
    fn from(error: sqlx::Error) -> Self {
        Self::Repository(error.into())
    }
}

impl From<RecoveryUnavailable> for RecoveryProofError {
    fn from(reason: RecoveryUnavailable) -> Self {
        Self::Unavailable(reason)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RecoveryAttempt {
    pub execution_id: Id,
    pub task: String,
    /// Zero-based item or batch ordinal for an iteration attempt.
    pub item_index: Option<i32>,
    pub status: ExecutionStatus,
    pub updated: DateTime<Utc>,
    pub will_retry_task: bool,
    pub reason: RecoveryUncertainty,
}

impl RecoveryAttempt {
    fn uncertain_effect(child: &Execution, task: &str, item_index: Option<i32>) -> Self {
        Self {
            execution_id: child.id,
            task: task.to_owned(),
            item_index,
            status: child.status,
            updated: child.updated,
            will_retry_task: false,
            reason: match child.status {
                ExecutionStatus::Timeout => RecoveryUncertainty::TimedOut,
                ExecutionStatus::Abandoned => RecoveryUncertainty::Abandoned,
                _ => RecoveryUncertainty::OutcomeUnverified,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryUncertainty {
    TimedOut,
    Abandoned,
    OutcomeUnverified,
    ApprovalRequestReissued,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct RecoveryTask {
    pub task: String,
    pub action_ref: String,
    pub release_id: Id,
    pub release_digest: String,
    pub reused_execution_id: Option<Id>,
    /// Result used by the historical transition when it differs from the named result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transition_execution_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transition_output_paths: Vec<String>,
    pub externally_verified: bool,
    pub output_paths: Vec<String>,
    /// Fresh retry allowance for a task dispatched at recovery startup.
    pub startup_retry_count: Option<u32>,
    /// Number of independently dispatched items or batches in a resumed iteration.
    pub startup_batch_count: Option<u32>,
    /// Completed ordinals reused by a resumed iteration.
    pub reused_batch_count: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryStartTask {
    pub task: String,
    pub predecessor: Option<String>,
    pub source_attempt: Option<Id>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryInquiryContext {
    pub task: String,
    pub snapshot: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryItemResult {
    pub execution_id: Id,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheExhaustionWitness {
    workflow: Id,
    iteration: Id,
    generation: Id,
    attempts: Vec<Id>,
    batch_sizes: Vec<i32>,
    transition_attempt: Id,
    records: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    named_result_on_successor: Option<bool>,
}

pub struct RecoveryCandidate {
    pub source: Execution,
    pub workflow: Option<Id>,
    pub snapshot: ExecutionExecutableSnapshot,
    pub binding: ActionSchemaBinding,
    pub tasks: Vec<RecoveryTask>,
    pub selected: String,
    pub selected_attempt: Option<Id>,
    pub retry_count: u32,
    pub additional_start_tasks: Vec<RecoveryStartTask>,
    startup_items: Option<Value>,
    reused_items: BTreeMap<i32, RecoveryItemResult>,
    cache_witnesses: BTreeMap<String, CacheExhaustionWitness>,
    cache_start: Option<RecoveryCacheStart>,
    queue_source: Option<queue::QueueRecoverySource>,
    pub uncertain: Vec<RecoveryAttempt>,
    pub evidence_digest: String,
    pub prefix_results: BTreeMap<String, Value>,
    prefix_transition_results: BTreeMap<String, Value>,
    pub prefix_variables: Option<Value>,
    prefix_inquiry: Option<RecoveryInquiryContext>,
    pub rule_origin: Option<RuleRecoveryOrigin>,
    pub required_reconciliation: Vec<ReconciliationChallenge>,
    pub reconciled: Vec<ReconciledAttempt>,
    pub reconciliation_expires_at: Option<i64>,
    reconciliation: Vec<String>,
    reconciliation_verified_at: Option<i64>,
    startup_predecessor: Option<String>,
    verified_startup_task: Option<String>,
    recorded_startup: Option<recorded::RecordedStartup>,
    fired_transitions: BTreeMap<String, Vec<String>>,
    pub pruned_tasks: HashSet<String>,
    nested_starts: BTreeMap<String, NestedRecoveryStart>,
}

impl RecoveryCandidate {
    fn reused_transition_attempts(&self) -> BTreeMap<&str, Id> {
        self.tasks
            .iter()
            .filter_map(|task| {
                task.transition_execution_id
                    .map(|id| (task.task.as_str(), id))
            })
            .collect()
    }

    fn owner(&self) -> Option<Id> {
        self.source.executor.or_else(|| self.recorded_sponsor())
    }

    pub fn queue_lease_expires_at(&self) -> Option<DateTime<Utc>> {
        self.queue_source.as_ref().map(|queue| queue.expires_at)
    }

    pub async fn ensure_cache_start_readable(&self, conn: &mut PgConnection) -> Result<()> {
        if let Some(start) = &self.cache_start {
            if !start.require_readable(conn).await? {
                return Err(Error::cache_snapshot_expired(
                    "Recovery cache generation is no longer readable",
                ));
            }
        }
        Ok(())
    }

    pub fn required_acknowledgements(&self) -> Vec<Id> {
        let mut ids: Vec<_> = self
            .uncertain
            .iter()
            .chain(
                self.nested_starts
                    .values()
                    .flat_map(|start| &start.uncertain),
            )
            .filter(|attempt| attempt.will_retry_task)
            .map(|attempt| attempt.execution_id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn preview_uncertainty(&self) -> Vec<RecoveryAttempt> {
        let mut uncertain = self.uncertain.clone();
        for (task, start) in &self.nested_starts {
            uncertain.extend(start.uncertain.iter().cloned().map(|mut attempt| {
                attempt.task = format!("{task} / {}", attempt.task);
                attempt
            }));
        }
        uncertain
    }

    pub fn preview_tasks(&self) -> Vec<RecoveryTask> {
        let mut tasks = Vec::new();
        for task in self
            .tasks
            .iter()
            .filter(|task| !self.pruned_tasks.contains(&task.task))
        {
            tasks.push(task.clone());
            if let Some(start) = self.nested_starts.get(&task.task) {
                tasks.extend(start.tasks.iter().cloned().map(|mut nested| {
                    nested.task = format!("{} / {}", task.task, nested.task);
                    nested
                }));
            }
        }
        tasks
    }

    pub fn reused_item_attempts(&self) -> Vec<Id> {
        self.reused_items
            .values()
            .map(|item| item.execution_id)
            .chain(
                self.cache_start
                    .iter()
                    .flat_map(RecoveryCacheStart::reused_attempts),
            )
            .collect()
    }

    pub fn recorded_sponsor(&self) -> Option<Id> {
        self.recorded_startup
            .as_ref()
            .map(|startup| startup.sponsor)
    }

    fn startup_predecessor_for(&self, task: &str) -> Option<Option<&str>> {
        if task == self.selected {
            return Some(self.startup_predecessor.as_deref());
        }
        self.additional_start_tasks
            .iter()
            .find(|start| start.task == task)
            .map(|start| start.predecessor.as_deref())
    }
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct RuleRecoveryOrigin {
    pub enforcement: Id,
    pub rule: Id,
    pub rule_ref: String,
    pub trigger_ref: String,
    pub sponsor: Id,
    grant_digest: String,
    schema_digest: String,
    input_digest: String,
}

#[derive(Debug, sqlx::FromRow)]
pub struct RecoveryAdmission {
    pub source_execution: Id,
    pub execution: Id,
    pub actor: Id,
    pub idempotency_key: Uuid,
    pub request_digest: String,
    pub selected_task: String,
    pub reused_tasks: Vec<String>,
    pub recovery_retained: bool,
}

#[derive(Debug, sqlx::FromRow)]
pub struct RecoveryContext {
    pub selected_task: String,
    pub reused_tasks: Vec<String>,
    #[sqlx(json)]
    pub prefix_results: BTreeMap<String, Value>,
    #[sqlx(json)]
    pub prefix_transition_results: BTreeMap<String, Value>,
    pub prefix_variables: Option<Value>,
    #[sqlx(json(nullable))]
    pub prefix_inquiry: Option<RecoveryInquiryContext>,
    pub startup_predecessor: Option<String>,
    pub verified_startup_task: Option<String>,
    pub verified_startup_attempt: Option<Id>,
    #[sqlx(json)]
    pub additional_start_tasks: Vec<RecoveryStartTask>,
    pub startup_items: Option<Value>,
    #[sqlx(json)]
    pub reused_items: BTreeMap<i32, RecoveryItemResult>,
    #[sqlx(json(nullable))]
    pub cache_start: Option<RecoveryCacheStart>,
    pub cache_named_predecessors: Vec<String>,
    pub queue_handoff: bool,
    #[sqlx(json)]
    pub nested_starts: BTreeMap<String, NestedRecoveryStart>,
}

#[derive(sqlx::FromRow)]
pub struct ForkOutcome {
    task: String,
    producer_attempt: Id,
    fired_targets: Option<Vec<String>>,
    dispatch_targets: Option<Vec<String>>,
}

pub struct RecoveryEvidence {
    histories: BTreeMap<Id, RecoveryHistory>,
}

struct RecoveryHistory {
    children: Vec<Execution>,
    predecessors: Vec<RecoveryPredecessor>,
}

impl RecoveryEvidence {
    pub fn executions(&self) -> impl Iterator<Item = &Execution> {
        self.histories.values().flat_map(|history| {
            history.children.iter().chain(
                history
                    .predecessors
                    .iter()
                    .flat_map(|run| std::iter::once(&run.source).chain(&run.children)),
            )
        })
    }
}

struct RecoveryPredecessor {
    source: Execution,
    children: Vec<Execution>,
    admission: RecoveryEdge,
}

enum RecoveryEvidenceSource<'a> {
    Submitted(&'a [String]),
    Admitted(&'a RecoveryEdge),
}

#[derive(sqlx::FromRow)]
struct RecoveryEdge {
    source_execution: Id,
    source_workflow: Option<Id>,
    owner: Id,
    selected_task: String,
    selected_attempt: Option<Id>,
    reused_tasks: Vec<String>,
    reused_attempts: Vec<Id>,
    #[sqlx(json(nullable))]
    reused_transition_attempts: Option<BTreeMap<String, Id>>,
    acknowledged_attempts: Vec<Id>,
    prefix_results: Option<sqlx::types::Json<BTreeMap<String, Value>>>,
    #[sqlx(json)]
    prefix_transition_results: BTreeMap<String, Value>,
    prefix_variables: Option<Value>,
    #[sqlx(json(nullable))]
    prefix_inquiry: Option<RecoveryInquiryContext>,
    reconciliation: Vec<String>,
    reconciliation_verified_at: Option<i64>,
    startup_predecessor: Option<String>,
    verified_startup_task: Option<String>,
    #[sqlx(json)]
    additional_start_tasks: Vec<RecoveryStartTask>,
    startup_items: Option<Value>,
    #[sqlx(json)]
    reused_items: BTreeMap<i32, RecoveryItemResult>,
    #[sqlx(json)]
    cache_witnesses: BTreeMap<String, CacheExhaustionWitness>,
    #[sqlx(json(nullable))]
    cache_start: Option<RecoveryCacheStart>,
    #[sqlx(json(nullable))]
    queue_source: Option<queue::QueueRecoverySource>,
    #[sqlx(json)]
    nested_starts: BTreeMap<String, NestedRecoveryStart>,
}

impl RecoveryEdge {
    fn verify(&self, proof: &RecoveryCandidate) -> std::result::Result<(), RecoveryProofError> {
        let reused = proof.tasks.iter().filter_map(|task| {
            // Before transition IDs were retained independently, verified
            // item completions saved their transition producer in this array.
            let attempt = if self.reused_transition_attempts.is_none()
                && task.externally_verified
                && task.reused_batch_count.is_some()
                && !proof.cache_witnesses.contains_key(&task.task)
            {
                task.transition_execution_id.or(task.reused_execution_id)
            } else {
                task.reused_execution_id
            };
            attempt.map(|id| (task.task.as_str(), id))
        });
        if !proof.required_reconciliation.is_empty()
            || proof.owner() != Some(self.owner)
            || proof.workflow != self.source_workflow
            || proof.selected != self.selected_task
            || proof.selected_attempt != self.selected_attempt
            || reused.ne(self
                .reused_tasks
                .iter()
                .map(String::as_str)
                .zip(self.reused_attempts.iter().copied()))
            || self
                .reused_transition_attempts
                .as_ref()
                .is_some_and(|stored| {
                    proof
                        .reused_transition_attempts()
                        .into_iter()
                        .ne(stored.iter().map(|(task, &id)| (task.as_str(), id)))
                })
            || proof.required_acknowledgements() != self.acknowledged_attempts
            || self.prefix_results.as_ref().map(|value| &value.0) != Some(&proof.prefix_results)
            || self.prefix_transition_results != proof.prefix_transition_results
            || self.prefix_variables != proof.prefix_variables
            || self.prefix_inquiry != proof.prefix_inquiry
            || self.startup_predecessor != proof.startup_predecessor
            || self.verified_startup_task != proof.verified_startup_task
            || self.additional_start_tasks != proof.additional_start_tasks
            || self.startup_items != proof.startup_items
            || self.reused_items != proof.reused_items
            || self.cache_witnesses != proof.cache_witnesses
            || self.cache_start != proof.cache_start
            || self.queue_source != proof.queue_source
            || serde_json::to_value(&self.nested_starts).map_err(Error::from)?
                != serde_json::to_value(&proof.nested_starts).map_err(Error::from)?
        {
            return Err(RecoveryUnavailable::IncompleteAttempts.into());
        }
        Ok(())
    }
}

const ADMISSION_COLUMNS: &str = "source_execution, execution, actor, idempotency_key,     request_digest, selected_task, reused_tasks, recovery_retained";

impl WorkflowRecoveryRepository {
    pub async fn find_source_for_update(
        conn: &mut PgConnection,
        execution: Id,
    ) -> Result<Option<Execution>> {
        if queue::lock_source(conn, execution).await? {
            // Queued startup and recorded cancellation lock workflow state
            // before updating its root. Take that same order for recovery.
            if let Some(workflow) =
                WorkflowExecutionRepository::find_by_execution(&mut *conn, execution).await?
            {
                WorkflowExecutionRepository::find_by_id_for_update(&mut *conn, workflow.id).await?;
            }
        }
        ExecutionRepository::find_by_id_for_update(conn, execution).await
    }

    pub async fn queue_start_allowed(conn: &mut PgConnection, execution: Id) -> Result<bool> {
        queue::start_allowed(conn, execution).await
    }

    pub async fn release_queue_after_failed_start(
        conn: &mut PgConnection,
        execution: Id,
    ) -> Result<()> {
        queue::release_failed_start(conn, execution).await
    }

    /// Select the outer cache lock from the immutable release before locking the source.
    pub async fn may_pin_cache(conn: &mut PgConnection, source: Id) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT executable_snapshot @? '$.executable.workflow_definition.definition.tasks[*].iterate_cache ? (@ != null)'
                 OR executable_snapshot @? '$.executable.workflow_definition.definition.tasks.*.iterate_cache ? (@ != null)'
             FROM execution WHERE id=$1",
        )
        .bind(source)
        .fetch_optional(conn)
        .await?
        .flatten()
        .unwrap_or(false))
    }

    /// Called in the original workflow creation transaction, while the rule
    /// match still holds its explicit delegated selection.
    pub async fn record_delegated_rule_source(
        conn: &mut PgConnection,
        execution: &Execution,
        enforcement: &Enforcement,
        rule: &Rule,
    ) -> Result<()> {
        if !rule.is_adhoc
            || execution
                .executable_snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.executable.workflow_definition.is_none())
        {
            return Ok(());
        }
        let Ok(input_digest) = crate::value_schema::digest(&execution.config) else {
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO workflow_recovery_rule_source
                (execution, enforcement, rule, rule_ref, trigger_ref, sponsor,
                 grant_digest, schema_digest, input_digest)
             SELECT x.id, e.id, e.rule, e.rule_ref, e.trigger_ref, s.owner,
                    s.grant_digest, s.schema_digest, $5
             FROM execution x
             JOIN enforcement e ON e.id=x.enforcement
             JOIN delegated_enforcement_selection m ON m.enforcement=e.id
             JOIN execution_authority_selection s ON s.execution=x.id
             WHERE x.id=$1 AND e.id=$2 AND e.rule=$3 AND e.rule_ref=$4
               AND x.parent IS NULL AND x.status='requested'
               AND x.config IS NOT DISTINCT FROM e.config
               AND s.mode='delegated' AND s.explicit AND s.owner=$6 AND s.owner=x.executor
               AND s.owner=m.owner AND s.selected_refs=m.selected_refs
               AND s.executable_snapshot=m.executable_snapshot
               AND s.grant_digest=m.grant_digest AND s.schema_digest=m.schema_digest",
        )
        .bind(execution.id)
        .bind(enforcement.id)
        .bind(rule.id)
        .bind(&rule.r#ref)
        .bind(input_digest)
        .bind(rule.owner_identity)
        .execute(conn)
        .await?;
        Ok(())
    }

    pub async fn admission(
        conn: &mut PgConnection,
        source: Id,
    ) -> Result<Option<RecoveryAdmission>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {ADMISSION_COLUMNS} FROM workflow_recovery WHERE source_execution=$1"
        ))
        .bind(source)
        .fetch_optional(conn)
        .await?)
    }

    pub async fn predecessor(
        conn: &mut PgConnection,
        execution: Id,
    ) -> Result<Option<RecoveryAdmission>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {ADMISSION_COLUMNS} FROM workflow_recovery WHERE execution=$1"
        ))
        .bind(execution)
        .fetch_optional(conn)
        .await?)
    }

    pub async fn context(
        conn: &mut PgConnection,
        execution: Id,
    ) -> Result<Option<RecoveryContext>> {
        Ok(sqlx::query_as(
            "SELECT selected_task, reused_tasks, prefix_results, prefix_transition_results, prefix_variables, prefix_inquiry, startup_predecessor,
                    verified_startup_task, additional_start_tasks, startup_items, reused_items,
                    CASE WHEN cache_start->>'completion_only' IS DISTINCT FROM 'true'
                         THEN cache_start END AS cache_start,
                    COALESCE((reused_transition_attempts->>verified_startup_task)::BIGINT,
                             (cache_witnesses->verified_startup_task->>'transition_attempt')::BIGINT,
                             reused_attempts[array_position(reused_tasks, verified_startup_task)]) AS verified_startup_attempt,
                    queue_lease IS NOT NULL AS queue_handoff, nested_starts,
                    ARRAY(SELECT key FROM jsonb_each(cache_witnesses)
                          WHERE value->>'named_result_on_successor'='true' ORDER BY key) AS cache_named_predecessors
                         FROM workflow_recovery WHERE execution=$1 AND recovery_retained",
        )
        .bind(execution)
        .fetch_optional(conn)
        .await?)
    }

    pub fn is_static_fork(graph: &TaskGraph) -> bool {
        fork_graph_tasks(graph).is_some()
    }

    pub fn is_conditional_graph(graph: &TaskGraph) -> bool {
        conditional_graph_tasks(graph).is_some()
    }

    pub fn is_approval_wait(graph: &TaskGraph, task: &str) -> bool {
        linear_graph_tasks_with_initial_dispatch(graph, false).is_some_and(|ordered| {
            approval::boundary(graph, &ordered)
                .is_ok_and(|boundary| boundary.is_some_and(|boundary| boundary.guarded == task))
        })
    }

    pub async fn fork_outcomes(
        conn: &mut PgConnection,
        workflow: Id,
    ) -> Result<BTreeMap<String, ForkOutcome>> {
        Ok(sqlx::query_as::<_, ForkOutcome>("SELECT task, producer_attempt, fired_targets, dispatch_targets FROM workflow_recovery_fork_outcome WHERE workflow=$1 FOR SHARE")
            .bind(workflow)
            .fetch_all(conn)
            .await?
            .into_iter()
            .map(|outcome| (outcome.task.clone(), outcome))
            .collect())
    }

    pub async fn record_fork_outcome(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        attempt: Id,
        fired_targets: Option<&[String]>,
        dispatch_targets: &[String],
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO workflow_recovery_fork_outcome (workflow, task, producer_attempt, fired_targets, dispatch_targets)
             VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(workflow)
        .bind(task)
        .bind(attempt)
        .bind(fired_targets)
        .bind(fired_targets.map(|_| dispatch_targets))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// A single publishing success edge of a graph supported by recovery.
    pub fn public_publish_edge<'a>(
        graph: &'a TaskGraph,
        task: &str,
    ) -> Option<&'a GraphTransition> {
        let edge = publishing_transition(&graph.get_task(task)?.transitions)?;
        linear_graph_tasks_with_initial_dispatch(graph, false)
            .or_else(|| fork_graph_tasks(graph))
            .or_else(|| conditional_graph_tasks(graph))?;
        Some(edge)
    }

    /// A final task can publish before the workflow renders its output.
    pub fn terminal_publish_edge(transitions: &[GraphTransition]) -> Option<&GraphTransition> {
        let [edge] = transitions else {
            return None;
        };
        (edge.kind() == TransitionKind::Succeeded
            && edge.do_tasks.is_empty()
            && !edge.publish.is_empty())
        .then_some(edge)
    }

    /// A fork can publish before its successor's join becomes ready.
    pub async fn record_fork_checkpoint(
        conn: &mut PgConnection,
        graph: &TaskGraph,
        producer: &Execution,
        edge: &GraphTransition,
        rendered: &RenderedJson,
    ) -> Result<()> {
        let Some(task) = producer.workflow_task.as_ref() else {
            return Ok(());
        };
        if (fork_graph_tasks(graph).is_none() && conditional_graph_tasks(graph).is_none())
            || !rendered.secret_path_sources.is_empty()
            || !public_variable_state(&rendered.value)
        {
            return Ok(());
        }
        let Ok(digest) = crate::value_schema::digest(edge) else {
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO workflow_recovery_fork_checkpoint
                 (workflow, task, producer_attempt, transition_digest, variables)
             SELECT $1,$2,$3,$4,$5 FROM execution_authority_selection a
             WHERE a.execution=$6 AND a.mode='delegated' AND a.explicit
             ON CONFLICT (workflow, task) DO NOTHING",
        )
        .bind(task.workflow_execution)
        .bind(&task.task_name)
        .bind(producer.id)
        .bind(digest)
        .bind(&rendered.value)
        .bind(producer.parent)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Replay publication of an already dispatched child without evaluating
    /// the original transition again or admitting another child.
    pub async fn requested_publish_successor(
        conn: &mut PgConnection,
        producer: &Execution,
        edge: &GraphTransition,
    ) -> Result<Option<Execution>> {
        let Some(task) = &producer.workflow_task else {
            return Ok(None);
        };
        let indexed_producer = task.task_index.map(|_| producer.id);
        let Ok(digest) = indexed_producer
            .map(|_| crate::value_schema::digest(edge))
            .transpose()
        else {
            return Ok(None);
        };
        let successor: Option<Id> = sqlx::query_scalar(
            "SELECT e.id
             FROM workflow_task_dispatch d JOIN execution e ON e.id=d.execution_id
             WHERE d.workflow_execution=$1 AND d.task_name=$2 AND d.task_index IS NULL
               AND e.parent=$3 AND e.status='requested' AND e.workflow_task->>'triggered_by'=$4
               AND ($5::BIGINT IS NULL OR EXISTS (
                   SELECT 1 FROM workflow_publish_checkpoint c WHERE c.successor_dispatch=d.id
                     AND c.producer_attempt=$5 AND c.transition_digest=$6
               ))
             FOR SHARE OF e,d",
        )
        .bind(task.workflow_execution)
        .bind(&edge.do_tasks[0])
        .bind(producer.parent)
        .bind(&task.task_name)
        .bind(indexed_producer)
        .bind(digest)
        .fetch_optional(&mut *conn)
        .await?;
        match successor {
            Some(id) => ExecutionRepository::find_by_id(conn, id).await,
            None => Ok(None),
        }
    }

    /// Called on the transaction applying the edge and admitting its successor.
    /// The original render must classify the entire variable snapshot as public.
    pub async fn record_publish_checkpoint(
        conn: &mut PgConnection,
        producer: &Execution,
        successor: Id,
        edge: &GraphTransition,
        rendered: &RenderedJson,
    ) -> Result<()> {
        let Some(task) = &producer.workflow_task else {
            return Ok(());
        };
        Self::write_publish_checkpoint(
            conn,
            task.workflow_execution,
            &task.task_name,
            producer.id,
            successor,
            edge,
            rendered,
        )
        .await
    }

    pub async fn write_publish_checkpoint(
        conn: &mut PgConnection,
        workflow: Id,
        task: &str,
        attempt: Id,
        successor: Id,
        edge: &GraphTransition,
        rendered: &RenderedJson,
    ) -> Result<()> {
        if !rendered.secret_path_sources.is_empty() || !public_variable_state(&rendered.value) {
            return Ok(());
        }
        let Ok(digest) = crate::value_schema::digest(edge) else {
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO workflow_publish_checkpoint
                 (successor_dispatch, producer_attempt, transition_digest, variables)
             SELECT d.id, $1, $2, $3 FROM workflow_task_dispatch d
             JOIN execution e ON e.id=d.execution_id
             JOIN execution_authority_selection a ON a.execution=e.parent
             JOIN workflow_execution w ON w.id=d.workflow_execution AND w.execution=e.parent
             WHERE d.execution_id=$4 AND d.workflow_execution=$5 AND d.task_name=$6
               AND d.task_index IS NULL AND e.workflow_task->>'triggered_by'=$7
               AND e.status='requested' AND a.mode='delegated' AND a.explicit
               AND (EXISTS (
                    SELECT 1 FROM execution p WHERE p.id=$1 AND p.parent=w.execution
                      AND p.workflow_task->>'workflow_execution'=w.id::TEXT
                      AND p.workflow_task->>'task_name'=$7 AND p.status='completed'
               ) OR EXISTS (
                    SELECT 1 FROM workflow_recovery r WHERE r.execution=w.execution
                      AND r.recovery_retained AND r.verified_startup_task=$7
                      AND COALESCE((r.reused_transition_attempts->>$7)::BIGINT,
                                   (r.cache_witnesses->$7->>'transition_attempt')::BIGINT,
                                   r.reused_attempts[array_position(r.reused_tasks, $7)])=$1
               ))
             ON CONFLICT (successor_dispatch) DO NOTHING",
        )
        .bind(attempt)
        .bind(digest)
        .bind(&rendered.value)
        .bind(successor)
        .bind(workflow)
        .bind(&edge.do_tasks[0])
        .bind(task)
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn checked_publish_checkpoint(
        conn: &mut PgConnection,
        workflow: Id,
        attempt: Id,
        successor: Id,
        edge: &GraphTransition,
    ) -> std::result::Result<Value, RecoveryProofError> {
        let digest = crate::value_schema::digest(edge)
            .map_err(|_| RecoveryUnavailable::UnavailableValues)?;
        let variables: Option<sqlx::types::Json<Value>> = sqlx::query_scalar(
            "SELECT c.variables FROM workflow_publish_checkpoint c
             JOIN workflow_task_dispatch d ON d.id=c.successor_dispatch
             WHERE d.workflow_execution=$1 AND d.task_name=$2 AND d.task_index IS NULL
               AND d.execution_id=$3 AND c.producer_attempt=$4 AND c.transition_digest=$5
             FOR SHARE OF c,d",
        )
        .bind(workflow)
        .bind(&edge.do_tasks[0])
        .bind(successor)
        .bind(attempt)
        .bind(digest)
        .fetch_optional(conn)
        .await?;
        variables
            .map(|variable| variable.0)
            .filter(public_variable_state)
            .ok_or_else(|| RecoveryUnavailable::UnavailableValues.into())
    }

    /// Hold execution rows through authorization, proof and admission. One
    /// extra attempt distinguishes a complete history from a truncated query.
    async fn children(conn: &mut PgConnection, source: Id, limit: usize) -> Result<Vec<Execution>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {SELECT_COLUMNS} FROM execution WHERE parent=$1              ORDER BY id LIMIT $2 FOR SHARE"
        ))
        .bind(source)
        .bind((limit + 1) as i64)
        .fetch_all(conn)
        .await?)
    }

    /// The caller holds the tip execution row. Lock ancestors from the tip
    /// backwards and retain the source rows through proof and confirmation.
    pub async fn evidence(
        conn: &mut PgConnection,
        tip: &Execution,
    ) -> std::result::Result<RecoveryEvidence, RecoveryProofError> {
        let mut histories = BTreeMap::new();
        let mut pending = vec![(tip.id, 0)];
        let mut remaining = MAX_ATTEMPTS;
        while let Some((id, depth)) = pending.pop() {
            if histories.contains_key(&id) {
                continue;
            }
            if depth > MAX_NESTED_DEPTH {
                return Err(RecoveryUnavailable::UnsupportedGraph.into());
            }
            let history = Self::history(conn, id, &mut remaining).await?;
            let children = history
                .children
                .iter()
                .chain(history.predecessors.iter().flat_map(|run| &run.children));
            for child in children.filter(|child| {
                is_nested_workflow(child)
                    && matches!(
                        child.status,
                        ExecutionStatus::Cancelled | ExecutionStatus::Failed
                    )
            }) {
                pending.push((child.id, depth + 1));
            }
            histories.insert(id, history);
        }
        Ok(RecoveryEvidence { histories })
    }

    async fn history(
        conn: &mut PgConnection,
        tip: Id,
        remaining: &mut usize,
    ) -> std::result::Result<RecoveryHistory, RecoveryProofError> {
        use RecoveryUnavailable::*;
        let children = Self::children(conn, tip, *remaining).await?;
        *remaining = remaining
            .checked_sub(children.len())
            .ok_or(IncompleteAttempts)?;
        let mut predecessors = Vec::new();
        let mut visited = HashSet::from([tip]);
        let mut current = tip;
        while let Some(admission) = sqlx::query_as::<_, RecoveryEdge>(
            "SELECT source_execution, source_workflow, owner, selected_task, selected_attempt,
                    reused_tasks, reused_attempts, reused_transition_attempts, acknowledged_attempts, prefix_results, prefix_transition_results, prefix_variables, prefix_inquiry,
                    reconciliation, reconciliation_verified_at, startup_predecessor, verified_startup_task,
                    additional_start_tasks, startup_items, reused_items, cache_witnesses, cache_start, queue_source, nested_starts
             FROM workflow_recovery WHERE execution=$1",
        )
        .bind(current)
        .fetch_optional(&mut *conn)
        .await?
        {
            current = admission.source_execution;
            *remaining = remaining.checked_sub(1).ok_or(IncompleteAttempts)?;
            if !visited.insert(current) {
                return Err(IncompleteAttempts.into());
            }
            if admission.queue_source.is_some() {
                if let Some(workflow) = WorkflowExecutionRepository::find_by_execution(&mut *conn, current).await? {
                    WorkflowExecutionRepository::find_by_id_for_update(&mut *conn, workflow.id).await?;
                }
            }
            let source: Execution = sqlx::query_as(&format!(
                "SELECT {SELECT_COLUMNS} FROM execution WHERE id=$1 FOR SHARE"
            ))
            .bind(current)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(IncompleteAttempts)?;
            let children = Self::children(conn, source.id, *remaining).await?;
            *remaining = remaining.checked_sub(children.len()).ok_or(IncompleteAttempts)?;
            predecessors.push(RecoveryPredecessor {
                source,
                children,
                admission,
            });
        }
        Ok(RecoveryHistory {
            children,
            predecessors,
        })
    }

    pub async fn prove(
        conn: &mut PgConnection,
        source: Execution,
        evidence: RecoveryEvidence,
        requested_task: Option<&str>,
    ) -> std::result::Result<RecoveryCandidate, RecoveryProofError> {
        Self::prove_reconciled(conn, source, evidence, requested_task, &[]).await
    }

    pub async fn prove_reconciled(
        conn: &mut PgConnection,
        source: Execution,
        evidence: RecoveryEvidence,
        requested_task: Option<&str>,
        statements: &[String],
    ) -> std::result::Result<RecoveryCandidate, RecoveryProofError> {
        Self::prove_with_input_key(conn, source, evidence, requested_task, statements, None).await
    }

    pub async fn prove_with_input_key(
        conn: &mut PgConnection,
        source: Execution,
        evidence: RecoveryEvidence,
        requested_task: Option<&str>,
        statements: &[String],
        encryption_key: Option<&str>,
    ) -> std::result::Result<RecoveryCandidate, RecoveryProofError> {
        let proof = Box::pin(Self::prove_history(
            conn,
            source,
            &evidence,
            statements,
            encryption_key,
            0,
        ))
        .await?;
        if requested_task.is_some_and(|requested| requested != proof.selected) {
            return Err(RecoveryUnavailable::WrongTask.into());
        }
        Ok(proof)
    }

    async fn prove_history(
        conn: &mut PgConnection,
        source: Execution,
        evidence: &RecoveryEvidence,
        statements: &[String],
        encryption_key: Option<&str>,
        depth: usize,
    ) -> std::result::Result<RecoveryCandidate, RecoveryProofError> {
        if depth > MAX_NESTED_DEPTH {
            return Err(RecoveryUnavailable::UnsupportedGraph.into());
        }
        let history = evidence
            .histories
            .get(&source.id)
            .ok_or(RecoveryUnavailable::IncompleteAttempts)?;
        let mut previous = None;
        for run in history.predecessors.iter().rev() {
            let proof = Self::prove_run(
                conn,
                run.source.clone(),
                &run.children,
                previous.as_ref(),
                RecoveryEvidenceSource::Admitted(&run.admission),
                encryption_key,
                evidence,
                depth,
            )
            .await?;
            run.admission.verify(&proof)?;
            previous = Some(proof);
        }
        Self::prove_run(
            conn,
            source,
            &history.children,
            previous.as_ref(),
            RecoveryEvidenceSource::Submitted(statements),
            encryption_key,
            evidence,
            depth,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn prove_run(
        conn: &mut PgConnection,
        source: Execution,
        children: &[Execution],
        previous: Option<&RecoveryCandidate>,
        evidence_source: RecoveryEvidenceSource<'_>,
        encryption_key: Option<&str>,
        evidence: &RecoveryEvidence,
        depth: usize,
    ) -> std::result::Result<RecoveryCandidate, RecoveryProofError> {
        use RecoveryUnavailable::*;
        let (
            statements,
            verification_time,
            admitted_cache_witnesses,
            admitted_cache_start,
            admitted_queue,
        ) = match evidence_source {
            RecoveryEvidenceSource::Submitted(statements) => (
                statements,
                (!statements.is_empty()).then(|| Utc::now().timestamp()),
                None,
                None,
                None,
            ),
            RecoveryEvidenceSource::Admitted(edge) => (
                edge.reconciliation.as_slice(),
                edge.reconciliation_verified_at,
                Some(&edge.cache_witnesses),
                edge.cache_start.as_ref(),
                edge.queue_source.as_ref(),
            ),
        };
        if children.len() > MAX_ATTEMPTS {
            return Err(IncompleteAttempts.into());
        }
        let from_cancellation = match source.status {
            ExecutionStatus::Cancelled => true,
            ExecutionStatus::Canceling => return Err(CancellationPending.into()),
            ExecutionStatus::Failed => false,
            _ => return Err(NotFailed.into()),
        };
        if from_cancellation {
            if children.iter().any(|child| {
                matches!(
                    child.status,
                    ExecutionStatus::Requested
                        | ExecutionStatus::Scheduling
                        | ExecutionStatus::Scheduled
                        | ExecutionStatus::Running
                        | ExecutionStatus::Canceling
                )
            }) {
                return Err(CancellationPending.into());
            }
        } else if children
            .iter()
            .any(|child| child.status == ExecutionStatus::Canceling)
        {
            return Err(Cancelled.into());
        }
        let dispatch = super::work_queue::WorkQueueDispatchRepository::find_by_execution(
            &mut *conn, source.id,
        )
        .await?;
        let queued = dispatch.is_some() || admitted_queue.is_some();
        let nested = depth > 0;
        if (nested && (source.parent.is_none() || source.workflow_task.is_none() || queued))
            || (!nested
                && (source.parent.is_some()
                    || source.workflow_task.is_some()
                    || source.original_execution.is_some()
                    || source.retry_count != 0))
            || (!queued && source.executor.is_none())
            || (queued && (source.enforcement.is_some() || source.executor.is_some()))
        {
            return Err(UnsupportedSource.into());
        }
        if let Some(previous) = previous {
            if (!nested && source.enforcement.is_some())
                || source.executor != previous.source.executor
                || source.config != previous.source.config
                || source.permission_set_refs != previous.source.permission_set_refs
                || serde_json::to_value(&source.executable_snapshot).map_err(Error::from)?
                    != serde_json::to_value(&previous.source.executable_snapshot)
                        .map_err(Error::from)?
            {
                return Err(UnavailableBinding.into());
            }
        } else if !nested
            && !queued
            && source.enforcement.is_none()
            && !AuditRepository::retain_manual_execution_request(
                conn,
                source.id,
                source.executor.ok_or(UnsupportedSource)?,
                source.created,
            )
            .await?
        {
            return Err(UnsupportedSource.into());
        }
        let snapshot = source
            .executable_snapshot
            .clone()
            .ok_or(UnavailableBinding)?;
        let pinned_workflow = snapshot
            .executable
            .workflow_definition
            .as_ref()
            .ok_or(UnsupportedSource)?;
        let is_recorded = ExecutionAdmissionRepository::is_recorded(conn, source.id)
            .await
            .map_err(authority_error)?;
        if previous.is_some_and(|prior| prior.recorded_startup.is_some() != is_recorded) {
            return Err(AuthorityUnavailable.into());
        }
        let workflow = lock_source_workflow(conn, &source, is_recorded).await?;
        if (queued && !is_recorded) || (nested && is_recorded) {
            return Err(UnsupportedSource.into());
        }
        if is_recorded {
            let clean_entry = if let Some(workflow) = &workflow {
                from_cancellation && children.len() == 1 && workflow.completed_tasks.is_empty()
            } else {
                children.is_empty()
            };
            if !clean_entry || !statements.is_empty() {
                return Err(UnsupportedSource.into());
            }
        }
        let workflow_id = workflow.as_ref().map(|workflow| workflow.id);
        if snapshot.executable.action.workflow_def != Some(pinned_workflow.id)
            || workflow
                .as_ref()
                .is_some_and(|workflow| workflow.workflow_def != pinned_workflow.id)
            || source.action != Some(snapshot.executable.action.id)
            || source.pack_release != Some(snapshot.release.id)
            || source.pack_release_digest.as_ref() != Some(&snapshot.release.digest)
        {
            return Err(UnavailableBinding.into());
        }
        let definition: WorkflowDefinition =
            serde_json::from_value(pinned_workflow.definition.clone())
                .map_err(|_| UnsupportedGraph)?;
        if nested
            && (!definition.recovery_policies.is_empty()
                || definition
                    .tasks
                    .iter()
                    .any(|task| task.iterate_cache.is_some()))
        {
            return Err(UnsupportedGraph.into());
        }
        let graph = TaskGraph::from_workflow(&definition).map_err(|_| UnsupportedGraph)?;
        if queued
            && !matches!(graph.entry_points.as_slice(), [name] if static_action(&graph.nodes[name]))
        {
            return Err(UnsupportedGraph.into());
        }
        if !recoverable_definition(&definition, &graph) {
            return Err(UnsupportedGraph.into());
        }
        let graph = if let Some(workflow) = &workflow {
            let retained: TaskGraph = serde_json::from_value(workflow.task_graph.clone())
                .map_err(|_| UnavailableBinding)?;
            if !matches_retained_graph(&graph, &retained) {
                return Err(UnavailableBinding.into());
            }
            // Historical checkpoints were hashed using the graph applied by
            // the source workflow. Keep its original edge order for lookup.
            retained
        } else {
            graph
        };
        let (ordered, fork, conditional) =
            if let Some(ordered) = linear_graph_tasks_with_initial_dispatch(&graph, is_recorded) {
                (ordered, false, false)
            } else if definition.recovery_policies.is_empty() {
                if let Some(ordered) = fork_graph_tasks(&graph) {
                    (ordered, true, false)
                } else {
                    (
                        conditional_graph_tasks(&graph).ok_or(UnsupportedGraph)?,
                        true,
                        true,
                    )
                }
            } else {
                return Err(UnsupportedGraph.into());
            };
        let approval_boundary = if !is_recorded && !fork {
            approval::boundary(&graph, &ordered)?
        } else {
            None
        };
        if approval_boundary.as_ref().is_some_and(|boundary| {
            definition
                .recovery_policies
                .keys()
                .any(|task| task != boundary.guarded)
        }) {
            return Err(UnsupportedGraph.into());
        }
        let binding = SchemaContractRepository::find(conn, BindingOwner::Execution, source.id)
            .await?
            .ok_or(UnavailableBinding)?;
        binding.validate().map_err(|_| UnavailableBinding)?;
        if previous.is_some_and(|previous| previous.binding != binding) {
            return Err(UnavailableBinding.into());
        }
        let root_selection = if is_recorded {
            None
        } else {
            let selection = DelegatedExecutionRepository::require_closed_output(conn, source.id)
                .await
                .map_err(authority_error)?;
            if selection.owner != source.executor {
                return Err(AuthorityUnavailable.into());
            }
            Some(selection)
        };
        let rule_origin = if let Some(previous) = previous {
            previous.rule_origin.clone()
        } else if let (false, Some(enforcement), Some(root_selection)) =
            (nested, source.enforcement, &root_selection)
        {
            let origin: RuleRecoveryOrigin = sqlx::query_as(
                "SELECT enforcement, rule, rule_ref, trigger_ref, sponsor,
                        grant_digest, schema_digest, input_digest
                 FROM workflow_recovery_rule_source WHERE execution=$1 FOR SHARE",
            )
            .bind(source.id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(UnsupportedSource)?;
            let input_digest =
                crate::value_schema::digest(&source.config).map_err(|_| UnavailableValues)?;
            if origin.enforcement != enforcement
                || Some(origin.sponsor) != root_selection.owner
                || Some(&origin.grant_digest) != root_selection.grant_digest.as_ref()
                || Some(&origin.schema_digest) != root_selection.schema_digest.as_ref()
                || origin.input_digest != input_digest
            {
                return Err(AuthorityUnavailable.into());
            }
            let current = RuleRepository::find_by_id_for_share(conn, origin.rule).await?;
            if !current.is_some_and(|rule| {
                rule.is_adhoc
                    && rule.r#ref == origin.rule_ref
                    && rule.owner_identity == Some(origin.sponsor)
            }) {
                return Err(AuthorityUnavailable.into());
            }
            Some(origin)
        } else {
            None
        };

        if !is_recorded {
            let params = source.config.clone().unwrap_or_else(|| json!({}));
            let contract = CompiledContract::new(&binding.input).map_err(|_| UnavailableBinding)?;
            if !params.is_object()
                || !redacted_paths(&params).is_empty()
                || has_artifact_handle(&params)
                || !contract
                    .secret_paths(&params)
                    .map_err(|_| UnavailableValues)?
                    .is_empty()
                || contract.validate(&params).is_err()
                || contains_secrets(conn, source.id, ENTITY_EXECUTION_CONFIG).await?
            {
                return Err(UnavailableValues.into());
            }
        }
        if source
            .env_vars
            .as_ref()
            .is_some_and(|env| !env.as_object().is_some_and(serde_json::Map::is_empty))
        {
            // User-supplied environment has no bound value schema.
            return Err(UnavailableValues.into());
        }

        let history_ids: Vec<Id> = std::iter::once(source.id)
            .chain(children.iter().map(|child| child.id))
            .collect();
        let since = children
            .iter()
            .map(|child| child.created)
            .fold(source.created, |first, created| first.min(created));
        let history: Vec<(Id, bool, bool, bool, bool, bool)> = sqlx::query_as(
            "WITH retained AS MATERIALIZED (
                 SELECT entity_id, operation, new_values, old_values FROM execution_history
                 WHERE time >= $1 AND entity_id=ANY($2)
                   AND (operation='INSERT' OR 'status'=ANY(changed_fields))
                 FOR SHARE
             )
             SELECT h.entity_id, bool_or(h.operation='INSERT'),
                    bool_or(COALESCE(h.new_values->>'status' IN ('canceling','cancelled'), false)
                         OR COALESCE(h.old_values->>'status' IN ('canceling','cancelled'), false)),
                    bool_or(COALESCE(h.new_values->>'status'='running', false)
                         OR COALESCE(h.old_values->>'status'='running', false)),
                    bool_or(COALESCE(h.new_values->>'status'=e.status::text, false)),
                    bool_or(COALESCE(h.new_values->>'status' IN ('running','completed','failed','timeout','abandoned'), false)
                         OR COALESCE(h.old_values->>'status' IN ('running','completed','failed','timeout','abandoned'), false))
             FROM retained h JOIN execution e ON e.id=h.entity_id GROUP BY h.entity_id",
        )
        .bind(since)
        .bind(&history_ids)
        .fetch_all(&mut *conn)
        .await?;
        if !from_cancellation
            && history
                .iter()
                .any(|(id, _, stopped, _, _, _)| *id == source.id && *stopped)
        {
            return Err(Cancelled.into());
        }
        if history.len() != history_ids.len()
            || history
                .iter()
                .any(|(_, inserted, _, _, terminal, _)| !inserted || !terminal)
        {
            return Err(IncompleteAttempts.into());
        }
        let ran: HashSet<Id> = history
            .iter()
            .filter_map(|(id, _, _, running, _, _)| running.then_some(*id))
            .collect();
        let stopped: HashSet<Id> = history
            .iter()
            .filter_map(|(id, _, stopped, _, _, _)| stopped.then_some(*id))
            .collect();
        if workflow.is_none()
            && (ran.contains(&source.id) || source.started_at.is_some() || !children.is_empty())
        {
            return Err(CancellationBoundaryUnproven.into());
        }
        let (recorded_startup, queue_source) = if is_recorded {
            let key = encryption_key.ok_or(AuthorityUnavailable)?;
            let (recorded, queue) =
                recorded::prove(conn, &source, key, dispatch.as_ref(), admitted_queue).await?;
            (Some(recorded), queue)
        } else {
            (None, None)
        };

        let dispatches: Vec<(String, Option<i32>, Option<Id>)> = sqlx::query_as(
            "SELECT task_name, task_index, execution_id FROM workflow_task_dispatch
             WHERE workflow_execution=$1 ORDER BY task_name, task_index LIMIT $2 FOR SHARE",
        )
        .bind(workflow_id)
        .bind((MAX_ATTEMPTS + 1) as i64)
        .fetch_all(&mut *conn)
        .await?;
        if dispatches.len() > MAX_ATTEMPTS {
            return Err(IncompleteAttempts.into());
        }
        let mut dispatches_by_task = BTreeMap::new();
        let mut indexed_dispatches = BTreeMap::<String, BTreeMap<i32, Id>>::new();
        for (name, index, id) in dispatches {
            let id = id.ok_or(IncompleteAttempts)?;
            let existing = if let Some(index) = index {
                indexed_dispatches
                    .entry(name)
                    .or_default()
                    .insert(index, id)
            } else {
                dispatches_by_task.insert(name, id)
            };
            if existing.is_some() {
                return Err(IncompleteAttempts.into());
            }
        }
        let mut attempts = BTreeMap::<&str, Vec<&Execution>>::new();
        for child in children {
            let task = child
                .workflow_task
                .as_ref()
                .filter(|task| {
                    Some(task.workflow_execution) == workflow_id
                        && (task.task_batch.is_none()
                            || graph
                                .get_task(&task.task_name)
                                .is_some_and(|node| node.iterate_cache.is_some()))
                })
                .ok_or(IncompleteAttempts)?;
            attempts.entry(&task.task_name).or_default().push(child);
        }

        let mut selected = None;
        let completed_tasks: std::borrow::Cow<'_, [String]> = if let Some(workflow) = &workflow {
            std::borrow::Cow::Borrowed(&workflow.completed_tasks)
        } else {
            // An unstarted linked run inherited the committed prefix even
            // though the scheduler never materialized its workflow state.
            std::borrow::Cow::Owned(
                previous
                    .into_iter()
                    .flat_map(|proof| proof.prefix_results.keys().cloned())
                    .collect(),
            )
        };
        let failed_tasks = workflow
            .as_ref()
            .map_or(&[][..], |workflow| workflow.failed_tasks.as_slice());
        let approval_proof = match (&approval_boundary, &workflow) {
            (Some(boundary), Some(workflow)) => {
                let mut restart_guard = None;
                let guarded_attempts = attempts
                    .get(boundary.guarded)
                    .map_or(&[][..], Vec::as_slice);
                if let Some(original) = dispatches_by_task.get(boundary.guarded).and_then(|id| {
                    guarded_attempts
                        .iter()
                        .copied()
                        .find(|child| child.id == *id)
                }) {
                    if guarded_attempts
                        .iter()
                        .max_by_key(|child| child.retry_count)
                        .is_some_and(|child| {
                            matches!(
                                child.status,
                                ExecutionStatus::Failed
                                    | ExecutionStatus::Timeout
                                    | ExecutionStatus::Abandoned
                                    | ExecutionStatus::Cancelled
                            )
                        })
                    {
                        restart_guard = Some(original);
                    }
                }
                approval::prove(conn, workflow, boundary, from_cancellation, restart_guard).await?
            }
            _ => None,
        };
        let approval_restart = match &approval_proof {
            Some(approval::WaitProof::Restart(proof)) => Some(proof),
            _ => None,
        };
        let approval_release = match &approval_proof {
            Some(approval::WaitProof::Released(proof)) => Some(proof),
            _ => None,
        };
        let prefix_inquiry = approval_release
            .map(|proof| proof.context.clone())
            .or_else(|| previous.and_then(|prior| prior.prefix_inquiry.clone()));
        let has_threshold_join = fork
            && graph.nodes.values().any(|node| {
                node.join
                    .is_some_and(|count| count < node.inbound_tasks.len())
            });
        let require_outcomes =
            has_threshold_join || conditional || (fork && failed_tasks.len() > 1);
        let mut recorded_outcomes =
            if let Some(workflow_id) = workflow_id.filter(|_| require_outcomes) {
                Self::fork_outcomes(conn, workflow_id).await?
            } else {
                BTreeMap::new()
            };
        let mut unapplied_success = false;
        let mut tasks = Vec::new();
        let mut uncertain = previous.map_or_else(Vec::new, |previous| previous.uncertain.clone());
        let mut nested_starts = BTreeMap::new();
        let mut prefix_results = BTreeMap::new();
        let mut prefix_transition_results = previous.map_or_else(BTreeMap::new, |prior| {
            prior.prefix_transition_results.clone()
        });
        let mut fired_transitions =
            previous.map_or_else(BTreeMap::new, |prior| prior.fired_transitions.clone());
        let mut local_dispatch_targets = BTreeMap::<String, Option<Vec<String>>>::new();
        let mut pruned_tasks = HashSet::new();
        let mut prefix_variables = previous.and_then(|previous| previous.prefix_variables.clone());
        let mut required_reconciliation = Vec::new();
        let mut reconciled = Vec::new();
        let mut reconciliation_expires_at = None::<i64>;
        let submitted = reconciliation::submitted_by_challenge(statements)?;
        let mut imported_failure = None;
        let mut startup_predecessor = previous
            .filter(|_| workflow.is_none())
            .and_then(|previous| previous.startup_predecessor.clone());
        let mut verified_startup_task = previous
            .filter(|_| workflow.is_none())
            .and_then(|previous| previous.verified_startup_task.clone());
        let mut additional_start_tasks = Vec::new();
        let mut startup_items = None;
        let mut reused_items = BTreeMap::new();
        let mut cache_witnesses = BTreeMap::new();
        let mut cache_start = None;
        let mut latest_fork_checkpoint = 0;
        let mut release_pins = BTreeMap::from([(snapshot.release.id, &snapshot.release)]);
        let mut child_pins = Vec::with_capacity(ordered.len());
        for name in &ordered {
            let node = &graph.nodes[*name];
            let action_ref = node.action.as_ref().ok_or(UnsupportedGraph)?;
            let (pinned, bound) = if is_recorded {
                recorded::task_binding(conn, source.id, name, action_ref).await?
            } else {
                let bound = binding
                    .static_actions
                    .get(action_ref)
                    .ok_or(UnavailableBinding)?;
                let pinned = serde_json::from_value(bound.executable_snapshot.clone())
                    .map_err(|_| UnavailableBinding)?;
                (pinned, bound.clone())
            };
            let nested_workflow = pinned.executable.workflow_definition.is_some();
            let node = &graph.nodes[*name];
            if nested_workflow != pinned.executable.action.workflow_def.is_some()
                || (nested_workflow
                    && (is_recorded
                        || !static_action(node)
                        || definition.recovery_policies.contains_key(*name)))
            {
                return Err(UnsupportedGraph.into());
            }
            child_pins.push((pinned, bound));
        }
        for (position, (name, (pinned, bound))) in ordered.iter().zip(&child_pins).enumerate() {
            let node = &graph.nodes[*name];
            release_pins.insert(pinned.release.id, &pinned.release);
            let mut task = RecoveryTask {
                task: (*name).to_owned(),
                action_ref: pinned.executable.action.r#ref.clone(),
                release_id: pinned.release.id,
                release_digest: pinned.release.digest.clone(),
                reused_execution_id: None,
                transition_execution_id: None,
                transition_output_paths: Vec::new(),
                externally_verified: false,
                output_paths: Vec::new(),
                startup_retry_count: None,
                startup_batch_count: None,
                reused_batch_count: None,
            };
            let original = dispatches_by_task.remove(*name);
            let indexed = indexed_dispatches.remove(*name);
            let chain = attempts.remove(*name);
            if let Some(previous) =
                previous.filter(|previous| previous.prefix_results.contains_key(*name))
            {
                if original.is_some()
                    || indexed.is_some()
                    || chain.is_some()
                    || !completed_tasks.iter().any(|completed| completed == name)
                    || previous.tasks[position].task != *name
                {
                    return Err(IncompleteAttempts.into());
                }
                let result = previous
                    .prefix_results
                    .get(*name)
                    .ok_or(IncompleteAttempts)?;
                if previous.verified_startup_task.as_deref() == Some(*name) {
                    if let (Some(workflow_id), Some(edge)) = (
                        workflow_id,
                        publishing_transition(&graph.nodes[*name].transitions),
                    ) {
                        let attempt = previous.tasks[position]
                            .transition_execution_id
                            .or(previous.tasks[position].reused_execution_id)
                            .ok_or(IncompleteAttempts)?;
                        let successor = dispatches_by_task
                            .get(&edge.do_tasks[0])
                            .copied()
                            .ok_or(UnavailableValues)?;
                        prefix_variables = Some(
                            Self::checked_publish_checkpoint(
                                conn,
                                workflow_id,
                                attempt,
                                successor,
                                edge,
                            )
                            .await?,
                        );
                    }
                }
                prefix_results.insert(task.task.clone(), result.clone());
                if let Some(witness) = previous
                    .cache_witnesses
                    .get(*name)
                    .filter(|witness| witness.named_result_on_successor == Some(true))
                {
                    cache_witnesses.insert(task.task.clone(), witness.clone());
                }
                tasks.push(previous.tasks[position].clone());
                continue;
            }
            let restarted_guard = approval_boundary
                .as_ref()
                .filter(|boundary| boundary.guarded == *name)
                .and_then(|_| approval_restart.and_then(|restart| restart.guard_dispatch));
            if (!fork || is_recorded) && selected.is_some() && restarted_guard.is_none() {
                if original.is_some() || indexed.is_some() || chain.is_some() {
                    return Err(IncompleteAttempts.into());
                }
                tasks.push(task);
                continue;
            }
            if approval_boundary.as_ref().is_some_and(|boundary| {
                boundary.guarded == *name && approval_release.is_none() && restarted_guard.is_none()
            }) {
                // A previously released wait needs its own retained response
                // context. This path obtains a new decision at the creator.
                return Err(UnsupportedGraph.into());
            }
            let retry_count = node.retry.as_ref().map_or(0, |retry| retry.count);
            if is_recorded && workflow_id.is_some() {
                let [child] = children else {
                    return Err(IncompleteAttempts.into());
                };
                let metadata = child.workflow_task.as_ref().ok_or(IncompleteAttempts)?;
                if position != 0
                    || !static_action(node)
                    || original != Some(child.id)
                    || indexed.is_some()
                    || !chain
                        .is_some_and(|attempts| attempts.len() == 1 && attempts[0].id == child.id)
                    || !valid_attempt(child.id, 0, child)
                    || metadata.triggered_by.is_some()
                    || metadata.task_index.is_some()
                    || metadata.max_retries != retry_count as i32
                    || child.status != ExecutionStatus::Cancelled
                    || child.action != Some(pinned.executable.action.id)
                    || child.action_ref != task.action_ref
                    || child.pack_release != Some(pinned.release.id)
                    || child.pack_release_digest.as_ref() != Some(&pinned.release.digest)
                    || serde_json::to_value(&child.executable_snapshot).map_err(Error::from)?
                        != bound.executable_snapshot
                {
                    return Err(CancellationBoundaryUnproven.into());
                }
                let claimed = child.started_at.is_some()
                    || history
                        .iter()
                        .any(|(id, _, _, _, _, launched)| *id == child.id && *launched);
                if claimed {
                    if queue_source.is_none()
                        || !ran.contains(&child.id)
                        || child.started_at.is_none()
                    {
                        return Err(CancellationBoundaryUnproven.into());
                    }
                    let could_have_acted =
                        WorkerDeliveryRepository::retained_recovery_exit(conn, child)
                            .await?
                            .ok_or(AttemptStillUnsettled)?;
                    if could_have_acted {
                        if definition.recovery_policies.contains_key(*name) {
                            // Recorded operation evidence needs its own verifier.
                            return Err(UnsupportedSource.into());
                        }
                        uncertain.push(RecoveryAttempt::uncertain_effect(child, name, None));
                    }
                }
                ExecutionAdmissionRepository::validate_recorded_recovery_entry(
                    conn, source.id, child, name, pinned,
                )
                .await
                .map_err(authority_error)?;
                checked_child_binding(conn, child.id, bound).await?;
                selected = Some((task.task.clone(), Some(child.id), retry_count));
                task.startup_retry_count = Some(retry_count);
                tasks.push(task);
                continue;
            }
            if !is_recorded && node.iterate_cache.is_some() {
                let complete = completed_tasks.iter().any(|task| task == name);
                let prior_start = previous
                    .filter(|prior| prior.selected == *name)
                    .and_then(|prior| prior.cache_start.as_ref())
                    .filter(|start| !start.is_completion());
                if fork
                    || original.is_some()
                    || unapplied_success
                    || (!complete
                        && !from_cancellation
                        && !failed_tasks.iter().any(|task| task == name))
                    || (node.transitions.iter().any(|edge| !edge.publish.is_empty())
                        && Self::terminal_publish_edge(&node.transitions).is_none()
                        && publishing_transition(&node.transitions).is_none_or(|edge| {
                            !graph.get_task(&edge.do_tasks[0]).is_some_and(static_action)
                        }))
                {
                    return Err(UnsupportedGraph.into());
                }
                if workflow.is_none() {
                    let start = prior_start.ok_or(CancellationBoundaryUnproven)?;
                    if chain.is_some()
                        || indexed.is_some()
                        || complete
                        || (admitted_cache_start.is_none() && !start.require_readable(conn).await?)
                    {
                        return Err(CancellationBoundaryUnproven.into());
                    }
                    cache_start = Some(start.clone());
                    selected = Some((task.task.clone(), None, retry_count));
                    task.startup_retry_count = Some(retry_count);
                    task.reused_batch_count = Some(start.reused_batch_count());
                    tasks.push(task);
                    continue;
                }
                let attempts = chain.ok_or(IncompleteAttempts)?;
                let base_ordinal = prior_start.map_or(0, |start| start.next_batch_index);
                let history = cache::HistoricalBatches {
                    task: name,
                    predecessor: position.checked_sub(1).map(|index| ordered[index]),
                    attempts: &attempts,
                    dispatches: indexed.ok_or(IncompleteAttempts)?,
                    prior: prior_start,
                    base_ordinal,
                    retry_count,
                    complete,
                    has_recovery_policy: definition.recovery_policies.contains_key(*name),
                    ran: &ran,
                    authority: root_selection.as_ref().ok_or(UnsupportedSource)?,
                    pinned,
                    binding: bound,
                }
                .prove(conn)
                .await?;
                let attempt_ids = history.dispatches;
                let batch_sizes = history.sizes;
                let batches = history.latest;
                let mut preserved_batch_results = history.later_successes;
                let workflow = workflow_id.ok_or(IncompleteAttempts)?;
                let records = prior_start.map_or(0, |start| start.scanned_count)
                    + batch_sizes.iter().map(|&size| i64::from(size)).sum::<i64>();
                let frontier = base_ordinal + attempt_ids.len() as i64;
                let mut last_verified_batch = None;
                let policy = definition.recovery_policies.get(*name);
                let ordinals = history
                    .uncertain
                    .iter()
                    .filter(|_| policy.is_some())
                    .map(|attempt| attempt.item_index.ok_or(IncompleteAttempts))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let (start, witness, fingerprints) = if !complete {
                    let start = cache::prove(
                        conn,
                        workflow,
                        node,
                        &pinned.executable.action,
                        &snapshot.executable.action,
                        root_selection.as_ref().ok_or(UnsupportedSource)?,
                        attempt_ids,
                        batch_sizes,
                        history.completed_prefix,
                        from_cancellation,
                        prior_start,
                        admitted_cache_start,
                    )
                    .await?;
                    if let Some(prior) = prior_start {
                        prior
                            .verify_reused_membership(conn, start.source_iteration())
                            .await?;
                    }
                    let fingerprints = start
                        .replay_fingerprints(
                            conn,
                            prior_start,
                            &ordinals,
                            admitted_cache_start.is_some(),
                        )
                        .await?;
                    (Some(start), None, fingerprints)
                } else {
                    let largest_batch = batch_sizes
                        .iter()
                        .copied()
                        .max()
                        .ok_or(IncompleteAttempts)?;
                    let witness = if let Some(witness) =
                        admitted_cache_witnesses.and_then(|witnesses| witnesses.get(*name))
                    {
                        if witness.workflow != workflow
                            || witness.attempts != attempt_ids
                            || witness.batch_sizes != batch_sizes
                            || witness.records != records
                        {
                            return Err(IncompleteAttempts.into());
                        }
                        witness.clone()
                    } else {
                        let (iteration, generation, transition) =
                            super::workflow_cache_iteration::WorkflowCacheIterationRepository::completed_scan(
                                conn, workflow, name, &attempt_ids, &batch_sizes, records, largest_batch,
                                base_ordinal, prior_start.and_then(|start| start.last_external_id.as_deref()),
                            )
                            .await?
                            .ok_or(IncompleteAttempts)?;
                        let transition_attempt = match batches.as_slice() {
                            [only] if attempt_ids.len() == 1 && only.retry_count == 0 => {
                                transition.unwrap_or(only.id)
                            }
                            _ => transition.ok_or(IncompleteAttempts)?,
                        };
                        CacheExhaustionWitness {
                            workflow,
                            iteration,
                            generation,
                            attempts: attempt_ids,
                            batch_sizes,
                            transition_attempt,
                            records,
                            named_result_on_successor: prior_start
                                .and_then(RecoveryCacheStart::last_reused_result)
                                .map(|_| true),
                        }
                    };
                    let fingerprints = cache::historical_fingerprints(
                        conn,
                        witness.iteration,
                        witness.generation,
                        &ordinals,
                        admitted_cache_witnesses.is_some(),
                    )
                    .await?;
                    (None, Some(witness), fingerprints)
                };
                if let Some(policy) = policy.filter(|_| !history.uncertain.is_empty()) {
                    match cache::reconciliation(
                        conn,
                        &history.uncertain,
                        &attempts,
                        &fingerprints,
                        policy,
                        bound,
                        &submitted,
                        verification_time,
                    )
                    .await?
                    {
                        cache::Reconciliation::Required(challenges) => {
                            required_reconciliation.extend(challenges);
                            uncertain.extend(history.uncertain);
                        }
                        cache::Reconciliation::Verified(verified) => {
                            for (index, (execution_id, value)) in verified.successes {
                                let ordinal = index.ok_or(InvalidReconciliation)?;
                                let start = start.as_ref().ok_or(InvalidReconciliation)?;
                                if i64::from(ordinal) < start.next_batch_index
                                    || preserved_batch_results.contains_key(&ordinal)
                                {
                                    // A second successful disposition for a retained batch
                                    // cannot establish a unique result for that ordinal.
                                    return Err(InvalidReconciliation.into());
                                }
                                preserved_batch_results.insert(
                                    ordinal,
                                    RecoveryItemResult {
                                        execution_id,
                                        value,
                                    },
                                );
                                last_verified_batch = Some(ordinal);
                            }
                            reconciliation_expires_at = Some(
                                reconciliation_expires_at.map_or(verified.expires_at, |earliest| {
                                    earliest.min(verified.expires_at)
                                }),
                            );
                            reconciled.extend(verified.facts);
                        }
                    }
                } else {
                    uncertain.extend(history.uncertain);
                }
                if let Some(mut start) = start {
                    start
                        .retain_successes(
                            conn,
                            preserved_batch_results,
                            admitted_cache_start.is_some(),
                        )
                        .await?;
                    let mut replay_batches = fingerprints;
                    replay_batches.retain(|ordinal, _| !start.reuses_batch(*ordinal));
                    if admitted_cache_start.is_some() && start.replay_batches != replay_batches {
                        return Err(IncompleteAttempts.into());
                    }
                    start.replay_batches = replay_batches;
                    let completes_scan = !start.has_pending_batch(records, frontier);
                    if admitted_cache_start
                        .is_some_and(|admitted| admitted.is_completion() != completes_scan)
                    {
                        return Err(IncompleteAttempts.into());
                    }
                    if completes_scan {
                        let transition = last_verified_batch
                            .and_then(|ordinal| start.reused_result(ordinal))
                            .ok_or(InvalidReconciliation)?;
                        let (_, named) = start.last_reused_result().ok_or(IncompleteAttempts)?;
                        let terminal = node.transitions.is_empty()
                            || Self::terminal_publish_edge(&node.transitions).is_some();
                        if !terminal
                            && !matches!(node.transitions.as_slice(), [edge]
                            if edge.kind() == TransitionKind::Succeeded
                                && matches!(edge.do_tasks.as_slice(), [successor]
                                    if graph.get_task(successor).is_some_and(static_action)))
                        {
                            return Err(UnsupportedGraph.into());
                        }
                        if terminal || publishing_transition(&node.transitions).is_some() {
                            verified_startup_task = Some(task.task.clone());
                        }
                        if terminal {
                            selected = Some((task.task.clone(), None, 0));
                        }
                        imported_failure = Some(task.task.clone());
                        task.reused_execution_id = Some(named.execution_id);
                        task.reused_batch_count = Some(start.reused_batch_count());
                        task.externally_verified = true;
                        task.output_paths = output_paths(&named.value);
                        prefix_results.insert(task.task.clone(), named.value.clone());
                        if transition.execution_id != named.execution_id {
                            task.transition_execution_id = Some(transition.execution_id);
                            task.transition_output_paths = output_paths(&transition.value);
                            prefix_transition_results
                                .insert(task.task.clone(), transition.value.clone());
                        }
                        cache_witnesses.insert(
                            task.task.clone(),
                            start.exhaustion_witness(workflow, transition.execution_id),
                        );
                        start.mark_complete();
                        cache_start = Some(start);
                        tasks.push(task);
                        continue;
                    }
                    selected = Some((task.task.clone(), None, retry_count));
                    task.startup_retry_count = Some(retry_count);
                    task.reused_batch_count = Some(start.reused_batch_count());
                    startup_predecessor = position
                        .checked_sub(1)
                        .map(|index| ordered[index].to_owned());
                    cache_start = Some(start);
                    tasks.push(task);
                    continue;
                }
                let witness = witness.ok_or(IncompleteAttempts)?;
                if let Some(start) = prior_start {
                    if start.generation != witness.generation {
                        return Err(IncompleteAttempts.into());
                    }
                    start
                        .verify_reused_membership(conn, witness.iteration)
                        .await?;
                }
                let transition = batches
                    .iter()
                    .find(|child| child.id == witness.transition_attempt)
                    .ok_or(IncompleteAttempts)?;
                if let Some(edge) = publishing_transition(&node.transitions) {
                    let successor = dispatches_by_task
                        .get(&edge.do_tasks[0])
                        .copied()
                        .ok_or(UnavailableValues)?;
                    prefix_variables = Some(
                        Self::checked_publish_checkpoint(
                            conn,
                            workflow,
                            transition.id,
                            successor,
                            edge,
                        )
                        .await?,
                    );
                }
                let (named, result) =
                    cache::named_result(conn, &batches, prior_start, bound).await?;
                if transition.id != named {
                    let binding = checked_child_binding(conn, transition.id, bound).await?;
                    let value = checked_result(conn, transition, &binding).await?;
                    task.transition_execution_id = Some(transition.id);
                    task.transition_output_paths = output_paths(&value);
                    prefix_transition_results.insert(task.task.clone(), value);
                }
                task.reused_execution_id = Some(named);
                task.reused_batch_count =
                    Some((base_ordinal + witness.attempts.len() as i64) as u32);
                cache_witnesses.insert(task.task.clone(), witness);
                task.output_paths = output_paths(&result);
                prefix_results.insert(task.task.clone(), result);
                tasks.push(task);
                continue;
            }
            if !is_recorded && node.with_items.is_some() {
                let complete = completed_tasks.iter().any(|task| task == name);
                let failed = failed_tasks.iter().any(|task| task == name);
                if (!from_cancellation && !complete && !failed)
                    || fork
                    || original.is_some()
                    || unapplied_success
                {
                    return Err(UnsupportedGraph.into());
                }
                if let Some(workflow) = workflow_id {
                    let proof = items::HistoricalItems {
                        workflow,
                        node,
                        dispatches: indexed.ok_or(IncompleteAttempts)?,
                        attempts: chain.ok_or(IncompleteAttempts)?,
                        ran: &ran,
                        predecessor: position.checked_sub(1).map(|index| ordered[index]),
                        parent_authority: root_selection.as_ref().ok_or(UnsupportedSource)?,
                        pinned,
                        executable_snapshot: &bound.executable_snapshot,
                        binding: bound,
                        retry_count,
                        previous,
                    };
                    let mut proof = proof.prove(conn).await?;
                    let mut imported_items = BTreeMap::new();
                    if let Some(policy) = definition.recovery_policies.get(*name) {
                        if let Some(first) = proof.uncertain.first() {
                            let membership = crate::value_schema::digest(&proof.items)
                                .map_err(|_| UnavailableValues)?;
                            let requirements = reconciliation::requirements(
                                conn,
                                &proof.uncertain,
                                children,
                                policy,
                                bound,
                                Some(&membership),
                            )
                            .await?;
                            if let Some(now) = verification_time {
                                let binding =
                                    checked_child_binding(conn, first.execution_id, bound).await?;
                                let verified = reconciliation::verify(
                                    policy,
                                    &requirements,
                                    &submitted,
                                    now,
                                    &binding,
                                )?;
                                for (index, (attempt, value)) in verified.successes {
                                    let index = index.ok_or(InvalidReconciliation)?;
                                    if proof.reused.contains_key(&index) {
                                        // A recorded success and another applied outcome at the
                                        // same ordinal make its effects ambiguous.
                                        return Err(InvalidReconciliation.into());
                                    }
                                    imported_items.insert(
                                        index,
                                        RecoveryItemResult {
                                            execution_id: attempt,
                                            value,
                                        },
                                    );
                                }
                                reconciliation_expires_at = Some(
                                    reconciliation_expires_at
                                        .map_or(verified.expires_at, |earliest| {
                                            earliest.min(verified.expires_at)
                                        }),
                                );
                                reconciled.extend(verified.facts);
                                proof.uncertain.clear();
                            } else {
                                required_reconciliation.extend(
                                    requirements.into_iter().map(|required| required.challenge),
                                );
                            }
                        }
                    }
                    if complete {
                        let outcome = proof
                            .outcome
                            .filter(|outcome| outcome.succeeded)
                            .ok_or(IncompleteAttempts)?;
                        let named = proof
                            .reused
                            .values()
                            .find(|item| Some(item.execution_id) == outcome.named_attempt)
                            .ok_or(IncompleteAttempts)?;
                        let transition = proof
                            .reused
                            .values()
                            .find(|item| item.execution_id == outcome.transition_attempt)
                            .ok_or(IncompleteAttempts)?;
                        if let Some(edge) = publishing_transition(&node.transitions) {
                            let successor = dispatches_by_task
                                .get(&edge.do_tasks[0])
                                .copied()
                                .ok_or(UnavailableValues)?;
                            prefix_variables = Some(
                                Self::checked_publish_checkpoint(
                                    conn,
                                    workflow,
                                    outcome.transition_attempt,
                                    successor,
                                    edge,
                                )
                                .await?,
                            );
                        } else if node.transitions.iter().any(|edge| !edge.publish.is_empty()) {
                            return Err(UnsupportedGraph.into());
                        }
                        task.reused_execution_id = Some(named.execution_id);
                        task.reused_batch_count = Some(proof.reused.len() as u32);
                        task.output_paths = output_paths(&named.value);
                        prefix_results.insert(task.task.clone(), named.value.clone());
                        if transition.execution_id != named.execution_id {
                            task.transition_execution_id = Some(transition.execution_id);
                            task.transition_output_paths = output_paths(&transition.value);
                        }
                        if transition.value != named.value {
                            prefix_transition_results
                                .insert(task.task.clone(), transition.value.clone());
                        }
                        uncertain.extend(proof.uncertain);
                        tasks.push(task);
                        continue;
                    }
                    if failed
                        && !proof
                            .outcome
                            .as_ref()
                            .is_some_and(|outcome| !outcome.succeeded)
                    {
                        return Err(IncompleteAttempts.into());
                    }
                    if !failed && proof.outcome.is_some() {
                        return Err(IncompleteAttempts.into());
                    }
                    let batch_count = proof
                        .items
                        .as_array()
                        .ok_or(UnavailableValues)?
                        .len()
                        .div_ceil(node.batch_size.unwrap_or(1).max(1));
                    if let Some((_, transition)) = imported_items
                        .last_key_value()
                        .filter(|_| proof.reused.len() + imported_items.len() == batch_count)
                    {
                        // With no dispatch left, the largest newly reconciled ordinal
                        // supplies the aggregate transition. Named access still refers
                        // to the highest ordinal in the entire iteration.
                        let named = proof
                            .reused
                            .last_key_value()
                            .into_iter()
                            .chain(imported_items.last_key_value())
                            .max_by_key(|(index, _)| *index)
                            .map(|(_, result)| result)
                            .ok_or(IncompleteAttempts)?;
                        let terminal = node.transitions.is_empty()
                            || Self::terminal_publish_edge(&node.transitions).is_some();
                        if terminal || publishing_transition(&node.transitions).is_some() {
                            verified_startup_task = Some(task.task.clone());
                        }
                        if terminal {
                            selected = Some((task.task.clone(), None, 0));
                        }
                        imported_failure = Some(task.task.clone());
                        task.reused_execution_id = Some(named.execution_id);
                        task.reused_batch_count = Some(batch_count as u32);
                        task.externally_verified = true;
                        task.output_paths = output_paths(&named.value);
                        prefix_results.insert(task.task.clone(), named.value.clone());
                        if transition.execution_id != named.execution_id {
                            task.transition_execution_id = Some(transition.execution_id);
                            task.transition_output_paths = output_paths(&transition.value);
                        }
                        if transition.value != named.value {
                            prefix_transition_results
                                .insert(task.task.clone(), transition.value.clone());
                        }
                        tasks.push(task);
                        continue;
                    }
                    startup_items = Some(proof.items);
                    reused_items = proof.reused;
                    reused_items.extend(imported_items);
                    uncertain.extend(proof.uncertain);
                } else if let Some(prior) = previous.filter(|prior| prior.selected == *name) {
                    startup_items = prior.startup_items.clone();
                    reused_items = prior.reused_items.clone();
                }
                let count = startup_items
                    .as_ref()
                    .and_then(Value::as_array)
                    .ok_or(UnsupportedGraph)?
                    .len();
                let total = count.div_ceil(node.batch_size.unwrap_or(1).max(1));
                task.startup_batch_count = Some(total.saturating_sub(reused_items.len()) as u32);
                task.reused_batch_count = Some(reused_items.len() as u32);
                selected = Some((task.task.clone(), None, retry_count));
                task.startup_retry_count = Some(retry_count);
                tasks.push(task);
                continue;
            }
            if indexed.is_some() {
                return Err(UnsupportedGraph.into());
            }
            if fork {
                let node = &graph.nodes[*name];
                let ready = if conditional {
                    let parents = &node.inbound_tasks;
                    let required = node.join.unwrap_or(parents.len());
                    let edge_fired = parents.iter().any(|parent| {
                        fired_transitions
                            .get(parent)
                            .is_some_and(|targets| targets.iter().any(|target| target == name))
                    });
                    // An unsuccessful parent may fire a different transition
                    // after replay. Only prune branches ruled out by retained
                    // successful decisions or too few possible predecessors.
                    let possible = parents
                        .iter()
                        .filter(|parent| !pruned_tasks.contains(*parent))
                        .count();
                    if possible < required
                        || (!edge_fired
                            && !parents.is_empty()
                            && parents.iter().all(|parent| {
                                pruned_tasks.contains(parent)
                                    || fired_transitions.contains_key(parent)
                            }))
                    {
                        pruned_tasks.insert(task.task.clone());
                    }
                    parents.is_empty()
                        || (edge_fired
                            && parents
                                .iter()
                                .filter(|parent| prefix_results.contains_key(*parent))
                                .count()
                                >= required)
                } else {
                    node.inbound_tasks
                        .iter()
                        .filter(|parent| prefix_results.contains_key(*parent))
                        .count()
                        >= node.join.unwrap_or(node.inbound_tasks.len())
                };
                let no_local_dispatch = conditional
                    && workflow.is_some()
                    && node.join.is_some()
                    && previous.is_none_or(|prior| prior.startup_predecessor_for(name).is_none())
                    && node.inbound_tasks.iter().all(|parent| {
                        if let Some(decision) = local_dispatch_targets.get(parent) {
                            let fired = fired_transitions
                                .get(parent)
                                .is_some_and(|targets| targets.iter().any(|target| target == name));
                            !fired
                                || decision.as_ref().is_some_and(|targets| {
                                    targets.iter().all(|target| target != name)
                                })
                        } else {
                            // Inherited successes only seed readiness. Their
                            // historical edges do not fire in this execution.
                            true
                        }
                    });
                if no_local_dispatch {
                    if original.is_some()
                        || chain.is_some()
                        || completed_tasks
                            .iter()
                            .chain(failed_tasks)
                            .any(|task| task == name)
                    {
                        return Err(IncompleteAttempts.into());
                    }
                    if node.inbound_tasks.iter().all(|parent| {
                        pruned_tasks.contains(parent) || prefix_results.contains_key(parent)
                    }) {
                        pruned_tasks.insert(task.task.clone());
                    }
                    tasks.push(task);
                    continue;
                }
                if !ready {
                    if original.is_some()
                        || chain.is_some()
                        || completed_tasks
                            .iter()
                            .chain(failed_tasks)
                            .any(|task| task == name)
                    {
                        return Err(IncompleteAttempts.into());
                    }
                    tasks.push(task);
                    continue;
                }
            }
            if imported_failure.is_some() {
                if original.is_some() || chain.is_some() {
                    return Err(IncompleteAttempts.into());
                }
                selected = Some((task.task.clone(), None, retry_count));
                task.startup_retry_count = Some(retry_count);
                tasks.push(task);
                continue;
            }
            if (from_cancellation || is_recorded) && original.is_none() && chain.is_none() {
                // Dispatch records disappear with their executions. Absence
                // proves no dispatch only before initialization or when the
                // immediate predecessor's transition was never committed.
                if workflow.is_some() && !unapplied_success {
                    return Err(CancellationBoundaryUnproven.into());
                }
                if let Some(start) = previous.and_then(|prior| prior.nested_starts.get(*name)) {
                    nested_starts.insert(task.task.clone(), start.clone());
                }
                if fork && selected.is_some() {
                    let predecessor = previous
                        .and_then(|prior| prior.startup_predecessor_for(name))
                        .ok_or(CancellationBoundaryUnproven)?;
                    additional_start_tasks.push(RecoveryStartTask {
                        task: task.task.clone(),
                        predecessor: predecessor.map(str::to_owned),
                        source_attempt: None,
                    });
                } else {
                    if fork
                        && previous
                            .is_some_and(|prior| prior.startup_predecessor_for(name).is_none())
                    {
                        return Err(CancellationBoundaryUnproven.into());
                    }
                    selected = Some((task.task.clone(), None, retry_count));
                }
                task.startup_retry_count = Some(retry_count);
                tasks.push(task);
                continue;
            }
            if unapplied_success {
                return Err(IncompleteAttempts.into());
            }
            let (Some(original), Some(mut chain)) = (original, chain) else {
                // An already-applied predecessor without a retained next
                // attempt may have failed during successor admission.
                let reason = if original.is_none()
                    && !completed_tasks.iter().any(|task| task == name)
                    && !failed_tasks.iter().any(|task| task == name)
                {
                    FailureBeforeDispatch
                } else {
                    IncompleteAttempts
                };
                return Err(reason.into());
            };
            chain.sort_by_key(|child| child.retry_count);
            let latest = chain.last().copied().ok_or(IncompleteAttempts)?;
            let released_guard =
                approval_release.is_some_and(|release| release.context.task == *name);
            if restarted_guard.is_some_and(|guard| {
                guard != original
                    || selected.is_none()
                    || latest.status == ExecutionStatus::Completed
                    || completed_tasks.iter().any(|task| task == name)
            }) {
                return Err(IncompleteAttempts.into());
            }
            if let Some(release) = approval_release {
                let boundary = approval_boundary.as_ref().ok_or(IncompleteAttempts)?;
                if (boundary.creator == *name
                    && (latest.id != release.creator_attempt
                        || latest.status != ExecutionStatus::Completed))
                    || (released_guard
                        && (chain[0].created != release.released_at
                            || latest.status != ExecutionStatus::Completed))
                {
                    return Err(IncompleteAttempts.into());
                }
            }
            let predecessor = if fork {
                let inbound = &graph.nodes[*name].inbound_tasks;
                let trigger = chain[0]
                    .workflow_task
                    .as_ref()
                    .ok_or(IncompleteAttempts)?
                    .triggered_by
                    .as_deref();
                if !match trigger {
                    Some(parent) => {
                        inbound.contains(parent)
                            && prefix_results.contains_key(parent)
                            && (!conditional
                                || fired_transitions.get(parent).is_some_and(|targets| {
                                    targets.iter().any(|target| target == name)
                                }))
                    }
                    None => inbound.is_empty(),
                } {
                    return Err(IncompleteAttempts.into());
                }
                trigger
            } else {
                position.checked_sub(1).map(|index| ordered[index])
            };
            let is_failed = matches!(
                latest.status,
                ExecutionStatus::Failed | ExecutionStatus::Timeout | ExecutionStatus::Abandoned
            );
            if require_outcomes && (is_failed || latest.status == ExecutionStatus::Completed) {
                let outcome = recorded_outcomes
                    .remove(*name)
                    .filter(|outcome| outcome.producer_attempt == latest.id)
                    .ok_or(IncompleteAttempts)?;
                if conditional {
                    let targets = outcome.fired_targets.ok_or(UnavailableValues)?;
                    let allowed = &graph.nodes[*name].transitions;
                    if (is_failed && !targets.is_empty())
                        || targets.iter().any(|target| {
                            !allowed.iter().any(|edge| edge.do_tasks.contains(target))
                        })
                    {
                        return Err(UnsupportedGraph.into());
                    }
                    if !is_failed {
                        fired_transitions.insert(task.task.clone(), targets);
                        local_dispatch_targets.insert(task.task.clone(), outcome.dispatch_targets);
                    }
                }
            }
            if latest.retry_count > retry_count as i32
                || (matches!(
                    latest.status,
                    ExecutionStatus::Failed | ExecutionStatus::Timeout
                ) && latest.retry_count < retry_count as i32)
            {
                // A retryable failure below the pinned limit may have a later
                // attempt that expired. The surviving prefix cannot prove settlement.
                return Err(IncompleteAttempts.into());
            }
            let interrupted = latest.status == ExecutionStatus::Cancelled;
            let at_recovery_boundary = is_failed || interrupted;
            if !at_recovery_boundary && latest.status != ExecutionStatus::Completed {
                return Err(IncompleteAttempts.into());
            }
            let local_uncertainty = uncertain.len();
            let nested_workflow = pinned.executable.workflow_definition.is_some();
            for (retry, child) in chain.iter().enumerate() {
                let metadata = child.workflow_task.as_ref().ok_or(IncompleteAttempts)?;
                if !valid_attempt(original, retry, child)
                    || metadata.task_index.is_some()
                    || metadata.max_retries != retry_count as i32
                    || (metadata.triggered_by.as_deref() != predecessor
                        && !((released_guard || restarted_guard.is_some())
                            && metadata.triggered_by.is_none()))
                    || (retry + 1 != chain.len()
                        && !matches!(
                            child.status,
                            ExecutionStatus::Failed | ExecutionStatus::Timeout
                        ))
                    || (stopped.contains(&child.id) && !(interrupted && child.id == latest.id))
                    || child.action != Some(pinned.executable.action.id)
                    || child.action_ref != task.action_ref
                    || child.pack_release != Some(pinned.release.id)
                    || child.pack_release_digest.as_ref() != Some(&pinned.release.digest)
                    || serde_json::to_value(&child.executable_snapshot).map_err(Error::from)?
                        != bound.executable_snapshot
                {
                    return Err(IncompleteAttempts.into());
                }
                let claimed = DelegatedExecutionRepository::validate_recovery_child(
                    conn,
                    root_selection.as_ref().ok_or(UnsupportedSource)?,
                    child,
                    ran.contains(&child.id),
                )
                .await
                .map_err(authority_error)?;
                if restarted_guard.is_some() {
                    checked_child_binding(conn, child.id, bound).await?;
                }
                if claimed
                    && !nested_workflow
                    && child.status == ExecutionStatus::Completed
                    && !DelegatedExecutionRepository::recovery_worker_settled(
                        conn,
                        child.id,
                        child.worker,
                    )
                    .await?
                {
                    return Err(AttemptStillUnsettled.into());
                }
                // The terminal row and closed producer fence establish eligibility.
                // Warn about possible effects even when the worker reports shutdown.
                if child.status != ExecutionStatus::Completed
                    && claimed
                    && !(nested_workflow && child.id == latest.id)
                {
                    uncertain.push(RecoveryAttempt::uncertain_effect(child, name, None));
                }
            }
            let mut verified_success = None;
            if let Some(policy) = definition.recovery_policies.get(*name) {
                let requirements = reconciliation::requirements(
                    conn,
                    &uncertain[local_uncertainty..],
                    children,
                    policy,
                    bound,
                    None,
                )
                .await?;
                if !requirements.is_empty() {
                    if let Some(now) = verification_time {
                        let binding = checked_child_binding(conn, latest.id, bound).await?;
                        let mut verified = reconciliation::verify(
                            policy,
                            &requirements,
                            &submitted,
                            now,
                            &binding,
                        )?;
                        verified_success = verified.successes.remove(&None);
                        if verified_success.is_some()
                            && (!at_recovery_boundary || restarted_guard.is_some())
                        {
                            // Another success makes a reused prefix ambiguous or
                            // prevents replay after a renewed approval.
                            return Err(InvalidReconciliation.into());
                        }
                        reconciliation_expires_at = Some(
                            reconciliation_expires_at.map_or(verified.expires_at, |earliest| {
                                earliest.min(verified.expires_at)
                            }),
                        );
                        reconciled.extend(verified.facts);
                        uncertain.truncate(local_uncertainty);
                    } else {
                        required_reconciliation
                            .extend(requirements.into_iter().map(|required| required.challenge));
                    }
                }
            }
            if restarted_guard.is_some() {
                // The old decision is used only to prove this attempt history. The
                // creator starts first, and a new response gates the new action.
                tasks.push(task);
                continue;
            }
            if let Some(restart) = approval_restart.as_ref().filter(|_| {
                approval_boundary
                    .as_ref()
                    .is_some_and(|boundary| boundary.creator == *name)
            }) {
                if latest.id != restart.creator_attempt
                    || latest.status != ExecutionStatus::Completed
                    || !completed_tasks.iter().any(|task| task == name)
                {
                    return Err(IncompleteAttempts.into());
                }
                uncertain.push(RecoveryAttempt {
                    execution_id: latest.id,
                    task: task.task.clone(),
                    item_index: None,
                    status: latest.status,
                    updated: latest.updated,
                    will_retry_task: true,
                    reason: RecoveryUncertainty::ApprovalRequestReissued,
                });
                selected = Some((task.task.clone(), Some(latest.id), retry_count));
                task.startup_retry_count = Some(retry_count);
            } else if at_recovery_boundary {
                if completed_tasks.iter().any(|task| task == name) {
                    return Err(IncompleteAttempts.into());
                }
                if fork
                    && graph.nodes[*name]
                        .transitions
                        .iter()
                        .any(|edge| edge.kind() == TransitionKind::Always)
                {
                    return Err(UnsupportedGraph.into());
                }
                if let Some((attempt, result)) = verified_success {
                    if fork {
                        // Importing success on a branch needs a fresh applied
                        // transition and join frontier for the verified result.
                        return Err(UnsupportedGraph.into());
                    }
                    let transitions = &graph.nodes[*name].transitions;
                    let terminal = transitions.is_empty()
                        || Self::terminal_publish_edge(transitions).is_some();
                    if terminal || publishing_transition(transitions).is_some() {
                        verified_startup_task = Some(task.task.clone());
                    }
                    if terminal {
                        selected = Some((task.task.clone(), None, 0));
                    }
                    imported_failure = Some(task.task.clone());
                    task.reused_execution_id = Some(attempt);
                    task.externally_verified = true;
                    task.output_paths = output_paths(&result);
                    prefix_results.insert(task.task.clone(), result);
                    tasks.push(task);
                    continue;
                }
                if nested_workflow {
                    checked_child_binding(conn, latest.id, bound).await?;
                    let proof = Box::pin(Self::prove_history(
                        conn,
                        latest.clone(),
                        evidence,
                        &[],
                        encryption_key,
                        depth + 1,
                    ))
                    .await?;
                    nested_starts.insert(
                        task.task.clone(),
                        NestedRecoveryStart::from_candidate(&proof)?,
                    );
                }
                if fork && selected.is_some() {
                    additional_start_tasks.push(RecoveryStartTask {
                        task: task.task.clone(),
                        predecessor: predecessor.map(str::to_owned),
                        source_attempt: Some(latest.id),
                    });
                } else {
                    if fork {
                        startup_predecessor = predecessor.map(str::to_owned);
                    }
                    selected = Some((task.task.clone(), Some(latest.id), retry_count));
                }
                task.startup_retry_count = Some(retry_count);
            } else {
                unapplied_success = !completed_tasks.iter().any(|completed| completed == name);
                if unapplied_success && (!from_cancellation || fork) {
                    return Err(IncompleteAttempts.into());
                }
                let child_binding = checked_child_binding(conn, latest.id, bound).await?;
                let result = checked_result(conn, latest, &child_binding).await?;
                if let Some(transition) = publishing_transition(&graph.nodes[*name].transitions) {
                    if fork {
                        let (sequence, variables) =
                            checked_fork_checkpoint(conn, latest, transition).await?;
                        if sequence > latest_fork_checkpoint {
                            latest_fork_checkpoint = sequence;
                            prefix_variables = Some(variables);
                        }
                    } else {
                        let successor = dispatches_by_task
                            .get(&transition.do_tasks[0])
                            .copied()
                            .filter(|_| !unapplied_success)
                            .ok_or(UnavailableValues)?;
                        prefix_variables = Some(
                            Self::checked_publish_checkpoint(
                                conn,
                                workflow_id.ok_or(IncompleteAttempts)?,
                                latest.id,
                                successor,
                                transition,
                            )
                            .await?,
                        );
                    }
                }
                task.reused_execution_id = Some(latest.id);
                task.output_paths = output_paths(&result);
                prefix_results.insert(task.task.clone(), result);
            }
            tasks.push(task);
        }
        if !dispatches_by_task.is_empty()
            || !indexed_dispatches.is_empty()
            || !attempts.is_empty()
            || !recorded_outcomes.is_empty()
        {
            return Err(IncompleteAttempts.into());
        }
        if reconciled.len() != submitted.len() || required_reconciliation.len() > MAX_STATEMENTS {
            return Err(InvalidReconciliation.into());
        }
        if selected.is_none() && workflow.is_none() {
            if let Some(previous) = previous.filter(|prior| {
                prior.verified_startup_task.as_deref() == Some(prior.selected.as_str())
            }) {
                selected = Some((previous.selected.clone(), None, 0));
            }
        }
        let (selected, selected_attempt, retry_count) =
            selected.ok_or(if from_cancellation || imported_failure.is_some() {
                NoRemainingTasks
            } else {
                FailureBeforeDispatch
            })?;
        let restarted_approval = approval_restart
            .as_ref()
            .and(approval_boundary.as_ref())
            .map(|boundary| boundary.guarded);
        for attempt in &mut uncertain {
            attempt.will_retry_task = (attempt.task == selected
                && verified_startup_task.as_deref() != Some(selected.as_str())
                && attempt.item_index.is_none_or(|index| {
                    !reused_items.contains_key(&index)
                        && cache_start
                            .as_ref()
                            .is_none_or(|start| !start.reuses_batch(index))
                }))
                || restarted_approval == Some(attempt.task.as_str())
                || additional_start_tasks
                    .iter()
                    .any(|start| start.task == attempt.task);
        }
        if prefix_inquiry.as_ref().is_some_and(|inquiry| {
            !prefix_results.contains_key(&inquiry.task)
                || approval_boundary
                    .as_ref()
                    .is_none_or(|boundary| !prefix_results.contains_key(boundary.creator))
        }) {
            return Err(IncompleteAttempts.into());
        }
        if completed_tasks.len()
            + usize::from(unapplied_success)
            + usize::from(imported_failure.is_some())
            != prefix_results.len() + usize::from(restarted_approval.is_some())
            || failed_tasks.iter().any(|task| {
                task != imported_failure.as_ref().unwrap_or(&selected)
                    && Some(task.as_str()) != restarted_approval
                    && !additional_start_tasks
                        .iter()
                        .any(|start| start.task == *task)
            })
        {
            return Err(IncompleteAttempts.into());
        }
        if let Some(variables) = &prefix_variables {
            if workflow
                .as_ref()
                .is_some_and(|workflow| &workflow.variables != variables)
                || contains_secrets(
                    conn,
                    source.id,
                    crate::secret_values::ENTITY_WORKFLOW_VARIABLES,
                )
                .await?
            {
                return Err(UnavailableValues.into());
            }
        }
        for pin in release_pins.values() {
            let retained: Option<Id> = sqlx::query_scalar(
                "SELECT id FROM pack_release WHERE id=$1 AND digest=$2 AND content_path=$3 FOR SHARE",
            )
            .bind(pin.id).bind(&pin.digest).bind(&pin.content_path)
            .fetch_optional(&mut *conn).await?;
            if retained.is_none() {
                return Err(UnavailableBinding.into());
            }
        }
        let public_context = serde_json::to_value(&prefix_results).map_err(Error::from)?;
        let nested_context = serde_json::to_value(&nested_starts).map_err(Error::from)?;
        check_json(&nested_context, Limits::default(), MAX_CONTEXT_BYTES)
            .map_err(|_| UnavailableValues)?;
        check_json(&public_context, Limits::default(), MAX_CONTEXT_BYTES)
            .map_err(|_| UnavailableValues)?;
        check_json(
            &serde_json::to_value(&prefix_transition_results).map_err(Error::from)?,
            Limits::default(),
            MAX_CONTEXT_BYTES,
        )
        .map_err(|_| UnavailableValues)?;
        check_json(
            &serde_json::to_value(&reused_items).map_err(Error::from)?,
            Limits::default(),
            MAX_CONTEXT_BYTES,
        )
        .map_err(|_| UnavailableValues)?;
        let evidence_digest = crate::value_schema::digest(&json!({
            "root": source.id, "source_status": source.status, "workflow": workflow_id,
            "updated": source.updated, "workflow_updated": workflow.as_ref().map(|workflow| workflow.updated),
            "owner": source.executor,
            "grant_digest": root_selection.as_ref().and_then(|selection| selection.grant_digest.as_ref()),
            "schema_digest": root_selection.as_ref().and_then(|selection| selection.schema_digest.as_ref()),
            "config": source.config, "selected_attempt": selected_attempt, "tasks": tasks,
            "attempts": children.iter().map(|child| (child.id, child.updated, child.status)).collect::<Vec<_>>(),
            "uncertainty": uncertain,
            "reconciled": reconciled,
            "startup_predecessor": startup_predecessor,
            "additional_start_tasks": additional_start_tasks,
            "startup_items": startup_items,
            "reused_items": reused_items,
            "cache_witnesses": cache_witnesses,
            "cache_start": cache_start,
            "queue_source": queue_source,
            "verified_startup_task": verified_startup_task,
            "prefix": public_context,
            "prefix_transition_results": prefix_transition_results,
            "prefix_variables": prefix_variables,
            "prior_evidence": previous.map(|previous| &previous.evidence_digest),
            "rule_origin": rule_origin,
            "recorded_startup": recorded_startup,
            "fired_transitions": fired_transitions,
            "local_dispatch_targets": local_dispatch_targets,
            "approval_restart": approval_restart,
            "approval_release": approval_release,
            "prefix_inquiry": prefix_inquiry,
            "nested_starts": nested_context,
        })).map_err(|_| UnavailableValues)?;
        Ok(RecoveryCandidate {
            source,
            workflow: workflow_id,
            snapshot,
            binding,
            tasks,
            selected,
            selected_attempt,
            retry_count,
            additional_start_tasks,
            startup_items,
            reused_items,
            cache_witnesses,
            cache_start,
            queue_source,
            uncertain,
            evidence_digest,
            prefix_results,
            prefix_transition_results,
            prefix_variables,
            prefix_inquiry,
            rule_origin,
            required_reconciliation,
            reconciled,
            reconciliation_expires_at,
            reconciliation: statements.to_vec(),
            reconciliation_verified_at: verification_time,
            startup_predecessor,
            verified_startup_task,
            recorded_startup,
            fired_transitions,
            pruned_tasks,
            nested_starts,
        })
    }

    pub async fn admit(
        conn: &mut PgConnection,
        candidate: &RecoveryCandidate,
        actor: Id,
        key: Uuid,
        request_digest: &str,
        acknowledgements: &[Id],
    ) -> Result<Execution> {
        Self::admit_with_input_key(
            conn,
            candidate,
            actor,
            key,
            request_digest,
            acknowledgements,
            None,
        )
        .await
    }

    pub async fn admit_with_input_key(
        conn: &mut PgConnection,
        candidate: &RecoveryCandidate,
        actor: Id,
        key: Uuid,
        request_digest: &str,
        acknowledgements: &[Id],
        encryption_key: Option<&str>,
    ) -> Result<Execution> {
        if !candidate.required_reconciliation.is_empty() {
            return Err(Error::PermissionDenied(
                "Verified reconciliation is required".into(),
            ));
        }
        if candidate.required_acknowledgements() != acknowledgements {
            return Err(Error::validation(
                "Acknowledge each uncertain attempt of the tasks being retried",
            ));
        }
        let source = &candidate.source;
        let owner = candidate.owner().ok_or_else(|| {
            Error::PermissionDenied("Recovery execution owner is unavailable".into())
        })?;
        let execution = ExecutionRepository::create_pinned(
            &mut *conn,
            CreateExecutionInput {
                action: source.action,
                action_ref: source.action_ref.clone(),
                executor: source.executor,
                config: candidate
                    .recorded_startup
                    .as_ref()
                    .and(source.config.clone()),
                permission_set_refs: source.permission_set_refs.clone(),
                artifact_retention_policy: source.artifact_retention_policy,
                artifact_retention_limit: source.artifact_retention_limit,
                worker_selector: source.worker_selector.clone(),
                worker_tolerations: source.worker_tolerations.clone(),
                worker_affinity: source.worker_affinity.clone(),
                timeout_seconds: source.timeout_seconds,
                ..Default::default()
            },
            &candidate.snapshot,
        )
        .await?;
        SchemaContractRepository::attach(
            conn,
            BindingOwner::Execution,
            execution.id,
            &candidate.binding,
        )
        .await?;
        let queue_handoff = if let Some(queue) = &candidate.queue_source {
            Some(queue.transfer(conn, source.id, execution.id).await?)
        } else {
            None
        };
        let execution = if candidate.recorded_startup.is_some() {
            let encryption_key = encryption_key.ok_or_else(|| {
                Error::PermissionDenied(
                    "Accepted input validation requires its encryption key".into(),
                )
            })?;
            let queue_dispatch = candidate
                .queue_source
                .as_ref()
                .zip(queue_handoff.as_ref())
                .and_then(|(source, handoff)| source.rebinding(handoff, encryption_key));
            recorded::attach(conn, candidate, &execution, encryption_key, queue_dispatch).await?;
            execution
        } else {
            DelegatedExecutionRepository::select(conn, execution.id, None).await?;
            ExecutionRepository::initialize_config_with_conn(
                conn,
                execution.id,
                None,
                &candidate.snapshot,
                source.config.clone(),
                &[],
            )
            .await?
        };
        let (reused_tasks, reused_attempts): (Vec<&str>, Vec<Id>) = candidate
            .tasks
            .iter()
            .filter_map(|task| task.reused_execution_id.map(|id| (task.task.as_str(), id)))
            .unzip();
        candidate.ensure_cache_start_readable(conn).await?;
        let queue_lease = queue_handoff.map(|handoff| handoff.token);
        sqlx::query(
            "INSERT INTO workflow_recovery
             (source_execution, source_workflow, execution, actor, owner, idempotency_key, request_digest,
              selected_task, selected_attempt, reused_tasks, reused_attempts, acknowledged_attempts, prefix_results, prefix_variables,
              reconciliation, reconciliation_verified_at, startup_predecessor, verified_startup_task, additional_start_tasks, startup_items, prefix_inquiry, reused_items, prefix_transition_results, cache_witnesses, cache_start, queue_source, queue_lease, reused_transition_attempts, nested_starts)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29)",
        )
        .bind(source.id).bind(candidate.workflow).bind(execution.id).bind(actor).bind(owner).bind(key)
        .bind(request_digest).bind(&candidate.selected).bind(candidate.selected_attempt)
        .bind(reused_tasks).bind(reused_attempts).bind(acknowledgements)
        .bind(sqlx::types::Json(&candidate.prefix_results))
        .bind(&candidate.prefix_variables)
        .bind(&candidate.reconciliation)
        .bind(candidate.reconciliation_verified_at)
        .bind(&candidate.startup_predecessor)
        .bind(&candidate.verified_startup_task)
        .bind(sqlx::types::Json(&candidate.additional_start_tasks))
        .bind(&candidate.startup_items)
        .bind(candidate.prefix_inquiry.as_ref().map(sqlx::types::Json))
        .bind(sqlx::types::Json(&candidate.reused_items))
        .bind(sqlx::types::Json(&candidate.prefix_transition_results))
        .bind(sqlx::types::Json(&candidate.cache_witnesses))
        .bind(candidate.cache_start.as_ref().map(sqlx::types::Json))
        .bind(candidate.queue_source.as_ref().map(sqlx::types::Json))
        .bind(queue_lease)
        .bind(sqlx::types::Json(candidate.reused_transition_attempts()))
        .bind(sqlx::types::Json(&candidate.nested_starts))
        .execute(conn).await?;
        Ok(execution)
    }
}

fn is_nested_workflow(execution: &Execution) -> bool {
    execution
        .executable_snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.executable.workflow_definition.is_some())
}

async fn lock_source_workflow(
    conn: &mut PgConnection,
    source: &Execution,
    allow_unstarted_failure: bool,
) -> std::result::Result<Option<WorkflowExecution>, RecoveryProofError> {
    use RecoveryUnavailable::*;
    let from_cancellation = source.status == ExecutionStatus::Cancelled;
    let Some(workflow) =
        WorkflowExecutionRepository::find_by_execution(&mut *conn, source.id).await?
    else {
        return if from_cancellation
            || (allow_unstarted_failure && source.status == ExecutionStatus::Failed)
        {
            Ok(None)
        } else {
            Err(FailureBeforeDispatch.into())
        };
    };
    let workflow = WorkflowExecutionRepository::find_by_id_for_update(conn, workflow.id)
        .await?
        .ok_or(IncompleteAttempts)?;
    if from_cancellation {
        if workflow.status != ExecutionStatus::Cancelled {
            return Err(CancellationBoundaryUnproven.into());
        }
    } else if cancelled(workflow.status) {
        return Err(Cancelled.into());
    } else if workflow.status != ExecutionStatus::Failed {
        return Err(NotFailed.into());
    }
    if workflow.paused || !workflow.current_tasks.is_empty() || !workflow.skipped_tasks.is_empty() {
        return Err(IncompleteAttempts.into());
    }
    Ok(Some(workflow))
}

fn cancelled(status: ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Canceling | ExecutionStatus::Cancelled
    )
}

fn authority_error(error: Error) -> RecoveryProofError {
    match error {
        Error::PermissionDenied(_) | Error::AuthenticationFailed(_) => {
            RecoveryUnavailable::AuthorityUnavailable.into()
        }
        other => other.into(),
    }
}

fn valid_attempt(original: Id, retry: usize, child: &Execution) -> bool {
    let Some(metadata) = child.workflow_task.as_ref() else {
        return false;
    };
    child.retry_count == retry as i32
        && metadata.retry_count == retry as i32
        && if retry == 0 {
            child.id == original && child.original_execution.is_none()
        } else {
            child.original_execution == Some(original)
        }
}

fn recoverable_definition(definition: &WorkflowDefinition, graph: &TaskGraph) -> bool {
    graph.nodes.len() == definition.tasks.len()
        && definition.validate_recovery_policies().is_ok()
        && definition
            .tasks
            .iter()
            .all(|task| task.tasks.is_none() && task.allowed_action_refs.is_empty())
        && definition.vars.values().all(|value| {
            !has_template(value) && !has_artifact_handle(value) && redacted_paths(value).is_empty()
        })
}

fn matches_retained_graph(definition: &TaskGraph, retained: &TaskGraph) -> bool {
    if definition == retained {
        return true;
    }
    let ordered = |graph: &TaskGraph| {
        let mut graph = graph.clone();
        for edge in graph
            .nodes
            .values_mut()
            .flat_map(|node| &mut node.transitions)
        {
            // The old parser's maps did not order distinct keys. Keep the
            // relative order of repeated assignments from separate directives.
            edge.publish
                .sort_by(|left, right| left.name.cmp(&right.name));
        }
        graph
    };
    ordered(definition) == ordered(retained)
}

fn static_action(node: &crate::workflow::graph::TaskNode) -> bool {
    static_target(node)
        && node.when.is_none()
        && node.wait_for.is_none()
        && node.with_items.is_none()
        && node.iterate_cache.is_none()
        && node.batch_size.is_none()
        && node.concurrency.is_none()
}

fn static_target(node: &crate::workflow::graph::TaskNode) -> bool {
    node.task_type == TaskType::Action
        && node
            .action
            .as_ref()
            .is_some_and(|action| !action.contains("{{"))
}

fn linear_graph_tasks_with_initial_dispatch(
    graph: &TaskGraph,
    unstarted_recorded: bool,
) -> Option<Vec<&str>> {
    if graph.nodes.len() > MAX_TASKS
        || graph
            .inbound_edges
            .values()
            .any(|parents| parents.len() > 1)
    {
        return None;
    }
    let [entry] = graph.entry_points.as_slice() else {
        return None;
    };
    let mut current = entry.as_str();
    let mut visited = HashSet::new();
    let mut ordered = Vec::with_capacity(graph.nodes.len());
    loop {
        let node = graph.nodes.get(current)?;
        let static_node = static_target(node)
            && (unstarted_recorded
                || (node.when.is_none()
                    && matches!(
                        node.wait_for,
                        None | Some(crate::workflow::TaskWaitFor::Inquiry(_))
                    )));
        if !visited.insert(current)
            || !static_node
            || node.join.is_some()
            || node.transitions.len() > 1
        {
            return None;
        }
        ordered.push(current);
        let Some(next) = node.transitions.first() else {
            break;
        };
        if WorkflowRecoveryRepository::terminal_publish_edge(&node.transitions).is_some() {
            break;
        }
        if next.kind() != TransitionKind::Succeeded || next.do_tasks.len() != 1 {
            return None;
        }
        current = next.do_tasks.first()?.as_str();
    }
    (ordered.len() == graph.nodes.len()).then_some(ordered)
}

fn fork_graph_tasks(graph: &TaskGraph) -> Option<Vec<&str>> {
    if graph.nodes.len() > MAX_TASKS || graph.entry_points.len() != 1 {
        return None;
    }
    let mut has_fork = false;
    for node in graph.nodes.values() {
        let predecessors = node.inbound_tasks.len();
        if !static_action(node)
            || !supported_join(node.join, predecessors)
            || node.transitions.len() > 1
        {
            return None;
        }
        if let Some(edge) = node.transitions.first() {
            if !matches!(
                edge.kind(),
                TransitionKind::Always | TransitionKind::Succeeded
            ) || edge.do_tasks.is_empty()
                || edge.do_tasks.iter().collect::<HashSet<_>>().len() != edge.do_tasks.len()
                || (!edge.publish.is_empty() && edge.do_tasks.len() != 1)
            {
                return None;
            }
            has_fork |= edge.do_tasks.len() > 1;
        }
    }
    if !has_fork {
        return None;
    }
    ordered_graph_tasks(graph)
}

fn supported_join(join: Option<usize>, predecessors: usize) -> bool {
    if predecessors > 1 {
        join.is_some_and(|count| (1..=predecessors).contains(&count))
    } else {
        join.is_none()
    }
}

fn conditional_graph_tasks(graph: &TaskGraph) -> Option<Vec<&str>> {
    if graph.nodes.len() > MAX_TASKS || graph.entry_points.len() != 1 {
        return None;
    }
    let mut has_condition = false;
    for node in graph.nodes.values() {
        if !static_action(node) || !supported_join(node.join, node.inbound_tasks.len()) {
            return None;
        }
        for edge in &node.transitions {
            let kind = edge.kind();
            let supported_publish = edge.publish.is_empty()
                || (node.transitions.len() == 1
                    && edge.do_tasks.len() == 1
                    && kind == TransitionKind::Succeeded);
            if !supported_publish
                || edge.do_tasks.is_empty()
                || !matches!(
                    kind,
                    TransitionKind::Always | TransitionKind::Succeeded | TransitionKind::Custom
                )
            {
                return None;
            }
            has_condition |= kind == TransitionKind::Custom;
        }
    }
    if !has_condition {
        return None;
    }
    ordered_graph_tasks(graph)
}

fn ordered_graph_tasks(graph: &TaskGraph) -> Option<Vec<&str>> {
    let mut remaining: BTreeMap<_, _> = graph
        .nodes
        .values()
        .map(|node| (node.name.as_str(), node))
        .collect();
    let mut ordered = Vec::with_capacity(remaining.len());
    let mut emitted = HashSet::new();
    while !remaining.is_empty() {
        let ready = remaining
            .iter()
            .find(|(_, node)| {
                node.inbound_tasks
                    .iter()
                    .all(|parent| emitted.contains(parent.as_str()))
            })
            .map(|(&name, _)| name)?;
        remaining.remove(ready);
        emitted.insert(ready);
        ordered.push(ready);
    }
    Some(ordered)
}

async fn checked_fork_checkpoint(
    conn: &mut PgConnection,
    producer: &Execution,
    edge: &GraphTransition,
) -> std::result::Result<(Id, Value), RecoveryProofError> {
    use RecoveryUnavailable::{IncompleteAttempts, UnavailableValues};
    let task = producer.workflow_task.as_ref().ok_or(IncompleteAttempts)?;
    let digest = crate::value_schema::digest(edge).map_err(|_| UnavailableValues)?;
    let (sequence, variables): (Id, Value) = sqlx::query_as(
        "SELECT id, variables FROM workflow_recovery_fork_checkpoint
         WHERE workflow=$1 AND task=$2 AND producer_attempt=$3 AND transition_digest=$4 FOR SHARE",
    )
    .bind(task.workflow_execution)
    .bind(&task.task_name)
    .bind(producer.id)
    .bind(digest)
    .fetch_optional(conn)
    .await?
    .ok_or(UnavailableValues)?;
    if !public_variable_state(&variables) {
        return Err(UnavailableValues.into());
    }
    Ok((sequence, variables))
}

fn publishing_transition(transitions: &[GraphTransition]) -> Option<&GraphTransition> {
    let [edge] = transitions else {
        return None;
    };
    (!edge.publish.is_empty() && edge.do_tasks.len() == 1).then_some(edge)
}

fn public_variable_state(value: &Value) -> bool {
    value.is_object()
        && redacted_paths(value).is_empty()
        && !has_artifact_handle(value)
        && check_json(value, Limits::default(), MAX_CONTEXT_BYTES).is_ok()
}

fn has_template(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("{{"),
        Value::Array(values) => values.iter().any(has_template),
        Value::Object(values) => values.values().any(has_template),
        _ => false,
    }
}

async fn contains_secrets(conn: &mut PgConnection, id: Id, entity: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM execution_secret_value WHERE entity_type=$1 AND entity_id=$2)",
    )
    .bind(entity)
    .bind(id)
    .fetch_one(conn)
    .await?)
}

async fn checked_result(
    conn: &mut PgConnection,
    child: &Execution,
    binding: &ActionSchemaBinding,
) -> std::result::Result<Value, RecoveryProofError> {
    use RecoveryUnavailable::UnavailableValues;
    let result = child
        .result
        .as_ref()
        .filter(|result| result.is_object())
        .ok_or(UnavailableValues)?;
    if !redacted_paths(result).is_empty()
        || contains_secrets(conn, child.id, ENTITY_EXECUTION_RESULT).await?
        || result.get("output_validation_warning").is_some()
    {
        return Err(UnavailableValues.into());
    }
    let empty_output = json!({});
    let data = if is_nested_workflow(child) {
        result
    } else {
        result.get("data").unwrap_or(&empty_output)
    };
    if !checked_bound_output(data, binding) {
        return Err(UnavailableValues.into());
    }
    let projections =
        output_channel_projections(result, child.id).map_err(|_| UnavailableValues)?;
    for (channel, policy) in [
        (OutputChannel::Stdout, binding.output_policy.stdout),
        (
            OutputChannel::Stderr,
            channel_policy(binding.output_policy.stderr),
        ),
        (
            OutputChannel::Error,
            channel_policy(binding.output_policy.error),
        ),
    ] {
        if result
            .get(channel.as_str())
            .is_some_and(|value| !value.is_null())
            && ((policy != StdoutPolicy::Public
                && projections
                    .get(&channel)
                    .map(|projection| projection.policy)
                    != Some(policy))
                || policy == StdoutPolicy::Secret)
        {
            return Err(UnavailableValues.into());
        }
    }
    let public_view = workflow_result_view(result);
    if !redacted_paths(&public_view).is_empty() || has_artifact_handle(&public_view) {
        return Err(UnavailableValues.into());
    }
    Ok(public_view)
}

fn checked_bound_output(data: &Value, binding: &ActionSchemaBinding) -> bool {
    let Some(output) = &binding.output else {
        return true;
    };
    let Ok(contract) = CompiledContract::new(output) else {
        return false;
    };
    let records = if binding.output_format == crate::models::OutputFormat::Jsonl {
        match data.as_array() {
            Some(records) if records.len() <= output.limits.max_literal_checks => {
                records.as_slice()
            }
            _ => return false,
        }
    } else {
        std::slice::from_ref(data)
    };
    records.iter().all(|record| {
        contract.validate(record).is_ok()
            && contract
                .secret_paths(record)
                .is_ok_and(|paths| paths.is_empty())
    })
}

async fn checked_child_binding(
    conn: &mut PgConnection,
    child: Id,
    bound: &super::schema_contract::StaticActionSchemaBinding,
) -> std::result::Result<ActionSchemaBinding, RecoveryProofError> {
    use RecoveryUnavailable::UnavailableBinding;
    let binding = SchemaContractRepository::find(conn, BindingOwner::Execution, child)
        .await?
        .ok_or(UnavailableBinding)?;
    if binding.input != bound.input
        || binding.output != bound.output
        || binding.output_policy != bound.output_policy
        || binding.output_format != bound.output_format
    {
        return Err(UnavailableBinding.into());
    }
    Ok(binding)
}

fn output_paths(result: &Value) -> Vec<String> {
    result
        .as_object()
        .into_iter()
        .flatten()
        .take(32)
        .map(|(key, _)| format!("/{}", key.replace('~', "~0").replace('/', "~1")))
        .collect()
}

fn has_artifact_handle(value: &Value) -> bool {
    match value {
        Value::Array(values) => values.iter().any(has_artifact_handle),
        Value::Object(fields) => {
            ((fields.contains_key("artifact_id") || fields.contains_key("artifact_ref"))
                && (fields.contains_key("artifact_version") || fields.contains_key("version")))
                || fields.values().any(has_artifact_handle)
        }
        _ => false,
    }
}

fn channel_policy(policy: OutputVisibility) -> StdoutPolicy {
    match policy {
        OutputVisibility::Public => StdoutPolicy::Public,
        OutputVisibility::Secret => StdoutPolicy::Secret,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_requires_one_explicit_success_chain() {
        let linear = r#"
version: "1.0.0"
tasks:
  - name: first
    action: test.first
    next:
      - when: "{{ succeeded() }}"
        do: [last]
  - name: last
    action: test.last
"#;
        let chain = |yaml: &str| {
            let definition = crate::workflow::parse_workflow_yaml(yaml).unwrap();
            let graph = TaskGraph::from_workflow(&definition).unwrap();
            assert!(recoverable_definition(&definition, &graph));
            linear_graph_tasks_with_initial_dispatch(&graph, false)
                .map(|tasks| tasks.into_iter().map(str::to_owned).collect::<Vec<_>>())
        };
        assert_eq!(chain(linear), Some(vec!["first".into(), "last".into()]));
        assert_eq!(
            chain(&linear.replace("when: \"{{ succeeded() }}\"", "when: \"{{ failed() }}\"")),
            None
        );
        assert_eq!(
            chain(&linear.replace("- when: \"{{ succeeded() }}\"\n        do:", "- do:")),
            None
        );
        assert_eq!(
            chain(&linear.replace(
                "        do: [last]",
                "        publish: [{saved: true}]\n        do: [last]"
            )),
            Some(vec!["first".into(), "last".into()])
        );
        assert_eq!(
            chain(&linear.replace(
                "    action: test.last",
                "    action: test.last\n    with_items: \"{{ parameters.items }}\""
            )),
            Some(vec!["first".into(), "last".into()])
        );
    }

    #[test]
    fn versioned_artifact_handles_are_distinct_from_public_identifiers() {
        assert!(has_artifact_handle(
            &json!({"data": [{"artifact_id": 7, "artifact_version": 2}]})
        ));
        assert!(!has_artifact_handle(
            &json!({"data": {"record_id": 7, "version": 2}})
        ));
    }
}
