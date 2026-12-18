//! Execution Scheduler - Routes executions to available workers
//!
//! This module is responsible for:
//! - Listening for ExecutionRequested messages
//! - Selecting appropriate workers for executions
//! - Queuing executions to worker-specific queues
//! - Updating execution status to Scheduled
//! - Handling worker unavailability and retries
//! - Detecting workflow actions and orchestrating them via child task executions
//! - Resolving `{{ }}` template expressions in workflow task inputs
//! - Processing `publish` directives from transitions
//! - Expanding `with_items` into parallel child executions

#[path = "scheduler/advance_sources.rs"]
mod advance_sources;
#[path = "scheduler/advancement_failure.rs"]
mod advancement_failure;
#[path = "scheduler/child_input_receipts.rs"]
mod child_input_receipts;
#[path = "scheduler/native_iteration.rs"]
mod native_iteration;
#[path = "scheduler/recovery.rs"]
mod recovery;
use child_input_receipts::{
    PreparedExecutionInputs, PreparedWorkflowInputPublications, TransactionInputReceipts,
    WorkflowPublications,
};

use anyhow::Result;
use attune_common::{
    metadata_cache::MetadataCache,
    models::{
        enums::{
            ExecutionStatus, InquiryStatus, WorkflowCacheIterationState, WorkflowTaskWaitState,
        },
        execution::WorkflowTaskMetadata,
        workflow::{WorkflowDefinition as WorkflowDefinitionModel, WorkflowTaskWaitTarget},
        Action, CacheEntry, CacheGenerationState, Execution, ExecutionExecutableSnapshot,
        OwnerType, Runtime, WorkflowCacheIteration,
    },
    mq::{
        Consumer, ExecutionCompletedPayload, ExecutionRequestedPayload, MessageEnvelope,
        MessageType, MqError, Publisher,
    },
    rbac::{Action as RbacAction, AuthorizationContext, Grant, Resource},
    repositories::{
        action::ActionRepository,
        cache::{
            CacheEntryRepository, CacheGenerationRepository, CacheNamespaceRepository,
            CacheOwnerScope, CacheTransactionMode, MAX_SCAN_MATERIALIZATION_BYTES,
        },
        execution::{CreateExecutionInput, ExecutionRepository, UpdateExecutionInput},
        execution_secret_value::ExecutionSecretValueRepository,
        identity::{IdentityRepository, PermissionSetRepository},
        inquiry::InquiryRepository,
        pack::PackRepository,
        recorded_consumer_observations::{RecordedConsumerIdentity, RecordedRolloutReadiness},
        runtime::{RuntimeRepository, WorkerRepository},
        trigger::SensorRepository,
        work_queue::WorkQueueItemRepository,
        workflow::{
            CreateWorkflowExecutionInput, WorkflowDefinitionRepository, WorkflowExecutionRepository,
        },
        workflow_cache_iteration::{
            CreateWorkflowCacheIterationInput, WorkflowCacheIterationRepository,
        },
        workflow_recovery::WorkflowRecoveryRepository,
        workflow_task_wait::{CreateWorkflowTaskWaitInput, WorkflowTaskWaitRepository},
        FindById, FindByRef, Update,
    },
    runtime_detection::{normalize_runtime_name, runtime_aliases_contain},
    scheduling::{
        parse_worker_affinity, parse_worker_selector, parse_worker_tolerations,
        preferred_affinity_score_all, worker_labels_from_capabilities,
        worker_matches_all_placements, worker_taints_from_capabilities, WorkerPlacement,
    },
    secret_values::{
        prepare_secret_values, redacted_paths, restore_secret_values, JsonPointer, RenderedJson,
        SecretPathSource, SecretSource, SecretValueInput, ENTITY_EXECUTION_CONFIG,
        ENTITY_EXECUTION_RESULT,
    },
    trace_tag::normalize_trace_tag,
    version_matching::matches_constraint,
    workflow::{workflow_result_view, IterateCacheConfig, TaskWaitFor, WorkflowDefinition},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sqlx::{PgConnection, PgPool};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use crate::policy_enforcer::{PolicyEnforcer, SchedulingPolicyOutcome};
use crate::workflow::context::{TaskOutcome, WorkflowContext};
use crate::workflow::graph::{BackoffStrategy, TaskGraph};
use crate::workflow::log::{LogLevel, WorkflowLogger};
use crate::workflow::task_wait::{
    execution_resolution, work_queue_item_resolution, TargetResolution,
};

type RestoredWorkflowVariables = (JsonValue, Vec<(JsonPointer, SecretSource)>);

#[derive(Debug, Clone)]
struct EffectiveWorkerPlacement {
    constraints: Vec<WorkerPlacement>,
}

struct SchedulingRequestContext<'a> {
    round_robin_counter: &'a AtomicUsize,
    artifacts_dir: &'a str,
    encryption_key: Option<&'a str>,
    envelope: &'a MessageEnvelope<ExecutionRequestedPayload>,
    workflow_log_transport: &'a Arc<dyn attune_common::artifact_transport::ArtifactFileTransport>,
    workflow_log_segment_max_bytes: usize,
    workflow_log_flush_interval_ms: u64,
    recorded_identity: Option<&'a RecordedConsumerIdentity>,
}

/// Extract workflow parameters from an execution's `config` field.
///
/// All executions store config in flat format: `{"n": 5, ...}`.
/// The config object itself IS the parameters map.
fn extract_workflow_params(config: &Option<JsonValue>) -> JsonValue {
    match config {
        Some(c) if c.is_object() => c.clone(),
        _ => serde_json::json!({}),
    }
}

fn iteration_items(items: Vec<JsonValue>, batch_size: Option<usize>) -> Vec<JsonValue> {
    match batch_size {
        Some(size) if size > 1 => items
            .chunks(size)
            .map(|chunk| JsonValue::Array(chunk.to_vec()))
            .collect(),
        _ => items,
    }
}

fn cache_entry_item(entry: CacheEntry) -> JsonValue {
    serde_json::json!({
        "external_id": entry.external_id,
        "value": entry.value,
        "source_updated_at": entry.source_updated_at,
        "source_checksum": entry.source_checksum,
        "size_bytes": entry.size_bytes,
    })
}

fn cache_iteration_authorization_context(
    identity_id: i64,
    identity_attributes: JsonValue,
    owner_type: OwnerType,
    owner_ref: Option<&str>,
    namespace: &str,
) -> AuthorizationContext {
    let mut context = AuthorizationContext::new(identity_id);
    if let JsonValue::Object(attributes) = identity_attributes {
        context.identity_attributes = attributes.into_iter().collect();
    }
    context.owner_type = Some(owner_type);
    context.owner_ref = owner_ref.map(str::to_string);
    context.owner_identity_id = (owner_type == OwnerType::Identity).then_some(identity_id);
    context.target_ref = Some(namespace.to_string());
    context
}

fn standard_cache_read_allowed(
    has_standard: bool,
    permitted_owners: impl IntoIterator<Item = (i64, i64)>,
    owner: &CacheOwnerScope,
) -> bool {
    has_standard
        && permitted_owners
            .into_iter()
            .any(|(action, pack)| match owner.owner_type {
                OwnerType::Action => owner.owner_action == Some(action),
                OwnerType::Pack => owner.owner_pack == Some(pack),
                _ => false,
            })
}

fn cache_permission_refs_are_delegated(requested: &[String], delegated: &[String]) -> bool {
    requested
        .iter()
        .all(|reference| delegated.contains(reference))
}

fn cache_generation_is_stale(
    state: CacheGenerationState,
    activated: Option<DateTime<Utc>>,
    freshness_target_seconds: i64,
    now: DateTime<Utc>,
) -> bool {
    if state != CacheGenerationState::Active {
        return true;
    }
    if freshness_target_seconds <= 0 {
        return false;
    }
    activated.is_some_and(|activated| (now - activated).num_seconds() > freshness_target_seconds)
}

fn cache_iteration_item_increment(
    item: &JsonValue,
    current_count: usize,
    batched: bool,
) -> Result<usize> {
    let item_bytes = serde_json::to_vec(item)?.len();
    Ok(item_bytes
        + if batched {
            if current_count == 0 {
                2
            } else {
                1
            }
        } else {
            0
        })
}

fn try_materialize_cache_iteration_entry(
    entries: &mut Vec<JsonValue>,
    cursor: &mut Option<String>,
    materialized_bytes: &mut usize,
    entry: CacheEntry,
    batched: bool,
    max_materialization_bytes: usize,
) -> Result<bool> {
    let external_id = entry.external_id.clone();
    let item = cache_entry_item(entry);
    let increment = cache_iteration_item_increment(&item, entries.len(), batched)?;
    if *materialized_bytes + increment > max_materialization_bytes {
        return Ok(false);
    }
    *materialized_bytes += increment;
    *cursor = Some(external_id);
    entries.push(item);
    Ok(true)
}

/// Apply default values from a workflow's `param_schema` to the provided
/// parameters.
///
/// The param_schema uses the flat format where each key maps to an object
/// that may contain a `"default"` field:
///
/// ```json
/// { "n": { "type": "integer", "default": 10 } }
/// ```
///
/// Any parameter that has a default in the schema but is missing (or `null`)
/// in the supplied `params` will be filled in. Parameters already provided
/// by the caller are never overwritten.
fn apply_param_defaults(params: JsonValue, param_schema: &Option<JsonValue>) -> JsonValue {
    let schema = match param_schema {
        Some(s) if s.is_object() => s,
        _ => return params,
    };

    let mut obj = match params {
        JsonValue::Object(m) => m,
        _ => return params,
    };

    if let Some(schema_obj) = schema.as_object() {
        for (key, prop) in schema_obj {
            // Only fill in missing / null parameters
            let needs_default = matches!(obj.get(key), None | Some(JsonValue::Null));
            if needs_default {
                if let Some(default_val) = prop.get("default") {
                    debug!("Applying default for parameter '{}'", key);
                    obj.insert(key.clone(), default_val.clone());
                }
            }
        }
    }

    JsonValue::Object(obj)
}

async fn workflow_parameters_for_execution<'e, E>(
    executor: E,
    execution_id: i64,
    parameters: JsonValue,
    legacy_schema: &Option<JsonValue>,
) -> Result<JsonValue>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    use attune_common::repositories::schema_contract::{BindingOwner, SchemaContractRepository};
    if let Some(binding) = SchemaContractRepository::find_with_executor(
        executor,
        BindingOwner::Execution,
        execution_id,
    )
    .await?
    {
        validate_bound_workflow_parameters(parameters, &binding)
    } else {
        Ok(apply_param_defaults(parameters, legacy_schema))
    }
}

fn validate_bound_workflow_parameters(
    parameters: JsonValue,
    binding: &attune_common::repositories::schema_contract::ActionSchemaBinding,
) -> Result<JsonValue> {
    // Defaults/rendering were completed before persistence. Rebuilding a
    // workflow validates restored plaintext under the same input contract.
    attune_common::value_schema::CompiledContract::new(&binding.input)?.validate(&parameters)?;
    Ok(parameters)
}

fn workflow_action_ref(template: &str, context: &WorkflowContext) -> Result<String> {
    let rendered = context.render_json_with_sensitivity(&serde_json::json!(template))?;
    if !rendered.secret_paths.is_empty() {
        return Err(anyhow::anyhow!(
            "Workflow action selectors cannot contain secret values"
        ));
    }
    let action_ref = rendered.value.as_str().ok_or_else(|| {
        anyhow::anyhow!("Workflow action template must resolve to a component ref")
    })?;
    attune_common::schema::RefValidator::validate_component_ref(action_ref)?;
    Ok(action_ref.to_owned())
}

/// Evaluate a workflow's `output_map` (if any) against the current
/// `WorkflowContext`, producing a JSON object whose keys are the user-defined
/// output names and whose values are the rendered template results.
///
/// Returns `None` if the definition cannot be parsed or has no `output_map`.
/// Individual render errors are logged and the offending key is omitted.
fn build_output_map_result(
    definition_json: &JsonValue,
    wf_ctx: &WorkflowContext,
) -> Option<RenderedJson> {
    let definition: WorkflowDefinition = match serde_json::from_value(definition_json.clone()) {
        Ok(d) => d,
        Err(e) => {
            warn!(
                "Failed to parse workflow definition for output_map evaluation: {}",
                e
            );
            return None;
        }
    };

    let output_map = definition.output_map.as_ref()?;
    if output_map.is_empty() {
        return None;
    }

    let mut out = serde_json::Map::new();
    let mut sources = Vec::new();
    for (key, expr) in output_map {
        match wf_ctx.render_json_with_sensitivity(&JsonValue::String(expr.clone())) {
            Ok(rendered) => {
                out.insert(key.clone(), rendered.value);
                for mut source in rendered.secret_path_sources {
                    source.path = attune_common::secret_values::pointer_join(
                        &format!("/{}", key.replace('~', "~0").replace('/', "~1")),
                        &source.path,
                    );
                    sources.push(source);
                }
            }
            Err(e) => {
                warn!(
                    "Failed to render output_map[{}] (expr={:?}): {} — omitting key",
                    key, expr, e
                );
            }
        }
    }

    if out.is_empty() {
        None
    } else {
        Some(RenderedJson {
            value: JsonValue::Object(out),
            secret_paths: sources.iter().map(|source| source.path.clone()).collect(),
            sources: sources.iter().map(|source| source.source.clone()).collect(),
            secret_path_sources: sources,
        })
    }
}

/// Build the parent execution `result` payload for a completed workflow.
///
/// On success, if the workflow defined an `output_map`, the rendered outputs
/// become the top-level fields of the result, with `succeeded: true` merged in
/// (only if the user's output_map didn't already define a `succeeded` key). If
/// no output_map is defined, the legacy `{"succeeded": true}` shape is used.
///
/// On failure, returns `{"error": ..., "succeeded": false}`.
fn build_workflow_result_payload(
    success: bool,
    error_message: Option<&str>,
    output_override: Option<JsonValue>,
) -> JsonValue {
    if let Some(marker) = output_override
        .as_ref()
        .filter(|value| attune_common::secret_values::is_redaction_marker(value))
    {
        return marker.clone();
    }
    if !success {
        if let Some(JsonValue::Object(mut result)) = output_override {
            result.insert("succeeded".into(), JsonValue::Bool(false));
            return JsonValue::Object(result);
        }
        return serde_json::json!({
            "error": error_message.unwrap_or("Workflow failed"),
            "succeeded": false,
        });
    }

    match output_override {
        Some(JsonValue::Object(mut map)) => {
            map.entry("succeeded".to_string())
                .or_insert(JsonValue::Bool(true));
            JsonValue::Object(map)
        }
        Some(other) => serde_json::json!({
            "succeeded": true,
            "output": other,
        }),
        None => serde_json::json!({
            "succeeded": true,
        }),
    }
}

async fn prepare_receipted_workflow_output(
    conn: &mut PgConnection,
    plan: &attune_common::repositories::native_transition_materialization::PreparedNativeTransitions,
    output: Option<&attune_common::value_schema::Contract>,
    data: JsonValue,
    key: &str,
) -> Result<(JsonValue, Vec<SecretValueInput>)> {
    let mut result = build_workflow_result_payload(true, None, Some(data));
    if let Some(output) = output {
        let contract = attune_common::value_schema::CompiledContract::new(output)?;
        if let Some(warning) =
            attune_common::output_classification::output_validation_warning(&contract, &result)
        {
            result["output_validation_warning"] = warning;
        }
    }
    // Every authored output leaf has its own exact prepared Value destination,
    // including public literals controlled by conditions. No whole-result union
    // or schema fallback may relabel these field receipts as a root proof.
    let sources = plan.record_output(conn, output, &result, key).await?;
    classify_workflow_result(result, output, &sources)
}

fn prepare_bound_workflow_output(
    output: Option<&attune_common::value_schema::Contract>,
    rendered: RenderedJson,
) -> Result<(JsonValue, Vec<SecretValueInput>)> {
    let result = build_workflow_result_payload(true, None, Some(rendered.value));
    classify_workflow_result(result, output, &rendered.secret_path_sources)
}

/// Output annotations classify fields. Input receipts are retained only as
/// disclosure origins for those exact fields; they never expand classification.
fn classify_workflow_result(
    mut result: JsonValue,
    output: Option<&attune_common::value_schema::Contract>,
    origins: &[SecretPathSource],
) -> Result<(JsonValue, Vec<SecretValueInput>)> {
    let Some(output) = output else {
        return Ok((result, Vec::new()));
    };
    let contract = attune_common::value_schema::CompiledContract::new(output)?;
    if let Some(warning) =
        attune_common::output_classification::output_validation_warning(&contract, &result)
    {
        result["output_validation_warning"] = warning;
    }
    let mut classified = Vec::new();
    for path in contract.secret_paths(&result)? {
        let mut provenance = attune_common::secret_provenance::SecretProvenance::default();
        for source in origins.iter().filter(|source| {
            pointer_covers(&path, &source.path) || pointer_covers(&source.path, &path)
        }) {
            provenance.merge(source.source.provenance());
        }
        if provenance.origins.is_empty() {
            provenance = SecretSource::ParameterSchema { path: path.clone() }.provenance();
        }
        classified.push(SecretPathSource {
            path,
            source: SecretSource::Bound(provenance),
        });
    }
    Ok(attune_common::secret_values::redact_secret_path_sources(
        result,
        &classified,
    ))
}

fn pointer_covers(parent: &str, child: &str) -> bool {
    parent.is_empty()
        || parent == child
        || child
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

/// Generated failure diagnostics use the bound error-channel policy. A schema
/// protected business error already has a structured slot and is not duplicated.
async fn protect_workflow_error_channel(
    conn: &mut PgConnection,
    execution: i64,
    result: &mut JsonValue,
    visibility: attune_common::output_policy::OutputVisibility,
    key: Option<&str>,
) -> Result<()> {
    use attune_common::{
        output_policy::{OutputVisibility, ResolvedOutputPolicy, StdoutPolicy},
        secret_provenance::{SecretOrigin, SecretProvenance},
    };
    if visibility == OutputVisibility::Public {
        return Ok(());
    }
    let Some(error) = result
        .get("error")
        .filter(|value| {
            !value.is_null() && !attune_common::secret_values::is_redaction_marker(value)
        })
        .cloned()
    else {
        return Ok(());
    };
    let mut provenance = SecretProvenance::default();
    for field in ExecutionSecretValueRepository::find_stored_by_entity(
        &mut *conn,
        ENTITY_EXECUTION_CONFIG,
        execution,
    )
    .await?
    {
        provenance.origins.push(SecretOrigin::Entity {
            entity_type: ENTITY_EXECUTION_CONFIG.into(),
            entity_id: execution,
            path: field.json_path,
        });
    }
    provenance.origins.extend(attune_common::repositories::runtime_read::RuntimeReadRepository::references_for_executions(&mut *conn,&[execution]).await?.remove(&execution).unwrap_or_default());
    let classified = attune_common::output_classification::classify_action_output(
        serde_json::json!({"error":error}),
        None,
        attune_common::models::OutputFormat::Json,
        ResolvedOutputPolicy {
            stdout: StdoutPolicy::Public,
            stderr: OutputVisibility::Public,
            error: visibility,
        },
        execution,
        &provenance,
    )?;
    result["error"] = classified.public_result["error"].clone();
    result["output_channels"] = classified.public_result["output_channels"].clone();
    let key =
        key.ok_or_else(|| anyhow::anyhow!("Workflow error channel encryption is unavailable"))?;
    ExecutionSecretValueRepository::replace_entity_with_conn(
        conn,
        attune_common::output_classification::ENTITY_EXECUTION_OUTPUT_CHANNEL,
        execution,
        &prepare_secret_values(classified.channel_secrets, key)?,
    )
    .await?;
    Ok(())
}

fn workflow_result_secret_paths(result: &JsonValue) -> Vec<JsonPointer> {
    let mut paths = redacted_paths(result);
    let alias_paths = paths
        .iter()
        .filter_map(|path| path.strip_prefix("/data"))
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    paths.extend(alias_paths);
    paths.sort();
    paths.dedup();
    paths
}

fn iteration_item_sources(
    sources: &[SecretPathSource],
    index: usize,
    batch_size: Option<usize>,
    array_source: bool,
) -> Vec<SecretPathSource> {
    let size = batch_size.unwrap_or(1).max(1);
    let first = index * size;
    sources
        .iter()
        .filter_map(|source| {
            let mut source = source.clone();
            if !array_source || source.path.is_empty() {
                return Some(source);
            }
            let (position, suffix) = source
                .path
                .strip_prefix('/')?
                .split_once('/')
                .unwrap_or((source.path.strip_prefix('/')?, ""));
            let position = position.parse::<usize>().ok()?;
            if position < first || position >= first + size {
                return None;
            }
            source.path = if batch_size.is_some() {
                format!(
                    "/{}{}",
                    position - first,
                    if suffix.is_empty() {
                        String::new()
                    } else {
                        format!("/{suffix}")
                    }
                )
            } else if suffix.is_empty() {
                String::new()
            } else {
                format!("/{suffix}")
            };
            Some(source)
        })
        .collect()
}

fn reconcile_authoritative_task_statuses<I>(
    completed_tasks: &mut Vec<String>,
    failed_tasks: &mut Vec<String>,
    child_tasks: I,
    aggregate_task: impl Fn(&str) -> bool,
) where
    I: IntoIterator<Item = (String, Option<i32>, ExecutionStatus, Option<String>, i32)>,
{
    #[derive(Default)]
    struct TaskState {
        completed_count: usize,
        failed_count: usize,
        non_terminal_count: usize,
    }

    struct LatestAttempt {
        retry_count: i32,
        status: ExecutionStatus,
    }

    let mut latest_attempts: HashMap<(String, Option<i32>), LatestAttempt> = HashMap::new();
    let mut task_states: HashMap<String, TaskState> = HashMap::new();
    let mut handled_failed_tasks = HashSet::new();

    for (task_name, task_index, status, triggered_by, retry_count) in child_tasks {
        if let Some(triggered_by) = triggered_by {
            handled_failed_tasks.insert(triggered_by);
        }
        if !aggregate_task(&task_name) {
            continue;
        }

        let key = (task_name, task_index);
        let should_replace = latest_attempts
            .get(&key)
            .map(|existing| retry_count >= existing.retry_count)
            .unwrap_or(true);

        if should_replace {
            latest_attempts.insert(
                key,
                LatestAttempt {
                    retry_count,
                    status,
                },
            );
        }
    }

    for ((task_name, _task_index), attempt) in latest_attempts {
        let state = task_states.entry(task_name).or_default();
        match attempt.status {
            ExecutionStatus::Completed => {
                state.completed_count += 1;
            }
            ExecutionStatus::Failed | ExecutionStatus::Timeout => {
                state.failed_count += 1;
            }
            ExecutionStatus::Cancelled | ExecutionStatus::Abandoned => {
                state.failed_count += 1;
            }
            _ => {
                state.non_terminal_count += 1;
            }
        }
    }

    let mut authoritative_completed = HashSet::new();
    let mut authoritative_failed = HashSet::new();

    for (task_name, state) in task_states {
        if state.non_terminal_count > 0 {
            continue;
        }

        if state.failed_count > 0 {
            if handled_failed_tasks.contains(&task_name) {
                authoritative_completed.insert(task_name);
            } else {
                authoritative_failed.insert(task_name);
            }
        } else if state.completed_count > 0 {
            authoritative_completed.insert(task_name);
        }
    }

    completed_tasks.retain(|task_name| {
        !authoritative_completed.contains(task_name) && !authoritative_failed.contains(task_name)
    });
    failed_tasks.retain(|task_name| {
        !authoritative_completed.contains(task_name) && !authoritative_failed.contains(task_name)
    });

    for task_name in authoritative_failed {
        if !failed_tasks.contains(&task_name) {
            failed_tasks.push(task_name);
        }
    }

    for task_name in authoritative_completed {
        if !completed_tasks.contains(&task_name) {
            completed_tasks.push(task_name);
        }
    }
}

/// Payload for execution scheduled messages
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExecutionScheduledPayload {
    execution_id: i64,
    worker_id: i64,
    action_ref: String,
    config: Option<JsonValue>,
    scheduled_attempt_updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recorded_worker_boot: Option<uuid::Uuid>,
    release_id: Option<i64>,
    release_digest: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingExecutionRequested {
    execution_id: i64,
    action_id: i64,
    action_ref: String,
    parent_id: i64,
    enforcement_id: Option<i64>,
    config: Option<JsonValue>,
    release_id: Option<i64>,
    release_digest: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingExecutionCompleted {
    execution_id: i64,
    action_id: i64,
    action_ref: String,
    status: ExecutionStatus,
    result: Option<JsonValue>,
    completed_at: DateTime<Utc>,
}

#[expect(
    clippy::large_enum_variant,
    reason = "Consume one owned native checkpoint proof without changing inline custody across variants"
)]
enum NativeWaitCheckpoint {
    CompletionReplay(attune_common::repositories::native_wait_materialization::PreparedNativeWaitCompletionReplay),
    Delivery(attune_common::repositories::native_wait_materialization::PreparedNativeWait),
    Continuation(
        attune_common::repositories::native_wait_materialization::PreparedNativeWaitContinuation,
    ),
}
impl std::fmt::Debug for NativeWaitCheckpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeWaitCheckpoint")
            .field("workflow", &self.workflow())
            .field("wait", &self.terminal_wait())
            .finish_non_exhaustive()
    }
}
impl NativeWaitCheckpoint {
    async fn prepare(
        conn: &mut PgConnection,
        wait: &attune_common::models::WorkflowTaskWait,
        key: Option<&str>,
    ) -> Result<Option<Self>> {
        use attune_common::repositories::native_wait_materialization::{
            NativeWaitContinuationRepository, NativeWaitMaterializationRepository,
        };
        if let Some(plan) = attune_common::repositories::native_wait_materialization::NativeWaitCompletionReplayRepository::prepare(conn, wait, key).await? {
            return Ok(Some(Self::CompletionReplay(plan)));
        }
        if let Some(plan) = NativeWaitMaterializationRepository::prepare(conn, wait, key).await? {
            return Ok(Some(Self::Delivery(plan)));
        }
        Ok(NativeWaitContinuationRepository::prepare(conn, wait, key)
            .await?
            .map(Self::Continuation))
    }
    fn workflow(&self) -> i64 {
        match self {
            Self::CompletionReplay(plan) => plan.workflow(),
            Self::Delivery(plan) => plan.workflow(),
            Self::Continuation(plan) => plan.workflow(),
        }
    }
    async fn apply(&mut self, conn: &mut PgConnection, key: &str) -> Result<Vec<Execution>> {
        Ok(match self {
            Self::CompletionReplay(plan) => plan.apply(conn, key).await?,
            Self::Delivery(plan) => plan.apply(conn, key).await?.into_iter().collect(),
            Self::Continuation(plan) => plan.apply(conn, key).await?,
        })
    }
    async fn ensure_fresh_on(&self, conn: &mut PgConnection) -> Result<()> {
        match self {
            Self::CompletionReplay(plan) => plan.ensure_fresh_on(conn).await?,
            Self::Delivery(plan) => plan.ensure_fresh_on(conn).await?,
            Self::Continuation(plan) => plan.ensure_fresh_on(conn).await?,
        };
        Ok(())
    }
    fn ensure_fresh(&self) -> Result<()> {
        match self {
            Self::CompletionReplay(plan) => plan.ensure_fresh()?,
            Self::Delivery(plan) => plan.ensure_fresh()?,
            Self::Continuation(plan) => plan.ensure_fresh()?,
        };
        Ok(())
    }
    fn terminal_wait(&self) -> Option<i64> {
        match self {
            Self::CompletionReplay(plan) => Some(plan.wait()),
            Self::Delivery(_) => None,
            Self::Continuation(plan) => Some(plan.wait()),
        }
    }
    fn completions(&self) -> &[Execution] {
        match self {
            Self::CompletionReplay(plan) => plan.completions(),
            Self::Delivery(_) => &[],
            Self::Continuation(plan) => plan.completions(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct WorkflowAdvanceOutcome {
    execution_requests: WorkflowPublications,
    completed_children: Vec<PendingExecutionCompleted>,
    completed_execution: Option<PendingExecutionCompleted>,
}

/// Instance-local observation of the REAL transaction owner, compiled only in
/// tests. It carries no authority and cannot replace the final proof collector.
/// No callback or extra argument exists in the production build.
#[cfg(test)]
#[async_trait::async_trait]
trait WorkflowInputCommitObserver: Send + Sync {
    async fn after_input_mutations(
        &self,
        conn: &mut PgConnection,
        publications: &WorkflowPublications,
    ) -> Result<()>;

    /// Test-only application handoff wait, not a channel/socket/ack barrier.
    /// Existing observers default to no wait. Real per-child and publisher
    /// proof checks remain AFTER this callback and must supply any rejection.
    async fn before_child_publication(&self, _pending: &PendingExecutionRequested) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct TaskWaitPrerequisiteError {
    task_name: String,
    detail: String,
}

impl std::fmt::Display for TaskWaitPrerequisiteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.detail)
    }
}

impl std::error::Error for TaskWaitPrerequisiteError {}

#[derive(Debug, Clone)]
struct RenderedWorkflowTaskInput {
    supplied: JsonValue,
    value: JsonValue,
    secret_inputs: Vec<SecretValueInput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheIterationInitializationFailure {
    LiveNamespace,
    SelectorRendering,
    OwnerResolution,
    NamespaceResolution,
    PermissionResolution,
    NotAuthorized,
    NoActiveGeneration,
    InvalidGeneration,
    GenerationNotReadable,
    StaleGeneration,
}

impl CacheIterationInitializationFailure {
    fn code(self) -> &'static str {
        match self {
            Self::LiveNamespace => "live_namespace_not_iterable",
            Self::SelectorRendering => "selector_rendering",
            Self::OwnerResolution => "owner_resolution",
            Self::NamespaceResolution => "namespace_resolution",
            Self::PermissionResolution => "permission_resolution",
            Self::NotAuthorized => "not_authorized",
            Self::NoActiveGeneration => "no_active_generation",
            Self::InvalidGeneration => "invalid_generation",
            Self::GenerationNotReadable => "generation_not_readable",
            Self::StaleGeneration => "stale_generation",
        }
    }
}

#[derive(Debug)]
enum CacheIterationInitializationError {
    Logical(CacheIterationInitializationFailure),
    Infrastructure(anyhow::Error),
}

impl CacheIterationInitializationError {
    fn infrastructure(error: impl Into<anyhow::Error>) -> Self {
        Self::Infrastructure(error.into())
    }
}

type CacheIterationInitializationResult<T> =
    std::result::Result<T, CacheIterationInitializationError>;

struct InitializedCacheIteration {
    effect_fence: Option<attune_common::repositories::runtime_authority::ApprovalEffectFence>,
    existing: Option<WorkflowCacheIteration>,
    namespace_id: i64,
    generation_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheGenerationSelector {
    Active,
    Explicit(i64),
}

fn parse_cache_generation_selector(
    selector: &str,
) -> std::result::Result<CacheGenerationSelector, CacheIterationInitializationFailure> {
    if selector.eq_ignore_ascii_case("active") {
        Ok(CacheGenerationSelector::Active)
    } else {
        selector
            .parse::<i64>()
            .map(CacheGenerationSelector::Explicit)
            .map_err(|_| CacheIterationInitializationFailure::InvalidGeneration)
    }
}

fn cache_iteration_terminal_result(state: WorkflowCacheIterationState) -> JsonValue {
    serde_json::json!({
        "cache_iteration": {"state": format!("{:?}", state).to_lowercase()}
    })
}

fn cache_iteration_outcome_without_state(status: ExecutionStatus) -> Result<TaskOutcome> {
    if status == ExecutionStatus::Failed {
        Ok(TaskOutcome::Failed)
    } else {
        Err(anyhow::anyhow!(
            "Cache iteration state is missing for a non-failed execution"
        ))
    }
}

/// Execution scheduler that routes executions to workers
pub struct ExecutionScheduler {
    pool: PgPool,
    publisher: Arc<Publisher>,
    consumer: Arc<Consumer>,
    policy_enforcer: Arc<PolicyEnforcer>,
    /// Round-robin counter for distributing executions across workers
    round_robin_counter: AtomicUsize,
    /// Root directory for file-backed artifacts (workflow logs, etc.)
    artifacts_dir: Arc<String>,
    workflow_log_transport: Arc<dyn attune_common::artifact_transport::ArtifactFileTransport>,
    workflow_log_segment_max_bytes: usize,
    workflow_log_flush_interval_ms: u64,
    encryption_key: Option<String>,
    metadata_caches: Arc<SchedulerMetadataCaches>,
    recorded_identity: Option<Arc<RecordedConsumerIdentity>>,
}

/// Default heartbeat interval in seconds (should match worker config default)
const DEFAULT_HEARTBEAT_INTERVAL: u64 = 30;

/// Maximum age multiplier for heartbeat staleness check
/// Workers are considered stale if heartbeat is older than HEARTBEAT_INTERVAL * HEARTBEAT_STALENESS_MULTIPLIER
const HEARTBEAT_STALENESS_MULTIPLIER: u64 = 3;
const SCHEDULING_RECLAIM_GRACE_SECONDS: i64 = 30;
const RUNTIME_VERSIONS_CAPABILITY_KEY: &str = "runtime_versions";
const ACTION_METADATA_CACHE_TTL: Duration = Duration::from_secs(30);
const WORKFLOW_METADATA_CACHE_TTL: Duration = Duration::from_secs(30);
const WORKFLOW_METADATA_CACHE_MAX_ENTRIES: usize = 1024;

#[derive(Debug, Clone)]
struct CachedActionEntry {
    action: Action,
    expires_at: Instant,
}

type ActionIdCache = tokio::sync::RwLock<HashMap<i64, CachedActionEntry>>;
type ActionRefCache = tokio::sync::RwLock<HashMap<String, CachedActionEntry>>;

pub(crate) struct SchedulerMetadataCaches {
    action_by_id: ActionIdCache,
    action_by_ref: ActionRefCache,
    workflow_definition_by_id: MetadataCache<String, WorkflowDefinitionModel>,
}

impl SchedulerMetadataCaches {
    pub(crate) fn new() -> Self {
        Self {
            action_by_id: tokio::sync::RwLock::new(HashMap::new()),
            action_by_ref: tokio::sync::RwLock::new(HashMap::new()),
            workflow_definition_by_id: MetadataCache::new(
                WORKFLOW_METADATA_CACHE_TTL,
                WORKFLOW_METADATA_CACHE_MAX_ENTRIES,
            ),
        }
    }

    pub(crate) async fn invalidate_action(&self, action_id: Option<i64>, action_ref: Option<&str>) {
        if let Some(id) = action_id {
            self.action_by_id.write().await.remove(&id);
        }
        if let Some(r#ref) = action_ref {
            self.action_by_ref.write().await.remove(r#ref);
        }
    }

    async fn cache_action(&self, action: &Action) {
        let entry = CachedActionEntry {
            action: action.clone(),
            expires_at: Instant::now() + ACTION_METADATA_CACHE_TTL,
        };
        self.action_by_id
            .write()
            .await
            .insert(action.id, entry.clone());
        self.action_by_ref
            .write()
            .await
            .insert(action.r#ref.clone(), entry);
    }

    async fn cached_action_by_id(&self, id: i64) -> Option<Action> {
        let mut guard = self.action_by_id.write().await;
        let expired = guard
            .get(&id)
            .is_some_and(|entry| Instant::now() >= entry.expires_at);
        if expired {
            guard.remove(&id);
            return None;
        }
        guard.get(&id).map(|entry| entry.action.clone())
    }

    async fn cached_action_by_ref(&self, action_ref: &str) -> Option<Action> {
        let mut guard = self.action_by_ref.write().await;
        let expired = guard
            .get(action_ref)
            .is_some_and(|entry| Instant::now() >= entry.expires_at);
        if expired {
            guard.remove(action_ref);
            return None;
        }
        guard.get(action_ref).map(|entry| entry.action.clone())
    }

    async fn cache_workflow_definition(&self, workflow_def: &WorkflowDefinitionModel) {
        self.workflow_definition_by_id
            .insert(workflow_def.id.to_string(), workflow_def.clone())
            .await;
    }

    async fn cached_workflow_definition_by_id(
        &self,
        workflow_def_id: i64,
    ) -> Option<WorkflowDefinitionModel> {
        self.workflow_definition_by_id
            .get(&workflow_def_id.to_string())
            .await
    }
}

impl ExecutionScheduler {
    fn workflow_delay_context(execution: &Execution) -> Option<String> {
        execution.workflow_task.as_ref().map(|workflow_task| {
            let triggered_by = workflow_task
                .triggered_by
                .as_deref()
                .map(|task| format!(", triggered by '{}'", task))
                .unwrap_or_default();

            format!(
                "workflow task '{}' (execution {}, workflow_execution {}, action '{}'{})",
                workflow_task.task_name,
                execution.id,
                workflow_task.workflow_execution,
                execution.action_ref,
                triggered_by
            )
        })
    }

    fn retryable_mq_error(error: &anyhow::Error) -> Option<MqError> {
        let mq_error = error.downcast_ref::<MqError>()?;
        Some(match mq_error {
            MqError::Connection(msg) => MqError::Connection(msg.clone()),
            MqError::Channel(msg) => MqError::Channel(msg.clone()),
            MqError::Publish(msg) => MqError::Publish(msg.clone()),
            MqError::Timeout(msg) => MqError::Timeout(msg.clone()),
            MqError::Pool(msg) => MqError::Pool(msg.clone()),
            MqError::Lapin(err) => MqError::Connection(err.to_string()),
            _ => return None,
        })
    }

    /// Create a new execution scheduler
    #[allow(clippy::too_many_arguments)] // Explicit service dependencies keep scheduler ownership clear.
    pub(crate) fn new(
        pool: PgPool,
        publisher: Arc<Publisher>,
        consumer: Arc<Consumer>,
        policy_enforcer: Arc<PolicyEnforcer>,
        artifacts_dir: impl Into<String>,
        encryption_key: Option<String>,
        metadata_caches: Arc<SchedulerMetadataCaches>,
        workflow_log_segment_max_bytes: usize,
        workflow_log_flush_interval_ms: u64,
    ) -> Self {
        let artifacts_dir = artifacts_dir.into();
        let workflow_log_transport = Arc::new(
            attune_common::artifact_transport::VolumeTransport::new(&artifacts_dir),
        );
        Self {
            pool,
            publisher,
            consumer,
            policy_enforcer,
            round_robin_counter: AtomicUsize::new(0),
            artifacts_dir: Arc::new(artifacts_dir),
            workflow_log_transport,
            workflow_log_segment_max_bytes,
            workflow_log_flush_interval_ms,
            encryption_key,
            metadata_caches,
            recorded_identity: None,
        }
    }

    pub(crate) fn with_workflow_log_transport(
        mut self,
        workflow_log_transport: Arc<dyn attune_common::artifact_transport::ArtifactFileTransport>,
    ) -> Self {
        self.workflow_log_transport = workflow_log_transport;
        self
    }

    pub(crate) fn with_recorded_identity(
        mut self,
        identity: Option<Arc<RecordedConsumerIdentity>>,
    ) -> Self {
        self.recorded_identity = identity;
        self
    }

    /// Start processing execution requested messages
    pub async fn start(&self) -> Result<()> {
        info!("Starting execution scheduler");

        let pool = self.pool.clone();
        let publisher = self.publisher.clone();
        let policy_enforcer = self.policy_enforcer.clone();
        let artifacts_dir = self.artifacts_dir.clone();
        let encryption_key = self.encryption_key.clone();
        let recorded_identity = self.recorded_identity.clone();
        let metadata_caches = self.metadata_caches.clone();
        let workflow_log_transport = self.workflow_log_transport.clone();
        let workflow_log_segment_max_bytes = self.workflow_log_segment_max_bytes;
        let workflow_log_flush_interval_ms = self.workflow_log_flush_interval_ms;
        // Share the counter with the handler closure via Arc.
        // We wrap &self's AtomicUsize in a new Arc<AtomicUsize> by copying the
        // current value so the closure is 'static.
        let counter = Arc::new(AtomicUsize::new(
            self.round_robin_counter.load(Ordering::Relaxed),
        ));

        // Use the handler pattern to consume messages
        let consume = self.consumer.consume_with_handler(
            move |envelope: MessageEnvelope<ExecutionRequestedPayload>| {
                let pool = pool.clone();
                let publisher = publisher.clone();
                let policy_enforcer = policy_enforcer.clone();
                let counter = counter.clone();
                let artifacts_dir = artifacts_dir.clone();
                let encryption_key = encryption_key.clone();
                let recorded_identity = recorded_identity.clone();
                let metadata_caches = metadata_caches.clone();
                let workflow_log_transport = workflow_log_transport.clone();

                // Keep native workflow scheduling state off the consumer's
                // stack, including when the broker has not delivered work.
                Box::pin(async move {
                    if let Err(e) = Box::pin(Self::process_execution_requested(
                        &pool,
                        &publisher,
                        &policy_enforcer,
                        &counter,
                        artifacts_dir.as_str(),
                        encryption_key.as_deref(),
                        &workflow_log_transport,
                        workflow_log_segment_max_bytes,
                        workflow_log_flush_interval_ms,
                        &metadata_caches,
                        recorded_identity.as_deref(),
                        &envelope,
                    ))
                    .await
                    {
                        error!("Error scheduling execution: {}", e);
                        // Return error to trigger nack with requeue
                        if let Some(mq_err) = Self::retryable_mq_error(&e) {
                            return Err(mq_err);
                        }
                        return Err(format!("Failed to schedule execution: {}", e).into());
                    }
                    Ok(())
                })
            },
        );
        tokio::select! {
            result = consume => Ok(result?),
            () = self.recover_manager_assignments() => Ok(()),
        }
    }

    async fn recover_manager_assignments(&self) {
        use attune_common::repositories::manager_assignment::{
            ManagerAssignmentRecovery, ManagerAssignmentRepository,
        };
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            for _ in 0..32 {
                match ManagerAssignmentRepository::recover_expired(&self.pool).await {
                    Ok(Some(ManagerAssignmentRecovery::Reschedule(execution))) => {
                        // The original policy slot belongs to this same execution.
                        // A failed or interrupted publish leaves durable Requested
                        // work for the supervisor's normal recovery.
                        if let Err(error) = Self::republish_execution_requested(
                            &self.pool,
                            &self.publisher,
                            execution,
                        )
                        .await
                        {
                            warn!(execution, %error, "Manager offer reschedule deferred");
                        }
                    }
                    Ok(Some(ManagerAssignmentRecovery::Closed)) => {}
                    Ok(None) => break,
                    Err(error) => {
                        warn!(%error, "Manager assignment recovery deferred");
                        break;
                    }
                }
            }
        }
    }

    /// Process an execution requested message
    #[allow(clippy::too_many_arguments)] // Explicit service dependencies keep handler ownership clear.
    async fn process_execution_requested(
        pool: &PgPool,
        publisher: &Publisher,
        policy_enforcer: &PolicyEnforcer,
        round_robin_counter: &AtomicUsize,
        artifacts_dir: &str,
        encryption_key: Option<&str>,
        workflow_log_transport: &Arc<dyn attune_common::artifact_transport::ArtifactFileTransport>,
        workflow_log_segment_max_bytes: usize,
        workflow_log_flush_interval_ms: u64,
        metadata_caches: &SchedulerMetadataCaches,
        recorded_identity: Option<&RecordedConsumerIdentity>,
        envelope: &MessageEnvelope<ExecutionRequestedPayload>,
    ) -> Result<()> {
        debug!(
            "Processing MQ message (type: {:?}, message_id: {}, correlation_id: {}, execution_id: {})",
            envelope.message_type,
            envelope.message_id,
            envelope.correlation_id,
            envelope.payload.execution_id,
        );

        let execution_id = envelope.payload.execution_id;

        info!("Scheduling execution: {}", execution_id);

        // Fetch execution from database
        let execution = match ExecutionRepository::find_by_id(pool, execution_id).await? {
            Some(execution) => execution,
            None => {
                warn!("Execution {} not found during scheduling", execution_id);
                Self::remove_queued_policy_execution(
                    policy_enforcer,
                    pool,
                    publisher,
                    execution_id,
                )
                .await;
                return Ok(());
            }
        };

        if envelope.payload.release_id != execution.pack_release
            || envelope.payload.release_digest != execution.pack_release_digest
        {
            return Err(anyhow::anyhow!(
                "Execution {} release identity in MQ does not match its durable snapshot",
                execution_id
            ));
        }

        if execution.status == ExecutionStatus::Scheduling {
            if let Some(execution) = ExecutionRepository::reclaim_stale_scheduling(
                pool,
                execution_id,
                None,
                Utc::now() - chrono::Duration::seconds(SCHEDULING_RECLAIM_GRACE_SECONDS),
            )
            .await?
            {
                warn!(
                    "Reclaimed stale scheduling claim for execution {} after {}s",
                    execution_id, SCHEDULING_RECLAIM_GRACE_SECONDS
                );
                let request_context = SchedulingRequestContext {
                    round_robin_counter,
                    artifacts_dir,
                    encryption_key,
                    envelope,
                    workflow_log_transport,
                    workflow_log_segment_max_bytes,
                    workflow_log_flush_interval_ms,
                    recorded_identity,
                };
                return Box::pin(Self::process_claimed_execution(
                    pool,
                    publisher,
                    policy_enforcer,
                    &request_context,
                    execution,
                    metadata_caches,
                ))
                .await;
            }

            return Err(MqError::Timeout(format!(
                "Execution {} is already being scheduled; retry later",
                execution_id
            ))
            .into());
        }

        if execution.status != ExecutionStatus::Requested {
            if matches!(
                execution.status,
                ExecutionStatus::Completed
                    | ExecutionStatus::Failed
                    | ExecutionStatus::Cancelled
                    | ExecutionStatus::Timeout
                    | ExecutionStatus::Abandoned
            ) && execution
                .executable_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.executable.workflow_definition.is_some())
            {
                // Recover immediate native completion after a failed post-commit
                // broker publication. The consumer validates current authority
                // and lease generation before applying any result controls.
                let mut connection = pool.acquire().await?;
                let pending =
                    Self::workflow_completion_publication(&mut connection, &execution).await?;
                drop(connection);
                if let Some(pending) = pending {
                    Self::publish_execution_completed_payload(publisher, pending).await?;
                }
            }

            debug!(
                "Skipping execution {} with status {:?}; only Requested executions are schedulable",
                execution_id, execution.status
            );
            Self::remove_queued_policy_execution(policy_enforcer, pool, publisher, execution_id)
                .await;
            return Ok(());
        }

        let request_context = SchedulingRequestContext {
            round_robin_counter,
            artifacts_dir,
            encryption_key,
            envelope,
            workflow_log_transport,
            workflow_log_segment_max_bytes,
            workflow_log_flush_interval_ms,
            recorded_identity,
        };
        let execution =
            match ExecutionRepository::claim_for_scheduling(pool, execution_id, None).await? {
                Some(execution) => execution,
                None => {
                    return Self::handle_failed_scheduling_claim(
                        pool,
                        publisher,
                        policy_enforcer,
                        &request_context,
                        execution_id,
                        metadata_caches,
                    )
                    .await;
                }
            };

        Box::pin(Self::process_claimed_execution(
            pool,
            publisher,
            policy_enforcer,
            &request_context,
            execution,
            metadata_caches,
        ))
        .await
    }

    async fn process_claimed_execution(
        pool: &PgPool,
        publisher: &Publisher,
        policy_enforcer: &PolicyEnforcer,
        request_context: &SchedulingRequestContext<'_>,
        execution: Execution,
        metadata_caches: &SchedulerMetadataCaches,
    ) -> Result<()> {
        let execution_id = execution.id;

        // Fetch action to determine runtime requirements
        let action = Self::get_action_for_execution(pool, metadata_caches, &execution).await?;
        let mut tx = pool.begin().await?;
        let authority = attune_common::repositories::execution_runtime_admission::ExecutionAdmissionRepository::existing_authority(&mut tx,execution.id).await?;
        let recorded = authority == attune_common::repositories::execution_runtime_admission::ExistingExecutionAuthority::Recorded;
        let recorded_evidence = if recorded {
            let evidence = match request_context.recorded_identity {
                Some(identity) => identity.require_current(
                    &mut tx,
                    attune_common::execution_authority::consumer_contract::ConsumerRole::Executor,
                ).await,
                None => Err(attune_common::Error::PermissionDenied(
                    "Recorded scheduling requires coordinated runtime readiness".into(),
                )),
            };
            match evidence {
                Ok(evidence) => Some(evidence),
                Err(error) => {
                    tx.rollback().await?;
                    Self::revert_scheduling_claim(pool, execution_id).await?;
                    return Err(MqError::Timeout(error.to_string()).into());
                }
            }
        } else {
            None
        };
        tx.commit().await?;
        if !recorded && (!action.enabled || action.retired_at.is_some()) {
            Self::fail_unschedulable_execution(
                pool,
                publisher,
                request_context.envelope,
                execution_id,
                action.id,
                &action.r#ref,
                &format!("Action '{}' is disabled", action.r#ref),
            )
            .await?;
            return Ok(());
        }

        // Apply parameter defaults from the action's param_schema.
        // This mirrors what `process_workflow_execution` does for workflows
        // so that non-workflow executions also get missing parameters filled
        // in from the action's declared defaults.
        let binding = attune_common::repositories::schema_contract::SchemaContractRepository::find_with_executor(
            pool, attune_common::repositories::schema_contract::BindingOwner::Execution, execution.id,
        ).await?;
        let execution_config = if binding.is_some() {
            // Stored parameters may contain encrypted markers. Do not traverse
            // or default them again using a current schema.
            execution.config.clone()
        } else {
            let raw_config = execution.config.clone();
            let params = extract_workflow_params(&raw_config);
            let params_with_defaults = apply_param_defaults(params, &action.param_schema);
            // Config is already flat — just use the defaults-applied version
            if params_with_defaults.is_object()
                && !params_with_defaults.as_object().unwrap().is_empty()
            {
                Some(params_with_defaults)
            } else {
                raw_config
            }
        };

        let policy_result = if action.workflow_def.is_some() {
            policy_enforcer
                .enforce_shared_for_workflow(action.id, execution_id, execution_config.as_ref())
                .await
        } else {
            policy_enforcer
                .enforce_for_scheduling(
                    action.id,
                    Some(action.pack),
                    execution_id,
                    execution_config.as_ref(),
                )
                .await
        };
        match policy_result {
            Ok(SchedulingPolicyOutcome::Queued) => {
                if ExecutionRepository::update_if_status(
                    pool,
                    execution_id,
                    ExecutionStatus::Scheduling,
                    UpdateExecutionInput {
                        status: Some(ExecutionStatus::Requested),
                        ..Default::default()
                    },
                )
                .await?
                .is_none()
                {
                    warn!(
                        "Execution {} could not be returned to Requested after queueing",
                        execution_id
                    );
                }
                if let Some(context) = Self::workflow_delay_context(&execution) {
                    warn!(
                        "Delayed {}: worker selection deferred because the execution was queued by scheduling policy",
                        context
                    );
                }
                info!(
                    "Execution {} queued by policy for action {}; deferring worker selection",
                    execution_id, action.id
                );
                return Ok(());
            }
            Ok(SchedulingPolicyOutcome::Ready) => {}
            Err(err) => {
                if Self::is_policy_cancellation_error(&err) {
                    Self::remove_queued_policy_execution(
                        policy_enforcer,
                        pool,
                        publisher,
                        execution_id,
                    )
                    .await;
                    Self::cancel_execution_for_policy_violation(
                        pool,
                        publisher,
                        request_context.envelope,
                        execution_id,
                        action.id,
                        &action.r#ref,
                        &err.to_string(),
                    )
                    .await?;
                    return Ok(());
                }

                if ExecutionRepository::update_if_status(
                    pool,
                    execution_id,
                    ExecutionStatus::Scheduling,
                    UpdateExecutionInput {
                        status: Some(ExecutionStatus::Requested),
                        ..Default::default()
                    },
                )
                .await?
                .is_none()
                {
                    warn!(
                        "Execution {} lost its scheduling claim before policy retry cleanup",
                        execution_id
                    );
                }
                return Err(err);
            }
        }

        // A workflow holds a shared slot only when its own action participates.
        // Child actions use their normal, independent scheduling admissions.
        if action.workflow_def.is_some() {
            let result = Box::pin(Self::process_workflow_execution(
                pool,
                publisher,
                request_context.round_robin_counter,
                request_context.artifacts_dir,
                request_context.workflow_log_transport,
                request_context.workflow_log_segment_max_bytes,
                request_context.workflow_log_flush_interval_ms,
                request_context.encryption_key,
                &execution,
                &action,
                metadata_caches,
            ))
            .await;
            if result.is_err() {
                Self::revert_scheduling_claim(pool, execution_id).await?;
            }
            return result;
        }

        // Regular action: select appropriate worker only after policy
        // readiness is confirmed, so queued executions don't reserve stale
        // workers while they wait.
        let worker = match Box::pin(Self::select_worker_for_action_execution(
            pool,
            &action,
            Some(&execution),
            request_context.round_robin_counter,
            recorded_evidence.as_ref(),
        ))
        .await
        {
            Ok(worker) => worker,
            Err(err) if Self::is_unschedulable_error(&err) => {
                Self::release_acquired_policy_slot(policy_enforcer, pool, publisher, execution_id)
                    .await?;
                Self::fail_unschedulable_execution(
                    pool,
                    publisher,
                    request_context.envelope,
                    execution_id,
                    action.id,
                    &action.r#ref,
                    &err.to_string(),
                )
                .await?;
                return Ok(());
            }
            Err(err) => {
                Self::release_acquired_policy_slot(policy_enforcer, pool, publisher, execution_id)
                    .await?;
                if ExecutionRepository::update_if_status(
                    pool,
                    execution_id,
                    ExecutionStatus::Scheduling,
                    UpdateExecutionInput {
                        status: Some(ExecutionStatus::Requested),
                        ..Default::default()
                    },
                )
                .await?
                .is_none()
                {
                    warn!(
                        "Execution {} lost its scheduling claim before worker-selection retry cleanup",
                        execution_id
                    );
                }
                if let Some(context) = Self::workflow_delay_context(&execution) {
                    warn!(
                        "Delayed {}: transient worker-selection failure left the task waiting to be retried: {}",
                        context, err
                    );
                }
                return Err(err);
            }
        };

        info!(
            "Selected worker {} for execution {}",
            worker.id, execution_id
        );

        // Persist the selected worker so later cancellation requests can be
        // routed to the correct per-worker cancel queue.
        let update = UpdateExecutionInput {
            status: Some(ExecutionStatus::Scheduled),
            worker: Some(worker.id),
            ..Default::default()
        };
        let result = Self::assign_worker_for_dispatch(
            pool,
            execution_id,
            &worker,
            recorded,
            request_context.recorded_identity,
            update,
        )
        .await;
        let (assignment, recorded_worker_boot, via_manager) = match result {
            Ok(assignment) => assignment,
            Err(error) => {
                Self::release_acquired_policy_slot(policy_enforcer, pool, publisher, execution_id)
                    .await?;
                Self::revert_scheduling_claim(pool, execution_id).await?;
                return Err(MqError::Timeout(error.to_string()).into());
            }
        };
        let scheduled_execution = match assignment {
            Some(execution) => execution,
            None => {
                warn!(
                    "Execution {} left Scheduling before worker {} could be assigned",
                    execution_id, worker.id
                );
                Self::release_acquired_policy_slot(policy_enforcer, pool, publisher, execution_id)
                    .await?;
                return Ok(());
            }
        };

        // API-backed assignments are claimable as soon as placement commits.
        if !via_manager {
            if let Err(err) = Self::queue_to_worker(
                publisher,
                &execution_id,
                &worker.id,
                &request_context.envelope.payload.action_ref,
                &execution_config,
                scheduled_execution.updated,
                recorded_worker_boot,
                scheduled_execution.pack_release,
                scheduled_execution.pack_release_digest.clone(),
            )
            .await
            {
                if let Err(revert_err) =
                    Self::revert_scheduled_execution(pool, execution_id, policy_enforcer, publisher)
                        .await
                {
                    warn!(
                    "Failed to revert execution {} back to Requested after worker publish error: {}",
                    execution_id, revert_err
                );
                }
                if let Some(context) = Self::workflow_delay_context(&execution) {
                    warn!(
                    "Delayed {}: failed to publish the execution to a worker queue, the task will remain pending until retried: {}",
                    context, err
                );
                }
                return Err(err);
            }
        }

        info!(
            "Execution {} scheduled to worker {}",
            execution_id,
            scheduled_execution.worker.unwrap_or(worker.id)
        );

        Ok(())
    }

    async fn handle_failed_scheduling_claim(
        pool: &PgPool,
        publisher: &Publisher,
        policy_enforcer: &PolicyEnforcer,
        request_context: &SchedulingRequestContext<'_>,
        execution_id: i64,
        metadata_caches: &SchedulerMetadataCaches,
    ) -> Result<()> {
        let execution = match ExecutionRepository::find_by_id(pool, execution_id).await? {
            Some(execution) => execution,
            None => {
                Self::remove_queued_policy_execution(
                    policy_enforcer,
                    pool,
                    publisher,
                    execution_id,
                )
                .await;
                return Ok(());
            }
        };

        match execution.status {
            ExecutionStatus::Requested => {
                if let Some(context) = Self::workflow_delay_context(&execution) {
                    warn!(
                        "Delayed {}: the scheduler could not immediately acquire the execution claim; retrying later",
                        context
                    );
                }
                Err(MqError::Timeout(format!(
                    "Execution {} changed while claiming; retry later",
                    execution_id
                ))
                .into())
            }
            ExecutionStatus::Scheduling => {
                if let Some(execution) = ExecutionRepository::reclaim_stale_scheduling(
                    pool,
                    execution_id,
                    None,
                    Utc::now() - chrono::Duration::seconds(SCHEDULING_RECLAIM_GRACE_SECONDS),
                )
                .await?
                {
                    warn!(
                        "Recovered stale scheduling claim for execution {} after failed initial claim",
                        execution_id
                    );
                    return Box::pin(Self::process_claimed_execution(
                        pool,
                        publisher,
                        policy_enforcer,
                        request_context,
                        execution,
                        metadata_caches,
                    ))
                    .await;
                }

                if let Some(context) = Self::workflow_delay_context(&execution) {
                    warn!(
                        "Delayed {}: the execution is still being scheduled elsewhere, so this attempt will retry later",
                        context
                    );
                }
                Err(MqError::Timeout(format!(
                    "Execution {} is still being scheduled; retry later",
                    execution_id
                ))
                .into())
            }
            _ => {
                Self::cleanup_unclaimable_execution(policy_enforcer, pool, publisher, execution_id)
                    .await?;
                Ok(())
            }
        }
    }

    // -----------------------------------------------------------------------
    // Workflow orchestration
    // -----------------------------------------------------------------------

    /// Handle a workflow execution by loading its definition, creating a
    /// `workflow_execution` record, and dispatching the entry-point tasks as
    /// child executions that workers *can* handle.
    ///
    /// Orchestration boundaries return boxed futures at construction. Boxing
    /// only at an await site still reserves large constructor temporaries in
    /// the caller's debug poll frame, exhausting the default service stack.
    #[allow(clippy::too_many_arguments)] // Explicit workflow dependencies keep orchestration inputs clear.
    fn process_workflow_execution<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        round_robin_counter: &'a AtomicUsize,
        _artifacts_dir: &'a str,
        _workflow_log_transport: &'a Arc<
            dyn attune_common::artifact_transport::ArtifactFileTransport,
        >,
        workflow_log_segment_max_bytes: usize,
        _workflow_log_flush_interval_ms: u64,
        encryption_key: Option<&'a str>,
        execution: &'a Execution,
        action: &'a Action,
        metadata_caches: &'a SchedulerMetadataCaches,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let workflow_def_id = action
                .workflow_def
                .ok_or_else(|| anyhow::anyhow!("Action '{}' has no workflow_def", action.r#ref))?;

            // Load workflow definition
            let workflow_def = if let Some(snapshot) = execution.executable_snapshot.as_ref() {
                snapshot
                    .executable
                    .workflow_definition
                    .clone()
                    .ok_or_else(|| {
                        anyhow::anyhow!("Pinned workflow definition missing for '{}'", action.r#ref)
                    })?
            } else if let Some(cached) = metadata_caches
                .cached_workflow_definition_by_id(workflow_def_id)
                .await
            {
                cached
            } else {
                let workflow_def = WorkflowDefinitionRepository::find_by_id_including_retired(
                    pool,
                    workflow_def_id,
                )
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Workflow definition {} not found for action '{}'",
                        workflow_def_id,
                        action.r#ref
                    )
                })?;
                metadata_caches
                    .cache_workflow_definition(&workflow_def)
                    .await;
                workflow_def
            };

            // Parse workflow definition JSON into the strongly-typed struct
            let definition: WorkflowDefinition =
                serde_json::from_value(workflow_def.definition.clone()).map_err(|e| {
                    anyhow::anyhow!(
                        "Invalid workflow definition for '{}': {}",
                        workflow_def.r#ref,
                        e
                    )
                })?;

            // Build the task graph to determine entry points and transitions
            let graph = TaskGraph::from_workflow(&definition).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to build task graph for workflow '{}': {}",
                    workflow_def.r#ref,
                    e
                )
            })?;

            let task_graph_json: JsonValue = serde_json::to_value(&graph).unwrap_or_default();

            // Gather initial variables from the definition
            let initial_vars: JsonValue =
                serde_json::to_value(&definition.vars).unwrap_or_else(|_| serde_json::json!({}));

            let mut initialization = pool.begin().await?;
            let recovery =
                WorkflowRecoveryRepository::context(&mut initialization, execution.id).await?;
            let queue_recovery = recovery
                .as_ref()
                .is_some_and(|recovery| recovery.queue_handoff);
            if recovery
                .as_ref()
                .is_some_and(|recovery| recovery.cache_start.is_some())
            {
                CacheEntryRepository::protect_recovery_pin(&mut initialization).await?;
            } else {
                attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                    &mut initialization,
                )
                .await?;
            }
            if queue_recovery
                && !WorkflowRecoveryRepository::queue_start_allowed(
                    &mut initialization,
                    execution.id,
                )
                .await?
            {
                let completion = Self::fail_recovery_with_lost_queue_lease(
                    &mut initialization,
                    execution.id,
                    encryption_key,
                )
                .await?;
                initialization.commit().await?;
                if let Some(completion) = completion {
                    Self::publish_execution_completed_payload(publisher, completion).await?;
                }
                return Ok(());
            }
            let recorded_initialization =
                attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut initialization, execution.id)
                    .await?;
            if let Some(recovery) = recovery {
                if !recorded_initialization {
                    anyhow::ensure!(
                        !queue_recovery,
                        "Queue recovery requires its recorded admission"
                    );
                    return Self::start_recovered_workflow(
                        initialization,
                        publisher,
                        round_robin_counter,
                        workflow_log_segment_max_bytes,
                        encryption_key,
                        execution,
                        workflow_def.id,
                        &graph,
                        task_graph_json,
                        initial_vars,
                        recovery,
                    )
                    .await;
                }
                anyhow::ensure!(
                    recovery.reused_tasks.is_empty()
                        && recovery.prefix_results.is_empty()
                        && recovery.prefix_transition_results.is_empty()
                        && recovery.prefix_variables.is_none()
                        && recovery.prefix_inquiry.is_none()
                        && recovery.verified_startup_task.is_none()
                        && recovery.additional_start_tasks.is_empty()
                        && recovery.startup_items.is_none()
                        && recovery.cache_start.is_none()
                        && graph.entry_points.as_slice() == [recovery.selected_task],
                    "Recorded workflow recovery requires a clean entry boundary"
                );
            }
            let initialization_closure = if recorded_initialization {
                Some(attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture_with_key(&mut initialization,execution.id,&[],encryption_key).await?)
            } else {
                None
            };
            let existing_state =
                WorkflowExecutionRepository::find_by_execution(&mut *initialization, execution.id)
                    .await?;
            if existing_state.as_ref().is_some_and(|state| {
                matches!(
                    state.status,
                    ExecutionStatus::Canceling
                        | ExecutionStatus::Cancelled
                        | ExecutionStatus::Completed
                        | ExecutionStatus::Failed
                        | ExecutionStatus::Timeout
                        | ExecutionStatus::Abandoned
                )
            }) {
                if let Some(closure) = &initialization_closure {
                    closure.ensure_fresh_on(&mut initialization).await?;
                }
                initialization.commit().await?;
                if let Some(closure) = &initialization_closure {
                    closure.ensure_fresh()?;
                }
                return Ok(());
            }
            let prepared_initial = if recorded_initialization && existing_state.is_none() {
                Some(attune_common::repositories::native_workflow_materialization::NativeWorkflowMaterializationRepository::prepare_initial_variables(
                &mut initialization, execution.id,
                encryption_key.ok_or_else(|| anyhow::anyhow!("Workflow receipt encryption is unavailable"))?,
            ).await?)
            } else {
                None
            };
            let mut workflow_execution_result =
                WorkflowExecutionRepository::create_or_get_by_execution_with_conn(
                    &mut initialization,
                    CreateWorkflowExecutionInput {
                        execution: execution.id,
                        workflow_def: workflow_def.id,
                        task_graph: task_graph_json,
                        variables: prepared_initial
                            .as_ref()
                            .map(|prepared| prepared.variables().clone())
                            .unwrap_or(initial_vars),
                        status: ExecutionStatus::Running,
                    },
                )
                .await?;
            if workflow_execution_result.created {
                // Publish actual canonical entry-task state before any child source
                // factory captures its original workflow. Resumes must keep their
                // persisted state rather than resetting to the entry points.
                workflow_execution_result.workflow_execution = WorkflowExecutionRepository::update(
                    &mut *initialization,
                    workflow_execution_result.workflow_execution.id,
                    attune_common::repositories::workflow::UpdateWorkflowExecutionInput {
                        current_tasks: Some(graph.entry_points.clone()),
                        ..Default::default()
                    },
                )
                .await?;
            }
            if let Some(prepared) = &prepared_initial {
                if !workflow_execution_result.created {
                    // Do not commit the loser's proposed receipts or reinterpret
                    // existing variables. Parent protection should serialize this;
                    // any unexpected collision rolls the complete preparation back.
                    return Err(anyhow::anyhow!(
                        "Workflow initialization changed during preparation"
                    ));
                }
                ExecutionSecretValueRepository::replace_entity_with_conn(
                    &mut initialization,
                    attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES,
                    execution.id,
                    prepared.secrets(),
                )
                .await?;
                prepared.ensure_fresh_on(&mut initialization).await?;
            }
            if let Some(closure) = &initialization_closure {
                closure.ensure_fresh_on(&mut initialization).await?;
            }
            if queue_recovery
                && !WorkflowRecoveryRepository::queue_start_allowed(
                    &mut initialization,
                    execution.id,
                )
                .await?
            {
                initialization.rollback().await?;
                return Self::settle_lost_queue_recovery(
                    pool,
                    publisher,
                    execution.id,
                    encryption_key,
                )
                .await;
            }
            initialization.commit().await?;
            if let Some(prepared) = &prepared_initial {
                prepared.ensure_fresh()?;
            }
            if let Some(closure) = &initialization_closure {
                closure.ensure_fresh()?;
            }
            let workflow_execution = workflow_execution_result.workflow_execution;
            let logger = WorkflowLogger::new(workflow_execution.id, workflow_log_segment_max_bytes);

            if workflow_execution_result.created {
                info!(
                    "Created workflow_execution {} for workflow '{}' (parent execution {})",
                    workflow_execution.id, workflow_def.r#ref, execution.id
                );
                logger
                    .info(
                        pool,
                        format!(
                            "Workflow '{}' started (workflow_execution {})",
                            workflow_def.r#ref, workflow_execution.id
                        ),
                    )
                    .await?;
            } else {
                info!(
                "Reusing existing workflow_execution {} for workflow '{}' (parent execution {})",
                workflow_execution.id, workflow_def.r#ref, execution.id
            );
                logger
                    .info(
                        pool,
                        format!(
                            "Workflow '{}' resumed (workflow_execution {})",
                            workflow_def.r#ref, workflow_execution.id
                        ),
                    )
                    .await?;
            }

            if graph.entry_points.is_empty() {
                warn!(
                    "Workflow '{}' has no entry-point tasks, completing immediately",
                    workflow_def.r#ref
                );
                let mut transaction = pool.begin().await?;
                CacheEntryRepository::protect_transaction(
                    &mut transaction,
                    CacheTransactionMode::PinMutation,
                )
                .await?;
                attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                    &mut transaction,
                )
                .await?;
                let empty_output = if let Some(key) = encryption_key {
                    attune_common::repositories::native_transition_materialization::NativeTransitionMaterializationRepository::prepare_empty_workflow_output(
                    &mut transaction, execution.id, key,
                ).await?
                } else {
                    None
                };
                if let Some(plan) = empty_output {
                    // All declaration/source/output authority is already prepared.
                    // Capture and the OUTER workflow locks follow, never precede it.
                    let sources = attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture_workflow_with_key(
                    &mut transaction, execution.id, encryption_key,
                ).await?;
                    let parent = ExecutionRepository::find_by_id(&mut *transaction, execution.id)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("Empty workflow parent disappeared"))?;
                    if !matches!(
                        parent.status,
                        ExecutionStatus::Requested
                            | ExecutionStatus::Scheduling
                            | ExecutionStatus::Scheduled
                            | ExecutionStatus::Running
                    ) {
                        return Err(anyhow::anyhow!(
                            "Empty workflow parent no longer permits completion"
                        ));
                    }
                    sqlx::query("SELECT pg_advisory_xact_lock($1)")
                        .bind(workflow_execution.id)
                        .execute(&mut *transaction)
                        .await?;
                    let current = WorkflowExecutionRepository::find_by_id_for_update(
                        &mut *transaction,
                        workflow_execution.id,
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Empty workflow state disappeared"))?;
                    plan.require_current(&current)?;
                    let binding =
                    attune_common::repositories::schema_contract::SchemaContractRepository::find(
                        &mut transaction,
                        attune_common::repositories::schema_contract::BindingOwner::Execution,
                        execution.id,
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Empty workflow output contract unavailable"))?;
                    let key = encryption_key.ok_or_else(|| {
                        anyhow::anyhow!("Empty workflow output encryption is unavailable")
                    })?;
                    let (output, secrets) = prepare_receipted_workflow_output(
                        &mut transaction,
                        &plan,
                        binding.output.as_ref(),
                        plan.output()
                            .ok_or_else(|| anyhow::anyhow!("Empty workflow output plan is absent"))?
                            .clone(),
                        key,
                    )
                    .await?;
                    let prepared = prepare_secret_values(secrets, key)?;
                    if serde_json::to_vec(&prepared)?.len() > 1024 * 1024 {
                        return Err(anyhow::anyhow!(
                            "Empty workflow output ciphertext exceeds its byte bound"
                        ));
                    }
                    attune_common::repositories::runtime_read::RuntimeReadRepository::close_execution(
                    &mut transaction,
                    execution.id,
                )
                .await?;
                    ExecutionSecretValueRepository::replace_entity_with_conn(
                        &mut transaction,
                        ENTITY_EXECUTION_RESULT,
                        execution.id,
                        &prepared,
                    )
                    .await?;
                    logger
                        .log_with_conn(
                            &mut transaction,
                            LogLevel::Warn,
                            "Workflow has no entry-point tasks; completing immediately",
                        )
                        .await?;
                    let completed = Self::complete_workflow_with_conn(
                        &mut transaction,
                        execution.id,
                        workflow_execution.id,
                        true,
                        None,
                        Some(output),
                        encryption_key,
                    )
                    .await?;
                    let pending =
                        Self::workflow_completion_publication(&mut transaction, &completed).await?;
                    logger
                        .log_with_conn(&mut transaction, LogLevel::Info, "Workflow completed")
                        .await?;
                    logger.seal_with_conn(&mut transaction).await?;
                    plan.ensure_fresh_on(&mut transaction).await?;
                    sources.ensure_fresh_on(&mut transaction).await?;
                    transaction.commit().await?;
                    plan.ensure_fresh()?;
                    sources.ensure_fresh()?;
                    if let Some(pending) = pending {
                        Self::publish_execution_completed_payload(publisher, pending).await?;
                        plan.ensure_fresh()?;
                        sources.ensure_fresh()?;
                    }
                    return Ok(());
                }
                logger
                    .log_with_conn(
                        &mut transaction,
                        crate::workflow::log::LogLevel::Warn,
                        "Workflow has no entry-point tasks; completing immediately",
                    )
                    .await?;
                let completed = Self::complete_workflow_with_conn(
                    &mut transaction,
                    execution.id,
                    workflow_execution.id,
                    true,
                    None,
                    None,
                    encryption_key,
                )
                .await?;
                let pending =
                    Self::workflow_completion_publication(&mut transaction, &completed).await?;
                logger
                    .log_with_conn(
                        &mut transaction,
                        crate::workflow::log::LogLevel::Info,
                        "Workflow completed",
                    )
                    .await?;
                logger.seal_with_conn(&mut transaction).await?;
                transaction.commit().await?;
                if let Some(pending) = pending {
                    Self::publish_execution_completed_payload(publisher, pending).await?;
                }
                return Ok(());
            }

            if !queue_recovery
                && ExecutionRepository::update_if_status(
                    pool,
                    execution.id,
                    ExecutionStatus::Scheduling,
                    UpdateExecutionInput {
                        status: Some(ExecutionStatus::Running),
                        ..Default::default()
                    },
                )
                .await?
                .is_none()
            {
                let current = ExecutionRepository::find_by_id(pool, execution.id).await?;
                if !matches!(
                    current.as_ref().map(|execution| execution.status),
                    Some(
                        ExecutionStatus::Running
                            | ExecutionStatus::Completed
                            | ExecutionStatus::Failed
                    )
                ) {
                    return Err(anyhow::anyhow!(
                        "Workflow parent execution {} left Scheduling before entry dispatch",
                        execution.id
                    ));
                }
            }

            // Ordinary committed-input iteration owns source preparation before the
            // legacy WorkflowContext/config restoration below. In particular, do not
            // rerender authored vars or materialize sibling history for broker retry.
            let mut native_iteration_entries = std::collections::BTreeSet::new();
            for name in &graph.entry_points {
                if let Some(node) = graph.get_task(name) {
                    if node.with_items.is_some()
                        && node.iterate_cache.is_none()
                        && node.wait_for.is_none()
                        && Self::dispatch_native_iteration(
                            pool,
                            publisher,
                            execution,
                            &node.name,
                            None,
                            encryption_key,
                            None,
                        )
                        .await?
                    {
                        native_iteration_entries.insert(name.clone());
                    }
                }
            }
            if native_iteration_entries.len() == graph.entry_points.len() {
                return Ok(());
            }

            // Build initial workflow context from execution parameters and
            // workflow-level vars so that entry-point task inputs are rendered.
            // Apply defaults from the workflow's param_schema for any parameters
            // that were not supplied by the caller.
            let restored_execution_config = Self::restore_secret_entity_from_pool(
                pool,
                encryption_key,
                ENTITY_EXECUTION_CONFIG,
                execution.id,
                execution.config.clone().unwrap_or(JsonValue::Null),
                execution.id,
            )
            .await?;
            let workflow_params = extract_workflow_params(&Some(restored_execution_config));
            let workflow_params = workflow_parameters_for_execution(
                pool,
                execution.id,
                workflow_params,
                &workflow_def.param_schema,
            )
            .await?;
            let mut wf_ctx = WorkflowContext::new(
                workflow_params,
                definition
                    .vars
                    .iter()
                    .map(|(k, v)| {
                        let jv: JsonValue =
                            serde_json::to_value(v).unwrap_or(JsonValue::String(v.to_string()));
                        (k.clone(), jv)
                    })
                    .collect(),
            );
            Self::mark_workflow_parameter_secret_sources(&wf_ctx, execution);
            wf_ctx.set_template_origin("workflow", &execution.action_ref);
            Self::populate_workflow_pack_config(
                &mut *pool.acquire().await?,
                execution,
                &mut wf_ctx,
                encryption_key,
            )
            .await?;

            // For each entry-point task, create a child execution and dispatch it
            for entry_task_name in &graph.entry_points {
                if native_iteration_entries.contains(entry_task_name) {
                    continue;
                }
                if let Some(task_node) = graph.get_task(entry_task_name) {
                    logger
                        .info(
                            pool,
                            format!(
                                "Dispatching entry task '{}' (action '{}')",
                                task_node.name,
                                task_node.action.as_deref().unwrap_or("(none)")
                            ),
                        )
                        .await?;
                    Self::dispatch_or_resume_entry_workflow_task(
                        pool,
                        publisher,
                        round_robin_counter,
                        execution,
                        &workflow_execution.id,
                        task_node,
                        &wf_ctx,
                        encryption_key,
                        None, // entry-point task — no predecessor
                        queue_recovery,
                    )
                    .await?;
                } else {
                    warn!(
                        "Entry-point task '{}' not found in graph for workflow '{}'",
                        entry_task_name, workflow_def.r#ref
                    );
                    logger
                        .warn(
                            pool,
                            format!(
                                "Entry-point task '{}' not found in workflow graph",
                                entry_task_name
                            ),
                        )
                        .await?;
                }
            }

            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_or_resume_entry_workflow_task<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        round_robin_counter: &'a AtomicUsize,
        parent_execution: &'a Execution,
        workflow_execution_id: &'a i64,
        task_node: &'a crate::workflow::graph::TaskNode,
        wf_ctx: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
        triggered_by: Option<&'a str>,
        queue_recovery: bool,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if Self::checkpoint_native_cache(
                pool,
                publisher,
                parent_execution,
                &task_node.name,
                encryption_key,
                None,
            )
            .await?
            {
                return Ok(());
            }
            let existing_children: Vec<(i64, Option<i64>, ExecutionStatus)> = sqlx::query_as(
                "SELECT id, action, status \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND workflow_task->>'task_name' = $2 \
             ORDER BY created ASC",
            )
            .bind(workflow_execution_id.to_string())
            .bind(task_node.name.as_str())
            .fetch_all(pool)
            .await?;

            if existing_children.is_empty() {
                if task_node.wait_for.is_some() {
                    return Self::activate_entry_workflow_task(
                        pool,
                        publisher,
                        round_robin_counter,
                        parent_execution,
                        workflow_execution_id,
                        task_node,
                        wf_ctx,
                        encryption_key,
                        triggered_by,
                    )
                    .await;
                }
                return Self::dispatch_workflow_task(
                    pool,
                    publisher,
                    round_robin_counter,
                    parent_execution,
                    workflow_execution_id,
                    task_node,
                    wf_ctx,
                    encryption_key,
                    triggered_by,
                    queue_recovery,
                )
                .await;
            }

            if task_node.with_items.is_some() || task_node.iterate_cache.is_some() {
                return Self::dispatch_workflow_task(
                    pool,
                    publisher,
                    round_robin_counter,
                    parent_execution,
                    workflow_execution_id,
                    task_node,
                    wf_ctx,
                    encryption_key,
                    triggered_by,
                    false,
                )
                .await;
            }

            for (child_id, action_id, status) in existing_children {
                if status == ExecutionStatus::Requested {
                    let action_id = action_id.ok_or_else(|| {
                        anyhow::anyhow!(
                            "Workflow child execution {} has no action id while resuming task '{}'",
                            child_id,
                            task_node.name
                        )
                    })?;
                    let child = ExecutionRepository::find_by_id(pool, child_id)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("Execution {} not found", child_id))?;

                    Self::publish_execution_requested(
                        pool,
                        publisher,
                        child_id,
                        action_id,
                        &child.action_ref,
                        parent_execution,
                        encryption_key,
                    )
                    .await?;
                }
            }

            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn activate_entry_workflow_task<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        round_robin_counter: &'a AtomicUsize,
        parent_execution: &'a Execution,
        workflow_execution_id: &'a i64,
        task_node: &'a crate::workflow::graph::TaskNode,
        wf_ctx: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
        triggered_by: Option<&'a str>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if task_node.wait_for.is_some()
                && Self::checkpoint_initial_native_wait(
                    pool,
                    publisher,
                    parent_execution,
                    *workflow_execution_id,
                    &task_node.name,
                    encryption_key,
                    triggered_by,
                )
                .await?
            {
                return Ok(());
            }
            // Select the authenticated cache frontier before legacy target locks.
            if Self::checkpoint_native_cache(
                pool,
                publisher,
                parent_execution,
                &task_node.name,
                encryption_key,
                None,
            )
            .await?
            {
                return Ok(());
            }
            let mut transaction = pool.begin().await?;
            CacheEntryRepository::protect_transaction(
                &mut transaction,
                CacheTransactionMode::PinMutation,
            )
            .await?;
            attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                &mut transaction,
            )
            .await?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(*workflow_execution_id)
                .execute(&mut *transaction)
                .await?;
            WorkflowExecutionRepository::find_by_id_for_update(
                &mut *transaction,
                *workflow_execution_id,
            )
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Workflow execution {workflow_execution_id} not found")
            })?;

            let mut pending_messages = WorkflowPublications::default();
            let mut pending_completions = Vec::new();
            let activation = Self::activate_workflow_task_with_conn(
                &mut transaction,
                round_robin_counter,
                parent_execution,
                workflow_execution_id,
                task_node,
                wf_ctx,
                encryption_key,
                triggered_by,
                &mut pending_messages,
                &mut pending_completions,
            )
            .await;
            if let Err(error) = activation {
                let Some(prerequisite_error) = error.downcast_ref::<TaskWaitPrerequisiteError>()
                else {
                    return Err(error);
                };
                let logical_outcome = Self::task_wait_prerequisite_failure_execution(
                    parent_execution,
                    *workflow_execution_id,
                    prerequisite_error,
                    triggered_by.map(str::to_string),
                );
                let outcome = Self::advance_workflow_serialized(
                    &mut transaction,
                    round_robin_counter,
                    encryption_key,
                    &logical_outcome,
                    &SchedulerMetadataCaches::new(),
                )
                .await?;
                pending_messages.extend(outcome.execution_requests);
                pending_completions.extend(outcome.completed_children);
                pending_completions.extend(outcome.completed_execution);
            }
            let outcome = Self::advance_resolved_task_wait_with_conn(
                &mut transaction,
                round_robin_counter,
                encryption_key,
                parent_execution,
                *workflow_execution_id,
                &task_node.name,
                None,
            )
            .await?;
            pending_messages.extend(outcome.execution_requests);
            pending_completions.extend(outcome.completed_children);
            pending_completions.extend(outcome.completed_execution);
            let input_publications = PreparedWorkflowInputPublications::prepare(
                &mut transaction,
                &pending_messages,
                encryption_key,
            )
            .await?;
            input_publications.ensure_fresh_on(&mut transaction).await?;
            transaction.commit().await?;
            input_publications.ensure_fresh()?;

            for pending in pending_messages.into_messages_after_preparation() {
                input_publications.ensure_child_fresh(pending.execution_id)?;
                let execution = pending.execution_id;
                Self::publish_execution_requested_payload_guarded(
                    publisher,
                    pending,
                    input_publications.publication_wait_deadline(execution)?,
                    &|| input_publications.ensure_child_fresh(execution),
                )
                .await?;
            }
            for pending in pending_completions {
                Self::publish_execution_completed_payload(publisher, pending).await?;
            }
            Ok(())
        })
    }

    fn mark_workflow_parameter_secret_sources(wf_ctx: &WorkflowContext, execution: &Execution) {
        let paths = redacted_paths(&execution.config.clone().unwrap_or(JsonValue::Null));
        wf_ctx.mark_secret_pointer_paths("parameters", &paths, |path| {
            SecretSource::WorkflowParameter {
                execution_id: execution.id,
                path: path.clone(),
            }
        });
    }

    fn mark_workflow_task_result_secret_sources(
        wf_ctx: &WorkflowContext,
        child_executions: &[Execution],
        workflow_execution_id: i64,
        iteration_result_source: Option<(&str, Option<i64>)>,
    ) {
        for child in child_executions {
            let Some(workflow_task) = &child.workflow_task else {
                continue;
            };
            if workflow_task.workflow_execution != workflow_execution_id {
                continue;
            }
            if iteration_result_source.is_some_and(|(task, execution)| {
                task == workflow_task.task_name && execution != Some(child.id)
            }) {
                continue;
            }
            let result = child.result.clone().unwrap_or(JsonValue::Null);
            let paths = workflow_result_secret_paths(&result);
            wf_ctx.mark_secret_pointer_paths(
                &format!("task[{}]", serde_json::json!(workflow_task.task_name)),
                &paths,
                |path| SecretSource::ExecutionResult {
                    execution_id: child.id,
                    path: if result
                        .pointer(path)
                        .is_some_and(attune_common::secret_values::is_redaction_marker)
                    {
                        path.clone()
                    } else {
                        format!("/data{path}")
                    },
                },
            );
            wf_ctx.mark_secret_pointer_paths(
                &format!("tasks[{}]", serde_json::json!(workflow_task.task_name)),
                &paths,
                |path| SecretSource::ExecutionResult {
                    execution_id: child.id,
                    path: if result
                        .pointer(path)
                        .is_some_and(attune_common::secret_values::is_redaction_marker)
                    {
                        path.clone()
                    } else {
                        format!("/data{path}")
                    },
                },
            );
        }
    }

    fn render_workflow_task_input(
        parent_execution: &Execution,
        parent_execution_config: &JsonValue,
        task_node: &crate::workflow::graph::TaskNode,
        binding: &attune_common::repositories::schema_contract::ActionSchemaBinding,
        wf_ctx: &WorkflowContext,
        deferred_defaults: bool,
    ) -> Result<RenderedWorkflowTaskInput> {
        let rendered =
            if task_node.input.is_object() && !task_node.input.as_object().unwrap().is_empty() {
                wf_ctx
                    .render_json_with_sensitivity(&task_node.input)
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "Template rendering failed for task '{}': {}",
                            task_node.name,
                            error
                        )
                    })?
            } else {
                RenderedJson::plain(task_node.input.clone())
            };

        let mut secret_path_sources = rendered.secret_path_sources;
        let rendered_value = if rendered.value.is_object()
            && !rendered.value.as_object().unwrap().is_empty()
        {
            rendered.value
        } else {
            for path in redacted_paths(&parent_execution.config.clone().unwrap_or(JsonValue::Null))
            {
                secret_path_sources.push(SecretPathSource {
                    path: path.clone(),
                    source: SecretSource::WorkflowParameter {
                        execution_id: parent_execution.id,
                        path,
                    },
                });
            }
            if parent_execution.config.is_none() && parent_execution_config.is_null() {
                serde_json::json!({})
            } else {
                parent_execution_config.clone()
            }
        };

        let secret_paths = secret_path_sources
            .iter()
            .map(|source| source.path.clone())
            .collect::<Vec<_>>();
        let contract = attune_common::value_schema::CompiledContract::new(&binding.input)?;
        let supplied = rendered_value.clone();
        let rendered_value = if deferred_defaults {
            rendered_value
        } else {
            contract.apply_defaults(&rendered_value)?
        };
        if !deferred_defaults {
            contract.validate(&rendered_value)?;
        }
        attune_common::secret_values::validate_contract_secret_destination_paths(
            &rendered_value,
            &contract,
            &secret_paths,
        )?;
        let (redacted_input, secret_inputs) =
            attune_common::secret_values::merge_contract_secret_redactions(
                rendered_value,
                &secret_path_sources,
                &contract,
            )?;

        Ok(RenderedWorkflowTaskInput {
            supplied,
            value: redacted_input,
            secret_inputs,
        })
    }

    fn persist_execution_config_secrets_with_conn<'a>(
        conn: &'a mut PgConnection,
        encryption_key: Option<&'a str>,
        child_execution_id: i64,
        supplied: &'a JsonValue,
        secret_inputs: Vec<SecretValueInput>,
    ) -> futures::future::BoxFuture<'a, Result<Execution>> {
        Box::pin(async move {
            // Actual outer commit owners reopen canonical retained input proofs
            // after all mutations. No proof or deadline is recreated by this wrapper.
            let prepared = Self::persist_prepared_execution_inputs_with_conn(
                conn,
                encryption_key,
                child_execution_id,
                supplied,
                secret_inputs,
            )
            .await?;
            Ok(prepared.execution)
        })
    }

    fn persist_prepared_execution_inputs_with_conn<'a>(
        conn: &'a mut PgConnection,
        encryption_key: Option<&'a str>,
        child_execution_id: i64,
        supplied: &'a JsonValue,
        secret_inputs: Vec<SecretValueInput>,
    ) -> futures::future::BoxFuture<'a, Result<PreparedExecutionInputs>> {
        Box::pin(async move {
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::existing_authority(conn, child_execution_id).await?;
            let recorded =
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::find(
                conn,
                attune_common::repositories::runtime_authority::RuntimeOwner::Execution(
                    child_execution_id,
                ),
            )
            .await?;
            let generic_fence = if recorded.is_some() {
                Some(attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture(conn, child_execution_id, &[]).await?)
            } else {
                None
            };
            let (initial_config, secret_inputs) = if recorded.is_some() {
                let (config, inputs) = attune_common::repositories::declared_input_materialization::DeclaredInputMaterializationRepository::workflow_child_defaults(conn, child_execution_id, supplied, secret_inputs, encryption_key).await?;
                (Some(config), inputs)
            } else {
                (None, secret_inputs)
            };
            if let Some(closure) = &generic_fence {
                closure.authorize_delivery(conn, &secret_inputs).await?;
            }
            attune_common::repositories::declared_input_materialization::DeclaredInputMaterializationRepository::workflow_deliveries(conn, child_execution_id, &secret_inputs).await?;
            let prepared = if secret_inputs.is_empty() {
                Vec::new()
            } else {
                let encryption_key = encryption_key.ok_or_else(|| {
                    anyhow::anyhow!(
                "Cannot store secret workflow execution parameters without security.encryption_key"
            )
                })?;
                prepare_secret_values(secret_inputs, encryption_key)?
            };
            if let Some(record) = recorded {
                let row = ExecutionRepository::find_by_id(&mut *conn, child_execution_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Child input destination unavailable"))?;
                let snapshot = row
                    .executable_snapshot
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Child executable unavailable"))?;
                let initialized = ExecutionRepository::initialize_config_with_conn(
                    conn,
                    child_execution_id,
                    Some(record.id),
                    snapshot,
                    initial_config,
                    &prepared,
                )
                .await?;
                // Finalize the accepted input in its original creation transaction,
                // after schema, contributors, config and encrypted fields exist.
                // This also validates the exact first-delivery receipt contract.
                let input_receipts = attune_common::repositories::declared_input_materialization::DeclaredInputMaterializationRepository::seal_execution_inputs(
                conn,
                child_execution_id,
                encryption_key.ok_or_else(|| anyhow::anyhow!(
                    "Accepted workflow input receipt encryption is unavailable"
                ))?,
            )
            .await?;
                if let Some(fence) = &generic_fence {
                    fence.ensure_fresh_on(conn).await?;
                }
                return Ok(PreparedExecutionInputs::new(
                    initialized,
                    input_receipts,
                    generic_fence,
                ));
            }
            if !prepared.is_empty() {
                ExecutionSecretValueRepository::upsert_many_with_conn(
                    conn,
                    ENTITY_EXECUTION_CONFIG,
                    child_execution_id,
                    &prepared,
                )
                .await?;
            }
            if let Some(fence) = &generic_fence {
                fence.ensure_fresh_on(conn).await?;
            }
            let execution = ExecutionRepository::find_by_id(&mut *conn, child_execution_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Child input destination unavailable"))?;
            Ok(PreparedExecutionInputs::new(
                execution,
                Vec::new(),
                generic_fence,
            ))
        })
    }

    /// Transaction callers use a concrete PgConnection to avoid higher-ranked
    /// Acquire requirements in Send MQ/spawn futures. The returned future is
    /// heap-owned to bound the orchestration poll frames.
    fn restore_secret_entity<'a>(
        connection: &'a mut PgConnection,
        encryption_key: Option<&'a str>,
        entity_type: &'a str,
        entity_id: i64,
        redacted_value: JsonValue,
        consumer: i64,
    ) -> futures::future::BoxFuture<'a, Result<JsonValue>> {
        Box::pin(async move {
            let mut transaction = sqlx::Connection::begin(connection).await?;
            let closure = if matches!(
                entity_type,
                ENTITY_EXECUTION_CONFIG | ENTITY_EXECUTION_RESULT
            ) {
                if attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut transaction, consumer)
            .await?
            {
                // The root config is already prepared by capture_with_key. Its
                // external sources must remain strict descendants, never the root.
                let sources = if entity_type == ENTITY_EXECUTION_CONFIG && entity_id == consumer {
                    vec![]
                } else {
                    vec![entity_id]
                };
                Some(attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture_with_key(
                    &mut transaction, consumer, &sources, encryption_key,
                ).await?)
            } else {
                None
            }
            } else {
                None
            };
            if let Some(closure) = closure {
                let restored = closure
                    .restore_prepared(
                        &mut transaction,
                        entity_type,
                        entity_id,
                        redacted_value,
                        encryption_key,
                    )
                    .await?;
                closure.ensure_fresh_on(&mut transaction).await?;
                transaction.commit().await?;
                return Ok(restored);
            }
            let (restored, _) = attune_common::repositories::delegated_execution::DelegatedExecutionRepository::restore_workflow_value(
                &mut transaction, consumer, entity_type, entity_id, redacted_value, encryption_key,
            ).await?;
            transaction.commit().await?;
            Ok(restored)
        })
    }

    /// Only standalone scheduler entry points acquire a pooled connection.
    /// Native effect paths must call the concrete-connection helper above.
    fn restore_secret_entity_from_pool<'a>(
        pool: &'a PgPool,
        encryption_key: Option<&'a str>,
        entity_type: &'a str,
        entity_id: i64,
        redacted_value: JsonValue,
        consumer: i64,
    ) -> futures::future::BoxFuture<'a, Result<JsonValue>> {
        Box::pin(async move {
            let mut connection = pool.acquire().await?;
            Self::restore_secret_entity(
                &mut connection,
                encryption_key,
                entity_type,
                entity_id,
                redacted_value,
                consumer,
            )
            .await
        })
    }

    fn restore_workflow_variables<'a>(
        conn: &'a mut PgConnection,
        encryption_key: Option<&'a str>,
        parent: &'a Execution,
        variables: &'a JsonValue,
    ) -> futures::future::BoxFuture<'a, Result<RestoredWorkflowVariables>> {
        Box::pin(async move {
            let prepared =
            if attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(conn, parent.id)
            .await?
            {
                Some(attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture_with_key(
                conn, parent.id, &[], encryption_key,
            ).await?)
            } else {
                None
            };
            let entity_type = attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES;
            let (restored, secrets) = if let Some(prepared) = &prepared {
                let mut secrets = ExecutionSecretValueRepository::find_stored_by_entity(
                    &mut *conn,
                    entity_type,
                    parent.id,
                )
                .await?;
                secrets.retain(|secret| {
                    variables
                        .pointer(&secret.json_path)
                        .is_some_and(attune_common::secret_values::is_redaction_marker)
                });
                if secrets.is_empty() {
                    prepared.ensure_fresh_on(conn).await?;
                    return Ok((variables.clone(), Vec::new()));
                }
                let restored = prepared
                    .restore_prepared(
                        conn,
                        entity_type,
                        parent.id,
                        variables.clone(),
                        encryption_key,
                    )
                    .await?;
                (restored, secrets)
            } else {
                let mut transaction = sqlx::Connection::begin(conn).await?;
                let restored = attune_common::repositories::delegated_execution::DelegatedExecutionRepository::restore_workflow_value(
                    &mut transaction, parent.id, entity_type, parent.id, variables.clone(), encryption_key,
                ).await?;
                transaction.commit().await?;
                restored
            };
            let sources = secrets
                .into_iter()
                .map(|secret| {
                    let provenance = if secret.source_kind == "provenance" {
                        secret
                            .source_ref
                            .as_deref()
                            .and_then(|reference| serde_json::from_str(reference).ok())
                            .unwrap_or_default()
                    } else {
                        attune_common::secret_provenance::SecretProvenance::default()
                    };
                    (secret.json_path, SecretSource::Bound(provenance))
                })
                .collect();
            if let Some(prepared) = &prepared {
                prepared.ensure_fresh_on(conn).await?;
            }
            Ok((restored, sources))
        })
    }

    fn bind_native_workflow_closure<'a>(
        conn: &'a mut PgConnection,
        parent: i64,
        context: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
    ) -> futures::future::BoxFuture<
        'a,
        Result<Option<attune_common::repositories::native_input_origin::NativeInputClosure>>,
    > {
        Box::pin(async move {
            if !attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(conn, parent)
        .await?
        {
            return Ok(None);
        }
            let closure = attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture_workflow_with_key(conn, parent, encryption_key).await?;
            context.bind_native_input_closure(&closure);
            Ok(Some(closure))
        })
    }

    async fn resolve_child_task_input(
        conn: &mut PgConnection,
        parent: &Execution,
        task: &crate::workflow::graph::TaskNode,
        snapshot: &attune_common::models::ExecutionExecutableSnapshot,
        context: &WorkflowContext,
        encryption_key: Option<&str>,
    ) -> Result<(
        attune_common::repositories::schema_contract::ActionSchemaBinding,
        RenderedWorkflowTaskInput,
    )> {
        let binding = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::workflow_schema(
            &mut *conn, parent.id, snapshot,
        ).await?;
        let config = Self::restore_secret_entity(
            &mut *conn,
            encryption_key,
            ENTITY_EXECUTION_CONFIG,
            parent.id,
            parent.config.clone().unwrap_or(JsonValue::Null),
            parent.id,
        )
        .await?;
        // Reuse graph admission on this connection. A queued exclusive cleanup
        // lock can block a second connection's shared lock behind our own lock.
        let context =
            Self::bind_workflow_task_keys(&mut *conn, parent, task, context, encryption_key)
                .await?;
        let rendered = Self::render_workflow_task_input(
            parent,
            &config,
            task,
            &binding,
            &context,
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut *conn, parent.id)
            .await?,
        )?;
        Ok((binding, rendered))
    }

    async fn bind_workflow_task_keys(
        conn: &mut PgConnection,
        parent: &Execution,
        task: &crate::workflow::graph::TaskNode,
        context: &WorkflowContext,
        encryption_key: Option<&str>,
    ) -> Result<WorkflowContext> {
        let mut context = context.clone();
        context.set_template_origin(
            "workflow_task",
            &format!("{}/tasks/{}", parent.action_ref, task.name),
        );
        use attune_common::repositories::{
            declared_input::DeclaredInputRepository,
            declared_input_materialization::DeclaredInputMaterializationRepository,
            execution_admission::ExecutionAdmissionRepository,
        };
        if ExecutionAdmissionRepository::is_recorded(conn, parent.id).await? {
            let native_closure = attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture_workflow(conn, parent.id).await?;
            context.bind_native_input_closure(&native_closure);
            let action_ref = workflow_action_ref(
                task.action
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Authored task action missing"))?,
                &context,
            )?;
            let sites = DeclaredInputMaterializationRepository::workflow_sites(
                conn,
                parent.id,
                &task.name,
                &action_ref,
                &task.input,
            )
            .await?;
            let mut keys = std::collections::BTreeMap::new();
            for (_, site) in sites {
                let permit = DeclaredInputRepository::permit(
                    conn,
                    parent.id,
                    &site.declaration_revision,
                    &site.source_path,
                    &site.expression,
                )
                .await?;
                let expression = JsonValue::String(site.expression);
                if attune_common::template_resolver::references_pack_configuration(&expression) {
                    let (values, revision, paths) =
                        DeclaredInputMaterializationRepository::pack_values(
                            conn,
                            &permit,
                            encryption_key,
                        )
                        .await?;
                    context.set_bound_pack_config(values, revision, &paths);
                }
                let refs = context.referenced_key_refs(&expression)?;
                keys.extend(
                    DeclaredInputMaterializationRepository::keys(
                        conn,
                        &permit,
                        &refs,
                        encryption_key,
                    )
                    .await?,
                );
            }
            if context
                .referenced_key_refs(&task.input)?
                .iter()
                .any(|reference| !keys.contains_key(reference))
            {
                return Err(anyhow::anyhow!(
                    "Task input Key selector has no exact authored declaration"
                ));
            }
            context.set_resolved_keys(keys);
            native_closure.ensure_fresh_on(conn).await?;
            return Ok(context);
        }
        Self::populate_workflow_pack_config(&mut *conn, parent, &mut context, encryption_key)
            .await?;
        let refs = context.referenced_key_refs(&task.input)?;
        if !refs.is_empty() {
            let authorities = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::input_authorities(
                &mut *conn, parent.id, parent.executor).await?;
            let keys = attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::resolve_keys(
                &mut *conn,
                &authorities,
                &refs,
                encryption_key,
            )
            .await?;
            context.set_resolved_keys(keys);
        }
        Ok(context)
    }

    fn populate_workflow_pack_config<'a>(
        conn: &'a mut PgConnection,
        parent: &'a Execution,
        context: &'a mut WorkflowContext,
        encryption_key: Option<&'a str>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if let Some(action) = parent
                .executable_snapshot
                .as_ref()
                .map(|snapshot| &snapshot.executable.action)
            {
                if let Some(pack) = attune_common::repositories::pack::PackRepository::find_by_id(
                    &mut *conn,
                    action.pack,
                )
                .await?
                {
                    let authorities = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::input_authorities(
                    &mut *conn, parent.id, parent.executor).await?;
                    let (values, paths, revision) = attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::pack_template_values(
                    conn, &pack, &authorities, encryption_key).await?;
                    if let Some(revision) = revision {
                        context.set_bound_pack_config(values, revision, &paths);
                    } else {
                        context.set_pack_config(values);
                    }
                }
            }
            Ok(())
        })
    }

    fn workflow_task_permission_set_refs(
        task_node: &crate::workflow::graph::TaskNode,
        task_action: &Action,
        wf_ctx: &WorkflowContext,
    ) -> Result<Vec<String>> {
        let Some(template) = &task_node.permission_set_refs else {
            return Ok(task_action.default_execution_permission_set_refs.clone());
        };

        let rendered = wf_ctx.render_json(template).map_err(|e| {
            anyhow::anyhow!(
                "Failed to render permission_set_refs for workflow task '{}': {}",
                task_node.name,
                e
            )
        })?;

        Self::normalize_workflow_permission_set_refs(&task_node.name, rendered)
    }

    fn normalize_workflow_permission_set_refs(
        task_name: &str,
        value: JsonValue,
    ) -> Result<Vec<String>> {
        let raw_refs: Vec<String> = match value {
            JsonValue::Null => Vec::new(),
            JsonValue::String(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    Vec::new()
                } else {
                    vec![trimmed.to_string()]
                }
            }
            JsonValue::Array(values) => values
                .into_iter()
                .map(|value| match value {
                    JsonValue::String(value) => Ok(value.trim().to_string()),
                    other => Err(anyhow::anyhow!(
                        "permission_set_refs for workflow task '{}' must render to a string or array of strings; found array item {}",
                        task_name,
                        other
                    )),
                })
                .collect::<Result<Vec<_>>>()?,
            other => {
                return Err(anyhow::anyhow!(
                    "permission_set_refs for workflow task '{}' must render to a string or array of strings; found {}",
                    task_name,
                    other
                ));
            }
        };

        let mut seen = HashSet::new();
        Ok(raw_refs
            .into_iter()
            .filter(|value| !value.is_empty())
            .filter(|value| seen.insert(value.clone()))
            .collect())
    }

    /// Resolve a workflow task's timeout to a concrete number of seconds.
    ///
    /// The task's `timeout` may be a literal integer or a template expression
    /// (e.g., `{{ parameters.task_timeout_seconds }}`) that must resolve to an
    /// integer at scheduling time. Returns `None` when the task declares no
    /// timeout.
    fn resolve_workflow_task_timeout(
        task_node: &crate::workflow::graph::TaskNode,
        wf_ctx: &WorkflowContext,
    ) -> Result<Option<i64>> {
        let Some(value) = &task_node.timeout else {
            return Ok(None);
        };

        let rendered = wf_ctx.render_json(value).map_err(|error| {
            anyhow::anyhow!(
                "Failed to render timeout for workflow task '{}': {}",
                task_node.name,
                error
            )
        })?;

        let seconds = match rendered {
            JsonValue::Null => return Ok(None),
            JsonValue::Number(number) => number.as_i64().ok_or_else(|| {
                anyhow::anyhow!(
                    "timeout for workflow task '{}' must resolve to an integer; found {}",
                    task_node.name,
                    number
                )
            })?,
            JsonValue::String(text) => text.trim().parse::<i64>().map_err(|_| {
                anyhow::anyhow!(
                    "timeout for workflow task '{}' must resolve to an integer; found '{}'",
                    task_node.name,
                    text
                )
            })?,
            other => {
                return Err(anyhow::anyhow!(
                    "timeout for workflow task '{}' must resolve to an integer; found {}",
                    task_node.name,
                    other
                ));
            }
        };

        if seconds < 0 {
            return Err(anyhow::anyhow!(
                "timeout for workflow task '{}' must be a non-negative integer; found {}",
                task_node.name,
                seconds
            ));
        }

        Ok(Some(seconds))
    }

    fn render_cache_selector(
        _task_name: &str,
        field: &str,
        template: &str,
        wf_ctx: &WorkflowContext,
    ) -> CacheIterationInitializationResult<String> {
        let rendered = wf_ctx
            .render_json(&JsonValue::String(template.to_string()))
            .map_err(|_| {
                CacheIterationInitializationError::Logical(
                    CacheIterationInitializationFailure::SelectorRendering,
                )
            })?;
        match rendered {
            JsonValue::String(value) if !value.trim().is_empty() => Ok(value.trim().to_string()),
            JsonValue::Number(value) if field == "generation" => Ok(value.to_string()),
            _ => Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::SelectorRendering,
            )),
        }
    }

    async fn resolve_cache_owner_scope(
        conn: &mut PgConnection,
        config: &IterateCacheConfig,
        task_name: &str,
        parent_execution: &Execution,
        wf_ctx: &WorkflowContext,
    ) -> CacheIterationInitializationResult<(CacheOwnerScope, Option<String>)> {
        let default_pack_ref = parent_execution
            .executable_snapshot
            .as_ref()
            .map(|snapshot| snapshot.executable.action.pack_ref.clone())
            .or_else(|| {
                parent_execution
                    .action_ref
                    .split_once('.')
                    .map(|(pack_ref, _)| pack_ref.to_string())
            });
        let owner_type = match config.owner_type.as_deref() {
            Some(template) => {
                let value = Self::render_cache_selector(task_name, "owner_type", template, wf_ctx)?
                    .to_ascii_lowercase();
                serde_json::from_value::<OwnerType>(JsonValue::String(value)).map_err(|_| {
                    CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    )
                })?
            }
            None => OwnerType::Pack,
        };
        let rendered_owner_ref = config
            .owner_ref
            .as_deref()
            .map(|template| Self::render_cache_selector(task_name, "owner_ref", template, wf_ctx))
            .transpose()?;

        let (scope, owner_ref) = match owner_type {
            OwnerType::System => {
                if rendered_owner_ref.is_some() {
                    return Err(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ));
                }
                (CacheOwnerScope::system(), None)
            }
            OwnerType::Identity => {
                if rendered_owner_ref.is_some() {
                    return Err(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ));
                }
                let recorded = if attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(conn, parent_execution.id).await.map_err(CacheIterationInitializationError::infrastructure)? {
                    Some(attune_common::repositories::execution_admission::ExecutionAdmissionRepository::require(conn, attune_common::repositories::runtime_authority::RuntimeOwner::Execution(parent_execution.id)).await.map_err(CacheIterationInitializationError::infrastructure)?)
                } else { None };
                let identity_id = recorded
                    .map(|record| record.authority.owner.sponsor_identity_id)
                    .or(parent_execution.executor)
                    .ok_or(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ))?;
                (CacheOwnerScope::identity(identity_id), None)
            }
            OwnerType::Pack => {
                let reference = rendered_owner_ref.or(default_pack_ref).ok_or(
                    CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ),
                )?;
                let pack = PackRepository::find_by_ref(&mut *conn, &reference)
                    .await
                    .map_err(CacheIterationInitializationError::infrastructure)?
                    .ok_or(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ))?;
                (
                    CacheOwnerScope::pack(pack.id, Some(reference.clone())),
                    Some(reference),
                )
            }
            OwnerType::Action => {
                let reference =
                    rendered_owner_ref.ok_or(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ))?;
                let action = ActionRepository::find_by_ref(&mut *conn, &reference)
                    .await
                    .map_err(CacheIterationInitializationError::infrastructure)?
                    .ok_or(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ))?;
                (
                    CacheOwnerScope::action(action.id, Some(reference.clone())),
                    Some(reference),
                )
            }
            OwnerType::Sensor => {
                let reference =
                    rendered_owner_ref.ok_or(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ))?;
                let sensor = SensorRepository::find_by_ref(&mut *conn, &reference)
                    .await
                    .map_err(CacheIterationInitializationError::infrastructure)?
                    .ok_or(CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::OwnerResolution,
                    ))?;
                (
                    CacheOwnerScope::sensor(sensor.id, Some(reference.clone())),
                    Some(reference),
                )
            }
        };
        Ok((scope, owner_ref))
    }

    async fn authorize_cache_iteration_read(
        conn: &mut PgConnection,
        parent_execution: &Execution,
        task_action: &Action,
        owner: &CacheOwnerScope,
        owner_ref: Option<&str>,
        namespace: &str,
        refs: &[String],
    ) -> CacheIterationInitializationResult<()> {
        let selection = attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate(conn, parent_execution.id).await.map_err(|error| match error {
            attune_common::Error::PermissionDenied(_) | attune_common::Error::AuthenticationFailed(_) => CacheIterationInitializationError::Logical(CacheIterationInitializationFailure::NotAuthorized),
            other => CacheIterationInitializationError::infrastructure(other),
        })?;
        if !cache_permission_refs_are_delegated(refs, &selection.selected_refs) {
            return Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::NotAuthorized,
            ));
        }
        let identity_id = selection
            .owner
            .ok_or(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::NotAuthorized,
            ))?;
        let identity = IdentityRepository::find_by_id_for_share(&mut *conn, identity_id)
            .await
            .map_err(CacheIterationInitializationError::infrastructure)?
            .ok_or(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::NotAuthorized,
            ))?;
        let named_refs = refs
            .iter()
            .filter(|reference| {
                reference.as_str() != attune_common::auth::jwt::STANDARD_EXECUTION_ACCESS_REF
            })
            .cloned()
            .collect::<Vec<_>>();
        let permission_sets = PermissionSetRepository::find_by_refs(&mut *conn, &named_refs)
            .await
            .map_err(CacheIterationInitializationError::infrastructure)?;
        if permission_sets.len() != named_refs.len() {
            return Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::PermissionResolution,
            ));
        }

        let mut grants = Vec::<Grant>::new();
        for permission_set in permission_sets {
            grants.extend(
                serde_json::from_value::<Vec<Grant>>(permission_set.grants).map_err(|_| {
                    CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::PermissionResolution,
                    )
                })?,
            );
        }
        let authority =
            attune_common::delegation::DelegationAuthority::load_for_share(&mut *conn, identity_id)
                .await
                .map_err(|error| match error {
                    attune_common::Error::AuthenticationFailed(_)
                    | attune_common::Error::PermissionDenied(_) => {
                        CacheIterationInitializationError::Logical(
                            CacheIterationInitializationFailure::NotAuthorized,
                        )
                    }
                    other => CacheIterationInitializationError::infrastructure(other),
                })?;
        if !authority.covers(&grants) {
            return Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::NotAuthorized,
            ));
        }
        let context = cache_iteration_authorization_context(
            identity_id,
            identity.attributes,
            owner.owner_type,
            owner_ref,
            namespace,
        );
        let named_allowed = grants
            .iter()
            .any(|grant| grant.allows(Resource::Caches, RbacAction::Read, &context));

        let standard_allowed = standard_cache_read_allowed(
            refs.iter().any(|reference| {
                reference == attune_common::auth::jwt::STANDARD_EXECUTION_ACCESS_REF
            }),
            std::iter::once(task_action)
                .chain(
                    parent_execution
                        .executable_snapshot
                        .as_ref()
                        .map(|snapshot| &snapshot.executable.action),
                )
                .map(|action| (action.id, action.pack)),
            owner,
        );

        if named_allowed || standard_allowed {
            Ok(())
        } else {
            Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::NotAuthorized,
            ))
        }
    }

    fn workflow_task_placement_overrides(
        task_node: &crate::workflow::graph::TaskNode,
        wf_ctx: &WorkflowContext,
    ) -> Result<(Option<JsonValue>, Option<JsonValue>, Option<JsonValue>)> {
        let worker_selector = Self::render_workflow_placement_field(
            task_node,
            wf_ctx,
            "worker_selector",
            task_node.worker_selector.as_ref(),
            parse_worker_selector,
        )?;
        let worker_tolerations = Self::render_workflow_placement_field(
            task_node,
            wf_ctx,
            "worker_tolerations",
            task_node.worker_tolerations.as_ref(),
            parse_worker_tolerations,
        )?;
        let worker_affinity = Self::render_workflow_placement_field(
            task_node,
            wf_ctx,
            "worker_affinity",
            task_node.worker_affinity.as_ref(),
            parse_worker_affinity,
        )?;

        Ok((worker_selector, worker_tolerations, worker_affinity))
    }

    fn workflow_task_trace_tag(
        task_node: &crate::workflow::graph::TaskNode,
        parent_execution: &Execution,
        wf_ctx: &WorkflowContext,
    ) -> Result<Option<String>> {
        let Some(template) = &task_node.trace_tag_template else {
            return Ok(parent_execution.trace_tag.clone());
        };

        let rendered = wf_ctx
            .render_json(&JsonValue::String(template.clone()))
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to render trace_tag_template for workflow task '{}': {}",
                    task_node.name,
                    e
                )
            })?;

        let rendered_string = match rendered {
            JsonValue::Null => String::new(),
            JsonValue::String(value) => value,
            other => other.to_string(),
        };

        if rendered_string.trim().is_empty() {
            return Ok(parent_execution.trace_tag.clone());
        }

        Ok(Some(normalize_trace_tag(&rendered_string)?))
    }

    fn render_workflow_placement_field<T, E>(
        task_node: &crate::workflow::graph::TaskNode,
        wf_ctx: &WorkflowContext,
        field_name: &str,
        template: Option<&JsonValue>,
        validate: impl FnOnce(&JsonValue) -> std::result::Result<T, E>,
    ) -> Result<Option<JsonValue>>
    where
        E: std::fmt::Display,
    {
        let Some(template) = template else {
            return Ok(None);
        };

        let rendered = wf_ctx.render_json(template).map_err(|e| {
            anyhow::anyhow!(
                "Failed to render {} for workflow task '{}': {}",
                field_name,
                task_node.name,
                e
            )
        })?;
        validate(&rendered).map_err(|e| {
            anyhow::anyhow!(
                "Invalid {} for workflow task '{}': {}",
                field_name,
                task_node.name,
                e
            )
        })?;
        Ok(Some(rendered))
    }

    fn same_release_workflow_task_snapshot(
        parent: &Execution,
        action_ref: &str,
    ) -> Option<ExecutionExecutableSnapshot> {
        let parent_snapshot = parent.executable_snapshot.as_ref()?;
        let released = parent_snapshot.pack_executables.get(action_ref)?.clone();
        Some(ExecutionExecutableSnapshot {
            release: released.release,
            executable: released.executable,
            pack_executables: parent_snapshot.pack_executables.clone(),
        })
    }

    async fn workflow_task_snapshot(
        pool: &PgPool,
        parent: &Execution,
        action_ref: &str,
        task: &str,
    ) -> Result<ExecutionExecutableSnapshot> {
        let mut connection = pool.acquire().await?;
        if attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut connection, parent.id)
        .await?
        {
            return attune_common::repositories::execution_admission::ExecutionAdmissionRepository::resolve_workflow_snapshot(&mut connection, parent.id, task, action_ref).await.map_err(Into::into);
        }
        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate(
            &mut connection,
            parent.id,
        )
        .await?;
        drop(connection);

        if let Some(binding) = attune_common::repositories::schema_contract::SchemaContractRepository::find_with_executor(
            pool, attune_common::repositories::schema_contract::BindingOwner::Execution, parent.id,
        ).await? {
            if let Some(selected) = binding.static_actions.get(action_ref) {
                return serde_json::from_value(selected.executable_snapshot.clone()).map_err(Into::into);
            }
        }
        if let Some(snapshot) = Self::same_release_workflow_task_snapshot(parent, action_ref) {
            return Ok(snapshot);
        }
        attune_common::repositories::executable_snapshot::ExecutableSnapshotRepository::resolve_for_action_ref(
            pool,
            action_ref,
        )
        .await
        .map_err(Into::into)
    }

    async fn workflow_task_snapshot_with_conn(
        conn: &mut PgConnection,
        parent: &Execution,
        action_ref: &str,
        task: &str,
    ) -> Result<ExecutionExecutableSnapshot> {
        if attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(conn, parent.id)
        .await?
        {
            return attune_common::repositories::execution_admission::ExecutionAdmissionRepository::resolve_workflow_snapshot(conn, parent.id, task, action_ref).await.map_err(Into::into);
        }

        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate(
            conn, parent.id,
        )
        .await?;
        if let Some(binding) = attune_common::repositories::schema_contract::SchemaContractRepository::find_with_executor(
            &mut *conn, attune_common::repositories::schema_contract::BindingOwner::Execution, parent.id,
        ).await? {
            if let Some(selected) = binding.static_actions.get(action_ref) {
                return serde_json::from_value(selected.executable_snapshot.clone()).map_err(Into::into);
            }
        }
        if WorkflowRecoveryRepository::predecessor(conn, parent.id)
            .await?
            .is_some()
        {
            return Err(attune_common::Error::PermissionDenied(
                "Pinned recovery task binding is unavailable".into(),
            )
            .into());
        }
        if let Some(snapshot) = Self::same_release_workflow_task_snapshot(parent, action_ref) {
            return Ok(snapshot);
        }
        attune_common::repositories::executable_snapshot::ExecutableSnapshotRepository::resolve_for_action_ref(
            &mut *conn,
            action_ref,
        )
        .await
        .map_err(Into::into)
    }

    /// Create a child execution for a single workflow task and dispatch it to
    /// a worker. The child execution references the parent workflow execution
    /// via `workflow_task` metadata.
    ///
    /// `triggered_by` is the name of the predecessor task whose completion
    /// caused this task to be scheduled.  Pass `None` for entry-point tasks
    /// dispatched at workflow start.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_workflow_task<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        _round_robin_counter: &'a AtomicUsize,
        parent_execution: &'a Execution,
        workflow_execution_id: &'a i64,
        task_node: &'a crate::workflow::graph::TaskNode,
        wf_ctx: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
        triggered_by: Option<&'a str>,
        queue_recovery: bool,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if task_node.with_items.is_some()
                && task_node.iterate_cache.is_none()
                && Self::dispatch_native_iteration(
                    pool,
                    publisher,
                    parent_execution,
                    &task_node.name,
                    triggered_by,
                    encryption_key,
                    None,
                )
                .await?
            {
                return Ok(());
            }
            let action_ref: String = match &task_node.action {
                Some(a) => workflow_action_ref(a, wf_ctx)?,
                None => {
                    warn!(
                        "Workflow task '{}' has no action reference, skipping",
                        task_node.name
                    );
                    return Ok(());
                }
            };

            let task_snapshot =
                Self::workflow_task_snapshot(pool, parent_execution, &action_ref, &task_node.name)
                    .await?;
            let task_action = task_snapshot.executable.action.clone();

            if task_node.iterate_cache.is_some() {
                return Self::dispatch_cache_iteration_task(
                    pool,
                    publisher,
                    parent_execution,
                    workflow_execution_id,
                    task_node,
                    &task_action,
                    &task_snapshot,
                    &action_ref,
                    wf_ctx,
                    encryption_key,
                    triggered_by,
                )
                .await;
            }

            // -----------------------------------------------------------------
            // with_items expansion: if the task declares `with_items`, resolve
            // the list expression and create one child execution per item (up
            // to `concurrency` in parallel — though concurrency limiting is
            // left for a future enhancement; we fan out all items now).
            // -----------------------------------------------------------------
            if let Some(ref with_items_expr) = task_node.with_items {
                return Self::dispatch_with_items_task(
                    pool,
                    publisher,
                    parent_execution,
                    workflow_execution_id,
                    task_node,
                    &task_action,
                    &task_snapshot,
                    &action_ref,
                    with_items_expr,
                    wf_ctx,
                    encryption_key,
                    triggered_by,
                )
                .await;
            }

            // -----------------------------------------------------------------
            // Render task input templates through the WorkflowContext
            // -----------------------------------------------------------------
            let mut child_transaction = pool.begin().await?;
            if queue_recovery {
                attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                    &mut child_transaction,
                )
                .await?;
                if !WorkflowRecoveryRepository::queue_start_allowed(
                    &mut child_transaction,
                    parent_execution.id,
                )
                .await?
                {
                    let completion = Self::fail_recovery_with_lost_queue_lease(
                        &mut child_transaction,
                        parent_execution.id,
                        encryption_key,
                    )
                    .await?;
                    child_transaction.commit().await?;
                    if let Some(completion) = completion {
                        Self::publish_execution_completed_payload(publisher, completion).await?;
                    }
                    return Ok(());
                }
                // Keep Scheduling recoverable until the first child commits.
                WorkflowExecutionRepository::find_by_id_for_update(
                    &mut *child_transaction,
                    *workflow_execution_id,
                )
                .await?
                .ok_or_else(|| anyhow::anyhow!("Queue recovery workflow state disappeared"))?;
                if ExecutionRepository::update_if_status(
                    &mut *child_transaction,
                    parent_execution.id,
                    ExecutionStatus::Scheduling,
                    UpdateExecutionInput {
                        status: Some(ExecutionStatus::Running),
                        ..Default::default()
                    },
                )
                .await?
                .is_none()
                {
                    return Ok(());
                }
            }
            let (child_binding, rendered_input) = Self::resolve_child_task_input(
                &mut child_transaction,
                parent_execution,
                task_node,
                &task_snapshot,
                wf_ctx,
                encryption_key,
            )
            .await?;
            let task_config = if rendered_input.value.is_object()
                && !rendered_input.value.as_object().unwrap().is_empty()
            {
                Some(rendered_input.value.clone())
            } else {
                parent_execution.config.clone()
            };

            let permission_set_refs =
                Self::workflow_task_permission_set_refs(task_node, &task_action, wf_ctx)?;
            let (worker_selector, worker_tolerations, worker_affinity) =
                Self::workflow_task_placement_overrides(task_node, wf_ctx)?;
            let task_timeout_seconds = Self::resolve_workflow_task_timeout(task_node, wf_ctx)?;

            // Build workflow task metadata
            let workflow_task = WorkflowTaskMetadata {
                workflow_execution: *workflow_execution_id,
                task_name: task_node.name.clone(),
                triggered_by: triggered_by.map(String::from),
                task_index: None,
                task_batch: None,
                retry_count: 0,
                max_retries: task_node
                    .retry
                    .as_ref()
                    .map(|r| r.count as i32)
                    .unwrap_or(0),
                next_retry_at: None,
                timeout_seconds: task_timeout_seconds.map(|seconds| seconds as i32),
                timed_out: false,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            };

            // Create child execution record, or reuse an existing one if another
            // scheduler/advance path already dispatched this workflow task.
            let child_execution_result =
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::create_workflow_task_if_absent_pinned_with_conn(
                &mut child_transaction,
                CreateExecutionInput {
                    action: Some(task_action.id),
                    action_ref: action_ref.clone(),
                    config: task_config,
                    env_vars: parent_execution.env_vars.clone(),
                    parent: Some(parent_execution.id),
                    enforcement: parent_execution.enforcement,
                    executor: parent_execution.executor,
                    permission_set_refs,
                    artifact_retention_policy: parent_execution
                        .artifact_retention_policy
                        .or(task_action.artifact_retention_policy),
                    artifact_retention_limit: parent_execution
                        .artifact_retention_limit
                        .or(task_action.artifact_retention_limit),
                    worker_selector,
                    worker_tolerations,
                    worker_affinity,
                    worker: None,
                    status: ExecutionStatus::Requested,
                    trace_tag: Self::workflow_task_trace_tag(task_node, parent_execution, wf_ctx)?,
                    timeout_seconds: Some(
                        task_timeout_seconds
                            .map(|seconds| seconds as i32)
                            .or(task_action.timeout_seconds)
                            .unwrap_or(
                                attune_common::config::app_default_execution_timeout_seconds()
                                    as i32,
                            ),
                    ),
                    result: None,
                    workflow_task: Some(workflow_task),
                },
                &task_snapshot,
                *workflow_execution_id,
                &task_node.name,
                None,
            )
            .await?;
            let mut child_execution = child_execution_result.execution;
            let mut input_receipts = TransactionInputReceipts::default();
            if child_execution_result.created {
                attune_common::repositories::schema_contract::SchemaContractRepository::attach(
                    &mut child_transaction,
                    attune_common::repositories::schema_contract::BindingOwner::Execution,
                    child_execution.id,
                    &child_binding,
                )
                .await?;
                let prepared = Self::persist_prepared_execution_inputs_with_conn(
                    &mut child_transaction,
                    encryption_key,
                    child_execution.id,
                    &rendered_input.supplied,
                    rendered_input.secret_inputs,
                )
                .await?;
                child_execution = input_receipts.retain(prepared);
            } else if child_execution.status == ExecutionStatus::Requested {
                input_receipts
                    .retain_existing(&mut child_transaction, &child_execution, encryption_key)
                    .await?;
            }
            input_receipts
                .ensure_fresh_on(&mut child_transaction)
                .await?;
            if queue_recovery
                && !WorkflowRecoveryRepository::queue_start_allowed(
                    &mut child_transaction,
                    parent_execution.id,
                )
                .await?
            {
                child_transaction.rollback().await?;
                return Self::settle_lost_queue_recovery(
                    pool,
                    publisher,
                    parent_execution.id,
                    encryption_key,
                )
                .await;
            }
            child_transaction.commit().await?;
            input_receipts.ensure_fresh()?;

            if child_execution_result.created {
                info!(
                "Created child execution {} for workflow task '{}' (action '{}', workflow_execution {})",
                child_execution.id, task_node.name, action_ref, workflow_execution_id
            );
            } else {
                debug!(
                    "Reusing child execution {} for workflow task '{}' (workflow_execution {})",
                    child_execution.id, task_node.name, workflow_execution_id
                );
            }

            if child_execution.status == ExecutionStatus::Requested {
                // If the task's action is itself a workflow, the recursive
                // `process_execution_requested` call will detect that and orchestrate
                // it in turn. For regular actions it will be dispatched to a worker.
                let payload = ExecutionRequestedPayload {
                    execution_id: child_execution.id,
                    action_id: Some(task_action.id),
                    action_ref: action_ref.clone(),
                    parent_id: Some(parent_execution.id),
                    enforcement_id: parent_execution.enforcement,
                    config: child_execution.config.clone(),
                    release_id: child_execution.pack_release,
                    release_digest: child_execution.pack_release_digest.clone(),
                };

                let envelope = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
                    .with_source("executor-scheduler");

                input_receipts.ensure_execution_fresh(child_execution.id)?;
                Self::publish_input_envelope_guarded(
                    publisher,
                    &envelope,
                    input_receipts.publication_wait_deadline(child_execution.id)?,
                    &|| input_receipts.ensure_execution_fresh(child_execution.id),
                )
                .await?;

                info!(
                    "Published ExecutionRequested for child execution {} (task '{}')",
                    child_execution.id, task_node.name
                );
            }

            Ok(())
        })
    }

    /// If a failed workflow child has retry attempts remaining, create and
    /// publish the next attempt and leave workflow advancement paused until that
    /// retry reaches a terminal state.
    pub fn maybe_retry_workflow_task<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        execution: &'a Execution,
        encryption_key: Option<&'a str>,
        recorded_identity: Option<&'a RecordedConsumerIdentity>,
    ) -> futures::future::BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            use attune_common::execution_authority::consumer_contract::ConsumerRole;
            use attune_common::repositories::execution_admission::ExecutionAdmissionRepository;
            use attune_common::repositories::native_retry_materialization::NativeRetryMaterializationRepository as RetryInputs;

            if !matches!(
                execution.status,
                ExecutionStatus::Failed | ExecutionStatus::Timeout
            ) {
                return Ok(false);
            }

            let Some(workflow_task) = execution.workflow_task.as_ref() else {
                return Ok(false);
            };

            if workflow_task.retry_count >= workflow_task.max_retries {
                return Ok(false);
            }

            let workflow_execution =
                WorkflowExecutionRepository::find_by_id(pool, workflow_task.workflow_execution)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Workflow execution {} not found for retry of execution {}",
                            workflow_task.workflow_execution,
                            execution.id
                        )
                    })?;

            let graph: TaskGraph = serde_json::from_value(workflow_execution.task_graph.clone())
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to deserialize task graph for workflow_execution {}: {}",
                        workflow_task.workflow_execution,
                        e
                    )
                })?;

            let Some(task_node) = graph.nodes.get(&workflow_task.task_name) else {
                warn!(
                "Workflow task '{}' not found in workflow_execution {}, cannot retry execution {}",
                workflow_task.task_name, workflow_task.workflow_execution, execution.id
            );
                return Ok(false);
            };

            let Some(retry_config) = task_node.retry.as_ref() else {
                return Ok(false);
            };

            let next_retry_count = workflow_task.retry_count + 1;
            if next_retry_count > retry_config.count as i32 {
                return Ok(false);
            }

            let base_delay = retry_config.delay;
            let mut delay_seconds = match retry_config.backoff {
                BackoffStrategy::Constant => base_delay,
                BackoffStrategy::Linear => base_delay.saturating_mul(next_retry_count as u32),
                BackoffStrategy::Exponential => {
                    base_delay.saturating_mul(2_u32.saturating_pow((next_retry_count - 1) as u32))
                }
            };
            if let Some(max_delay) = retry_config.max_delay {
                delay_seconds = delay_seconds.min(max_delay);
            }

            let mut retry_metadata = workflow_task.clone();
            retry_metadata.retry_count = next_retry_count;
            retry_metadata.max_retries = retry_config.count as i32;
            retry_metadata.next_retry_at =
                Some(Utc::now() + chrono::Duration::seconds(delay_seconds as i64));
            retry_metadata.started_at = None;
            retry_metadata.completed_at = None;
            retry_metadata.duration_ms = None;
            retry_metadata.timed_out = false;

            let mut retry_transaction = pool.begin().await?;
            let key = encryption_key
                .ok_or_else(|| anyhow::anyhow!("Retry input encryption is unavailable"))?;
            let prepared = Box::pin(async {
                RetryInputs::prepare(&mut retry_transaction, execution, &workflow_execution, key)
                    .await
            })
            .await?;
            let retry_identity =
                if ExecutionAdmissionRepository::is_recorded(&mut retry_transaction, execution.id)
                    .await?
                {
                    let identity = recorded_identity.ok_or_else(|| {
                        MqError::Timeout(
                            "Recorded workflow retry requires coordinated runtime readiness".into(),
                        )
                    })?;
                    identity
                        .require_current(&mut retry_transaction, ConsumerRole::Executor)
                        .await
                        .map_err(|error| MqError::Timeout(error.to_string()))?;
                    Some(identity)
                } else {
                    None
                };
            let retry_execution = Box::pin(async {
                prepared
                    .materialize(&mut retry_transaction, retry_metadata)
                    .await
            })
            .await?;
            prepared.ensure_fresh_on(&mut retry_transaction).await?;
            if let Some(identity) = retry_identity {
                identity
                    .require_current(&mut retry_transaction, ConsumerRole::Executor)
                    .await
                    .map_err(|error| MqError::Timeout(error.to_string()))?;
            }
            retry_transaction.commit().await?;
            let Some(retry_execution) = retry_execution else {
                // Another completion already committed this task/index's successor.
                return Ok(true);
            };

            info!(
                "Scheduled retry execution {} for workflow task '{}' after {}s ({}/{})",
                retry_execution.id,
                workflow_task.task_name,
                delay_seconds,
                next_retry_count,
                retry_config.count
            );

            if let Some(deadline) = retry_execution
                .workflow_task
                .as_ref()
                .and_then(|task| task.next_retry_at.as_ref())
            {
                let delay = (*deadline - Utc::now()).to_std().unwrap_or_default();
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }

            let mut publication = pool.begin().await?;
            let prepared_publication = attune_common::repositories::requested_execution_publication::RequestedExecutionPublicationRepository::prepare(&mut publication,&retry_execution,key).await?.ok_or_else(||anyhow::anyhow!("Retry publication is no longer eligible"))?;
            prepared_publication.lock_target(&mut publication).await?;
            let payload = ExecutionRequestedPayload {
                execution_id: retry_execution.id,
                action_id: retry_execution.action,
                action_ref: retry_execution.action_ref.clone(),
                parent_id: retry_execution.parent,
                enforcement_id: retry_execution.enforcement,
                config: retry_execution.config.clone(),
                release_id: retry_execution.pack_release,
                release_digest: retry_execution.pack_release_digest.clone(),
            };
            let envelope = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
                .with_source("executor-scheduler");
            if let Err(error) = prepared_publication
                .publish_bounded(&mut publication, publisher.publish_envelope(&envelope))
                .await
            {
                publication.rollback().await?;
                return Err(error.into());
            }
            publication.commit().await?;

            Ok(true)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn activate_workflow_task_with_conn<'a>(
        conn: &'a mut PgConnection,
        round_robin_counter: &'a AtomicUsize,
        parent_execution: &'a Execution,
        workflow_execution_id: &'a i64,
        task_node: &'a crate::workflow::graph::TaskNode,
        wf_ctx: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
        triggered_by: Option<&'a str>,
        pending_messages: &'a mut WorkflowPublications,
        pending_completions: &'a mut Vec<PendingExecutionCompleted>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            Self::activate_workflow_task_with_input_plan(
                conn,
                round_robin_counter,
                parent_execution,
                workflow_execution_id,
                task_node,
                wf_ctx,
                encryption_key,
                triggered_by,
                pending_messages,
                pending_completions,
                None,
            )
            .await
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn activate_workflow_task_with_input_plan<'a>(
        conn: &'a mut PgConnection,
        round_robin_counter: &'a AtomicUsize,
        parent_execution: &'a Execution,
        workflow_execution_id: &'a i64,
        task_node: &'a crate::workflow::graph::TaskNode,
        wf_ctx: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
        triggered_by: Option<&'a str>,
        pending_messages: &'a mut WorkflowPublications,
        pending_completions: &'a mut Vec<PendingExecutionCompleted>,
        input_plan: Option<&'a attune_common::repositories::native_transition_materialization::PreparedNativeTransitions>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        // Ordinary tasks do not poll the much larger wait-registration future.
        // Keep this branch outside that async block on the completion stack.
        let Some(wait_for) = &task_node.wait_for else {
            return Self::dispatch_workflow_task_with_input_plan(
                conn,
                round_robin_counter,
                parent_execution,
                workflow_execution_id,
                task_node,
                wf_ctx,
                encryption_key,
                triggered_by,
                pending_messages,
                pending_completions,
                input_plan,
                None,
                None,
            );
        };
        Box::pin(async move {
            let invalid_prerequisite = |detail: String| {
                anyhow::Error::new(TaskWaitPrerequisiteError {
                    task_name: task_node.name.clone(),
                    detail,
                })
            };
            let (target_name, target_template) = wait_for.target();
            let rendered = wf_ctx.render_json(target_template).map_err(|error| {
                invalid_prerequisite(format!(
                    "failed to render {target_name} prerequisite for task '{}': {error}",
                    task_node.name
                ))
            })?;
            let target_id = rendered.as_i64().filter(|id| *id > 0).ok_or_else(|| {
                invalid_prerequisite(format!(
                    "{target_name} prerequisite for task '{}' must resolve to a positive integer",
                    task_node.name
                ))
            })?;
            let target = match wait_for {
                TaskWaitFor::Inquiry(_) => WorkflowTaskWaitTarget::Inquiry(target_id),
                TaskWaitFor::Execution(_) => WorkflowTaskWaitTarget::Execution(target_id),
                TaskWaitFor::WorkQueueItem(_) => WorkflowTaskWaitTarget::WorkQueueItem(target_id),
            };

            if let Some(existing) = WorkflowTaskWaitRepository::find_by_workflow_task(
                &mut *conn,
                *workflow_execution_id,
                &task_node.name,
            )
            .await?
            {
                if existing.target()? != target {
                    return Err(invalid_prerequisite(format!(
                        "task '{}' already waits on an unrelated target",
                        task_node.name
                    )));
                }
                match existing.state {
                    WorkflowTaskWaitState::Released => {
                        let mut target_context = wf_ctx.clone();
                        if let Some(snapshot) = existing.result {
                            Self::set_task_wait_context(
                                &mut target_context,
                                target,
                                &task_node.name,
                                snapshot,
                            );
                            Self::restore_inquiry_wait_context(
                                &mut *conn,
                                &mut target_context,
                                target,
                                &task_node.name,
                                parent_execution.executor,
                                encryption_key,
                            )
                            .await?;
                        }
                        return Self::dispatch_workflow_task_with_input_plan(
                            conn,
                            round_robin_counter,
                            parent_execution,
                            workflow_execution_id,
                            task_node,
                            &target_context,
                            encryption_key,
                            triggered_by,
                            pending_messages,
                            pending_completions,
                            input_plan,
                            None,
                            None,
                        )
                        .await;
                    }
                    WorkflowTaskWaitState::Waiting => {}
                    WorkflowTaskWaitState::TimedOut
                    | WorkflowTaskWaitState::Cancelled
                    | WorkflowTaskWaitState::Failed => return Ok(()),
                }
            }

            let resolution = Self::resolve_task_wait_target(
                conn,
                parent_execution.id,
                *workflow_execution_id,
                target,
                &task_node.name,
            )
            .await?;

            let wait = WorkflowTaskWaitRepository::create_or_get(
                conn,
                CreateWorkflowTaskWaitInput {
                    workflow_execution: *workflow_execution_id,
                    task_name: task_node.name.clone(),
                    target,
                },
            )
            .await?;

            if !matches!(
                wait.state,
                WorkflowTaskWaitState::Waiting | WorkflowTaskWaitState::Released
            ) {
                return Ok(());
            }

            if wait.state == WorkflowTaskWaitState::Released {
                let mut target_context = wf_ctx.clone();
                if let Some(snapshot) = wait.result {
                    Self::set_task_wait_context(
                        &mut target_context,
                        target,
                        &task_node.name,
                        snapshot,
                    );
                    Self::restore_inquiry_wait_context(
                        &mut *conn,
                        &mut target_context,
                        target,
                        &task_node.name,
                        parent_execution.executor,
                        encryption_key,
                    )
                    .await?;
                }
                return Self::dispatch_workflow_task_with_input_plan(
                    conn,
                    round_robin_counter,
                    parent_execution,
                    workflow_execution_id,
                    task_node,
                    &target_context,
                    encryption_key,
                    triggered_by,
                    pending_messages,
                    pending_completions,
                    input_plan,
                    None,
                    None,
                )
                .await;
            }

            match resolution {
                TargetResolution::Waiting => Ok(()),
                TargetResolution::Released(snapshot) => {
                    let mut target_context = wf_ctx.clone();
                    Self::set_task_wait_context(
                        &mut target_context,
                        target,
                        &task_node.name,
                        snapshot.clone(),
                    );
                    Self::restore_inquiry_wait_context(
                        &mut *conn,
                        &mut target_context,
                        target,
                        &task_node.name,
                        parent_execution.executor,
                        encryption_key,
                    )
                    .await?;
                    Self::dispatch_workflow_task_with_input_plan(
                        conn,
                        round_robin_counter,
                        parent_execution,
                        workflow_execution_id,
                        task_node,
                        &target_context,
                        encryption_key,
                        triggered_by,
                        pending_messages,
                        pending_completions,
                        input_plan,
                        None,
                        None,
                    )
                    .await?;
                    WorkflowTaskWaitRepository::transition_waiting(
                        conn,
                        wait.id,
                        WorkflowTaskWaitState::Released,
                        Some(snapshot),
                    )
                    .await?;
                    Ok(())
                }
                TargetResolution::Failed(snapshot) => {
                    WorkflowTaskWaitRepository::transition_waiting(
                        conn,
                        wait.id,
                        WorkflowTaskWaitState::Failed,
                        Some(snapshot),
                    )
                    .await?;
                    Ok(())
                }
                TargetResolution::TimedOut(snapshot) => {
                    WorkflowTaskWaitRepository::transition_waiting(
                        conn,
                        wait.id,
                        WorkflowTaskWaitState::TimedOut,
                        Some(snapshot),
                    )
                    .await?;
                    Ok(())
                }
            }
        })
    }

    async fn resolve_task_wait_target(
        conn: &mut PgConnection,
        workflow_root_execution: i64,
        workflow_execution_id: i64,
        target: WorkflowTaskWaitTarget,
        task_name: &str,
    ) -> Result<TargetResolution> {
        let invalid = |detail| {
            anyhow::Error::new(TaskWaitPrerequisiteError {
                task_name: task_name.to_string(),
                detail,
            })
        };
        match target {
            WorkflowTaskWaitTarget::Inquiry(inquiry_id) => {
                let inquiry = InquiryRepository::find_by_id_for_update(conn, inquiry_id)
                    .await?
                    .ok_or_else(|| invalid(format!("inquiry {inquiry_id} does not exist")))?;
                if inquiry.workflow_execution != Some(workflow_execution_id) {
                    return Err(invalid(format!(
                        "inquiry {inquiry_id} does not belong to workflow execution {workflow_execution_id}"
                    )));
                }
                let snapshot = serde_json::json!({
                    "id": inquiry.id,
                    "status": inquiry.status,
                    "response": inquiry.response,
                    "assigned_to": inquiry.assigned_to,
                    "responded_by": inquiry.responded_by,
                    "responded_at": inquiry.responded_at,
                    "timeout_at": inquiry.timeout_at,
                });
                Ok(match inquiry.status {
                    InquiryStatus::Pending => TargetResolution::Waiting,
                    InquiryStatus::Responded => TargetResolution::Released(snapshot),
                    InquiryStatus::Timeout => TargetResolution::TimedOut(serde_json::json!({
                        "code": "inquiry_timeout", "inquiry_id": inquiry.id, "status": "timeout"
                    })),
                    InquiryStatus::Cancelled => TargetResolution::Failed(serde_json::json!({
                        "code": "inquiry_cancelled", "inquiry_id": inquiry.id, "status": "cancelled"
                    })),
                })
            }
            WorkflowTaskWaitTarget::Execution(execution_id) => {
                let execution = ExecutionRepository::find_by_id_for_update(conn, execution_id)
                    .await?
                    .ok_or_else(|| invalid(format!("execution {execution_id} does not exist")))?;
                let owned = ExecutionRepository::is_in_execution_tree(
                    &mut *conn,
                    workflow_root_execution,
                    execution_id,
                    false,
                )
                .await?;
                if !owned || execution.workflow_task.is_some() {
                    return Err(invalid(format!(
                        "execution {execution_id} is not an eligible descendant of workflow root {workflow_root_execution}"
                    )));
                }
                Ok(execution_resolution(&execution))
            }
            WorkflowTaskWaitTarget::WorkQueueItem(item_id) => {
                let item = WorkQueueItemRepository::find_by_id_for_update(conn, item_id)
                    .await?
                    .ok_or_else(|| invalid(format!("work queue item {item_id} does not exist")))?;
                let requester = item.requested_by_execution.ok_or_else(|| {
                    invalid(format!(
                        "work queue item {item_id} was not requested by an execution"
                    ))
                })?;
                let owned = ExecutionRepository::is_in_execution_tree(
                    &mut *conn,
                    workflow_root_execution,
                    requester,
                    true,
                )
                .await?;
                if !owned {
                    return Err(invalid(format!(
                        "work queue item {item_id} is unrelated to workflow root {workflow_root_execution}"
                    )));
                }
                Ok(work_queue_item_resolution(&item))
            }
        }
    }

    fn set_task_wait_context(
        wf_ctx: &mut WorkflowContext,
        target: WorkflowTaskWaitTarget,
        task_name: &str,
        snapshot: JsonValue,
    ) {
        match target {
            WorkflowTaskWaitTarget::Inquiry(_) => wf_ctx.set_inquiry(task_name, snapshot),
            WorkflowTaskWaitTarget::Execution(_) => wf_ctx.set_execution(task_name, snapshot),
            WorkflowTaskWaitTarget::WorkQueueItem(_) => {
                wf_ctx.set_work_queue_item(task_name, snapshot)
            }
        }
    }

    async fn populate_task_wait_context(
        conn: &mut PgConnection,
        workflow_execution_id: i64,
        wf_ctx: &mut WorkflowContext,
        executor: Option<i64>,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        let waits =
            WorkflowTaskWaitRepository::list_for_workflow(&mut *conn, workflow_execution_id)
                .await?;
        if waits.is_empty() {
            return Ok(());
        }
        let inquiries =
            InquiryRepository::find_by_workflow_execution(&mut *conn, workflow_execution_id)
                .await?;
        let inquiries_by_id: HashMap<_, _> = inquiries
            .into_iter()
            .map(|inquiry| (inquiry.id, inquiry))
            .collect();
        for wait in waits {
            let target = wait.target()?;
            if let WorkflowTaskWaitTarget::Inquiry(inquiry_id) = target {
                if let Some(inquiry) = inquiries_by_id.get(&inquiry_id) {
                    wf_ctx.set_inquiry(
                        &wait.task_name,
                        serde_json::json!({
                            "id": inquiry.id,
                            "status": inquiry.status,
                            "response": inquiry.response,
                            "assigned_to": inquiry.assigned_to,
                            "responded_by": inquiry.responded_by,
                            "responded_at": inquiry.responded_at,
                            "timeout_at": inquiry.timeout_at,
                        }),
                    );
                    Self::restore_inquiry_wait_context(
                        &mut *conn,
                        wf_ctx,
                        target,
                        &wait.task_name,
                        executor,
                        encryption_key,
                    )
                    .await?;
                    continue;
                }
            }
            if wait.state != WorkflowTaskWaitState::Waiting {
                if let Some(snapshot) = wait.result {
                    Self::set_task_wait_context(wf_ctx, target, &wait.task_name, snapshot);
                    Self::restore_inquiry_wait_context(
                        &mut *conn,
                        wf_ctx,
                        target,
                        &wait.task_name,
                        executor,
                        encryption_key,
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn restore_inquiry_wait_context(
        connection: &mut PgConnection,
        context: &mut WorkflowContext,
        target: WorkflowTaskWaitTarget,
        task_name: &str,
        executor: Option<i64>,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        let WorkflowTaskWaitTarget::Inquiry(id) = target else {
            return Ok(());
        };
        let Some(inquiry) = InquiryRepository::find_by_id(&mut *connection, id).await? else {
            return Err(anyhow::anyhow!(
                "Inquiry source is unavailable for workflow delivery"
            ));
        };
        if inquiry.status != InquiryStatus::Responded {
            return Ok(());
        }
        let stored = attune_common::repositories::inquiry_schema::InquirySchemaRepository::find(
            &mut *connection,
            id,
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("Inquiry is missing its original response contract"))?;
        let secrets = ExecutionSecretValueRepository::find_stored_by_entity(
            &mut *connection,
            attune_common::secret_values::ENTITY_INQUIRY_RESPONSE,
            id,
        )
        .await?;
        let response = inquiry.response.unwrap_or(JsonValue::Null);
        let response = if secrets.is_empty() {
            response
        } else {
            attune_common::key_access::authorize_parameter_key_origins_with_conn(
                &mut *connection,
                executor,
                &secrets,
            )
            .await?;
            restore_secret_values(
                response,
                &secrets,
                encryption_key
                    .ok_or_else(|| anyhow::anyhow!("Inquiry response encryption is unavailable"))?,
            )?
        };
        attune_common::value_schema::CompiledContract::new(&stored.binding.contract)?
            .validate(&response)?;
        context.set_inquiry(task_name, serde_json::json!({
            "id": inquiry.id, "status": inquiry.status, "response": response, "assigned_to": inquiry.assigned_to,
            "responded_by": inquiry.responded_by, "responded_at": inquiry.responded_at, "timeout_at": inquiry.timeout_at,
        }));
        let paths = secrets
            .iter()
            .map(|secret| secret.json_path.clone())
            .collect::<Vec<_>>();
        context.mark_secret_pointer_paths(
            &format!("inquiry.{task_name}.response"),
            &paths,
            |path| SecretSource::InquiryResponse {
                inquiry_id: id,
                path: path.clone(),
            },
        );
        Ok(())
    }

    fn task_wait_prerequisite_failure_execution(
        parent_execution: &Execution,
        workflow_execution_id: i64,
        error: &TaskWaitPrerequisiteError,
        triggered_by: Option<String>,
    ) -> Execution {
        let mut logical_outcome = parent_execution.clone();
        logical_outcome.id = -workflow_execution_id;
        logical_outcome.action = None;
        logical_outcome.action_ref = "system.task_wait".to_string();
        logical_outcome.status = ExecutionStatus::Failed;
        logical_outcome.result = Some(serde_json::json!({
            "code": "task_wait_reference_invalid",
            "message": error.detail,
        }));
        logical_outcome.workflow_task = Some(WorkflowTaskMetadata {
            workflow_execution: workflow_execution_id,
            task_name: error.task_name.clone(),
            triggered_by,
            task_index: None,
            task_batch: None,
            retry_count: 0,
            max_retries: 0,
            next_retry_at: None,
            timeout_seconds: None,
            timed_out: false,
            duration_ms: None,
            started_at: None,
            completed_at: Some(Utc::now()),
        });
        logical_outcome
    }

    async fn advance_resolved_task_wait_with_conn(
        conn: &mut PgConnection,
        round_robin_counter: &AtomicUsize,
        encryption_key: Option<&str>,
        parent_execution: &Execution,
        workflow_execution_id: i64,
        task_name: &str,
        prepared: Option<NativeWaitCheckpoint>,
    ) -> Result<WorkflowAdvanceOutcome> {
        let Some(wait) = WorkflowTaskWaitRepository::find_by_workflow_task(
            &mut *conn,
            workflow_execution_id,
            task_name,
        )
        .await?
        else {
            return Ok(WorkflowAdvanceOutcome::default());
        };
        if !matches!(
            wait.state,
            WorkflowTaskWaitState::TimedOut
                | WorkflowTaskWaitState::Cancelled
                | WorkflowTaskWaitState::Failed
        ) {
            return Ok(WorkflowAdvanceOutcome::default());
        }

        let workflow_execution =
            WorkflowExecutionRepository::find_by_id(&mut *conn, workflow_execution_id)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("Workflow execution {workflow_execution_id} not found")
                })?;
        if workflow_execution
            .completed_tasks
            .iter()
            .any(|task| task == task_name)
            || workflow_execution
                .failed_tasks
                .iter()
                .any(|task| task == task_name)
        {
            return Ok(WorkflowAdvanceOutcome::default());
        }

        anyhow::ensure!(
            workflow_execution.execution == parent_execution.id,
            "Wait workflow owner differs"
        );
        if prepared.is_none()
            && matches!(wait.target()?, WorkflowTaskWaitTarget::Inquiry(_))
            && !attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(
                conn, parent_execution.id,
            ).await?
        {
            let graph = serde_json::from_value(workflow_execution.task_graph.clone())?;
            if WorkflowRecoveryRepository::is_approval_wait(&graph, task_name) {
                attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate(
                    conn, parent_execution.id,
                ).await?;
                WorkflowTaskWaitRepository::mark_terminal_delivery_complete(&mut *conn, wait.id).await?;
                let mut outcome = Self::task_wait_prerequisite_failure_execution(
                    parent_execution,
                    workflow_execution_id,
                    &TaskWaitPrerequisiteError {
                        task_name: task_name.to_owned(),
                        detail: "The approval did not receive a response".to_owned(),
                    },
                    None,
                );
                if wait.state == WorkflowTaskWaitState::TimedOut {
                    outcome.status = ExecutionStatus::Timeout;
                }
                return Self::advance_workflow_serialized(
                    conn, round_robin_counter, encryption_key, &outcome, &SchedulerMetadataCaches::new(),
                ).await;
            }
        }
        let key = encryption_key
            .ok_or_else(|| anyhow::anyhow!("Wait input encryption is unavailable"))?;
        let mut plan = prepared.ok_or_else(|| {
            anyhow::anyhow!("Terminal wait requires a source-first authenticated continuation")
        })?;
        anyhow::ensure!(
            plan.workflow() == workflow_execution_id && plan.terminal_wait() == Some(wait.id),
            "Prepared wait continuation differs from its target",
        );
        let children = plan
            .apply(conn, key)
            .await
            .map_err(|error| error.context("Terminal wait application"))?;
        WorkflowTaskWaitRepository::mark_terminal_delivery_complete(&mut *conn, wait.id).await?;
        plan.ensure_fresh_on(conn)
            .await
            .map_err(|error| error.context("Terminal wait custody after acknowledgement"))?;
        let mut outcome = WorkflowAdvanceOutcome::default();
        for child in children {
            let action = child
                .action
                .ok_or_else(|| anyhow::anyhow!("Wait recovery action is unavailable"))?;
            outcome.execution_requests.push(
                PreparedWorkflowInputPublications::prepare_pending_data(
                    &child,
                    action,
                    &child.action_ref,
                    parent_execution,
                )?,
            );
        }
        for completed in plan.completions() {
            outcome.completed_children.push(PendingExecutionCompleted {
                execution_id: completed.id,
                action_id: completed
                    .action
                    .ok_or_else(|| anyhow::anyhow!("Wait completion action is unavailable"))?,
                action_ref: completed.action_ref.clone(),
                status: completed.status,
                result: completed.result.clone(),
                completed_at: completed.updated,
            });
        }
        outcome.execution_requests.retain_wait(plan);
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    async fn dispatch_workflow_task_with_conn(
        conn: &mut PgConnection,
        _round_robin_counter: &AtomicUsize,
        parent_execution: &Execution,
        workflow_execution_id: &i64,
        task_node: &crate::workflow::graph::TaskNode,
        wf_ctx: &WorkflowContext,
        encryption_key: Option<&str>,
        triggered_by: Option<&str>,
        pending_messages: &mut WorkflowPublications,
        pending_completions: &mut Vec<PendingExecutionCompleted>,
    ) -> Result<()> {
        Self::dispatch_workflow_task_with_input_plan(
            conn,
            _round_robin_counter,
            parent_execution,
            workflow_execution_id,
            task_node,
            wf_ctx,
            encryption_key,
            triggered_by,
            pending_messages,
            pending_completions,
            None,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_workflow_task_with_input_plan<'a>(
        conn: &'a mut PgConnection,
        _round_robin_counter: &'a AtomicUsize,
        parent_execution: &'a Execution,
        workflow_execution_id: &'a i64,
        task_node: &'a crate::workflow::graph::TaskNode,
        wf_ctx: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
        triggered_by: Option<&'a str>,
        pending_messages: &'a mut WorkflowPublications,
        pending_completions: &'a mut Vec<PendingExecutionCompleted>,
        input_plan: Option<&'a attune_common::repositories::native_transition_materialization::PreparedNativeTransitions>,
        cache_recovery: Option<
            &'a attune_common::repositories::workflow_recovery::RecoveryCacheStart,
        >,
        nested_recovery: Option<
            &'a attune_common::repositories::workflow_recovery::NestedRecoveryStart,
        >,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        // Keep dispatch state out of every activation branch's native poll frame.
        Box::pin(async move {
            let action_ref: String = match &task_node.action {
                Some(a) => workflow_action_ref(a, wf_ctx)?,
                None => {
                    warn!(
                        "Workflow task '{}' has no action reference, skipping",
                        task_node.name
                    );
                    return Ok(());
                }
            };

            let task_snapshot = Self::workflow_task_snapshot_with_conn(
                conn,
                parent_execution,
                &action_ref,
                &task_node.name,
            )
            .await?;
            let task_action = task_snapshot.executable.action.clone();

            if task_node.iterate_cache.is_some() {
                return Self::dispatch_cache_iteration_task_with_conn(
                    conn,
                    parent_execution,
                    workflow_execution_id,
                    task_node,
                    &task_action,
                    &task_snapshot,
                    &action_ref,
                    wf_ctx,
                    encryption_key,
                    triggered_by,
                    pending_messages,
                    pending_completions,
                    cache_recovery,
                )
                .await;
            }

            if let Some(ref with_items_expr) = task_node.with_items {
                return Self::dispatch_with_items_task_with_conn(
                    conn,
                    parent_execution,
                    workflow_execution_id,
                    task_node,
                    &task_action,
                    &task_snapshot,
                    &action_ref,
                    with_items_expr,
                    wf_ctx,
                    encryption_key,
                    triggered_by,
                    pending_messages,
                )
                .await;
            }

            let parent_execution_config = Self::restore_secret_entity(
                &mut *conn,
                encryption_key,
                ENTITY_EXECUTION_CONFIG,
                parent_execution.id,
                parent_execution.config.clone().unwrap_or(JsonValue::Null),
                parent_execution.id,
            )
            .await?;
            let legacy_task_context = if input_plan.is_none() && nested_recovery.is_none() {
                Some(
                    Self::bind_workflow_task_keys(
                        &mut *conn,
                        parent_execution,
                        task_node,
                        wf_ctx,
                        encryption_key,
                    )
                    .await?,
                )
            } else {
                None
            };
            let child_binding = match nested_recovery {
                Some(start) => start.binding.clone(),
                None => attune_common::repositories::execution_admission::ExecutionAdmissionRepository::workflow_schema(
                    &mut *conn, parent_execution.id, &task_snapshot,
                ).await?,
            };
            let contract =
                attune_common::value_schema::CompiledContract::new(&child_binding.input)?;
            let canonical = match input_plan {
                Some(plan) => plan.supports_task_input(&task_node.input, &contract)?,
                None => false,
            };
            // A genuine frame owns this profile's one evaluation. Do not first
            // render it through the cloneable context's flattened source transport.
            let rendered_input = if let Some(start) = nested_recovery {
                let supplied = start
                    .config
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({}));
                Some(RenderedWorkflowTaskInput {
                    value: supplied.clone(),
                    supplied,
                    secret_inputs: Vec::new(),
                })
            } else if canonical {
                None
            } else {
                let task_context = if let Some(context) = legacy_task_context {
                    context
                } else {
                    Self::bind_workflow_task_keys(
                        &mut *conn,
                        parent_execution,
                        task_node,
                        wf_ctx,
                        encryption_key,
                    )
                    .await?
                };
                Some(Self::render_workflow_task_input(
                parent_execution,
                &parent_execution_config,
                task_node,
                &child_binding,
                &task_context,
attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut *conn, parent_execution.id).await?,
)?)
            };
            let task_config = rendered_input.as_ref().and_then(|rendered| {
                if rendered.value.is_object() && !rendered.value.as_object().unwrap().is_empty() {
                    Some(rendered.value.clone())
                } else {
                    parent_execution.config.clone()
                }
            });

            let permission_set_refs = match nested_recovery {
                Some(start) => start.permission_set_refs.clone(),
                None => Self::workflow_task_permission_set_refs(task_node, &task_action, wf_ctx)?,
            };
            let (worker_selector, worker_tolerations, worker_affinity) =
                Self::workflow_task_placement_overrides(task_node, wf_ctx)?;
            let task_timeout_seconds = Self::resolve_workflow_task_timeout(task_node, wf_ctx)?;

            let workflow_task = WorkflowTaskMetadata {
                workflow_execution: *workflow_execution_id,
                task_name: task_node.name.clone(),
                triggered_by: triggered_by.map(String::from),
                task_index: None,
                task_batch: None,
                retry_count: 0,
                max_retries: task_node
                    .retry
                    .as_ref()
                    .map(|r| r.count as i32)
                    .unwrap_or(0),
                next_retry_at: None,
                timeout_seconds: task_timeout_seconds.map(|seconds| seconds as i32),
                timed_out: false,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            };

            let child_execution_result =
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::create_workflow_task_if_absent_pinned_with_conn(
                &mut *conn,
                CreateExecutionInput {
                    action: Some(task_action.id),
                    action_ref: action_ref.clone(),
                    config: task_config,
                    env_vars: parent_execution.env_vars.clone(),
                    parent: Some(parent_execution.id),
                    enforcement: parent_execution.enforcement,
                    executor: parent_execution.executor,
                    permission_set_refs,
                    artifact_retention_policy: parent_execution
                        .artifact_retention_policy
                        .or(task_action.artifact_retention_policy),
                    artifact_retention_limit: parent_execution
                        .artifact_retention_limit
                        .or(task_action.artifact_retention_limit),
                    worker_selector,
                    worker_tolerations,
                    worker_affinity,
                    worker: None,
                    status: ExecutionStatus::Requested,
                    trace_tag: Self::workflow_task_trace_tag(task_node, parent_execution, wf_ctx)?,
                    timeout_seconds: Some(
                        task_timeout_seconds
                            .map(|seconds| seconds as i32)
                            .or(task_action.timeout_seconds)
                            .unwrap_or(
                                attune_common::config::app_default_execution_timeout_seconds()
                                    as i32,
                            ),
                    ),
                    result: None,
                    workflow_task: Some(workflow_task),
                },
                &task_snapshot,
                *workflow_execution_id,
                &task_node.name,
                None,
            )
            .await?;
            let mut child_execution = child_execution_result.execution;
            if child_execution_result.created {
                pending_messages.register_created(child_execution.id);
                attune_common::repositories::schema_contract::SchemaContractRepository::attach(
                    &mut *conn,
                    attune_common::repositories::schema_contract::BindingOwner::Execution,
                    child_execution.id,
                    &child_binding,
                )
                .await?;
                let (supplied, secret_inputs) = if canonical {
                    let key = encryption_key.ok_or_else(|| {
                        anyhow::anyhow!("Native child input encryption unavailable")
                    })?;
                    let prepared = input_plan
                        .ok_or_else(|| anyhow::anyhow!("Native child input frame unavailable"))?
                        .prepare_task_input(
                            &mut *conn,
                            &task_node.name,
                            &action_ref,
                            &task_node.input,
                            &contract,
                            key,
                        )
                        .await?;
                    let supplied = prepared.supplied().clone();
                    let secret_inputs = prepared
                        .record_child(&mut *conn, child_execution.id, &supplied, key)
                        .await?;
                    (supplied, secret_inputs)
                } else {
                    let rendered = rendered_input
                        .ok_or_else(|| anyhow::anyhow!("Workflow child input unavailable"))?;
                    (rendered.supplied, rendered.secret_inputs)
                };
                child_execution = Self::persist_execution_config_secrets_with_conn(
                    &mut *conn,
                    encryption_key,
                    child_execution.id,
                    &supplied,
                    secret_inputs,
                )
                .await?;
            }

            if child_execution_result.created {
                info!(
                "Created child execution {} for workflow task '{}' (action '{}', workflow_execution {})",
                child_execution.id, task_node.name, action_ref, workflow_execution_id
            );
            } else {
                debug!(
                    "Reusing child execution {} for workflow task '{}' (workflow_execution {})",
                    child_execution.id, task_node.name, workflow_execution_id
                );
            }

            if child_execution.status == ExecutionStatus::Requested {
                pending_messages.push(PendingExecutionRequested {
                    execution_id: child_execution.id,
                    action_id: task_action.id,
                    action_ref: action_ref.clone(),
                    parent_id: parent_execution.id,
                    enforcement_id: parent_execution.enforcement,
                    config: child_execution.config.clone(),
                    release_id: child_execution.pack_release,
                    release_digest: child_execution.pack_release_digest.clone(),
                });
            }

            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_cache_iteration_task(
        pool: &PgPool,
        publisher: &Publisher,
        parent_execution: &Execution,
        workflow_execution_id: &i64,
        task_node: &crate::workflow::graph::TaskNode,
        task_action: &Action,
        task_snapshot: &ExecutionExecutableSnapshot,
        action_ref: &str,
        wf_ctx: &WorkflowContext,
        encryption_key: Option<&str>,
        triggered_by: Option<&str>,
    ) -> Result<()> {
        let mut tx = pool.begin().await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation)
            .await?;
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await?;
        let mut pending_messages = WorkflowPublications::default();
        let mut pending_completions = Vec::new();
        let result = Self::dispatch_cache_iteration_task_with_conn(
            &mut tx,
            parent_execution,
            workflow_execution_id,
            task_node,
            task_action,
            task_snapshot,
            action_ref,
            wf_ctx,
            encryption_key,
            triggered_by,
            &mut pending_messages,
            &mut pending_completions,
            None,
        )
        .await;
        match result {
            Ok(()) => {}
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        }
        let input_publications =
            PreparedWorkflowInputPublications::prepare(&mut tx, &pending_messages, encryption_key)
                .await?;
        input_publications.ensure_fresh_on(&mut tx).await?;
        tx.commit().await?;
        input_publications.ensure_fresh()?;
        for pending in pending_messages.into_messages_after_preparation() {
            input_publications.ensure_child_fresh(pending.execution_id)?;
            let execution = pending.execution_id;
            Self::publish_execution_requested_payload_guarded(
                publisher,
                pending,
                input_publications.publication_wait_deadline(execution)?,
                &|| input_publications.ensure_child_fresh(execution),
            )
            .await?;
        }
        for completed in pending_completions {
            Self::publish_execution_completed_payload(publisher, completed).await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_cache_iteration_task_with_conn<'a>(
        conn: &'a mut PgConnection,
        parent_execution: &'a Execution,
        workflow_execution_id: &'a i64,
        task_node: &'a crate::workflow::graph::TaskNode,
        task_action: &'a Action,
        task_snapshot: &'a ExecutionExecutableSnapshot,
        action_ref: &'a str,
        wf_ctx: &'a WorkflowContext,
        encryption_key: Option<&'a str>,
        triggered_by: Option<&'a str>,
        pending_messages: &'a mut WorkflowPublications,
        pending_completions: &'a mut Vec<PendingExecutionCompleted>,
        cache_recovery: Option<
            &'a attune_common::repositories::workflow_recovery::RecoveryCacheStart,
        >,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let config = task_node.iterate_cache.as_ref().ok_or_else(|| {
                anyhow::anyhow!("cache iteration dispatch requires iterate_cache configuration")
            })?;
            let task_timeout_seconds = Self::resolve_workflow_task_timeout(task_node, wf_ctx)?;
            let existing = WorkflowCacheIterationRepository::find_by_workflow_task_for_update(
                &mut *conn,
                *workflow_execution_id,
                &task_node.name,
            )
            .await?;
            let initialized = match Self::initialize_cache_iteration_with_conn(
                conn,
                parent_execution,
                task_node,
                task_action,
                task_snapshot,
                wf_ctx,
                config,
                existing,
            )
            .await
            {
                Ok(initialized) => initialized,
                Err(CacheIterationInitializationError::Infrastructure(error)) => return Err(error),
                Err(CacheIterationInitializationError::Logical(failure)) => {
                    let existing =
                        WorkflowCacheIterationRepository::find_by_workflow_task_for_update(
                            &mut *conn,
                            *workflow_execution_id,
                            &task_node.name,
                        )
                        .await?;
                    if let Some(iteration) = existing.as_ref() {
                        if iteration.state == WorkflowCacheIterationState::Scanning {
                            WorkflowCacheIterationRepository::mark_terminal(
                                &mut *conn,
                                iteration.id,
                                WorkflowCacheIterationState::Failed,
                                Some("cache iteration initialization failed"),
                            )
                            .await?;
                        }
                    }
                    if existing
                        .as_ref()
                        .is_none_or(|iteration| iteration.dispatched_count == 0)
                    {
                        Self::create_cache_iteration_terminal_child_with_conn(
                            conn,
                            parent_execution,
                            task_node,
                            task_action,
                            task_snapshot,
                            action_ref,
                            *workflow_execution_id,
                            triggered_by,
                            task_timeout_seconds,
                            WorkflowCacheIterationState::Failed,
                            pending_completions,
                        )
                        .await?;
                    }
                    warn!(
                        "Cache iteration initialization failed for workflow task '{}' ({})",
                        task_node.name,
                        failure.code()
                    );
                    return Ok(());
                }
            };

            let iteration = if let Some(iteration) = initialized.existing {
                iteration
            } else {
                WorkflowCacheIterationRepository::create_or_find_for_update(
                    conn,
                    CreateWorkflowCacheIterationInput {
                        workflow_execution: *workflow_execution_id,
                        task_name: task_node.name.clone(),
                        namespace: initialized.namespace_id,
                        generation: initialized.generation_id,
                        page_size: i32::try_from(config.page_size)?,
                        batch_size: i32::try_from(task_node.batch_size.unwrap_or(1))?,
                        concurrency: i32::try_from(task_node.concurrency.unwrap_or(1))?,
                    },
                )
                .await?
            };
            if let Some(fence) = &initialized.effect_fence {
                fence.ensure_fresh_on(conn).await?;
            }
            if iteration.state != WorkflowCacheIterationState::Scanning {
                if iteration.dispatched_count == 0 {
                    Self::create_cache_iteration_terminal_child_with_conn(
                        conn,
                        parent_execution,
                        task_node,
                        task_action,
                        task_snapshot,
                        action_ref,
                        iteration.workflow_execution,
                        triggered_by,
                        task_timeout_seconds,
                        iteration.state,
                        pending_completions,
                    )
                    .await?;
                }
                return Ok(());
            }

            let iteration_id = iteration.id;
            let refill_result = Self::refill_cache_iteration_with_conn(
                conn,
                initialized.effect_fence.as_ref(),
                parent_execution,
                task_node,
                task_action,
                task_snapshot,
                action_ref,
                wf_ctx,
                encryption_key,
                triggered_by,
                iteration,
                cache_recovery,
                pending_messages,
                pending_completions,
            )
            .await;
            if let Some(fence) = &initialized.effect_fence {
                fence.ensure_fresh_on(conn).await?;
            }
            if let Err(error) = refill_result {
                WorkflowCacheIterationRepository::mark_terminal(
                    &mut *conn,
                    iteration_id,
                    WorkflowCacheIterationState::Failed,
                    Some("cache iteration materialization failed"),
                )
                .await?;
                let iteration =
                    WorkflowCacheIterationRepository::find_by_id(&mut *conn, iteration_id)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("Cache iteration state is missing"))?;
                if iteration.dispatched_count == 0 {
                    Self::create_cache_iteration_terminal_child_with_conn(
                        conn,
                        parent_execution,
                        task_node,
                        task_action,
                        task_snapshot,
                        action_ref,
                        iteration.workflow_execution,
                        triggered_by,
                        task_timeout_seconds,
                        WorkflowCacheIterationState::Failed,
                        pending_completions,
                    )
                    .await?;
                }
                warn!(
                    "Cache iteration for workflow task '{}' failed: {}",
                    task_node.name, error
                );
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn initialize_cache_iteration_with_conn(
        conn: &mut PgConnection,
        parent_execution: &Execution,
        task_node: &crate::workflow::graph::TaskNode,
        task_action: &Action,
        task_snapshot: &ExecutionExecutableSnapshot,
        wf_ctx: &WorkflowContext,
        config: &IterateCacheConfig,
        existing: Option<WorkflowCacheIteration>,
    ) -> CacheIterationInitializationResult<InitializedCacheIteration> {
        let namespace_name =
            Self::render_cache_selector(&task_node.name, "namespace", &config.namespace, wf_ctx)?
                .to_ascii_lowercase();
        let permission_set_refs =
            Self::workflow_task_permission_set_refs(task_node, task_action, wf_ctx).map_err(
                |_| {
                    CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::PermissionResolution,
                    )
                },
            )?;
        let recorded=attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(conn,parent_execution.id).await.map_err(CacheIterationInitializationError::infrastructure)?;
        // Capture source/approval deadlines before any cache target/pin waits.
        let selection = if recorded {
            Some(attune_common::repositories::execution_admission::ExecutionAdmissionRepository::workflow_child(conn, parent_execution.id, &task_node.name, task_snapshot, &permission_set_refs).await.map_err(CacheIterationInitializationError::infrastructure)?)
        } else {
            None
        };
        let (owner_scope, owner_ref) = Self::resolve_cache_owner_scope(
            conn,
            config,
            &task_node.name,
            parent_execution,
            wf_ctx,
        )
        .await?;
        let namespace =
            CacheNamespaceRepository::resolve(&mut *conn, &owner_scope, &namespace_name)
                .await
                .map_err(CacheIterationInitializationError::infrastructure)?
                .ok_or(CacheIterationInitializationError::Logical(
                    CacheIterationInitializationFailure::NamespaceResolution,
                ))?;

        if let Some(selection) = &selection {
            let allowed = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::authorize_workflow_cache_read(conn, selection, namespace.id).await.map_err(|error| match error {
                attune_common::Error::PermissionDenied(_) | attune_common::Error::AuthenticationFailed(_) => CacheIterationInitializationError::Logical(CacheIterationInitializationFailure::NotAuthorized),
                attune_common::Error::Validation(_) => CacheIterationInitializationError::Logical(CacheIterationInitializationFailure::PermissionResolution),
                other => CacheIterationInitializationError::infrastructure(other),
            })?;
            if !allowed {
                return Err(CacheIterationInitializationError::Logical(
                    CacheIterationInitializationFailure::NotAuthorized,
                ));
            }
        } else {
            Self::authorize_cache_iteration_read(
                conn,
                parent_execution,
                &task_snapshot.executable.action,
                &owner_scope,
                owner_ref.as_deref(),
                &namespace_name,
                &permission_set_refs,
            )
            .await?;
        }
        if namespace.mode == attune_common::models::CacheMode::Live {
            return Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::LiveNamespace,
            ));
        }
        let generation_id = if let Some(iteration) = existing.as_ref() {
            if iteration.namespace != namespace.id {
                return Err(CacheIterationInitializationError::Logical(
                    CacheIterationInitializationFailure::NamespaceResolution,
                ));
            }
            iteration.generation
        } else {
            let selector = Self::render_cache_selector(
                &task_node.name,
                "generation",
                &config.generation,
                wf_ctx,
            )?;
            match parse_cache_generation_selector(&selector)
                .map_err(CacheIterationInitializationError::Logical)?
            {
                CacheGenerationSelector::Active => namespace.active_generation.ok_or(
                    CacheIterationInitializationError::Logical(
                        CacheIterationInitializationFailure::NoActiveGeneration,
                    ),
                )?,
                CacheGenerationSelector::Explicit(id) => id,
            }
        };
        let generation = CacheGenerationRepository::find_by_id_for_share(conn, generation_id)
            .await
            .map_err(CacheIterationInitializationError::infrastructure)?
            .filter(|generation| generation.namespace == namespace.id)
            .ok_or(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::InvalidGeneration,
            ))?;
        let readable = generation.state == CacheGenerationState::Active
            || (generation.state == CacheGenerationState::Retired
                && generation
                    .readable_until
                    .is_some_and(|until| until > Utc::now()))
            || existing.as_ref().is_some_and(|iteration| {
                iteration.state == WorkflowCacheIterationState::Scanning
                    && iteration.generation == generation.id
            });
        if !readable {
            return Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::GenerationNotReadable,
            ));
        }
        let stale = cache_generation_is_stale(
            generation.state,
            generation.activated,
            namespace.freshness_target_seconds,
            Utc::now(),
        );
        if config.require_fresh && stale && existing.is_none() {
            return Err(CacheIterationInitializationError::Logical(
                CacheIterationInitializationFailure::StaleGeneration,
            ));
        }

        if let Some(selection) = &selection {
            selection
                .ensure_fresh_on(conn)
                .await
                .map_err(CacheIterationInitializationError::infrastructure)?;
        }
        Ok(InitializedCacheIteration {
            effect_fence: selection.map(|selection| selection.effect_fence().clone()),
            existing,
            namespace_id: namespace.id,
            generation_id,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_cache_iteration_terminal_child_with_conn(
        conn: &mut PgConnection,
        parent_execution: &Execution,
        task_node: &crate::workflow::graph::TaskNode,
        task_action: &Action,
        task_snapshot: &ExecutionExecutableSnapshot,
        action_ref: &str,
        workflow_execution_id: i64,
        triggered_by: Option<&str>,
        timeout_seconds: Option<i64>,
        state: WorkflowCacheIterationState,
        pending_completions: &mut Vec<PendingExecutionCompleted>,
    ) -> Result<()> {
        let status = match state {
            WorkflowCacheIterationState::Completed => ExecutionStatus::Completed,
            WorkflowCacheIterationState::Failed => ExecutionStatus::Failed,
            WorkflowCacheIterationState::Cancelled => ExecutionStatus::Cancelled,
            WorkflowCacheIterationState::Scanning => {
                return Err(anyhow::anyhow!("terminal cache iteration state required"));
            }
        };
        let metadata = WorkflowTaskMetadata {
            workflow_execution: workflow_execution_id,
            task_name: task_node.name.clone(),
            triggered_by: triggered_by.map(str::to_string),
            task_index: None,
            task_batch: Some(0),
            retry_count: 0,
            max_retries: 0,
            next_retry_at: None,
            timeout_seconds: timeout_seconds.map(|seconds| seconds as i32),
            timed_out: false,
            duration_ms: Some(0),
            started_at: Some(Utc::now()),
            completed_at: Some(Utc::now()),
        };
        let result = ExecutionRepository::create_workflow_task_if_absent_pinned_with_conn(
            &mut *conn,
            CreateExecutionInput {
                action: Some(task_action.id),
                action_ref: action_ref.to_string(),
                config: None,
                env_vars: parent_execution.env_vars.clone(),
                parent: Some(parent_execution.id),
                enforcement: parent_execution.enforcement,
                executor: parent_execution.executor,
                permission_set_refs: Vec::new(),
                artifact_retention_policy: parent_execution
                    .artifact_retention_policy
                    .or(task_action.artifact_retention_policy),
                artifact_retention_limit: parent_execution
                    .artifact_retention_limit
                    .or(task_action.artifact_retention_limit),
                worker_selector: None,
                worker_tolerations: None,
                worker_affinity: None,
                worker: None,
                status,
                trace_tag: parent_execution.trace_tag.clone(),
                timeout_seconds: Some(
                    attune_common::config::app_default_execution_timeout_seconds() as i32,
                ),
                result: Some(cache_iteration_terminal_result(state)),
                workflow_task: Some(metadata),
            },
            task_snapshot,
            workflow_execution_id,
            &task_node.name,
            None,
        )
        .await?;
        let execution = result.execution;
        if result.created {
            let binding = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::workflow_schema(
                &mut *conn, parent_execution.id, task_snapshot,
            ).await?;
            attune_common::repositories::schema_contract::SchemaContractRepository::attach(
                &mut *conn,
                attune_common::repositories::schema_contract::BindingOwner::Execution,
                execution.id,
                &binding,
            )
            .await?;
        }
        pending_completions.push(PendingExecutionCompleted {
            execution_id: execution.id,
            action_id: task_action.id,
            action_ref: action_ref.to_string(),
            status,
            result: execution.result,
            completed_at: Utc::now(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn refill_cache_iteration_with_conn(
        conn: &mut PgConnection,
        effect_fence: Option<&attune_common::repositories::runtime_authority::ApprovalEffectFence>,
        parent_execution: &Execution,
        task_node: &crate::workflow::graph::TaskNode,
        task_action: &Action,
        task_snapshot: &ExecutionExecutableSnapshot,
        action_ref: &str,
        wf_ctx: &WorkflowContext,
        encryption_key: Option<&str>,
        triggered_by: Option<&str>,
        mut iteration: attune_common::models::WorkflowCacheIteration,
        recovery: Option<&attune_common::repositories::workflow_recovery::RecoveryCacheStart>,
        pending_messages: &mut WorkflowPublications,
        pending_completions: &mut Vec<PendingExecutionCompleted>,
    ) -> Result<()> {
        let attempt_summary = ExecutionRepository::summarize_workflow_task_latest_attempts(
            &mut *conn,
            iteration.workflow_execution,
            &iteration.task_name,
        )
        .await?;
        if attempt_summary.has_failed {
            WorkflowCacheIterationRepository::mark_terminal(
                &mut *conn,
                iteration.id,
                WorkflowCacheIterationState::Failed,
                Some("one or more cache iteration batches failed"),
            )
            .await?;
            return Ok(());
        }

        let in_flight = usize::try_from(attempt_summary.in_flight)?;
        let mut slots = usize::try_from(iteration.concurrency)?.saturating_sub(in_flight);
        if let Some(fence) = effect_fence {
            fence.ensure_fresh_on(conn).await?;
        }
        let task_timeout_seconds = Self::resolve_workflow_task_timeout(task_node, wf_ctx)?;
        let parent_execution_config = Self::restore_secret_entity(
            &mut *conn,
            encryption_key,
            ENTITY_EXECUTION_CONFIG,
            parent_execution.id,
            parent_execution.config.clone().unwrap_or(JsonValue::Null),
            parent_execution.id,
        )
        .await?;
        let mut exhausted = false;
        let mut created_batches = 0usize;
        loop {
            let batch_index = i32::try_from(iteration.next_batch_index)?;
            if let Some(reused) = recovery.and_then(|start| start.reused_membership(batch_index)) {
                iteration = WorkflowCacheIterationRepository::advance_reused_batch(
                    conn,
                    &iteration,
                    parent_execution.id,
                    reused,
                )
                .await?
                .ok_or_else(|| anyhow::anyhow!("Reused cache batch cursor did not advance"))?;
                if let Some(fence) = effect_fence {
                    fence.ensure_fresh_on(conn).await?;
                }
                continue;
            }
            if slots == 0 {
                break;
            }
            let mut entries = Vec::new();
            let mut entry_ids = Vec::new();
            let mut cursor = iteration.last_external_id.clone();
            let mut materialized_bytes = 0usize;
            let batched = iteration.batch_size > 1;
            let mut budget_exhausted = false;
            while entries.len() < usize::try_from(iteration.batch_size)? {
                let remaining = usize::try_from(iteration.batch_size)? - entries.len();
                let limit = usize::try_from(iteration.page_size)?.min(remaining);
                let remaining_bytes = usize::try_from(MAX_SCAN_MATERIALIZATION_BYTES)?
                    .saturating_sub(materialized_bytes);
                if remaining_bytes == 0 {
                    break;
                }
                let page = CacheEntryRepository::scan_pinned_page_with_budget_conn(
                    conn,
                    iteration.namespace,
                    iteration.generation,
                    cursor.as_deref(),
                    i64::try_from(limit)?,
                    i64::try_from(remaining_bytes)?,
                )
                .await?;
                if let Some(fence) = effect_fence {
                    fence.ensure_fresh_on(conn).await?;
                }
                if page.entries.is_empty() {
                    exhausted = true;
                    break;
                }
                for entry in page.entries {
                    let entry_id = entry.id;
                    if !try_materialize_cache_iteration_entry(
                        &mut entries,
                        &mut cursor,
                        &mut materialized_bytes,
                        entry,
                        batched,
                        usize::try_from(MAX_SCAN_MATERIALIZATION_BYTES)?,
                    )? {
                        budget_exhausted = true;
                        break;
                    }
                    entry_ids.push(entry_id);
                }
                if budget_exhausted {
                    break;
                }
                if !page.has_more {
                    exhausted = true;
                    break;
                }
            }
            if entries.is_empty() {
                break;
            }

            slots -= 1;
            let item = if iteration.batch_size == 1 {
                entries.remove(0)
            } else {
                JsonValue::Array(entries)
            };
            let batch_count = i32::try_from(entry_ids.len())?;
            let mut item_ctx = wf_ctx.clone();
            item_ctx.set_current_item(item, usize::try_from(batch_index)?);
            let item_ctx = Self::bind_workflow_task_keys(
                &mut *conn,
                parent_execution,
                task_node,
                &item_ctx,
                encryption_key,
            )
            .await?;
            let batch_timeout_seconds = Self::resolve_workflow_task_timeout(task_node, &item_ctx)?;
            let child_binding = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::workflow_schema(
                &mut *conn, parent_execution.id, task_snapshot,
            ).await?;
            let rendered_input = Self::render_workflow_task_input(
                parent_execution,
                &parent_execution_config,
                task_node,
                &child_binding,
                &item_ctx,
attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut *conn, parent_execution.id).await?,
)?;
            let task_config = if rendered_input.value.is_object()
                && !rendered_input
                    .value
                    .as_object()
                    .expect("checked object")
                    .is_empty()
            {
                Some(rendered_input.value.clone())
            } else {
                parent_execution.config.clone()
            };
            let permission_set_refs =
                Self::workflow_task_permission_set_refs(task_node, task_action, &item_ctx)?;
            let (worker_selector, worker_tolerations, worker_affinity) =
                Self::workflow_task_placement_overrides(task_node, &item_ctx)?;
            let workflow_task = WorkflowTaskMetadata {
                workflow_execution: iteration.workflow_execution,
                task_name: task_node.name.clone(),
                triggered_by: triggered_by.map(str::to_string),
                task_index: Some(batch_index),
                task_batch: Some(batch_count),
                retry_count: 0,
                max_retries: task_node
                    .retry
                    .as_ref()
                    .map(|retry| retry.count as i32)
                    .unwrap_or(0),
                next_retry_at: None,
                timeout_seconds: batch_timeout_seconds.map(|seconds| seconds as i32),
                timed_out: false,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            };
            let mut child_result =
                attune_common::repositories::execution_admission::ExecutionAdmissionRepository::create_workflow_task_if_absent_pinned_with_conn(
                    &mut *conn,
                    CreateExecutionInput {
                        action: Some(task_action.id),
                        action_ref: action_ref.to_string(),
                        config: task_config,
                        env_vars: parent_execution.env_vars.clone(),
                        parent: Some(parent_execution.id),
                        enforcement: parent_execution.enforcement,
                        executor: parent_execution.executor,
                        permission_set_refs,
                        artifact_retention_policy: parent_execution
                            .artifact_retention_policy
                            .or(task_action.artifact_retention_policy),
                        artifact_retention_limit: parent_execution
                            .artifact_retention_limit
                            .or(task_action.artifact_retention_limit),
                        worker_selector,
                        worker_tolerations,
                        worker_affinity,
                        worker: None,
                        status: ExecutionStatus::Requested,
                        trace_tag: Self::workflow_task_trace_tag(
                            task_node,
                            parent_execution,
                            &item_ctx,
                        )?,
                        timeout_seconds: Some(
                            batch_timeout_seconds
                                .map(|seconds| seconds as i32)
                                .or(task_action.timeout_seconds)
                                .unwrap_or(
                                    attune_common::config::app_default_execution_timeout_seconds()
                                        as i32,
                                ),
                        ),
                        result: None,
                        workflow_task: Some(workflow_task),
                    },
                    task_snapshot,
                    iteration.workflow_execution,
                    &task_node.name,
                    Some(batch_index),
                )
                .await?;
            if child_result.created {
                pending_messages.register_created(child_result.execution.id);
                created_batches += 1;
                attune_common::repositories::schema_contract::SchemaContractRepository::attach(
                    &mut *conn,
                    attune_common::repositories::schema_contract::BindingOwner::Execution,
                    child_result.execution.id,
                    &child_binding,
                )
                .await?;
                child_result.execution = Self::persist_execution_config_secrets_with_conn(
                    &mut *conn,
                    encryption_key,
                    child_result.execution.id,
                    &rendered_input.supplied,
                    rendered_input.secret_inputs,
                )
                .await?;
            }
            if let Some(fence) = effect_fence {
                fence.ensure_fresh_on(conn).await?;
            }
            if child_result.execution.status == ExecutionStatus::Requested {
                Self::publish_execution_requested_with_conn(
                    &mut *conn,
                    child_result.execution.id,
                    task_action.id,
                    action_ref,
                    parent_execution,
                    pending_messages,
                )
                .await?;
            }
            iteration = WorkflowCacheIterationRepository::advance_admitted_batch(
                conn,
                &iteration,
                child_result.execution.id,
                cursor
                    .as_deref()
                    .expect("non-empty cache batch has a cursor"),
                &entry_ids,
            )
            .await?
            .ok_or_else(|| anyhow::anyhow!("cache iteration cursor did not advance"))?;
            if let Some(fence) = effect_fence {
                fence.ensure_fresh_on(conn).await?;
            }
            if exhausted {
                break;
            }
        }

        if exhausted && in_flight == 0 && created_batches == 0 {
            WorkflowCacheIterationRepository::mark_terminal(
                &mut *conn,
                iteration.id,
                WorkflowCacheIterationState::Completed,
                None,
            )
            .await?;
            if iteration.dispatched_count == 0 {
                Self::create_cache_iteration_terminal_child_with_conn(
                    conn,
                    parent_execution,
                    task_node,
                    task_action,
                    task_snapshot,
                    action_ref,
                    iteration.workflow_execution,
                    triggered_by,
                    task_timeout_seconds,
                    WorkflowCacheIterationState::Completed,
                    pending_completions,
                )
                .await?;
            }
        }
        if let Some(fence) = effect_fence {
            fence.ensure_fresh_on(conn).await?;
        }
        Ok(())
    }

    /// Expand a `with_items` task into child executions.
    ///
    /// The `with_items` expression (e.g. `"{{ number_list }}"`) is resolved
    /// via the workflow context to produce a JSON array.  ALL child execution
    /// records are created in the database up front so that the sibling-count
    /// query in [`advance_workflow`] sees the complete set.
    ///
    /// When a `concurrency` limit is set on the task, only the first
    /// `concurrency` items are published to the message queue.  The remaining
    /// children stay at `Requested` status in the database.  As each item
    /// completes, [`advance_workflow`] publishes the next `Requested` sibling
    /// to keep the concurrency window full.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_with_items_task(
        pool: &PgPool,
        publisher: &Publisher,
        parent_execution: &Execution,
        workflow_execution_id: &i64,
        task_node: &crate::workflow::graph::TaskNode,
        task_action: &Action,
        task_snapshot: &ExecutionExecutableSnapshot,
        action_ref: &str,
        with_items_expr: &str,
        wf_ctx: &WorkflowContext,
        encryption_key: Option<&str>,
        triggered_by: Option<&str>,
    ) -> Result<()> {
        // Resolve the with_items expression to a JSON array
        let items_value = wf_ctx
            .render_json_with_sensitivity(&JsonValue::String(with_items_expr.to_string()))
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to resolve with_items expression '{}' for task '{}': {}",
                    with_items_expr,
                    task_node.name,
                    e
                )
            })?;

        let array_source = items_value.value.is_array();
        let item_sources = items_value.secret_path_sources;
        let items = match items_value.value.as_array() {
            Some(arr) => arr.clone(),
            None => {
                warn!(
                    "with_items for task '{}' resolved to a non-array value. \
                     Wrapping in single-element array.",
                    task_node.name
                );
                vec![items_value.value]
            }
        };
        let items = iteration_items(items, task_node.batch_size);

        let total = items.len();
        let concurrency_limit = task_node.concurrency.unwrap_or(1);
        let dispatch_count = total.min(concurrency_limit);

        info!(
            "Expanding with_items for task '{}': {} items (concurrency: {}, dispatching first {})",
            task_node.name, total, concurrency_limit, dispatch_count
        );

        // Phase 1: Create ALL child execution records in the database.
        // Each row captures the fully-rendered input so we never need to
        // re-render templates later when publishing deferred items.
        let existing_children: Vec<(i64, i32, ExecutionStatus)> = sqlx::query_as(
            "SELECT id, COALESCE((workflow_task->>'task_index')::int, -1) as task_index, status \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND workflow_task->>'task_name' = $2 \
               AND workflow_task->>'task_index' IS NOT NULL \
             ORDER BY (workflow_task->>'task_index')::int ASC",
        )
        .bind(workflow_execution_id.to_string())
        .bind(task_node.name.as_str())
        .fetch_all(pool)
        .await?;

        let existing_by_index: std::collections::HashMap<usize, (i64, ExecutionStatus)> =
            existing_children
                .into_iter()
                .filter_map(|(id, task_index, status)| {
                    usize::try_from(task_index)
                        .ok()
                        .map(|index| (index, (id, status)))
                })
                .collect();

        let mut child_ids: Vec<i64> = Vec::with_capacity(total);

        let mut publication_receipts = TransactionInputReceipts::default();
        for (index, item) in items.iter().enumerate() {
            if let Some((existing_id, _)) = existing_by_index.get(&index) {
                child_ids.push(*existing_id);
                continue;
            }

            let mut item_ctx = wf_ctx.clone();
            item_ctx.set_current_item(item.clone(), index);
            item_ctx.set_current_item_sources(&iteration_item_sources(
                &item_sources,
                index,
                task_node.batch_size,
                array_source,
            ));
            let mut child_transaction = pool.begin().await?;
            let child_binding = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::workflow_schema(
                &mut child_transaction, parent_execution.id, task_snapshot,
            ).await?;
            let item_ctx = Self::bind_workflow_task_keys(
                &mut child_transaction,
                parent_execution,
                task_node,
                &item_ctx,
                encryption_key,
            )
            .await?;

            let parent_execution_config = Self::restore_secret_entity_from_pool(
                pool,
                encryption_key,
                ENTITY_EXECUTION_CONFIG,
                parent_execution.id,
                parent_execution.config.clone().unwrap_or(JsonValue::Null),
                parent_execution.id,
            )
            .await?;
            let rendered_input = Self::render_workflow_task_input(
                parent_execution,
                &parent_execution_config,
                task_node,
                &child_binding,
                &item_ctx,
attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut *pool.acquire().await?, parent_execution.id).await?,
)?;

            // Store as flat parameters (consistent with manual and rule-triggered
            // executions) — no {"parameters": ...} wrapper.
            let task_config: Option<JsonValue> = if rendered_input.value.is_object()
                && !rendered_input.value.as_object().unwrap().is_empty()
            {
                Some(rendered_input.value.clone())
            } else {
                parent_execution.config.clone()
            };

            let permission_set_refs =
                Self::workflow_task_permission_set_refs(task_node, task_action, &item_ctx)?;
            let (worker_selector, worker_tolerations, worker_affinity) =
                Self::workflow_task_placement_overrides(task_node, &item_ctx)?;
            let item_timeout_seconds = Self::resolve_workflow_task_timeout(task_node, &item_ctx)?;

            let workflow_task = WorkflowTaskMetadata {
                workflow_execution: *workflow_execution_id,
                task_name: task_node.name.clone(),
                triggered_by: triggered_by.map(String::from),
                task_index: Some(index as i32),
                task_batch: None,
                retry_count: 0,
                max_retries: task_node
                    .retry
                    .as_ref()
                    .map(|r| r.count as i32)
                    .unwrap_or(0),
                next_retry_at: None,
                timeout_seconds: item_timeout_seconds.map(|seconds| seconds as i32),
                timed_out: false,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            };

            let child_execution_result =
                attune_common::repositories::execution_admission::ExecutionAdmissionRepository::create_workflow_task_if_absent_pinned_with_conn(
                    &mut child_transaction,
                    CreateExecutionInput {
                        action: Some(task_action.id),
                        action_ref: action_ref.to_string(),
                        config: task_config,
                        env_vars: parent_execution.env_vars.clone(),
                        parent: Some(parent_execution.id),
                        enforcement: parent_execution.enforcement,
                        executor: parent_execution.executor,
                        permission_set_refs,
                        artifact_retention_policy: parent_execution
                            .artifact_retention_policy
                            .or(task_action.artifact_retention_policy),
                        artifact_retention_limit: parent_execution
                            .artifact_retention_limit
                            .or(task_action.artifact_retention_limit),
                        worker_selector,
                        worker_tolerations,
                        worker_affinity,
                        worker: None,
                        status: ExecutionStatus::Requested,
                        trace_tag: Self::workflow_task_trace_tag(
                            task_node,
                            parent_execution,
                            &item_ctx,
                        )?,
                        timeout_seconds: Some(
                            item_timeout_seconds
                                .map(|seconds| seconds as i32)
                                .or(task_action.timeout_seconds)
                                .unwrap_or(
                                    attune_common::config::app_default_execution_timeout_seconds()
                                        as i32,
                                ),
                        ),
                        result: None,
                        workflow_task: Some(workflow_task),
                    },
                    task_snapshot,
                    *workflow_execution_id,
                    &task_node.name,
                    Some(index as i32),
                )
                .await?;
            let mut child_execution = child_execution_result.execution;
            let mut input_receipts = TransactionInputReceipts::default();
            if child_execution_result.created {
                attune_common::repositories::schema_contract::SchemaContractRepository::attach(
                    &mut child_transaction,
                    attune_common::repositories::schema_contract::BindingOwner::Execution,
                    child_execution.id,
                    &child_binding,
                )
                .await?;
                let prepared = Self::persist_prepared_execution_inputs_with_conn(
                    &mut child_transaction,
                    encryption_key,
                    child_execution.id,
                    &rendered_input.supplied,
                    rendered_input.secret_inputs,
                )
                .await?;
                child_execution = input_receipts.retain(prepared);
            } else if child_execution.status == ExecutionStatus::Requested {
                input_receipts
                    .retain_existing(&mut child_transaction, &child_execution, encryption_key)
                    .await?;
            }
            input_receipts
                .ensure_fresh_on(&mut child_transaction)
                .await?;
            child_transaction.commit().await?;
            input_receipts.ensure_fresh()?;
            publication_receipts.append_committed(input_receipts);

            if child_execution_result.created {
                info!(
                    "Created with_items child execution {} for task '{}' item {} \
                     (action '{}', workflow_execution {})",
                    child_execution.id, task_node.name, index, action_ref, workflow_execution_id
                );
            } else {
                debug!(
                    "Reusing with_items child execution {} for task '{}' item {} \
                     (workflow_execution {})",
                    child_execution.id, task_node.name, index, workflow_execution_id
                );
            }

            child_ids.push(child_execution.id);
        }

        // Phase 2: Publish only the first `dispatch_count` to the MQ.
        // The rest stay at Requested status until advance_workflow picks
        // them up as earlier items complete.
        for &child_id in child_ids.iter().take(dispatch_count) {
            let child = ExecutionRepository::find_by_id(pool, child_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Execution {} not found", child_id))?;

            if child.status == ExecutionStatus::Requested {
                // Fast-path reuse skipped creation. Validate its original
                // persisted seal in a fresh transaction, without resealing it.
                if !publication_receipts.contains(child.id) {
                    let mut validation = pool.begin().await?;
                    let mut receipts = TransactionInputReceipts::default();
                    receipts
                        .retain_existing(&mut validation, &child, encryption_key)
                        .await?;
                    receipts.ensure_fresh_on(&mut validation).await?;
                    validation.commit().await?;
                    receipts.ensure_fresh()?;
                    publication_receipts.append_committed(receipts);
                }
                let pending = PreparedWorkflowInputPublications::prepare_pending_data(
                    &child,
                    task_action.id,
                    action_ref,
                    parent_execution,
                )?;
                // This checks after previous children. The publisher can still
                // await channel readiness or retry; proposal 05 treats that
                // separate boundary and documents the remaining driver limit.
                publication_receipts.ensure_execution_fresh(child.id)?;
                Self::publish_execution_requested_payload_guarded(
                    publisher,
                    pending,
                    publication_receipts.publication_wait_deadline(child.id)?,
                    &|| publication_receipts.ensure_execution_fresh(child.id),
                )
                .await?;
            }
        }

        info!(
            "Dispatched {} of {} with_items child executions for task '{}'",
            dispatch_count, total, task_node.name
        );

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_with_items_task_with_conn(
        conn: &mut PgConnection,
        parent_execution: &Execution,
        workflow_execution_id: &i64,
        task_node: &crate::workflow::graph::TaskNode,
        task_action: &Action,
        task_snapshot: &ExecutionExecutableSnapshot,
        action_ref: &str,
        with_items_expr: &str,
        wf_ctx: &WorkflowContext,
        encryption_key: Option<&str>,
        triggered_by: Option<&str>,
        pending_messages: &mut WorkflowPublications,
    ) -> Result<()> {
        let membership = WorkflowRecoveryRepository::retained_item_membership(
            conn,
            *workflow_execution_id,
            &task_node.name,
        )
        .await?;
        let existing_membership = membership.is_some();
        let reused_items = if existing_membership {
            WorkflowRecoveryRepository::reused_iteration_items(
                conn,
                parent_execution.id,
                &task_node.name,
            )
            .await?
        } else {
            Default::default()
        };
        let items_value = match membership {
            Some(items) => RenderedJson::plain(items),
            None => wf_ctx
                .render_json_with_sensitivity(&JsonValue::String(with_items_expr.to_string()))
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to resolve with_items expression '{}' for task '{}': {}",
                        with_items_expr,
                        task_node.name,
                        e
                    )
                })?,
        };

        let array_source = items_value.value.is_array();
        let item_sources = &items_value.secret_path_sources;
        let items = match items_value.value.as_array() {
            Some(arr) => arr.clone(),
            None => {
                warn!(
                    "with_items for task '{}' resolved to a non-array value. \
                     Wrapping in single-element array.",
                    task_node.name
                );
                vec![items_value.value.clone()]
            }
        };
        let items = iteration_items(items, task_node.batch_size);

        let total = items.len();
        let concurrency_limit = task_node.concurrency.unwrap_or(1);
        let dispatch_count = total
            .saturating_sub(reused_items.len())
            .min(concurrency_limit);

        info!(
            "Expanding with_items for task '{}': {} items (concurrency: {}, dispatching first {})",
            task_node.name, total, concurrency_limit, dispatch_count
        );

        let existing_children: Vec<(i64, i32, ExecutionStatus)> = sqlx::query_as(
            "SELECT id, COALESCE((workflow_task->>'task_index')::int, -1) as task_index, status \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND workflow_task->>'task_name' = $2 \
               AND workflow_task->>'task_index' IS NOT NULL \
             ORDER BY (workflow_task->>'task_index')::int ASC",
        )
        .bind(workflow_execution_id.to_string())
        .bind(task_node.name.as_str())
        .fetch_all(&mut *conn)
        .await?;
        let mut public_membership = !existing_membership && existing_children.is_empty();

        let existing_by_index: HashMap<usize, (i64, ExecutionStatus)> = existing_children
            .into_iter()
            .filter_map(|(id, task_index, status)| {
                usize::try_from(task_index)
                    .ok()
                    .map(|index| (index, (id, status)))
            })
            .collect();

        let mut child_ids: Vec<i64> = Vec::with_capacity(total);

        for (index, item) in items.iter().enumerate() {
            if reused_items.contains_key(&(index as i32)) {
                continue;
            }
            if let Some((existing_id, _)) = existing_by_index.get(&index) {
                child_ids.push(*existing_id);
                continue;
            }

            let mut item_ctx = wf_ctx.clone();
            item_ctx.set_current_item(item.clone(), index);
            item_ctx.set_current_item_sources(&iteration_item_sources(
                item_sources,
                index,
                task_node.batch_size,
                array_source,
            ));
            let item_ctx = Self::bind_workflow_task_keys(
                &mut *conn,
                parent_execution,
                task_node,
                &item_ctx,
                encryption_key,
            )
            .await?;

            let parent_execution_config = Self::restore_secret_entity(
                &mut *conn,
                encryption_key,
                ENTITY_EXECUTION_CONFIG,
                parent_execution.id,
                parent_execution.config.clone().unwrap_or(JsonValue::Null),
                parent_execution.id,
            )
            .await?;
            let child_binding = attune_common::repositories::execution_admission::ExecutionAdmissionRepository::workflow_schema(
                &mut *conn, parent_execution.id, task_snapshot,
            ).await?;
            let rendered_input = Self::render_workflow_task_input(
                parent_execution,
                &parent_execution_config,
                task_node,
                &child_binding,
                &item_ctx,
attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut *conn, parent_execution.id).await?,
)?;
            public_membership &= rendered_input.secret_inputs.is_empty();

            let task_config: Option<JsonValue> = if rendered_input.value.is_object()
                && !rendered_input.value.as_object().unwrap().is_empty()
            {
                Some(rendered_input.value.clone())
            } else {
                parent_execution.config.clone()
            };

            let permission_set_refs =
                Self::workflow_task_permission_set_refs(task_node, task_action, &item_ctx)?;
            let (worker_selector, worker_tolerations, worker_affinity) =
                Self::workflow_task_placement_overrides(task_node, &item_ctx)?;
            let item_timeout_seconds = Self::resolve_workflow_task_timeout(task_node, &item_ctx)?;

            let workflow_task = WorkflowTaskMetadata {
                workflow_execution: *workflow_execution_id,
                task_name: task_node.name.clone(),
                triggered_by: triggered_by.map(String::from),
                task_index: Some(index as i32),
                task_batch: None,
                retry_count: 0,
                max_retries: task_node
                    .retry
                    .as_ref()
                    .map(|r| r.count as i32)
                    .unwrap_or(0),
                next_retry_at: None,
                timeout_seconds: item_timeout_seconds.map(|seconds| seconds as i32),
                timed_out: false,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            };

            let child_execution_result =
                attune_common::repositories::execution_admission::ExecutionAdmissionRepository::create_workflow_task_if_absent_pinned_with_conn(
                    &mut *conn,
                    CreateExecutionInput {
                        action: Some(task_action.id),
                        action_ref: action_ref.to_string(),
                        config: task_config,
                        env_vars: parent_execution.env_vars.clone(),
                        parent: Some(parent_execution.id),
                        enforcement: parent_execution.enforcement,
                        executor: parent_execution.executor,
                        permission_set_refs,
                        artifact_retention_policy: parent_execution
                            .artifact_retention_policy
                            .or(task_action.artifact_retention_policy),
                        artifact_retention_limit: parent_execution
                            .artifact_retention_limit
                            .or(task_action.artifact_retention_limit),
                        worker_selector,
                        worker_tolerations,
                        worker_affinity,
                        worker: None,
                        status: ExecutionStatus::Requested,
                        trace_tag: Self::workflow_task_trace_tag(
                            task_node,
                            parent_execution,
                            &item_ctx,
                        )?,
                        timeout_seconds: Some(
                            item_timeout_seconds
                                .map(|seconds| seconds as i32)
                                .or(task_action.timeout_seconds)
                                .unwrap_or(
                                    attune_common::config::app_default_execution_timeout_seconds()
                                        as i32,
                                ),
                        ),
                        result: None,
                        workflow_task: Some(workflow_task),
                    },
                    task_snapshot,
                    *workflow_execution_id,
                    &task_node.name,
                    Some(index as i32),
                )
                .await?;
            let mut child_execution = child_execution_result.execution;
            if child_execution_result.created {
                pending_messages.register_created(child_execution.id);
                attune_common::repositories::schema_contract::SchemaContractRepository::attach(
                    &mut *conn,
                    attune_common::repositories::schema_contract::BindingOwner::Execution,
                    child_execution.id,
                    &child_binding,
                )
                .await?;
                child_execution = Self::persist_execution_config_secrets_with_conn(
                    &mut *conn,
                    encryption_key,
                    child_execution.id,
                    &rendered_input.supplied,
                    rendered_input.secret_inputs,
                )
                .await?;
            }

            if child_execution_result.created {
                info!(
                    "Created with_items child execution {} for task '{}' item {} \
                     (action '{}', workflow_execution {})",
                    child_execution.id, task_node.name, index, action_ref, workflow_execution_id
                );
            } else {
                debug!(
                    "Reusing with_items child execution {} for task '{}' item {} \
                     (workflow_execution {})",
                    child_execution.id, task_node.name, index, workflow_execution_id
                );
            }

            child_ids.push(child_execution.id);
        }

        if public_membership {
            WorkflowRecoveryRepository::record_item_membership(
                conn,
                *workflow_execution_id,
                parent_execution.id,
                &task_node.name,
                &items_value,
            )
            .await?;
        }
        for &child_id in child_ids.iter().take(dispatch_count) {
            let child = ExecutionRepository::find_by_id(&mut *conn, child_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Execution {} not found", child_id))?;

            if child.status == ExecutionStatus::Requested {
                Self::publish_execution_requested_with_conn(
                    &mut *conn,
                    child_id,
                    task_action.id,
                    action_ref,
                    parent_execution,
                    pending_messages,
                )
                .await?;
            }
        }

        info!(
            "Dispatched {} of {} with_items child executions for task '{}'",
            dispatch_count, total, task_node.name
        );

        Ok(())
    }

    /// Publish an `ExecutionRequested` message for an existing execution row.
    ///
    /// Used to MQ-publish child executions that were created in the database
    /// but not yet dispatched (deferred by concurrency limiting).
    async fn publish_execution_requested(
        pool: &PgPool,
        publisher: &Publisher,
        execution_id: i64,
        action_id: i64,
        action_ref: &str,
        parent_execution: &Execution,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        let mut validation = pool.begin().await?;
        let child = ExecutionRepository::find_by_id(&mut *validation, execution_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Execution {} not found", execution_id))?;

        let pending = PendingExecutionRequested {
            execution_id: child.id,
            action_id,
            action_ref: action_ref.to_string(),
            parent_id: parent_execution.id,
            enforcement_id: parent_execution.enforcement,
            config: child.config.clone(),
            release_id: child.pack_release,
            release_digest: child.pack_release_digest.clone(),
        };
        let mut publications = WorkflowPublications::default();
        publications.push(pending.clone());
        let input_publications = PreparedWorkflowInputPublications::prepare(
            &mut validation,
            &publications,
            encryption_key,
        )
        .await?;
        input_publications.ensure_fresh_on(&mut validation).await?;
        validation.commit().await?;
        input_publications.ensure_fresh()?;
        input_publications.ensure_child_fresh(child.id)?;
        Self::publish_execution_requested_payload_guarded(
            publisher,
            pending,
            input_publications.publication_wait_deadline(child.id)?,
            &|| input_publications.ensure_child_fresh(child.id),
        )
        .await?;

        debug!(
            "Published deferred ExecutionRequested for child execution {}",
            execution_id
        );

        Ok(())
    }

    async fn publish_execution_requested_payload(
        publisher: &Publisher,
        pending: PendingExecutionRequested,
    ) -> Result<()> {
        // Native callers retain their existing stronger prepared plans. This
        // ordinary helper's policy is unchanged for those callers.
        Self::publish_execution_requested_payload_ordinary(publisher, pending).await
    }

    async fn publish_input_envelope_guarded<F>(
        publisher: &Publisher,
        envelope: &MessageEnvelope<ExecutionRequestedPayload>,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
        fresh: &F,
    ) -> Result<()>
    where
        F: Fn() -> Result<()> + Sync,
    {
        use attune_common::mq::publisher::GuardedPublicationError;
        match publisher
            .publish_envelope_guarded(envelope, deadline, fresh)
            .await
        {
            Ok(()) => Ok(()),
            Err(GuardedPublicationError::Guard(error)) => Err(error),
            Err(GuardedPublicationError::Transport(error)) => Err(error.into()),
        }
    }

    async fn publish_execution_requested_payload_guarded<F>(
        publisher: &Publisher,
        pending: PendingExecutionRequested,
        deadline: Option<chrono::DateTime<chrono::Utc>>,
        fresh: &F,
    ) -> Result<()>
    where
        F: Fn() -> Result<()> + Sync,
    {
        let payload = ExecutionRequestedPayload {
            execution_id: pending.execution_id,
            action_id: Some(pending.action_id),
            action_ref: pending.action_ref,
            parent_id: Some(pending.parent_id),
            enforcement_id: pending.enforcement_id,
            config: pending.config,
            release_id: pending.release_id,
            release_digest: pending.release_digest,
        };
        let envelope = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
            .with_source("executor-scheduler");
        Self::publish_input_envelope_guarded(publisher, &envelope, deadline, fresh).await
    }

    async fn publish_execution_requested_payload_ordinary(
        publisher: &Publisher,
        pending: PendingExecutionRequested,
    ) -> Result<()> {
        let payload = ExecutionRequestedPayload {
            execution_id: pending.execution_id,
            action_id: Some(pending.action_id),
            action_ref: pending.action_ref,
            parent_id: Some(pending.parent_id),
            enforcement_id: pending.enforcement_id,
            config: pending.config,
            release_id: pending.release_id,
            release_digest: pending.release_digest,
        };

        let envelope = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
            .with_source("executor-scheduler");

        publisher.publish_envelope(&envelope).await?;

        debug!(
            "Published deferred ExecutionRequested for child execution {}",
            envelope.payload.execution_id
        );

        Ok(())
    }

    /// Queued root workflows need the same fenced acknowledgement consumer as
    /// workers. Ordinary roots keep their existing notification behavior.
    fn workflow_completion_publication<'a>(
        conn: &'a mut PgConnection,
        execution: &'a Execution,
    ) -> futures::future::BoxFuture<'a, Result<Option<PendingExecutionCompleted>>> {
        Box::pin(async move {
            if execution.parent.is_none() {
                let active_dispatch = attune_common::repositories::work_queue::WorkQueueDispatchRepository::find_by_execution(
                    &mut *conn, execution.id,
                ).await?.is_some_and(|dispatch| matches!(
                    dispatch.status,
                    attune_common::models::WorkQueueDispatchStatus::Leased
                        | attune_common::models::WorkQueueDispatchStatus::Dispatched
                ));
                if !active_dispatch
                    && !(execution.status == ExecutionStatus::Failed
                        && WorkflowRecoveryRepository::context(conn, execution.id)
                            .await?
                            .is_some_and(|recovery| recovery.queue_handoff))
                {
                    return Ok(None);
                }
            }
            Ok(Some(PendingExecutionCompleted {
                execution_id: execution.id,
                action_id: execution.action.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Completed workflow execution {} has no action id",
                        execution.id,
                    )
                })?,
                action_ref: execution.action_ref.clone(),
                status: execution.status,
                result: execution.result.clone(),
                completed_at: execution.updated,
            }))
        })
    }

    async fn publish_execution_completed_payload(
        publisher: &Publisher,
        pending: PendingExecutionCompleted,
    ) -> Result<()> {
        let envelope = MessageEnvelope::new(
            MessageType::ExecutionCompleted,
            ExecutionCompletedPayload {
                execution_id: pending.execution_id,
                action_id: pending.action_id,
                action_ref: pending.action_ref,
                status: match pending.status {
                    ExecutionStatus::Completed => "completed".to_string(),
                    ExecutionStatus::Failed => "failed".to_string(),
                    ExecutionStatus::Timeout => "timeout".to_string(),
                    ExecutionStatus::Cancelled => "cancelled".to_string(),
                    other => format!("{:?}", other).to_lowercase(),
                },
                result: pending.result,
                completed_at: pending.completed_at,
            },
        )
        .with_source("executor-scheduler");

        publisher.publish_envelope(&envelope).await?;

        debug!(
            "Published synthetic ExecutionCompleted for workflow execution {}",
            envelope.payload.execution_id
        );

        Ok(())
    }

    async fn publish_execution_requested_with_conn(
        conn: &mut PgConnection,
        execution_id: i64,
        action_id: i64,
        action_ref: &str,
        parent_execution: &Execution,
        pending_messages: &mut WorkflowPublications,
    ) -> Result<()> {
        let child = ExecutionRepository::find_by_id(&mut *conn, execution_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Execution {} not found", execution_id))?;

        pending_messages.push(PendingExecutionRequested {
            execution_id: child.id,
            action_id,
            action_ref: action_ref.to_string(),
            parent_id: parent_execution.id,
            enforcement_id: parent_execution.enforcement,
            config: child.config.clone(),
            release_id: child.pack_release,
            release_digest: child.pack_release_digest.clone(),
        });

        Ok(())
    }

    async fn collect_reconcilable_workflow_messages_with_conn(
        conn: &mut PgConnection,
        parent_execution: &Execution,
        workflow_execution_id: i64,
        pending_messages: &mut WorkflowPublications,
        pending_completions: &mut Vec<PendingExecutionCompleted>,
    ) -> Result<()> {
        let parent_execution = ExecutionRepository::find_by_id(&mut *conn, parent_execution.id)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Workflow parent execution {} disappeared during reconciliation",
                    parent_execution.id
                )
            })?;
        let children = ExecutionRepository::find_by_parent(&mut *conn, parent_execution.id).await?;
        for child in children {
            let belongs_to_workflow = child
                .workflow_task
                .as_ref()
                .is_some_and(|task| task.workflow_execution == workflow_execution_id);
            if !belongs_to_workflow
                || child.status != ExecutionStatus::Requested
                || pending_messages
                    .iter()
                    .any(|pending| pending.execution_id == child.id)
            {
                continue;
            }
            let action_id = child.action.ok_or_else(|| {
                anyhow::anyhow!("Requested workflow child {} has no action id", child.id)
            })?;
            pending_messages.push(PendingExecutionRequested {
                execution_id: child.id,
                action_id,
                action_ref: child.action_ref,
                parent_id: parent_execution.id,
                enforcement_id: parent_execution.enforcement,
                config: child.config,
                release_id: child.pack_release,
                release_digest: child.pack_release_digest,
            });
        }

        if parent_execution.parent.is_some()
            && matches!(
                parent_execution.status,
                ExecutionStatus::Completed
                    | ExecutionStatus::Failed
                    | ExecutionStatus::Timeout
                    | ExecutionStatus::Cancelled
            )
            && !pending_completions
                .iter()
                .any(|pending| pending.execution_id == parent_execution.id)
        {
            let action_id = parent_execution.action.ok_or_else(|| {
                anyhow::anyhow!(
                    "Terminal nested workflow execution {} has no action id",
                    parent_execution.id
                )
            })?;
            pending_completions.push(PendingExecutionCompleted {
                execution_id: parent_execution.id,
                action_id,
                action_ref: parent_execution.action_ref.clone(),
                status: parent_execution.status,
                result: parent_execution.result.clone(),
                completed_at: parent_execution.updated,
            });
        }

        Ok(())
    }

    /// Publish the next `Requested`-status with_items siblings to fill freed
    /// concurrency slots.
    ///
    /// When a with_items child completes, this method queries for siblings
    /// that are still at `Requested` status (created in DB but never
    /// published to MQ) and publishes enough of them to restore the
    /// concurrency window.
    ///
    /// Returns the number of items dispatched.
    #[allow(dead_code)]
    async fn publish_pending_with_items_children(
        pool: &PgPool,
        publisher: &Publisher,
        parent_execution: &Execution,
        workflow_execution_id: i64,
        task_name: &str,
        slots: usize,
        encryption_key: Option<&str>,
    ) -> Result<usize> {
        if slots == 0 {
            return Ok(0);
        }

        // Find siblings still at Requested status, ordered by task_index.
        let pending_rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, COALESCE(action, 0) as action_id \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND workflow_task->>'task_name' = $2 \
               AND status = 'requested' \
             ORDER BY (workflow_task->>'task_index')::int ASC \
             LIMIT $3",
        )
        .bind(workflow_execution_id.to_string())
        .bind(task_name)
        .bind(slots as i64)
        .fetch_all(pool)
        .await?;

        let mut dispatched = 0usize;
        for (child_id, action_id) in &pending_rows {
            // Read action_ref from the execution row
            let child = ExecutionRepository::find_by_id(pool, *child_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Pending fanout child disappeared"))?;
            Self::publish_execution_requested(
                pool,
                publisher,
                *child_id,
                *action_id,
                &child.action_ref,
                parent_execution,
                encryption_key,
            )
            .await?;
            dispatched += 1;
        }

        if dispatched > 0 {
            info!(
                "Published {} pending with_items children for task '{}' \
                 (workflow_execution {})",
                dispatched, task_name, workflow_execution_id
            );
        }

        Ok(dispatched)
    }

    async fn publish_pending_with_items_children_with_conn(
        conn: &mut PgConnection,
        parent_execution: &Execution,
        workflow_execution_id: i64,
        task_name: &str,
        slots: usize,
        pending_messages: &mut WorkflowPublications,
    ) -> Result<usize> {
        if slots == 0 {
            return Ok(0);
        }

        let pending_rows: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, COALESCE(action, 0) as action_id \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND workflow_task->>'task_name' = $2 \
               AND status = 'requested' AND retry_count=0 AND original_execution IS NULL \
             ORDER BY (workflow_task->>'task_index')::int ASC \
             LIMIT $3",
        )
        .bind(workflow_execution_id.to_string())
        .bind(task_name)
        .bind(slots as i64)
        .fetch_all(&mut *conn)
        .await?;

        let mut dispatched = 0usize;
        for (child_id, action_id) in &pending_rows {
            let child = ExecutionRepository::find_by_id(&mut *conn, *child_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("Pending fanout child disappeared"))?;
            Self::publish_execution_requested_with_conn(
                &mut *conn,
                *child_id,
                *action_id,
                &child.action_ref,
                parent_execution,
                pending_messages,
            )
            .await?;
            dispatched += 1;
        }

        if dispatched > 0 {
            info!(
                "Published {} pending with_items children for task '{}' \
                 (workflow_execution {})",
                dispatched, task_name, workflow_execution_id
            );
        }

        Ok(dispatched)
    }

    /// Advance a workflow after a child task completes. Called from the
    /// completion listener when it detects that the completed execution has
    /// `workflow_task` metadata.
    ///
    /// This evaluates transitions from the completed task, schedules successor
    /// tasks, and completes the workflow when all tasks are done.
    pub(crate) async fn release_inquiry_waits(
        pool: &PgPool,
        publisher: &Publisher,
        inquiry_id: i64,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        Self::release_target_waits(
            pool,
            publisher,
            WorkflowTaskWaitTarget::Inquiry(inquiry_id),
            encryption_key,
        )
        .await
    }

    pub(crate) async fn release_target_waits(
        pool: &PgPool,
        publisher: &Publisher,
        target: WorkflowTaskWaitTarget,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        let waits = WorkflowTaskWaitRepository::find_reconcilable_by_target(pool, target).await?;
        for wait in waits {
            if Self::checkpoint_native_wait(pool, publisher, &wait, encryption_key).await? {
                continue;
            }
            let mut transaction = pool.begin().await?;
            CacheEntryRepository::protect_transaction(
                &mut transaction,
                CacheTransactionMode::PinMutation,
            )
            .await?;
            attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                &mut transaction,
            )
            .await?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(wait.workflow_execution)
                .execute(&mut *transaction)
                .await?;
            let workflow_execution = WorkflowExecutionRepository::find_by_id_for_update(
                &mut *transaction,
                wait.workflow_execution,
            )
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Workflow execution {} not found for task wait {}",
                    wait.workflow_execution,
                    wait.id
                )
            })?;
            let parent_execution =
                ExecutionRepository::find_by_id(&mut *transaction, workflow_execution.execution)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Parent execution {} not found for workflow execution {}",
                            workflow_execution.execution,
                            workflow_execution.id
                        )
                    })?;
            let terminal_delivery_pending = matches!(
                wait.state,
                WorkflowTaskWaitState::TimedOut | WorkflowTaskWaitState::Failed
            );
            let workflow_cancelled = matches!(
                workflow_execution.status,
                ExecutionStatus::Cancelled | ExecutionStatus::Canceling
            ) || matches!(
                parent_execution.status,
                ExecutionStatus::Cancelled | ExecutionStatus::Canceling
            );
            let workflow_finished = matches!(
                workflow_execution.status,
                ExecutionStatus::Completed
                    | ExecutionStatus::Failed
                    | ExecutionStatus::Timeout
                    | ExecutionStatus::Abandoned
            );
            if workflow_cancelled || (workflow_finished && !terminal_delivery_pending) {
                WorkflowTaskWaitRepository::transition_waiting(
                    &mut *transaction,
                    wait.id,
                    WorkflowTaskWaitState::Cancelled,
                    Some(serde_json::json!({"reason": "workflow is terminal"})),
                )
                .await?;
                transaction.commit().await?;
                if terminal_delivery_pending {
                    WorkflowTaskWaitRepository::mark_terminal_delivery_complete(pool, wait.id)
                        .await?;
                }
                continue;
            }

            if wait.state == WorkflowTaskWaitState::Waiting {
                match Self::resolve_task_wait_target(
                    &mut transaction,
                    parent_execution.id,
                    workflow_execution.id,
                    target,
                    &wait.task_name,
                )
                .await
                {
                    Ok(TargetResolution::Waiting | TargetResolution::Released(_)) => {}
                    Ok(TargetResolution::TimedOut(snapshot)) => {
                        WorkflowTaskWaitRepository::transition_waiting(
                            &mut *transaction,
                            wait.id,
                            WorkflowTaskWaitState::TimedOut,
                            Some(snapshot),
                        )
                        .await?;
                    }
                    Ok(TargetResolution::Failed(snapshot)) => {
                        WorkflowTaskWaitRepository::transition_waiting(
                            &mut *transaction,
                            wait.id,
                            WorkflowTaskWaitState::Failed,
                            Some(snapshot),
                        )
                        .await?;
                    }
                    Err(error) => {
                        let Some(prerequisite) = error.downcast_ref::<TaskWaitPrerequisiteError>()
                        else {
                            return Err(error);
                        };
                        WorkflowTaskWaitRepository::transition_waiting(
                            &mut *transaction,
                            wait.id,
                            WorkflowTaskWaitState::Failed,
                            Some(serde_json::json!({
                                "code": "task_wait_target_invalid",
                                "message": prerequisite.detail,
                            })),
                        )
                        .await?;
                    }
                }
            }

            let workflow_def = WorkflowDefinitionRepository::find_by_id_including_retired(
                &mut *transaction,
                workflow_execution.workflow_def,
            )
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Workflow definition {} not found for workflow execution {}",
                    workflow_execution.workflow_def,
                    workflow_execution.id
                )
            })?;
            let graph: TaskGraph = serde_json::from_value(workflow_execution.task_graph.clone())?;
            let task_node = graph.get_task(&wait.task_name).ok_or_else(|| {
                anyhow::anyhow!(
                    "Guarded task '{}' not found in workflow execution {} graph",
                    wait.task_name,
                    workflow_execution.id
                )
            })?;

            let restored_parent_config = Self::restore_secret_entity(
                &mut transaction,
                encryption_key,
                ENTITY_EXECUTION_CONFIG,
                parent_execution.id,
                parent_execution.config.clone().unwrap_or(JsonValue::Null),
                parent_execution.id,
            )
            .await?;
            let child_executions =
                ExecutionRepository::find_by_parent(&mut *transaction, parent_execution.id).await?;
            let recovery =
                WorkflowRecoveryRepository::context(&mut transaction, parent_execution.id).await?;
            let mut task_results = recovery::TaskResultViews::new(recovery.as_ref());
            for child in &child_executions {
                let Some(metadata) = child.workflow_task.as_ref() else {
                    continue;
                };
                if metadata.workflow_execution != workflow_execution.id
                    || !matches!(
                        child.status,
                        ExecutionStatus::Completed
                            | ExecutionStatus::Failed
                            | ExecutionStatus::Timeout
                    )
                {
                    continue;
                }
                let result = Self::restore_secret_entity(
                    &mut transaction,
                    encryption_key,
                    ENTITY_EXECUTION_RESULT,
                    child.id,
                    child
                        .result
                        .clone()
                        .unwrap_or_else(|| serde_json::json!({})),
                    parent_execution.id,
                )
                .await?;
                task_results.insert(metadata, child.id, workflow_result_view(&result));
            }
            let (task_results, iteration_result_source) = task_results.finish();
            let parameters = workflow_parameters_for_execution(
                &mut *transaction,
                parent_execution.id,
                extract_workflow_params(&Some(restored_parent_config)),
                &workflow_def.param_schema,
            )
            .await?;
            let stored_variables = Self::restore_workflow_variables(
                &mut transaction,
                encryption_key,
                &parent_execution,
                &workflow_execution.variables,
            )
            .await?;
            let mut wf_ctx =
                WorkflowContext::rebuild(parameters, &stored_variables.0, task_results);
            if let Some(recovery) = &recovery {
                recovery::restore_inquiry(recovery, &mut wf_ctx);
            }
            let native_closure = Self::bind_native_workflow_closure(
                &mut transaction,
                parent_execution.id,
                &wf_ctx,
                encryption_key,
            )
            .await?;
            wf_ctx.set_template_origin("workflow", &parent_execution.action_ref);
            Self::populate_workflow_pack_config(
                &mut transaction,
                &parent_execution,
                &mut wf_ctx,
                encryption_key,
            )
            .await?;
            for (path, source) in stored_variables.1 {
                wf_ctx.mark_secret_pointer_paths("workflow", &[path], |_| source.clone());
            }
            Self::mark_workflow_parameter_secret_sources(&wf_ctx, &parent_execution);
            Self::mark_workflow_task_result_secret_sources(
                &wf_ctx,
                &child_executions,
                workflow_execution.id,
                iteration_result_source,
            );
            Self::populate_task_wait_context(
                &mut transaction,
                workflow_execution.id,
                &mut wf_ctx,
                parent_execution.executor,
                encryption_key,
            )
            .await?;

            let mut pending_messages = WorkflowPublications::default();
            let mut pending_completions = Vec::new();
            let round_robin_counter = AtomicUsize::new(0);
            Self::activate_workflow_task_with_conn(
                &mut transaction,
                &round_robin_counter,
                &parent_execution,
                &workflow_execution.id,
                task_node,
                &wf_ctx,
                encryption_key,
                None,
                &mut pending_messages,
                &mut pending_completions,
            )
            .await?;
            let outcome = Self::advance_resolved_task_wait_with_conn(
                &mut transaction,
                &round_robin_counter,
                encryption_key,
                &parent_execution,
                workflow_execution.id,
                &wait.task_name,
                None,
            )
            .await?;
            pending_messages.extend(outcome.execution_requests);
            pending_completions.extend(outcome.completed_children);
            if let Some(closure) = &native_closure {
                closure.ensure_fresh_on(&mut transaction).await?;
            }
            pending_completions.extend(outcome.completed_execution);
            Self::collect_reconcilable_workflow_messages_with_conn(
                &mut transaction,
                &parent_execution,
                workflow_execution.id,
                &mut pending_messages,
                &mut pending_completions,
            )
            .await?;
            let input_publications = PreparedWorkflowInputPublications::prepare(
                &mut transaction,
                &pending_messages,
                encryption_key,
            )
            .await?;
            if let Some(closure) = &native_closure {
                closure.ensure_fresh_on(&mut transaction).await?;
            }
            input_publications.ensure_fresh_on(&mut transaction).await?;
            transaction.commit().await?;
            input_publications.ensure_fresh()?;
            if let Some(closure) = &native_closure {
                closure.ensure_fresh()?;
            }

            for pending in pending_messages.into_messages_after_preparation() {
                if let Some(closure) = &native_closure {
                    closure.ensure_fresh()?;
                }
                input_publications.ensure_child_fresh(pending.execution_id)?;
                let execution = pending.execution_id;
                let mut deadline = input_publications.publication_wait_deadline(execution)?;
                if let Some(closure) = &native_closure {
                    if let Some(candidate) = closure.publication_wait_deadline()? {
                        deadline = Some(deadline.map_or(candidate, |old| old.min(candidate)));
                    }
                }
                Self::publish_execution_requested_payload_guarded(
                    publisher,
                    pending,
                    deadline,
                    &|| {
                        if let Some(closure) = &native_closure {
                            closure.ensure_fresh()?;
                        }
                        input_publications.ensure_child_fresh(execution)
                    },
                )
                .await?;
                if let Some(closure) = &native_closure {
                    closure.ensure_fresh()?;
                }
            }
            for pending in pending_completions {
                if let Some(closure) = &native_closure {
                    closure.ensure_fresh()?;
                }
                Self::publish_execution_completed_payload(publisher, pending).await?;
                if let Some(closure) = &native_closure {
                    closure.ensure_fresh()?;
                }
            }
            WorkflowTaskWaitRepository::mark_terminal_delivery_complete(pool, wait.id).await?;
        }
        Ok(())
    }

    async fn prepare_native_transition_context(
        conn: &mut PgConnection,
        plan: &attune_common::repositories::native_transition_materialization::PreparedNativeTransitions,
        sources: &attune_common::repositories::native_input_origin::NativeInputClosure,
        encryption_key: Option<&str>,
    ) -> Result<WorkflowContext> {
        let workflow = plan.workflow();
        let parent = ExecutionRepository::find_by_id(&mut *conn, workflow.execution)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Native transition parent disappeared"))?;
        let parameters = sources
            .restore_prepared(
                conn,
                ENTITY_EXECUTION_CONFIG,
                parent.id,
                parent.config.clone().unwrap_or(JsonValue::Null),
                encryption_key,
            )
            .await?;
        let variables = sources
            .restore_prepared(
                conn,
                attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES,
                parent.id,
                workflow.variables.clone(),
                encryption_key,
            )
            .await?;
        let children = ExecutionRepository::find_by_parent(&mut *conn, parent.id).await?;
        let mut results = HashMap::new();
        for child in &children {
            if let Some(metadata) = &child.workflow_task {
                if metadata.workflow_execution == workflow.id
                    && matches!(
                        child.status,
                        ExecutionStatus::Completed
                            | ExecutionStatus::Failed
                            | ExecutionStatus::Timeout
                    )
                {
                    if let Some(result) = plan.native_result_view(child.id) {
                        results.insert(metadata.task_name.clone(), result.clone());
                        continue;
                    }
                    let result = sources
                        .restore_prepared(
                            conn,
                            ENTITY_EXECUTION_RESULT,
                            child.id,
                            child.result.clone().unwrap_or(serde_json::json!({})),
                            encryption_key,
                        )
                        .await?;
                    results.insert(metadata.task_name.clone(), workflow_result_view(&result));
                }
            }
        }
        let mut context = WorkflowContext::rebuild(
            extract_workflow_params(&Some(parameters)),
            &variables,
            results,
        );
        context.bind_native_input_closure(sources);
        context.set_template_origin("workflow", &parent.action_ref);
        Self::populate_workflow_pack_config(conn, &parent, &mut context, encryption_key).await?;
        for (path, source) in plan.variable_sources()? {
            context.mark_secret_pointer_paths("workflow", &[path], |_| source.clone());
        }
        context.retain_namespace_control_sources("workflow");
        Self::populate_task_wait_context(
            conn,
            workflow.id,
            &mut context,
            parent.executor,
            encryption_key,
        )
        .await?;
        Self::mark_workflow_parameter_secret_sources(&context, &parent);
        Self::mark_workflow_task_result_secret_sources(&context, &children, workflow.id, None);
        Ok(context)
    }

    /// The real predecessor is prepared before outer targets. A selected Wait
    /// never enters legacy synthetic-failure advancement.
    fn checkpoint_native_wait_successor<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        completed: &'a Execution,
        key: Option<&'a str>,
    ) -> futures::future::BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            use attune_common::repositories::{
                native_transition_materialization::NativeTransitionMaterializationRepository as Transitions,
                native_wait_materialization::{
                    InitialWaitApply, NativeInitialWaitMaterializationRepository as Initial,
                },
            };
            let Some(key) = key else { return Ok(false) };
            let mut tx = pool.begin().await?;
            CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation)
                .await?;
            attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
                .await?;
            let Some(predecessor) =
                Transitions::prepare_wait_successor(&mut tx, completed, key).await?
            else {
                tx.rollback().await?;
                return Ok(false);
            };
            let mut plan = Initial::prepare_successor(&mut tx, predecessor.clone(), key).await?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(plan.workflow())
                .execute(&mut *tx)
                .await?;
            predecessor.publish(&mut tx, key).await?;
            let children = match plan.apply(&mut tx, key).await? {
                InitialWaitApply::Existing => {
                    tx.rollback().await?;
                    return Ok(true);
                }
                InitialWaitApply::Registered(child) => child.into_iter().collect(),
                InitialWaitApply::Recovered(children) => children,
            };
            predecessor.ensure_fresh_on(&mut tx).await?;
            plan.ensure_fresh_on(&mut tx).await?;
            tx.commit().await?;
            predecessor.ensure_fresh()?;
            plan.ensure_fresh()?;
            for child in children {
                predecessor.ensure_fresh()?;
                plan.ensure_fresh()?;
                Self::publish_execution_requested_payload(
                    publisher,
                    PendingExecutionRequested {
                        execution_id: child.id,
                        action_id: child
                            .action
                            .ok_or_else(|| anyhow::anyhow!("Wait successor action is absent"))?,
                        action_ref: child.action_ref,
                        parent_id: child
                            .parent
                            .ok_or_else(|| anyhow::anyhow!("Wait successor parent is absent"))?,
                        enforcement_id: child.enforcement,
                        config: child.config,
                        release_id: child.pack_release,
                        release_digest: child.pack_release_digest,
                    },
                )
                .await?;
                predecessor.ensure_fresh()?;
                plan.ensure_fresh()?;
            }
            for completed in plan.completions() {
                predecessor.ensure_fresh()?;
                plan.ensure_fresh()?;
                Self::publish_execution_completed_payload(
                    publisher,
                    PendingExecutionCompleted {
                        execution_id: completed.id,
                        action_id: completed
                            .action
                            .ok_or_else(|| anyhow::anyhow!("Wait completion action is absent"))?,
                        action_ref: completed.action_ref.clone(),
                        status: completed.status,
                        result: completed.result.clone(),
                        completed_at: completed.updated,
                    },
                )
                .await?;
                predecessor.ensure_fresh()?;
                plan.ensure_fresh()?;
            }
            Ok(true)
        })
    }

    /// Native initial registration must precede the legacy workflow/FK locks.
    fn checkpoint_initial_native_wait<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        parent: &'a Execution,
        workflow: i64,
        task: &'a str,
        key: Option<&'a str>,
        triggered_by: Option<&'a str>,
    ) -> futures::future::BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            use attune_common::repositories::{
                execution_runtime_admission::ExecutionAdmissionRepository as Admissions,
                native_wait_materialization::{
                    InitialWaitApply, NativeInitialWaitMaterializationRepository as Initial,
                },
            };
            let native = {
                let mut conn = pool.acquire().await?;
                Admissions::is_recorded(&mut conn, parent.id).await?
            };
            if !native {
                return Ok(false);
            }
            if let Some(wait) =
                WorkflowTaskWaitRepository::find_by_workflow_task(pool, workflow, task).await?
            {
                Self::checkpoint_native_wait(pool, publisher, &wait, key).await?;
                return Ok(true);
            }
            let mut conn = attune_common::db::SessionLease::acquire(pool).await?;
            let mut prepared = None;
            let mut locked = false;
            let mut committed = false;
            let result = async {
                conn.begin_transaction().await?;
                CacheEntryRepository::protect_transaction(
                    &mut conn,
                    CacheTransactionMode::PinMutation,
                )
                .await?;
                attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                    &mut conn,
                )
                .await?;
                prepared = Initial::prepare(&mut conn, workflow, task, key, triggered_by).await?;
                let Some(plan) = prepared.as_mut() else {
                    conn.rollback_transaction().await?;
                    return Ok::<_, anyhow::Error>(false);
                };
                let key = key.ok_or_else(|| {
                    anyhow::anyhow!("Native initial wait encryption is unavailable")
                })?;
                sqlx::query("SELECT pg_advisory_lock($1)")
                    .bind(plan.workflow())
                    .execute(&mut *conn)
                    .await?;
                locked = true;
                let children = match plan.apply(&mut conn, key).await? {
                    InitialWaitApply::Existing => {
                        // Do not commit a losing factory's source-phase child or
                        // snapshot. The winner already registered atomically.
                        conn.rollback_transaction().await?;
                        return Ok(true);
                    }
                    InitialWaitApply::Registered(child) => child.into_iter().collect(),
                    InitialWaitApply::Recovered(children) => children,
                };
                plan.ensure_fresh_on(&mut conn).await?;
                conn.commit_transaction().await?;
                committed = true;
                plan.ensure_fresh()?;
                for child in children {
                    let pending = PendingExecutionRequested {
                        execution_id: child.id,
                        action_id: child.action.ok_or_else(|| {
                            anyhow::anyhow!("Native initial wait child action is absent")
                        })?,
                        action_ref: child.action_ref,
                        parent_id: child.parent.ok_or_else(|| {
                            anyhow::anyhow!("Native initial wait parent is absent")
                        })?,
                        enforcement_id: child.enforcement,
                        config: child.config,
                        release_id: child.pack_release,
                        release_digest: child.pack_release_digest,
                    };
                    plan.ensure_fresh()?;
                    Self::publish_execution_requested_payload(publisher, pending).await?;
                    plan.ensure_fresh()?;
                }
                for completed in plan.completions() {
                    let pending = PendingExecutionCompleted {
                        execution_id: completed.id,
                        action_id: completed.action.ok_or_else(|| {
                            anyhow::anyhow!("Native initial wait completion action is absent")
                        })?,
                        action_ref: completed.action_ref.clone(),
                        status: completed.status,
                        result: completed.result.clone(),
                        completed_at: Utc::now(),
                    };
                    plan.ensure_fresh()?;
                    Self::publish_execution_completed_payload(publisher, pending).await?;
                    plan.ensure_fresh()?;
                }
                if let Some(wait) = plan.terminal_wait() {
                    plan.ensure_fresh()?;
                    WorkflowTaskWaitRepository::mark_terminal_delivery_complete(&mut *conn, wait)
                        .await?;
                    plan.ensure_fresh()?;
                }
                Ok(true)
            }
            .await;
            if result.is_err() {
                let _ = conn.rollback_transaction().await;
            }
            let unlock = if locked {
                sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
                    .bind(prepared.as_ref().expect("locked initial wait").workflow())
                    .fetch_one(&mut *conn)
                    .await
                    .and_then(|unlocked| {
                        if unlocked {
                            Ok(())
                        } else {
                            Err(sqlx::Error::Protocol("session lock was not owned".into()))
                        }
                    })
            } else {
                Ok(())
            };
            if committed {
                prepared
                    .as_ref()
                    .expect("committed initial wait")
                    .ensure_fresh()?;
            }
            let handled = result?;
            unlock?;
            conn.release_clean();
            Ok(handled)
        })
    }

    /// This path starts its own source-first transaction. Never invoke it from
    /// an already target-locked activation/advance transaction.
    fn checkpoint_native_cache<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        parent: &'a Execution,
        task: &'a str,
        encryption_key: Option<&'a str>,
        completed: Option<&'a Execution>,
    ) -> futures::future::BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            use attune_common::repositories::native_cache_materialization::NativeCacheMaterializationRepository as Cache;
            if !Cache::supports_work(parent, task, completed) {
                return Ok(false);
            }
            let activation = !Cache::supports(parent, task);
            let Some(key) = encryption_key else {
                return Err(anyhow::anyhow!(
                    "Native cache checkpoint requires encryption"
                ));
            };
            let mut conn = attune_common::db::SessionLease::acquire(pool).await?;
            let mut locked = false;
            let mut plan = None;
            let mut sources = None;
            let result = async {
            conn.begin_transaction().await?;
            CacheEntryRepository::protect_transaction(&mut conn, CacheTransactionMode::PinMutation).await?;
            attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut conn).await?;
            let actual = ExecutionRepository::find_by_id(&mut *conn, parent.id).await?
                .ok_or_else(|| anyhow::anyhow!("Native cache parent disappeared"))?;
            if !attune_common::repositories::execution_runtime_admission::ExecutionAdmissionRepository::is_recorded(&mut conn, actual.id).await? {
                conn.rollback_transaction().await?;
                return Ok::<_, anyhow::Error>(false);
            }
            if actual.status != ExecutionStatus::Running {
                conn.rollback_transaction().await?;
                // Terminal-message reconciliation and cancellation finalization
                // remain with their existing owner. Do not swallow that work.
                return Ok(false);
            }
            let workflow = WorkflowExecutionRepository::find_by_execution(&mut *conn, actual.id).await?;
            if workflow.as_ref().is_none_or(|workflow| workflow.status != ExecutionStatus::Running || !workflow.failed_tasks.is_empty()) {
                conn.rollback_transaction().await?;
                return Ok(false);
            }
            if ExecutionRepository::summarize_workflow_task_latest_attempts(&mut *conn,
                workflow.as_ref().expect("running workflow").id, task).await?.has_failed {
                conn.rollback_transaction().await?;
                return Ok(false);
            }
            if let Some(completed) = completed {
                let child = ExecutionRepository::find_by_id(&mut *conn, completed.id).await?
                    .ok_or_else(|| anyhow::anyhow!("Native cache completion disappeared"))?;
                if child.parent != Some(actual.id) || child.status != ExecutionStatus::Completed
                    || child.workflow_task.as_ref().is_none_or(|metadata| metadata.task_name != task || metadata.task_index.is_none() != activation
                        || Some(metadata.workflow_execution) != workflow.as_ref().map(|workflow| workflow.id)) {
                    return Err(anyhow::anyhow!("Native cache completion does not match its real batch"));
                }
            }
            plan = Some(Cache::prepare_work(&mut conn, &actual, task, completed, key).await?);
            let completion_sources: Vec<_> = completed.iter().map(|child| child.id).collect();
            sources = Some(attune_common::repositories::native_input_origin::NativeInputOriginRepository::capture_with_key(
                &mut conn, actual.id, &completion_sources, Some(key)).await?);
            let prepared = plan.as_mut().expect("prepared cache checkpoint");
            sqlx::query("SELECT pg_advisory_lock($1)").bind(prepared.workflow()).execute(&mut *conn).await?;
            locked = true;
            let outcome = prepared.apply(&mut conn, key).await?;
            let pending = outcome.children.into_iter().map(|child| Ok::<_, anyhow::Error>(PendingExecutionRequested {
                execution_id: child.id, action_id: child.action.ok_or_else(|| anyhow::anyhow!("Native cache child action is absent"))?,
                action_ref: child.action_ref, parent_id: actual.id, enforcement_id: actual.enforcement,
                config: child.config, release_id: child.pack_release, release_digest: child.pack_release_digest,
            })).collect::<Result<Vec<_>>>()?;
            let completed = outcome.completed.map(|execution| Ok::<_, anyhow::Error>(PendingExecutionCompleted {
                execution_id: execution.id, action_id: execution.action.ok_or_else(|| anyhow::anyhow!("Native cache parent action is absent"))?,
                action_ref: execution.action_ref, status: execution.status,
                result: execution.result, completed_at: Utc::now(),
            })).transpose()?;
            prepared.ensure_fresh_on(&mut conn).await?;
            sources.as_ref().expect("prepared native cache sources").ensure_fresh_on(&mut conn).await?;
            conn.commit_transaction().await?;
            prepared.ensure_fresh()?;
            sources.as_ref().expect("prepared native cache sources").ensure_fresh()?;
            for request in pending {
                prepared.ensure_fresh()?;
                sources.as_ref().expect("prepared native cache sources").ensure_fresh()?;
                Self::publish_execution_requested_payload(publisher, request).await?;
                prepared.ensure_fresh()?;
                sources.as_ref().expect("prepared native cache sources").ensure_fresh()?;
            }
            if let Some(completed) = completed {
                prepared.ensure_fresh()?;
                sources.as_ref().expect("prepared native cache sources").ensure_fresh()?;
                Self::publish_execution_completed_payload(publisher, completed).await?;
                prepared.ensure_fresh()?;
            }
            sources.as_ref().expect("prepared native cache sources").ensure_fresh()?;
            Ok(true)
        }.await;
            if result.is_err() {
                let _ = conn.rollback_transaction().await;
            }
            let unlock = if locked {
                sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
                    .bind(
                        plan.as_ref()
                            .expect("locked prepared cache checkpoint")
                            .workflow(),
                    )
                    .fetch_one(&mut *conn)
                    .await
                    .and_then(|unlocked| {
                        if unlocked {
                            Ok(())
                        } else {
                            Err(sqlx::Error::Protocol("session lock was not owned".into()))
                        }
                    })
            } else {
                Ok(())
            };
            let handled = result?;
            unlock?;
            conn.release_clean();
            if let Some(plan) = &plan {
                plan.ensure_fresh()?;
            }
            if let Some(sources) = &sources {
                sources.ensure_fresh()?;
            }
            Ok(handled)
        })
    }

    /// A registered wait starts a fresh source-first transaction, not a nested
    /// callback from the already target-locked legacy activation path.
    async fn checkpoint_native_wait(
        pool: &PgPool,
        publisher: &Publisher,
        wait: &attune_common::models::WorkflowTaskWait,
        encryption_key: Option<&str>,
    ) -> Result<bool> {
        let mut conn = attune_common::db::SessionLease::acquire(pool).await?;
        let mut prepared = None;
        let mut locked = false;
        let result = async {
            conn.begin_transaction().await?;
            CacheEntryRepository::protect_transaction(&mut conn, CacheTransactionMode::PinMutation)
                .await?;
            attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                &mut conn,
            )
            .await?;
            prepared = Box::pin(NativeWaitCheckpoint::prepare(
                &mut conn,
                wait,
                encryption_key,
            ))
            .await?;
            let Some(plan) = prepared.as_mut() else {
                conn.rollback_transaction().await?;
                return Ok::<_, anyhow::Error>(false);
            };
            let key = encryption_key
                .ok_or_else(|| anyhow::anyhow!("Native wait encryption is unavailable"))?;
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(plan.workflow())
                .execute(&mut *conn)
                .await?;
            locked = true;
            let children = plan.apply(&mut conn, key).await?;
            plan.ensure_fresh_on(&mut conn).await?;
            conn.commit_transaction().await?;
            plan.ensure_fresh()?;
            for child in children {
                let pending = PendingExecutionRequested {
                    execution_id: child.id,
                    action_id: child
                        .action
                        .ok_or_else(|| anyhow::anyhow!("Native wait child action is absent"))?,
                    action_ref: child.action_ref,
                    parent_id: child
                        .parent
                        .ok_or_else(|| anyhow::anyhow!("Native wait child parent is absent"))?,
                    enforcement_id: child.enforcement,
                    config: child.config,
                    release_id: child.pack_release,
                    release_digest: child.pack_release_digest,
                };
                plan.ensure_fresh()?;
                Self::publish_execution_requested_payload(publisher, pending).await?;
                plan.ensure_fresh()?;
            }
            for completed in plan.completions() {
                let pending = PendingExecutionCompleted {
                    execution_id: completed.id,
                    action_id: completed.action.ok_or_else(|| {
                        anyhow::anyhow!("Native wait cache completion action is absent")
                    })?,
                    action_ref: completed.action_ref.clone(),
                    status: completed.status,
                    result: completed.result.clone(),
                    completed_at: Utc::now(),
                };
                plan.ensure_fresh()?;
                Self::publish_execution_completed_payload(publisher, pending).await?;
                plan.ensure_fresh()?;
            }
            if let Some(wait) = plan.terminal_wait() {
                plan.ensure_fresh()?;
                WorkflowTaskWaitRepository::mark_terminal_delivery_complete(&mut *conn, wait)
                    .await?;
                plan.ensure_fresh()?;
            }
            Ok(true)
        }
        .await;
        if result.is_err() {
            let _ = conn.rollback_transaction().await;
        }
        let unlock = if locked {
            sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
                .bind(prepared.as_ref().expect("locked prepared wait").workflow())
                .fetch_one(&mut *conn)
                .await
                .and_then(|unlocked| {
                    if unlocked {
                        Ok(())
                    } else {
                        Err(sqlx::Error::Protocol("session lock was not owned".into()))
                    }
                })
        } else {
            Ok(())
        };
        let handled = result?;
        unlock?;
        conn.release_clean();
        if handled {
            prepared
                .as_ref()
                .expect("applied native wait")
                .ensure_fresh()?;
        }
        Ok(handled)
    }

    #[allow(clippy::too_many_arguments)] // Workflow advancement requires the complete durable execution context.
    pub(crate) fn advance_workflow<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        round_robin_counter: &'a AtomicUsize,
        _artifacts_dir: &'a str,
        _workflow_log_transport: &'a Arc<
            dyn attune_common::artifact_transport::ArtifactFileTransport,
        >,
        workflow_log_segment_max_bytes: usize,
        _workflow_log_flush_interval_ms: u64,
        encryption_key: Option<&'a str>,
        execution: &'a Execution,
        metadata_caches: &'a SchedulerMetadataCaches,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            Self::advance_workflow_owned(
                pool,
                publisher,
                round_robin_counter,
                _artifacts_dir,
                _workflow_log_transport,
                workflow_log_segment_max_bytes,
                _workflow_log_flush_interval_ms,
                encryption_key,
                execution,
                metadata_caches,
                #[cfg(test)]
                None,
            )
            .await
        })
    }

    // Both the normal entry and the regression invoke this SAME transaction
    // owner. The test does not reproduce a local subset of its commit logic.
    #[allow(clippy::too_many_arguments)]
    fn advance_workflow_owned<'a>(
        pool: &'a PgPool,
        publisher: &'a Publisher,
        round_robin_counter: &'a AtomicUsize,
        _artifacts_dir: &'a str,
        _workflow_log_transport: &'a Arc<
            dyn attune_common::artifact_transport::ArtifactFileTransport,
        >,
        workflow_log_segment_max_bytes: usize,
        _workflow_log_flush_interval_ms: u64,
        encryption_key: Option<&'a str>,
        execution: &'a Execution,
        metadata_caches: &'a SchedulerMetadataCaches,
        #[cfg(test)] observer: Option<&'a dyn WorkflowInputCommitObserver>,
    ) -> futures::future::BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let workflow_task = match execution.workflow_task.as_ref() {
                Some(workflow_task) => workflow_task.clone(),
                None => return Ok(()),
            };
            let workflow_execution_id = workflow_task.workflow_execution;
            if execution.id > 0
                && workflow_task.task_index.is_none()
                && execution.status == ExecutionStatus::Completed
                && Self::activate_native_iteration_successors(
                    pool,
                    publisher,
                    execution,
                    encryption_key,
                )
                .await?
            {
                return Ok(());
            }
            if execution.id > 0
                && workflow_task.task_index.is_some()
                && matches!(
                    execution.status,
                    ExecutionStatus::Completed
                        | ExecutionStatus::Failed
                        | ExecutionStatus::Timeout
                        | ExecutionStatus::Cancelled
                        | ExecutionStatus::Abandoned
                )
            {
                if let Some(parent) = ExecutionRepository::find_by_id(
                    pool,
                    execution
                        .parent
                        .ok_or_else(|| anyhow::anyhow!("Ordinary item parent is absent"))?,
                )
                .await?
                {
                    if Self::dispatch_native_iteration(
                        pool,
                        publisher,
                        &parent,
                        &workflow_task.task_name,
                        workflow_task.triggered_by.as_deref(),
                        encryption_key,
                        Some(execution),
                    )
                    .await?
                    {
                        return Ok(());
                    }
                }
            }
            if execution.id > 0 && execution.status == ExecutionStatus::Completed {
                if let Some(parent) = ExecutionRepository::find_by_id(
                    pool,
                    execution
                        .parent
                        .ok_or_else(|| anyhow::anyhow!("Cache batch parent is absent"))?,
                )
                .await?
                {
                    if Self::checkpoint_native_cache(
                        pool,
                        publisher,
                        &parent,
                        &workflow_task.task_name,
                        encryption_key,
                        Some(execution),
                    )
                    .await?
                    {
                        return Ok(());
                    }
                }
            }
            if Self::checkpoint_native_wait_successor(pool, publisher, execution, encryption_key)
                .await?
            {
                return Ok(());
            }
            let logger = WorkflowLogger::new(workflow_execution_id, workflow_log_segment_max_bytes);

            let task_outcome_label = match execution.status {
                ExecutionStatus::Completed => "Succeeded",
                ExecutionStatus::Timeout => "TimedOut",
                ExecutionStatus::Cancelled => "Cancelled",
                _ => "Failed",
            };
            let item_suffix = workflow_task
                .task_index
                .map(|index| format!(" (item {index})"))
                .unwrap_or_default();

            // Session advisory ownership outlives COMMIT and broker waits. Never
            // return a cancelled/uncertain session, or one with a failed unlock, to
            // the pool. Normal paths explicitly return it after awaited cleanup.
            struct AdvanceSession(Option<sqlx::pool::PoolConnection<sqlx::Postgres>>);
            impl std::ops::Deref for AdvanceSession {
                type Target = PgConnection;
                fn deref(&self) -> &Self::Target {
                    self.0.as_ref().expect("owned workflow advancement session")
                }
            }
            impl std::ops::DerefMut for AdvanceSession {
                fn deref_mut(&mut self) -> &mut Self::Target {
                    self.0.as_mut().expect("owned workflow advancement session")
                }
            }
            impl Drop for AdvanceSession {
                fn drop(&mut self) {
                    if let Some(mut connection) = self.0.take() {
                        // A dropped future cannot await cleanup. SQLx retains the
                        // pool permit while its bounded close-on-drop task closes
                        // this session, rather than detaching it or pooling locks.
                        connection.close_on_drop();
                        drop(connection);
                    }
                }
            }
            let mut lock_conn = AdvanceSession(Some(pool.acquire().await?));
            let mut workflow_locked = false;
            // Stable ownership lets H borrow the genuine B plan through commit and
            // broker/unlock, without copying a plan or preparing it again at targets.
            let native_transitions = std::sync::OnceLock::new();
            let mut native_success_output = None;
            let mut native_sources = None;
            let mut native_failure = None;
            let mut native_failure_output = None;

            // A managed root keeps nested repository transactions at savepoint
            // depth. The PoolConnection remains the same physical advisory session.
            let mut transaction = Some(sqlx::Connection::begin(&mut *lock_conn).await?);
            let mut commit_attempted = false;
            let mut committed = false;
            let mut result = async {
                let lock_conn = &mut **transaction.as_mut().ok_or_else(|| {
                    anyhow::anyhow!("Workflow advancement transaction unavailable")
                })?;
                CacheEntryRepository::protect_transaction(
                    lock_conn,
                    CacheTransactionMode::PinMutation,
                )
                .await?;
                attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                    lock_conn,
                )
                .await?;

                let prepared = Self::prepare_workflow_advance_sources(
                    lock_conn,
                    execution,
                    &workflow_task,
                    encryption_key,
                    &native_transitions,
                )
                .await?;
                native_failure = prepared.failure;
                native_failure_output = prepared.failure_output;
                native_success_output = prepared.success_output;
                native_sources = prepared.sources;
                let native_context = prepared.context;
                let transitions = native_transitions.get().and_then(Option::as_ref);
                sqlx::query("SELECT pg_advisory_lock($1)")
                    .bind(workflow_execution_id)
                    .execute(&mut *lock_conn)
                    .await?;
                workflow_locked = true;

                if let Some(output) = &native_success_output {
                    output.require_completed_execution(execution)?;
                    let parent = ExecutionRepository::find_by_id(
                        &mut *lock_conn,
                        execution
                            .parent
                            .ok_or_else(|| anyhow::anyhow!("Native success parent is absent"))?,
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Native success parent disappeared"))?;
                    let workflow = WorkflowExecutionRepository::find_by_id_for_update(
                        &mut *lock_conn,
                        workflow_execution_id,
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("Native success workflow disappeared"))?;
                    // A's own original-row marker precedes even the first log write.
                    output.require_original_rows(&parent, &workflow)?;
                }

                logger
                    .log_with_conn(
                        lock_conn,
                        LogLevel::Info,
                        format!(
                            "Task '{}'{} {}",
                            workflow_task.task_name, item_suffix, task_outcome_label
                        ),
                    )
                    .await?;

                let advance_result = Self::advance_workflow_prepared(
                    lock_conn,
                    round_robin_counter,
                    encryption_key,
                    execution,
                    metadata_caches,
                    transitions,
                    native_sources.as_ref(),
                    native_context.as_ref(),
                    native_failure.as_ref(),
                    native_failure_output.as_ref(),
                    native_success_output.as_deref(),
                )
                .await;

                match advance_result {
                    Ok(outcome) => {
                        for pending in &outcome.execution_requests {
                            if let Some(child) = ExecutionRepository::find_by_id(
                                &mut *lock_conn,
                                pending.execution_id,
                            )
                            .await?
                            {
                                if let Some(child_workflow_task) = child.workflow_task.as_ref() {
                                    let item_suffix = child_workflow_task
                                        .task_index
                                        .map(|index| format!(" (item {index})"))
                                        .unwrap_or_default();
                                    let trigger_suffix = child_workflow_task
                                        .triggered_by
                                        .as_deref()
                                        .map(|trigger| format!(", triggered by '{trigger}'"))
                                        .unwrap_or_default();
                                    logger
                                        .log_with_conn(
                                            lock_conn,
                                            LogLevel::Info,
                                            format!(
                                                "Dispatched task '{}'{}{}",
                                                child_workflow_task.task_name,
                                                item_suffix,
                                                trigger_suffix
                                            ),
                                        )
                                        .await?;
                                }
                            }
                        }

                        if let Some(workflow) = WorkflowExecutionRepository::find_by_id(
                            &mut *lock_conn,
                            workflow_execution_id,
                        )
                        .await?
                        {
                            let terminal = match workflow.status {
                                ExecutionStatus::Completed => {
                                    Some((LogLevel::Info, "Workflow Completed"))
                                }
                                ExecutionStatus::Failed => {
                                    Some((LogLevel::Error, "Workflow Failed"))
                                }
                                ExecutionStatus::Cancelled => {
                                    Some((LogLevel::Warn, "Workflow Cancelled"))
                                }
                                _ => None,
                            };
                            if let Some((level, message)) = terminal {
                                logger.log_with_conn(lock_conn, level, message).await?;
                                logger.seal_with_conn(lock_conn).await?;
                            }
                        }

                        // Later, instance-local owning barrier. The actual child
                        // has been prepared by production before this callback.
                        // Final original-proof reopening and COMMIT stay below it.
                        #[cfg(test)]
                        if let Some(observer) = observer {
                            observer
                                .after_input_mutations(lock_conn, &outcome.execution_requests)
                                .await?;
                        }
                        let input_publications = PreparedWorkflowInputPublications::prepare(
                            lock_conn,
                            &outcome.execution_requests,
                            encryption_key,
                        )
                        .await?;
                        if let Some(plan) = transitions {
                            plan.ensure_fresh_on(lock_conn).await?;
                        }
                        if let Some(output) = &native_success_output {
                            output.ensure_fresh_on(lock_conn).await?;
                        }
                        if let Some(sources) = &native_sources {
                            sources.ensure_fresh_on(lock_conn).await?;
                        }
                        if let Some(plan) = &native_failure {
                            plan.ensure_fresh_on(lock_conn).await?;
                        }
                        if let Some(output) = &native_failure_output {
                            output.ensure_fresh_on(lock_conn).await?;
                        }
                        input_publications.ensure_fresh_on(lock_conn).await?;
                        // Consuming the original root is the sole commit attempt.
                        // No transaction is reopened after an uncertain COMMIT.
                        commit_attempted = true;
                        transaction
                            .take()
                            .ok_or_else(|| {
                                anyhow::anyhow!("Workflow advancement transaction already ended")
                            })?
                            .commit()
                            .await?;
                        committed = true;
                        input_publications.ensure_fresh()?;
                        if let Some(plan) = &native_failure {
                            plan.ensure_fresh()?;
                        }
                        if let Some(output) = &native_failure_output {
                            output.ensure_fresh()?;
                        }
                        if let Some(plan) = transitions {
                            plan.ensure_fresh()?;
                        }
                        if let Some(output) = &native_success_output {
                            output.ensure_fresh()?;
                        }
                        if let Some(sources) = &native_sources {
                            sources.ensure_fresh()?;
                        }

                        for pending in outcome.execution_requests.into_messages_after_preparation()
                        {
                            #[cfg(test)]
                            if let Some(observer) = observer {
                                observer.before_child_publication(&pending).await?;
                            }
                            if let Some(output) = &native_success_output {
                                output.ensure_fresh()?;
                            }
                            if let Some(sources) = &native_sources {
                                sources.ensure_fresh()?;
                            }
                            input_publications.ensure_child_fresh(pending.execution_id)?;
                            let execution = pending.execution_id;
                            Self::publish_execution_requested_payload_guarded(
                                publisher,
                                pending,
                                input_publications.publication_wait_deadline(execution)?,
                                &|| {
                                    if let Some(output) = &native_success_output {
                                        output.ensure_fresh()?;
                                    }
                                    if let Some(sources) = &native_sources {
                                        sources.ensure_fresh()?;
                                    }
                                    if let Some(plan) = transitions {
                                        plan.ensure_fresh()?;
                                    }
                                    if let Some(plan) = &native_failure {
                                        plan.ensure_fresh()?;
                                    }
                                    if let Some(output) = &native_failure_output {
                                        output.ensure_fresh()?;
                                    }
                                    input_publications.ensure_child_fresh(execution)
                                },
                            )
                            .await?;
                            if let Some(output) = &native_success_output {
                                output.ensure_fresh()?;
                            }
                            if let Some(sources) = &native_sources {
                                sources.ensure_fresh()?;
                            }
                        }
                        for completed in outcome.completed_children {
                            if let Some(output) = &native_success_output {
                                output.ensure_fresh()?;
                            }
                            if let Some(sources) = &native_sources {
                                sources.ensure_fresh()?;
                            }
                            Self::publish_execution_completed_payload(publisher, completed).await?;
                            if let Some(output) = &native_success_output {
                                output.ensure_fresh()?;
                            }
                            if let Some(sources) = &native_sources {
                                sources.ensure_fresh()?;
                            }
                        }

                        if let Some(completed) = outcome.completed_execution {
                            if let Some(output) = &native_success_output {
                                output.ensure_fresh()?;
                            }
                            if let Some(sources) = &native_sources {
                                sources.ensure_fresh()?;
                            }
                            Self::publish_execution_completed_payload(publisher, completed).await?;
                            if let Some(output) = &native_success_output {
                                output.ensure_fresh()?;
                            }
                            if let Some(sources) = &native_sources {
                                sources.ensure_fresh()?;
                            }
                        }

                        if let Some(plan) = transitions {
                            plan.ensure_fresh()?;
                        }
                        if let Some(output) = &native_success_output {
                            output.ensure_fresh()?;
                        }
                        if let Some(sources) = &native_sources {
                            sources.ensure_fresh()?;
                        }
                        if let Some(plan) = &native_failure {
                            plan.ensure_fresh()?;
                        }
                        if let Some(output) = &native_failure_output {
                            output.ensure_fresh()?;
                        }

                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            }
            .await;
            let mut rollback_succeeded = true;
            if let Some(pending) = transaction.take() {
                if let Err(rollback_error) = pending.rollback().await {
                    rollback_succeeded = false;
                    error!(
                        "Failed to roll back workflow_execution {} advancement transaction: {}",
                        workflow_execution_id, rollback_error
                    );
                }
            }
            // End the borrow before unlocking the same physical session. Publication
            // errors after a confirmed commit have no live root to roll back.
            drop(transaction);
            let should_reject = !commit_attempted
                && rollback_succeeded
                && result
                    .as_ref()
                    .err()
                    .is_some_and(advancement_failure::is_rejection);
            let mut rejected = false;
            if should_reject {
                error!(
                    workflow_execution_id,
                    "Workflow advancement rejected before commit"
                );
                // Keep the cancellation-safe session owner, but release the old
                // workflow lock before reacquiring graph admission. The failure
                // transaction must use the same admission-before-parent order.
                let recovery = async {
                    if workflow_locked {
                        sqlx::query("SELECT pg_advisory_unlock($1)")
                            .bind(workflow_execution_id)
                            .execute(&mut *lock_conn)
                            .await?;
                        workflow_locked = false;
                    }
                    let mut failure = sqlx::Connection::begin(&mut *lock_conn).await?;
                    CacheEntryRepository::protect_transaction(
                        &mut failure,
                        CacheTransactionMode::PinMutation,
                    )
                    .await?;
                    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
                        &mut failure,
                    )
                    .await?;
                    sqlx::query("SELECT pg_advisory_xact_lock($1)")
                        .bind(workflow_execution_id)
                        .execute(&mut *failure)
                        .await?;
                    let pending = match Self::reject_workflow_advance(
                        &mut failure,
                        execution,
                        encryption_key,
                    )
                    .await
                    {
                        Ok(advancement_failure::RejectionOutcome::Handled(pending)) => pending,
                        Ok(advancement_failure::RejectionOutcome::PreserveRecorded) => {
                            failure.rollback().await?;
                            return Ok(false);
                        }
                        Err(error) => {
                            failure.rollback().await?;
                            return Err(error);
                        }
                    };
                    commit_attempted = true;
                    committed = false;
                    failure.commit().await?;
                    committed = true;
                    if let Some(pending) = pending {
                        Self::publish_execution_completed_payload(publisher, pending).await?;
                    }
                    Ok(true)
                }
                .await;
                let recovery_failed = recovery.is_err();
                match recovery {
                    Ok(true) => {
                        result = Ok(());
                        rejected = true;
                    }
                    Ok(false) => {}
                    Err(error) => {
                        result = Err(error);
                    }
                }
                if recovery_failed && !committed {
                    // Recovery may itself lose a transaction/lock acknowledgement.
                    // Conservative disposal also covers failed recovery rollback.
                    rollback_succeeded = false;
                }
            }
            let unlock_result = if workflow_locked {
                sqlx::query("SELECT pg_advisory_unlock($1)")
                    .bind(workflow_execution_id)
                    .execute(&mut *lock_conn)
                    .await
                    .map(|_| ())
            } else {
                Ok(())
            };

            if rollback_succeeded && unlock_result.is_ok() && (!commit_attempted || committed) {
                // Disarm only after transaction resolution and session unlock. Any
                // uncertain commit/cleanup/cancellation path discards the socket.
                drop(lock_conn.0.take());
            } else if let Some(mut connection) = lock_conn.0.take() {
                // The owned close future retains the pool permit. If interrupted
                // before its first poll, its connection must still never be pooled.
                connection.close_on_drop();
                // Bound only this new cleanup wait. Dropping a pending owned close
                // discards its socket; an uncertain COMMIT is never retried.
                match tokio::time::timeout(std::time::Duration::from_secs(5), connection.close()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => error!("Failed to close workflow_execution {} advancement session after uncertain cleanup", workflow_execution_id),
                Err(_) => error!("Timed out closing workflow_execution {} advancement session after uncertain cleanup", workflow_execution_id),
            }
            }
            result?;
            unlock_result?;
            if rejected {
                return Ok(());
            }
            if let Some(plan) = native_transitions.get().and_then(Option::as_ref) {
                plan.ensure_fresh()?;
            }
            if let Some(sources) = &native_sources {
                sources.ensure_fresh()?;
            }
            if let Some(plan) = &native_failure {
                plan.ensure_fresh()?;
            }
            if let Some(output) = &native_failure_output {
                output.ensure_fresh()?;
            }
            if let Some(output) = &native_success_output {
                output.ensure_fresh()?;
            }
            Ok(())
        })
    }

    fn advance_workflow_serialized<'a>(
        conn: &'a mut PgConnection,
        round_robin_counter: &'a AtomicUsize,
        encryption_key: Option<&'a str>,
        execution: &'a Execution,
        metadata_caches: &'a SchedulerMetadataCaches,
    ) -> futures::future::BoxFuture<'a, Result<WorkflowAdvanceOutcome>> {
        Box::pin(async move {
            Self::advance_workflow_prepared(
                conn,
                round_robin_counter,
                encryption_key,
                execution,
                metadata_caches,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_workflow_prepared<'a>(
        conn: &'a mut PgConnection,
        round_robin_counter: &'a AtomicUsize,
        encryption_key: Option<&'a str>,
        execution: &'a Execution,
        metadata_caches: &'a SchedulerMetadataCaches,
        prepared_transitions: Option<&'a attune_common::repositories::native_transition_materialization::PreparedNativeTransitions>,
        prepared_sources: Option<
            &'a attune_common::repositories::native_input_origin::NativeInputClosure,
        >,
        prepared_context: Option<&'a WorkflowContext>,
        prepared_failure: Option<
            &'a attune_common::repositories::native_failure_materialization::PreparedNativeFailure,
        >,
        prepared_failure_output: Option<
            &'a attune_common::repositories::native_failure_materialization::PreparedNativeFailureOutput,
        >,
        prepared_success_output: Option<
            &'a attune_common::repositories::native_failure_materialization::PreparedNativeSuccessOutput<'_>,
        >,
    ) -> futures::future::BoxFuture<'a, Result<WorkflowAdvanceOutcome>> {
        Box::pin(async move {
            let workflow_task = match &execution.workflow_task {
                Some(wt) => wt,
                None => return Ok(WorkflowAdvanceOutcome::default()), // Not a workflow task, nothing to do
            };

            let workflow_execution_id = workflow_task.workflow_execution;
            let task_name = &workflow_task.task_name;
            let mut task_succeeded = execution.status == ExecutionStatus::Completed;
            let mut task_timed_out = execution.status == ExecutionStatus::Timeout;

            let mut task_outcome = if task_succeeded {
                TaskOutcome::Succeeded
            } else if task_timed_out {
                TaskOutcome::TimedOut
            } else if execution.status == ExecutionStatus::Cancelled {
                TaskOutcome::Cancelled
            } else {
                TaskOutcome::Failed
            };

            info!(
                "Advancing workflow_execution {} after task '{}' {:?} (execution {})",
                workflow_execution_id, task_name, task_outcome, execution.id,
            );

            // Load the workflow execution record
            let workflow_execution = WorkflowExecutionRepository::find_by_id_for_update(
                &mut *conn,
                workflow_execution_id,
            )
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!("Workflow execution {} not found", workflow_execution_id)
            })?;

            if let Some(plan) = prepared_transitions {
                plan.require_current(&workflow_execution)?;
            }

            let parent_execution =
                ExecutionRepository::find_by_id(&mut *conn, workflow_execution.execution)
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Parent execution {} not found for workflow_execution {}",
                            workflow_execution.execution,
                            workflow_execution_id
                        )
                    })?;

            // Replay the stored, redacted completion after a broker failure.
            // Queue controls remain fenced and idempotent at their consumer.
            if matches!(
                workflow_execution.status,
                ExecutionStatus::Completed | ExecutionStatus::Failed
            ) || (workflow_execution.status == ExecutionStatus::Cancelled
                && parent_execution.status == ExecutionStatus::Cancelled)
            {
                debug!(
                    "Workflow execution {} already in terminal state {:?}, skipping advance",
                    workflow_execution_id, workflow_execution.status
                );
                return Ok(WorkflowAdvanceOutcome {
                    completed_execution: Self::workflow_completion_publication(
                        conn,
                        &parent_execution,
                    )
                    .await?,
                    ..Default::default()
                });
            }

            let mut pending_messages = WorkflowPublications::default();
            let mut pending_completed_children = Vec::new();
            let mut pending_completed_execution = None;

            if let Some(plan) = prepared_failure {
                plan.require_completed_execution(execution)?;
                plan.require_current_rows(&parent_execution, &workflow_execution)?;
            }
            if let Some(output) = prepared_failure_output {
                output.require_original_rows(&parent_execution, &workflow_execution)?;
            }
            if let Some(output) = prepared_success_output {
                output.require_completed_execution(execution)?;
                output.require_original_rows(&parent_execution, &workflow_execution)?;
            }

            let child_cancelled = execution.id >= 0
                && matches!(
                    execution.status,
                    ExecutionStatus::Canceling | ExecutionStatus::Cancelled
                );
            if child_cancelled
                && !matches!(
                    workflow_execution.status,
                    ExecutionStatus::Canceling | ExecutionStatus::Cancelled
                )
                && !matches!(
                    parent_execution.status,
                    ExecutionStatus::Canceling | ExecutionStatus::Cancelled
                )
            {
                let reason = format!("Workflow task '{}' was cancelled", task_name);
                WorkflowExecutionRepository::cancel_with_prerequisites_with_conn(
                    &mut *conn,
                    workflow_execution_id,
                    &reason,
                    Some((
                        ExecutionStatus::Canceling,
                        Some(serde_json::json!({
                            "error": reason,
                            "succeeded": false,
                        })),
                    )),
                )
                .await?;
            }

            // Cancellation must be a hard stop for workflow orchestration. Once
            // either the workflow record, the parent execution, or the completed
            // child itself is in a cancellation state, do not evaluate transitions,
            // release more with_items siblings, or dispatch any successor tasks.
            if Self::should_halt_workflow_advancement(
                workflow_execution.status,
                parent_execution.status,
                execution.status,
                execution.id < 0,
            ) {
                if let Some(iteration) =
                    WorkflowCacheIterationRepository::find_by_workflow_task_for_update(
                        &mut *conn,
                        workflow_execution_id,
                        task_name,
                    )
                    .await?
                {
                    if iteration.state == WorkflowCacheIterationState::Scanning {
                        WorkflowCacheIterationRepository::mark_terminal(
                            &mut *conn,
                            iteration.id,
                            WorkflowCacheIterationState::Cancelled,
                            Some("workflow cancellation stopped cache iteration"),
                        )
                        .await?;
                    }
                }
                if workflow_execution.status == ExecutionStatus::Cancelled || child_cancelled {
                    let running = Self::count_running_workflow_children_with_conn(
                        &mut *conn,
                        workflow_execution_id,
                        &workflow_execution.completed_tasks,
                        &workflow_execution.failed_tasks,
                    )
                    .await?;

                    if running == 0 {
                        info!(
                            "Cancelled workflow_execution {} has no more running children, \
                         finalizing parent execution {} as Cancelled",
                            workflow_execution_id, workflow_execution.execution
                        );
                        let completed_execution = Self::finalize_cancelled_workflow_with_conn(
                            &mut *conn,
                            workflow_execution.execution,
                            workflow_execution_id,
                        )
                        .await?;
                        if let Some(completed_execution) = completed_execution {
                            pending_completed_execution =
                                Self::workflow_completion_publication(conn, &completed_execution)
                                    .await?;
                        }
                    } else {
                        debug!(
                        "Workflow_execution {} is cancelling/cancelled with {} running children, \
                         skipping advancement",
                        workflow_execution_id, running
                    );
                    }
                } else {
                    debug!(
                        "Workflow_execution {} advancement halted due to cancellation state \
                     (workflow: {:?}, parent: {:?}, child: {:?})",
                        workflow_execution_id,
                        workflow_execution.status,
                        parent_execution.status,
                        execution.status
                    );
                }

                return Ok(WorkflowAdvanceOutcome {
                    execution_requests: pending_messages,
                    completed_children: pending_completed_children,
                    completed_execution: pending_completed_execution,
                });
            }

            let recovery = WorkflowRecoveryRepository::context(conn, parent_execution.id).await?;
            // A recovery keeps the admitted definition even if the action has
            // since published a different graph under the same reference.
            let workflow_def = if recovery.is_some() {
                parent_execution
                    .executable_snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.executable.workflow_definition.clone())
                    .filter(|definition| definition.id == workflow_execution.workflow_def)
                    .ok_or_else(|| anyhow::anyhow!("Pinned recovery definition is unavailable"))?
            } else if let Some(cached) = metadata_caches
                .cached_workflow_definition_by_id(workflow_execution.workflow_def)
                .await
            {
                cached
            } else {
                let workflow_def = WorkflowDefinitionRepository::find_by_id_including_retired(
                    &mut *conn,
                    workflow_execution.workflow_def,
                )
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Workflow definition {} not found for workflow_execution {}",
                        workflow_execution.workflow_def,
                        workflow_execution_id
                    )
                })?;
                metadata_caches
                    .cache_workflow_definition(&workflow_def)
                    .await;
                workflow_def
            };

            // Rebuild the task graph from the stored JSON
            let graph: TaskGraph = serde_json::from_value(workflow_execution.task_graph.clone())
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Failed to deserialize task graph for workflow_execution {}: {}",
                        workflow_execution_id,
                        e
                    )
                })?;

            let is_cache_iteration = graph
                .get_task(task_name)
                .is_some_and(|node| node.iterate_cache.is_some());
            let publish_producer = if is_cache_iteration {
                workflow_task.task_index.is_some()
            } else {
                workflow_task.task_index.is_none() && workflow_task.task_batch.is_none()
            };
            let mut eligible_publish_edge = if prepared_transitions.is_none()
                && task_succeeded
                && execution.id > 0
                && publish_producer
            {
                WorkflowRecoveryRepository::public_publish_edge(&graph, task_name)
            } else {
                None
            };
            let recoverable_conditions = prepared_transitions.is_none()
                && WorkflowRecoveryRepository::is_conditional_graph(&graph);
            let fork_outcomes = if prepared_transitions.is_none()
                && (recoverable_conditions || WorkflowRecoveryRepository::is_static_fork(&graph))
            {
                Some(WorkflowRecoveryRepository::fork_outcomes(conn, workflow_execution_id).await?)
            } else {
                None
            };
            let already_applied = fork_outcomes.as_ref().map_or_else(
                || {
                    eligible_publish_edge.is_some()
                        && workflow_execution.completed_tasks.contains(task_name)
                },
                |outcomes| outcomes.contains_key(task_name),
            );
            if already_applied {
                // The original publication and dispatch committed together.
                // A redelivery can republish that request without reading live
                // inputs or changing the workflow variables again.
                let successor = match eligible_publish_edge {
                    Some(edge) => {
                        WorkflowRecoveryRepository::requested_publish_successor(
                            conn, execution, edge,
                        )
                        .await?
                    }
                    None => None,
                };
                if let Some(child) = successor {
                    if let Some(action_id) = child.action {
                        pending_messages.push(PendingExecutionRequested {
                            execution_id: child.id,
                            action_id,
                            action_ref: child.action_ref,
                            parent_id: parent_execution.id,
                            enforcement_id: child.enforcement,
                            config: child.config,
                            release_id: child.pack_release,
                            release_digest: child.pack_release_digest,
                        });
                    }
                }
                return Ok(WorkflowAdvanceOutcome {
                    execution_requests: pending_messages,
                    completed_children: pending_completed_children,
                    completed_execution: None,
                });
            }

            // Update completed/failed task lists
            let mut completed_tasks: Vec<String> = workflow_execution.completed_tasks.clone();
            let mut failed_tasks: Vec<String> = workflow_execution.failed_tasks.clone();

            // For with_items tasks, only mark completed/failed when ALL items
            // for this task are done (no more running children with the same
            // task_name).
            let item_index = workflow_task.task_index.filter(|_| !is_cache_iteration);
            let is_with_items = item_index.is_some();
            let resumed_iteration = recovery
                .as_ref()
                .filter(|recovery| !recovery.reused_items.is_empty());
            let tracked_items = if is_with_items {
                WorkflowRecoveryRepository::retained_item_membership(
                    conn,
                    workflow_execution_id,
                    task_name,
                )
                .await?
            } else {
                None
            };
            if let Some(item_index) = item_index {
                if tracked_items.is_some()
                    && !WorkflowRecoveryRepository::record_item_completion(
                        conn,
                        workflow_execution_id,
                        task_name,
                        item_index,
                        execution.id,
                    )
                    .await?
                {
                    let requests = WorkflowRecoveryRepository::item_completion_publications(
                        conn,
                        workflow_execution_id,
                        task_name,
                        item_index,
                        execution.id,
                    )
                    .await?;
                    for id in requests {
                        if let Some(child) = ExecutionRepository::find_by_id(&mut *conn, id)
                            .await?
                            .filter(|child| {
                                child.status == ExecutionStatus::Requested
                                    && child.parent == Some(parent_execution.id)
                            })
                        {
                            let action = child.action.ok_or_else(|| {
                                anyhow::anyhow!(
                                    "Requested iteration successor {id} is missing its action"
                                )
                            })?;
                            Self::publish_execution_requested_with_conn(
                                conn,
                                id,
                                action,
                                &child.action_ref,
                                &parent_execution,
                                &mut pending_messages,
                            )
                            .await?;
                        }
                    }
                    return Ok(WorkflowAdvanceOutcome {
                        execution_requests: pending_messages,
                        ..Default::default()
                    });
                }
                // ---------------------------------------------------------
                // Concurrency: publish next Requested-status sibling(s) to
                // fill the slot freed by this completion.
                // ---------------------------------------------------------
                let parent_for_pending =
                    ExecutionRepository::find_by_id(&mut *conn, workflow_execution.execution)
                        .await?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Parent execution {} not found for workflow_execution {}",
                                workflow_execution.execution,
                                workflow_execution_id
                            )
                        })?;

                // Count siblings that are actively in-flight (Scheduling,
                // Scheduled, or Running — NOT Requested, which means "created
                // but not yet published to MQ").
                let in_flight_count: (i64,) = sqlx::query_as(
                    "SELECT COUNT(*) \
                 FROM execution \
                 WHERE workflow_task->>'workflow_execution' = $1::text \
                   AND workflow_task->>'task_name' = $2 \
                   AND status IN ('scheduling', 'scheduled', 'running') \
                   AND id != $3",
                )
                .bind(workflow_execution_id.to_string())
                .bind(task_name)
                .bind(execution.id)
                .fetch_one(&mut *conn)
                .await?;

                // Determine the concurrency limit from the task graph
                let concurrency_limit = graph
                    .get_task(task_name)
                    .and_then(|n| n.concurrency)
                    .unwrap_or(1);

                let free_slots = concurrency_limit
                    .saturating_sub(in_flight_count.0 as usize)
                    .min(1);

                if free_slots > 0 {
                    if let Err(e) = Self::publish_pending_with_items_children_with_conn(
                        &mut *conn,
                        &parent_for_pending,
                        workflow_execution_id,
                        task_name,
                        free_slots,
                        &mut pending_messages,
                    )
                    .await
                    {
                        if tracked_items.is_some() {
                            return Err(e);
                        }
                        error!(
                            "Failed to publish pending with_items for task '{}': {}",
                            task_name, e
                        );
                    }
                }

                // ---------------------------------------------------------
                // Race-condition guard: when multiple with_items children
                // complete nearly simultaneously, the worker updates their
                // DB status to Completed *before* the completion MQ message
                // is processed.  This means several advance_workflow calls
                // (processed sequentially by the completion listener) can
                // each see "0 siblings remaining" and fall through to
                // transition evaluation, dispatching successor tasks
                // multiple times.
                //
                // To prevent this we re-check the *persisted*
                // completed/failed task lists that were loaded from the
                // workflow_execution record at the top of this function.
                // If `task_name` is already present, a previous
                // advance_workflow invocation already handled the final
                // completion of this with_items task and dispatched its
                // successors — we can safely return.
                // ---------------------------------------------------------
                if workflow_execution
                    .completed_tasks
                    .contains(&task_name.to_string())
                    || workflow_execution
                        .failed_tasks
                        .contains(&task_name.to_string())
                {
                    debug!(
                        "with_items task '{}' already in persisted completed/failed list — \
                     another advance_workflow call already handled final completion, skipping",
                        task_name,
                    );
                    return Ok(WorkflowAdvanceOutcome {
                        execution_requests: pending_messages,
                        completed_children: pending_completed_children,
                        completed_execution: None,
                    });
                }
                let status = if let Some(items) = &tracked_items {
                    let node = graph
                        .get_task(task_name)
                        .ok_or_else(|| anyhow::anyhow!("Iteration task is unavailable"))?;
                    let items = items
                        .as_array()
                        .ok_or_else(|| anyhow::anyhow!("Iteration membership is unavailable"))?;
                    let total = items.len().div_ceil(node.batch_size.unwrap_or(1).max(1));
                    let reused = resumed_iteration
                        .filter(|recovery| recovery.selected_task == *task_name)
                        .map_or(0, |recovery| recovery.reused_items.len());
                    let expected = total.checked_sub(reused).ok_or_else(|| {
                        anyhow::anyhow!("Iteration membership differs from the admitted set")
                    })?;
                    let Some(status) = WorkflowRecoveryRepository::iteration_completion_summary(
                        conn,
                        workflow_execution_id,
                        task_name,
                        expected,
                    )
                    .await?
                    else {
                        let requests: Vec<_> = pending_messages
                            .iter()
                            .map(|pending| pending.execution_id)
                            .collect();
                        WorkflowRecoveryRepository::record_item_completion_publications(
                            conn,
                            workflow_execution_id,
                            task_name,
                            item_index,
                            execution.id,
                            &requests,
                        )
                        .await?;
                        return Ok(WorkflowAdvanceOutcome {
                            execution_requests: pending_messages,
                            completed_children: pending_completed_children,
                            completed_execution: None,
                        });
                    };
                    status
                } else {
                    let status = WorkflowExecutionRepository::settled_item_status(
                        conn,
                        workflow_execution_id,
                        task_name,
                    )
                    .await?;
                    let Some(status) = status else {
                        return Ok(WorkflowAdvanceOutcome {
                            execution_requests: pending_messages,
                            completed_children: pending_completed_children,
                            completed_execution: None,
                        });
                    };
                    status
                };
                task_succeeded = status == ExecutionStatus::Completed;
                task_timed_out = status == ExecutionStatus::Timeout;
                task_outcome = match status {
                    ExecutionStatus::Completed => TaskOutcome::Succeeded,
                    ExecutionStatus::Timeout => TaskOutcome::TimedOut,
                    _ => TaskOutcome::Failed,
                };
                if tracked_items.is_some() && task_succeeded && prepared_transitions.is_none() {
                    eligible_publish_edge =
                        WorkflowRecoveryRepository::public_publish_edge(&graph, task_name);
                }
                if task_succeeded {
                    if !completed_tasks.contains(task_name) {
                        completed_tasks.push(task_name.clone());
                    }
                } else if !failed_tasks.contains(task_name) {
                    failed_tasks.push(task_name.clone());
                }
            } else {
                // Normal (non-with_items) task
                if task_succeeded {
                    if !completed_tasks.contains(task_name) {
                        completed_tasks.push(task_name.clone());
                    }
                } else if !failed_tasks.contains(task_name) {
                    failed_tasks.push(task_name.clone());
                }
            }

            let restored_parent_config = if let Some(sources) = prepared_sources {
                sources
                    .restore_prepared(
                        conn,
                        ENTITY_EXECUTION_CONFIG,
                        parent_execution.id,
                        parent_execution.config.clone().unwrap_or(JsonValue::Null),
                        encryption_key,
                    )
                    .await?
            } else {
                Self::restore_secret_entity(
                    &mut *conn,
                    encryption_key,
                    ENTITY_EXECUTION_CONFIG,
                    parent_execution.id,
                    parent_execution.config.clone().unwrap_or(JsonValue::Null),
                    parent_execution.id,
                )
                .await?
            };
            let child_executions = if is_cache_iteration {
                ExecutionRepository::find_by_parent_excluding_workflow_task(
                    &mut *conn,
                    parent_execution.id,
                    workflow_execution_id,
                    task_name,
                )
                .await?
            } else {
                ExecutionRepository::find_by_parent(&mut *conn, parent_execution.id).await?
            };
            let mut task_results = recovery::TaskResultViews::new(recovery.as_ref());
            if is_cache_iteration {
                task_results.hide_active_cache_result(task_name);
            }
            for child in &child_executions {
                if let Some(ref wt) = child.workflow_task {
                    if wt.workflow_execution == workflow_execution_id
                        && matches!(
                            child.status,
                            ExecutionStatus::Completed
                                | ExecutionStatus::Failed
                                | ExecutionStatus::Timeout
                        )
                    {
                        let result_val = if let Some(sources) = prepared_sources {
                            sources
                                .restore_prepared(
                                    conn,
                                    ENTITY_EXECUTION_RESULT,
                                    child.id,
                                    child.result.clone().unwrap_or(serde_json::json!({})),
                                    encryption_key,
                                )
                                .await?
                        } else {
                            Self::restore_secret_entity(
                                &mut *conn,
                                encryption_key,
                                ENTITY_EXECUTION_RESULT,
                                child.id,
                                child.result.clone().unwrap_or(serde_json::json!({})),
                                parent_execution.id,
                            )
                            .await?
                        };
                        task_results.insert(wt, child.id, workflow_result_view(&result_val));
                    }
                }
            }
            let (task_results_map, iteration_result_source) = task_results.finish();
            if tracked_items.is_some() {
                let named = match iteration_result_source.filter(|(task, _)| *task == task_name) {
                    Some((_, Some(attempt))) => Some(attempt),
                    Some((_, None)) => resumed_iteration
                        .and_then(|recovery| recovery.reused_items.last_key_value())
                        .map(|(_, result)| result.execution_id),
                    None => child_executions
                        .iter()
                        .rev()
                        .find(|child| {
                            child.workflow_task.as_ref().is_some_and(|metadata| {
                                metadata.workflow_execution == workflow_execution_id
                                    && metadata.task_name == *task_name
                                    && matches!(
                                        child.status,
                                        ExecutionStatus::Completed
                                            | ExecutionStatus::Failed
                                            | ExecutionStatus::Timeout
                                    )
                            })
                        })
                        .map(|child| child.id),
                };
                WorkflowRecoveryRepository::record_iteration_outcome(
                    conn,
                    workflow_execution_id,
                    task_name,
                    execution.id,
                    named,
                    task_succeeded,
                )
                .await?;
            }

            if fork_outcomes.is_none() {
                let tracked = if graph.nodes.values().any(|node| node.with_items.is_some()) {
                    WorkflowRecoveryRepository::tracked_item_tasks(conn, workflow_execution_id)
                        .await?
                } else {
                    HashSet::new()
                };
                let child_tasks = child_executions.iter().filter_map(|child| {
                    let task = child.workflow_task.as_ref()?;
                    (task.workflow_execution == workflow_execution_id).then(|| {
                        (
                            task.task_name.clone(),
                            task.task_index,
                            child.status,
                            task.triggered_by.clone(),
                            task.retry_count,
                        )
                    })
                });
                let current_cache = is_cache_iteration.then(|| {
                    (
                        task_name.clone(),
                        workflow_task.task_index,
                        execution.status,
                        workflow_task.triggered_by.clone(),
                        workflow_task.retry_count,
                    )
                });
                reconcile_authoritative_task_statuses(
                    &mut completed_tasks,
                    &mut failed_tasks,
                    child_tasks.chain(current_cache),
                    |name| {
                        !tracked.contains(name)
                            && graph
                                .get_task(name)
                                .is_none_or(|node| node.iterate_cache.is_none())
                    },
                );
            }

            // -----------------------------------------------------------------
            // Rebuild the WorkflowContext from persisted state + completed task
            // results so that successor task inputs can be rendered.
            // -----------------------------------------------------------------
            let workflow_params = extract_workflow_params(&Some(restored_parent_config));
            let workflow_params = workflow_parameters_for_execution(
                &mut *conn,
                parent_execution.id,
                workflow_params,
                &workflow_def.param_schema,
            )
            .await?;

            let stored_variables =
                if let (Some(sources), Some(plan)) = (prepared_sources, prepared_transitions) {
                    (
                        sources
                            .restore_prepared(
                                conn,
                                attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES,
                                parent_execution.id,
                                workflow_execution.variables.clone(),
                                encryption_key,
                            )
                            .await?,
                        plan.variable_sources()?,
                    )
                } else {
                    Self::restore_workflow_variables(
                        &mut *conn,
                        encryption_key,
                        &parent_execution,
                        &workflow_execution.variables,
                    )
                    .await?
                };
            let mut wf_ctx = prepared_context.cloned().unwrap_or_else(|| {
                WorkflowContext::rebuild(workflow_params, &stored_variables.0, task_results_map)
            });
            let local_native_closure = if prepared_sources.is_none() {
                Self::bind_native_workflow_closure(
                    &mut *conn,
                    parent_execution.id,
                    &wf_ctx,
                    encryption_key,
                )
                .await?
            } else {
                None
            };
            let native_closure = prepared_sources.or(local_native_closure.as_ref());
            if let Some(sources) = prepared_sources {
                wf_ctx.bind_native_input_closure(sources);
            }
            wf_ctx.set_template_origin("workflow", &parent_execution.action_ref);
            if prepared_context.is_none() {
                Self::populate_workflow_pack_config(
                    &mut *conn,
                    &parent_execution,
                    &mut wf_ctx,
                    encryption_key,
                )
                .await?;
            }
            for (path, source) in stored_variables.1 {
                wf_ctx.mark_secret_pointer_paths("workflow", &[path], |_| source.clone());
            }
            wf_ctx.retain_namespace_control_sources("workflow");
            if prepared_context.is_none() {
                if let Some(recovery) = &recovery {
                    recovery::restore_inquiry(recovery, &mut wf_ctx);
                }
                Self::populate_task_wait_context(
                    &mut *conn,
                    workflow_execution_id,
                    &mut wf_ctx,
                    parent_execution.executor,
                    encryption_key,
                )
                .await?;
            }
            Self::mark_workflow_parameter_secret_sources(&wf_ctx, &parent_execution);
            Self::mark_workflow_task_result_secret_sources(
                &wf_ctx,
                &child_executions,
                workflow_execution_id,
                iteration_result_source,
            );

            // Set the just-completed task's outcome so that `result()`,
            // `succeeded()`, `failed()` resolve correctly for publish and
            // transition conditions.
            let native_result_view =
                prepared_transitions.and_then(|plan| plan.native_result_view(execution.id));
            let completed_result = if let Some(view) = native_result_view {
                view.clone()
            } else if let Some(sources) = prepared_sources {
                sources
                    .restore_prepared(
                        conn,
                        ENTITY_EXECUTION_RESULT,
                        execution.id,
                        execution.result.clone().unwrap_or(serde_json::json!({})),
                        encryption_key,
                    )
                    .await?
            } else {
                Self::restore_secret_entity(
                    &mut *conn,
                    encryption_key,
                    ENTITY_EXECUTION_RESULT,
                    execution.id,
                    execution.result.clone().unwrap_or(serde_json::json!({})),
                    parent_execution.id,
                )
                .await?
            };
            let completed_result = if native_result_view.is_some() {
                completed_result
            } else {
                workflow_result_view(&completed_result)
            };
            let completed_secret_paths = workflow_result_secret_paths(
                &execution.result.clone().unwrap_or(serde_json::json!({})),
            );
            wf_ctx.set_last_task_outcome_with_secret_paths(
                completed_result.clone(),
                task_outcome,
                &completed_secret_paths,
                |path| SecretSource::ExecutionResult {
                    execution_id: execution.id,
                    path: if execution
                        .result
                        .as_ref()
                        .and_then(|result| result.pointer(path))
                        .is_some_and(attune_common::secret_values::is_redaction_marker)
                    {
                        path.clone()
                    } else {
                        format!("/data{path}")
                    },
                },
            );

            if is_cache_iteration {
                if workflow_execution.completed_tasks.contains(task_name)
                    || workflow_execution.failed_tasks.contains(task_name)
                {
                    if let Some(closure) = &native_closure {
                        closure.ensure_fresh_on(conn).await?;
                    }
                    return Ok(WorkflowAdvanceOutcome {
                        execution_requests: pending_messages,
                        completed_children: pending_completed_children,
                        completed_execution: None,
                    });
                }
                let task_node = graph.get_task(task_name).ok_or_else(|| {
                    anyhow::anyhow!("Cache iteration task '{}' not found", task_name)
                })?;
                let action_ref = task_node.action.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("Cache iteration task '{}' has no action", task_name)
                })?;
                let mut iteration =
                    WorkflowCacheIterationRepository::find_by_workflow_task_for_update(
                        &mut *conn,
                        workflow_execution_id,
                        task_name,
                    )
                    .await?;
                if iteration.is_some() {
                    let task_snapshot = Self::workflow_task_snapshot_with_conn(
                        &mut *conn,
                        &parent_execution,
                        action_ref,
                        task_name,
                    )
                    .await?;
                    let task_action = task_snapshot.executable.action.clone();
                    Self::dispatch_cache_iteration_task_with_conn(
                        &mut *conn,
                        &parent_execution,
                        &workflow_execution_id,
                        task_node,
                        &task_action,
                        &task_snapshot,
                        action_ref,
                        &wf_ctx,
                        encryption_key,
                        workflow_task.triggered_by.as_deref(),
                        &mut pending_messages,
                        &mut pending_completed_children,
                        None,
                    )
                    .await?;
                    iteration = WorkflowCacheIterationRepository::find_by_workflow_task_for_update(
                        &mut *conn,
                        workflow_execution_id,
                        task_name,
                    )
                    .await?;
                }

                completed_tasks.retain(|name| name != task_name);
                failed_tasks.retain(|name| name != task_name);
                if let Some(iteration) = iteration {
                    if iteration.state == WorkflowCacheIterationState::Scanning {
                        if let Some(closure) = &native_closure {
                            closure.ensure_fresh_on(conn).await?;
                        }
                        return Ok(WorkflowAdvanceOutcome {
                            execution_requests: pending_messages,
                            completed_children: pending_completed_children,
                            completed_execution: None,
                        });
                    }
                    let attempt_summary =
                        ExecutionRepository::summarize_workflow_task_latest_attempts(
                            &mut *conn,
                            workflow_execution_id,
                            task_name,
                        )
                        .await?;
                    if attempt_summary.in_flight > 0 {
                        if let Some(closure) = &native_closure {
                            closure.ensure_fresh_on(conn).await?;
                        }
                        return Ok(WorkflowAdvanceOutcome {
                            execution_requests: pending_messages,
                            completed_children: pending_completed_children,
                            completed_execution: None,
                        });
                    }

                    match iteration.state {
                        WorkflowCacheIterationState::Completed => {
                            if prepared_transitions.is_none()
                                && execution.id > 0
                                && execution.status == ExecutionStatus::Completed
                                && workflow_task.task_index.is_some()
                            {
                                WorkflowCacheIterationRepository::record_recovery_transition_attempt(
                                    conn, iteration.id, execution.id,
                                )
                                .await?;
                            }
                            if let Some((ordinal, retained)) = recovery
                                .as_ref()
                                .filter(|context| context.selected_task == *task_name)
                                .and_then(|context| context.cache_start.as_ref())
                                .and_then(|start| start.last_reused_result())
                            {
                                Self::set_recovered_cache_named_result(
                                    conn,
                                    &mut wf_ctx,
                                    &parent_execution,
                                    workflow_execution_id,
                                    task_name,
                                    (ordinal, retained),
                                    encryption_key,
                                )
                                .await?;
                            }
                            completed_tasks.push(task_name.clone());
                            task_succeeded = true;
                            task_timed_out = false;
                            task_outcome = TaskOutcome::Succeeded;
                        }
                        WorkflowCacheIterationState::Failed
                        | WorkflowCacheIterationState::Cancelled => {
                            failed_tasks.push(task_name.clone());
                            task_succeeded = false;
                            task_timed_out = false;
                            task_outcome = TaskOutcome::Failed;
                        }
                        WorkflowCacheIterationState::Scanning => unreachable!(),
                    }
                } else {
                    // A synthetic failed child without an iteration row represents
                    // a logical initialization failure and must drive failed().
                    task_outcome = cache_iteration_outcome_without_state(execution.status)?;
                    if !failed_tasks.contains(task_name) {
                        failed_tasks.push(task_name.clone());
                    }
                    task_succeeded = false;
                    task_timed_out = false;
                }
                wf_ctx.set_last_task_outcome(completed_result.clone(), task_outcome);
            }

            // -----------------------------------------------------------------
            // Process transitions: evaluate conditions, process publish
            // directives, collect successor tasks.
            // -----------------------------------------------------------------
            let mut tasks_to_schedule: Vec<String> = Vec::new();
            let mut deferred_join = false;
            let mut applied_publish_edge = None;
            let mut recovery_fired_targets = (recoverable_conditions
                && !wf_ctx.has_protected_inputs())
            .then(std::collections::BTreeSet::new);

            let recorded_transitions = if let Some(plan) = prepared_transitions {
                plan.require_transitions(&serde_json::to_value(
                    &graph
                        .get_task(task_name)
                        .ok_or_else(|| anyhow::anyhow!("Prepared transition task disappeared"))?
                        .transitions,
                )?)?;
                let recorded = plan
                    .record(
                        conn,
                        &workflow_execution,
                        encryption_key.ok_or_else(|| {
                            anyhow::anyhow!("Native transition encryption is unavailable")
                        })?,
                    )
                    .await?;
                ExecutionSecretValueRepository::replace_entity_with_conn(
                    conn,
                    attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES,
                    parent_execution.id,
                    &recorded.secrets,
                )
                .await?;
                WorkflowExecutionRepository::update(
                    &mut *conn,
                    workflow_execution_id,
                    attune_common::repositories::workflow::UpdateWorkflowExecutionInput {
                        variables: Some(recorded.variables.clone()),
                        ..Default::default()
                    },
                )
                .await?;
                wf_ctx.retain_native_control_sources(&plan.control_sources());
                Some(recorded)
            } else {
                None
            };

            if let Some(completed_task_node) = graph.get_task(task_name) {
                for (transition_index, transition) in
                    completed_task_node.transitions.iter().enumerate()
                {
                    let should_fire = if let Some(plan) = prepared_transitions {
                        plan.fires(transition_index)?
                    } else {
                        match transition.kind() {
                            crate::workflow::graph::TransitionKind::Succeeded => task_succeeded,
                            crate::workflow::graph::TransitionKind::Failed => {
                                task_outcome == TaskOutcome::Failed
                            }
                            crate::workflow::graph::TransitionKind::Always => true,
                            crate::workflow::graph::TransitionKind::TimedOut => task_timed_out,
                            crate::workflow::graph::TransitionKind::Custom => {
                                // Try to evaluate via the workflow context
                                if let Some(ref when_expr) = transition.when {
                                    match wf_ctx.evaluate_condition(when_expr) {
                                        Ok(val) => val,
                                        Err(e) => {
                                            recovery_fired_targets = None;
                                            warn!(
                                                "Custom condition '{}' evaluation failed: {}. \
                                         Defaulting to fire-on-success.",
                                                when_expr, e
                                            );
                                            task_succeeded
                                        }
                                    }
                                } else {
                                    task_succeeded
                                }
                            }
                        }
                    };

                    if should_fire {
                        if let Some(fired) = &mut recovery_fired_targets {
                            fired.extend(transition.do_tasks.iter().cloned());
                        }
                        // Process publish directives from this transition
                        if !transition.publish.is_empty() {
                            if let Some(recorded) = &recorded_transitions {
                                for (index, name, value, sources) in &recorded.publications {
                                    if *index == transition_index {
                                        wf_ctx.publish_rendered(
                                            name,
                                            RenderedJson {
                                                value: value.clone(),
                                                secret_paths: sources
                                                    .iter()
                                                    .map(|source| source.path.clone())
                                                    .collect(),
                                                sources: sources
                                                    .iter()
                                                    .map(|source| source.source.clone())
                                                    .collect(),
                                                secret_path_sources: sources.clone(),
                                            },
                                        );
                                    }
                                }
                            } else {
                                let publish_map: HashMap<String, JsonValue> = transition
                                    .publish
                                    .iter()
                                    .map(|p| (p.name.clone(), p.value.clone()))
                                    .collect();
                                if let Err(e) = wf_ctx.publish_from_result(
                                    &serde_json::json!({}),
                                    &[],
                                    Some(&publish_map),
                                ) {
                                    warn!(
                                        "Failed to process publish for task '{}': {}",
                                        task_name, e
                                    );
                                } else {
                                    applied_publish_edge = eligible_publish_edge;
                                    debug!(
                                        "Published {} variables from task '{}' transition",
                                        publish_map.len(),
                                        task_name
                                    );
                                }
                            }
                        }

                        for next_task_name in &transition.do_tasks {
                            // Skip tasks that are already completed or failed
                            if completed_tasks.contains(next_task_name)
                                || failed_tasks.contains(next_task_name)
                            {
                                debug!(
                                    "Skipping task '{}' — already completed or failed",
                                    next_task_name
                                );
                                continue;
                            }

                            // Check join barrier: if the task has a `join` count,
                            // only schedule it when enough predecessors are done.
                            if let Some(next_node) = graph.get_task(next_task_name) {
                                if let Some(join_count) = next_node.join {
                                    let inbound_completed = next_node
                                        .inbound_tasks
                                        .iter()
                                        .filter(|t| completed_tasks.contains(*t))
                                        .count();
                                    if inbound_completed < join_count {
                                        debug!(
                                        "Task '{}' join barrier not met ({}/{} predecessors done)",
                                        next_task_name, inbound_completed, join_count
                                    );
                                        deferred_join = true;
                                        continue;
                                    }
                                }
                            }

                            if !tasks_to_schedule.contains(next_task_name) {
                                tasks_to_schedule.push(next_task_name.clone());
                            }
                        }
                    }
                }
            }

            if !task_succeeded && !tasks_to_schedule.is_empty() {
                failed_tasks.retain(|failed_task| failed_task != task_name);
                if !completed_tasks.contains(task_name) {
                    completed_tasks.push(task_name.clone());
                }
            }

            // Check if any tasks are still running (children of this workflow
            // that haven't completed yet). We query child executions that have
            // workflow_task metadata pointing to our workflow_execution.
            let running_children = Self::count_running_workflow_children_with_conn(
                &mut *conn,
                workflow_execution_id,
                &completed_tasks,
                &failed_tasks,
            )
            .await?;

            // Dispatch successor tasks, passing the updated workflow context
            let mut logical_prerequisite_failures = Vec::new();
            let mut terminal_wait_tasks = Vec::new();
            for next_task_name in &tasks_to_schedule {
                if let Some(task_node) = graph.get_task(next_task_name) {
                    if let Err(e) = Self::activate_workflow_task_with_input_plan(
                        &mut *conn,
                        round_robin_counter,
                        &parent_execution,
                        &workflow_execution_id,
                        task_node,
                        &wf_ctx,
                        encryption_key,
                        Some(task_name), // predecessor that triggered this task
                        &mut pending_messages,
                        &mut pending_completed_children,
                        prepared_transitions,
                    )
                    .await
                    {
                        if let Some(prerequisite_error) =
                            e.downcast_ref::<TaskWaitPrerequisiteError>()
                        {
                            logical_prerequisite_failures
                                .push((prerequisite_error.clone(), Some(task_name.clone())));
                            continue;
                        }
                        error!(
                            "Failed to dispatch workflow task '{}': {}",
                            next_task_name, e
                        );
                        return Err(e);
                    }
                    if WorkflowTaskWaitRepository::find_by_workflow_task(
                        &mut *conn,
                        workflow_execution_id,
                        next_task_name,
                    )
                    .await?
                    .is_some_and(|wait| {
                        matches!(
                            wait.state,
                            WorkflowTaskWaitState::TimedOut
                                | WorkflowTaskWaitState::Cancelled
                                | WorkflowTaskWaitState::Failed
                        )
                    }) {
                        terminal_wait_tasks.push(next_task_name.clone());
                    }
                }
            }

            // A terminal batch can still have a scan refill or transition to apply.
            let pending_cache = child_executions
                .iter()
                .filter_map(|child| child.workflow_task.as_ref())
                .filter(|task| {
                    task.workflow_execution == workflow_execution_id
                        && graph
                            .get_task(&task.task_name)
                            .is_some_and(|node| node.iterate_cache.is_some())
                        && !completed_tasks.contains(&task.task_name)
                        && !failed_tasks.contains(&task.task_name)
                        && !workflow_execution.skipped_tasks.contains(&task.task_name)
                })
                .map(|task| &task.task_name)
                .collect::<std::collections::BTreeSet<_>>();
            // Determine current executing tasks (for the workflow_execution record)
            let mut current_tasks: Vec<String> = tasks_to_schedule
                .iter()
                .filter(|task| {
                    !logical_prerequisite_failures
                        .iter()
                        .any(|(error, _)| error.task_name == task.as_str())
                        && !terminal_wait_tasks.contains(task)
                })
                .cloned()
                .collect();
            for task in &pending_cache {
                if !current_tasks.contains(task) {
                    current_tasks.push((*task).clone());
                }
            }
            if let Some(outcomes) = &fork_outcomes {
                for task in child_executions
                    .iter()
                    .filter_map(|child| child.workflow_task.as_ref())
                {
                    if task.workflow_execution == workflow_execution_id
                        && task.task_name != *task_name
                        && !outcomes.contains_key(&task.task_name)
                        && !workflow_execution.completed_tasks.contains(&task.task_name)
                        && !workflow_execution.failed_tasks.contains(&task.task_name)
                        && !current_tasks.contains(&task.task_name)
                    {
                        current_tasks.push(task.task_name.clone());
                    }
                }
            }

            // Persist updated workflow variables (from publish directives) and
            // completed/failed task lists.
            let (updated_variables, secret_inputs) = if let Some(recorded) = &recorded_transitions {
                (recorded.variables.clone(), Vec::new())
            } else {
                let rendered_variables = wf_ctx.export_variables_with_sensitivity()?;
                if let Some(edge) = applied_publish_edge {
                    WorkflowRecoveryRepository::record_fork_checkpoint(
                        conn,
                        &graph,
                        execution,
                        edge,
                        &rendered_variables,
                    )
                    .await?;
                }
                if let (Some(edge), [successor]) = (applied_publish_edge, &*pending_messages) {
                    WorkflowRecoveryRepository::record_publish_checkpoint(
                        conn,
                        execution,
                        successor.execution_id,
                        edge,
                        &rendered_variables,
                    )
                    .await?;
                }
                attune_common::secret_values::redact_secret_path_sources(
                    rendered_variables.value,
                    &rendered_variables.secret_path_sources,
                )
            };
            if recorded_transitions.is_none() {
                ExecutionSecretValueRepository::delete_by_entity(
                    &mut *conn,
                    attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES,
                    parent_execution.id,
                )
                .await?;
                if !secret_inputs.is_empty() {
                    let key = encryption_key.ok_or_else(|| {
                        anyhow::anyhow!("Workflow variable encryption is not configured")
                    })?;
                    ExecutionSecretValueRepository::upsert_many_with_conn(
                        &mut *conn,
                        attune_common::secret_values::ENTITY_WORKFLOW_VARIABLES,
                        parent_execution.id,
                        &prepare_secret_values(secret_inputs, key)?,
                    )
                    .await?;
                }
            }
            WorkflowExecutionRepository::update(
                &mut *conn,
                workflow_execution_id,
                attune_common::repositories::workflow::UpdateWorkflowExecutionInput {
                    current_tasks: Some(current_tasks),
                    completed_tasks: Some(completed_tasks.clone()),
                    failed_tasks: Some(failed_tasks.clone()),
                    skipped_tasks: None,
                    variables: Some(updated_variables),
                    status: None, // Updated below if terminal
                    error_message: None,
                    paused: None,
                    pause_reason: None,
                },
            )
            .await?;

            let has_logical_wait_failures = !logical_prerequisite_failures.is_empty();
            let has_terminal_waits = !terminal_wait_tasks.is_empty();
            if has_logical_wait_failures || has_terminal_waits {
                for (prerequisite_error, triggered_by) in logical_prerequisite_failures {
                    let logical_outcome = Self::task_wait_prerequisite_failure_execution(
                        &parent_execution,
                        workflow_execution_id,
                        &prerequisite_error,
                        triggered_by,
                    );
                    let outcome = Box::pin(Self::advance_workflow_serialized(
                        &mut *conn,
                        round_robin_counter,
                        encryption_key,
                        &logical_outcome,
                        metadata_caches,
                    ))
                    .await?;
                    pending_messages.extend(outcome.execution_requests);
                    pending_completed_children.extend(outcome.completed_children);
                    if outcome.completed_execution.is_some() {
                        pending_completed_execution = outcome.completed_execution;
                    }
                }
                for terminal_task in terminal_wait_tasks {
                    let outcome = Box::pin(Self::advance_resolved_task_wait_with_conn(
                        &mut *conn,
                        round_robin_counter,
                        encryption_key,
                        &parent_execution,
                        workflow_execution_id,
                        &terminal_task,
                        None,
                    ))
                    .await?;
                    pending_messages.extend(outcome.execution_requests);
                    pending_completed_children.extend(outcome.completed_children);
                    if outcome.completed_execution.is_some() {
                        pending_completed_execution = outcome.completed_execution;
                    }
                }
                if let Some(closure) = &native_closure {
                    closure.ensure_fresh_on(conn).await?;
                }
                if let Some(item_index) = item_index.filter(|_| tracked_items.is_some()) {
                    let requests: Vec<_> = pending_messages
                        .iter()
                        .map(|pending| pending.execution_id)
                        .collect();
                    WorkflowRecoveryRepository::record_item_completion_publications(
                        conn,
                        workflow_execution_id,
                        task_name,
                        item_index,
                        execution.id,
                        &requests,
                    )
                    .await?;
                }
                return Ok(WorkflowAdvanceOutcome {
                    execution_requests: pending_messages,
                    completed_children: pending_completed_children,
                    completed_execution: pending_completed_execution,
                });
            }

            // Check if workflow is complete: no more tasks to schedule and no
            // children still running (excluding the ones we just scheduled).
            // Tracked static graphs have no other producers. Once every child
            // outcome was applied, an unmet join has no pending work to await.
            let joins_can_finish = !deferred_join || fork_outcomes.is_some();
            let pending_fork_outcomes = if let Some(outcomes) = fork_outcomes {
                let fired_targets =
                    recovery_fired_targets.map(|targets| targets.into_iter().collect::<Vec<_>>());
                WorkflowRecoveryRepository::record_fork_outcome(
                    conn,
                    workflow_execution_id,
                    task_name,
                    execution.id,
                    fired_targets.as_deref(),
                    &tasks_to_schedule,
                )
                .await?;
                child_executions.iter().any(|child| {
                    child.workflow_task.as_ref().is_some_and(|task| {
                        task.workflow_execution == workflow_execution_id
                            && task.task_name != *task_name
                            && !outcomes.contains_key(&task.task_name)
                            && !workflow_execution.completed_tasks.contains(&task.task_name)
                            && !workflow_execution.failed_tasks.contains(&task.task_name)
                    })
                })
            } else {
                false
            };
            let all_done = tasks_to_schedule.is_empty()
                && joins_can_finish
                && !pending_fork_outcomes
                && pending_cache.is_empty()
                && running_children == 0
                && WorkflowTaskWaitRepository::count_waiting(&mut *conn, workflow_execution_id)
                    .await?
                    == 0
                && WorkflowTaskWaitRepository::count_pending_terminal_delivery(
                    &mut *conn,
                    workflow_execution_id,
                )
                .await?
                    == 0;

            if prepared_success_output.is_some() && !all_done {
                return Err(anyhow::anyhow!(
                    "Finite native success did not reach its actual all-done state"
                ));
            }
            if all_done {
                if native_closure.is_some() && prepared_success_output.is_none() {
                    attune_common::repositories::runtime_read::RuntimeReadRepository::close_execution(
                    &mut *conn,
                    parent_execution.id,
                )
                .await?;
                }
                let has_failures = !failed_tasks.is_empty();
                if has_failures && prepared_success_output.is_some() {
                    return Err(anyhow::anyhow!(
                        "Finite native success acquired an unobserved failed task"
                    ));
                }
                if !has_failures
                    && prepared_success_output.is_none()
                    && prepared_transitions.is_some_and(|plan| plan.needs_native_success_metadata())
                {
                    return Err(anyhow::anyhow!("Native result projection completion requires an authored status output or a finite success metadata recipe"));
                }
                if let Some(plan) = prepared_failure {
                    // Equality only. The held H token, not this caller array, owns
                    // the source projection. A's final VALUE receipt remains separate.
                    plan.require_projected_failure(&failed_tasks)?;
                    plan.ensure_fresh_on(conn).await?;
                }
                let error_msg = if has_failures {
                    Some(format!(
                        "Workflow failed: {} task(s) failed: {}",
                        failed_tasks.len(),
                        failed_tasks.join(", ")
                    ))
                } else {
                    None
                };

                // Evaluate the workflow's `output_map` (if any) using the
                // current WorkflowContext so the parent execution's `result`
                // surfaces user-defined outputs (e.g., a markdown summary,
                // structured fields composed from task results).
                let prepared_output = prepared_transitions.filter(|plan| plan.output().is_some());
                let output_map_result = if !has_failures && prepared_success_output.is_none() {
                    if let Some(value) = prepared_output.and_then(|plan| plan.output()) {
                        Some(RenderedJson::plain(value.clone()))
                    } else {
                        build_output_map_result(&workflow_def.definition, &wf_ctx)
                    }
                } else {
                    None
                };
                let binding = attune_common::repositories::schema_contract::SchemaContractRepository::find_with_executor(
                    &mut *conn, attune_common::repositories::schema_contract::BindingOwner::Execution, parent_execution.id,
                ).await?.ok_or_else(|| anyhow::anyhow!("Workflow is missing its output schema binding"))?;
                let output_map_result = if let Some(output) = prepared_success_output {
                    let key = encryption_key.ok_or_else(|| {
                        anyhow::anyhow!("Native success output encryption is unavailable")
                    })?;
                    let projected =
                        WorkflowExecutionRepository::find_by_id(&mut *conn, workflow_execution_id)
                            .await?
                            .ok_or_else(|| {
                                anyhow::anyhow!("Native success projected workflow disappeared")
                            })?;
                    // B's real frame and task lists are already published. A uses
                    // those SAME opaque renders and canonical leaf writer, not B's
                    // legacy record_output or a rerendered status/warning payload.
                    let (actual, sources) = output.record(conn, &projected, key).await?;
                    if actual.get("output_validation_warning").is_some() {
                        warn!(execution_id = parent_execution.id, "Workflow output did not conform to its stored schema; successful status retained");
                    }
                    let (value, secrets) =
                        classify_workflow_result(actual, binding.output.as_ref(), &sources)?;
                    let fields = prepare_secret_values(secrets, key)?;
                    if serde_json::to_vec(&fields)?.len() > 1024 * 1024 {
                        return Err(anyhow::anyhow!(
                            "Native success ciphertext exceeds its byte bound"
                        ));
                    }
                    ExecutionSecretValueRepository::replace_entity_with_conn(
                        &mut *conn,
                        ENTITY_EXECUTION_RESULT,
                        parent_execution.id,
                        &fields,
                    )
                    .await?;
                    output.ensure_fresh_on(conn).await?;
                    Some(value)
                } else if !has_failures {
                    let mut rendered_output = output_map_result
                        .unwrap_or_else(|| RenderedJson::plain(serde_json::json!({})));
                    if prepared_output.is_none() {
                        rendered_output
                            .secret_path_sources
                            .extend(wf_ctx.native_control_sources());
                        // Control flow can depend on a protected input even when the
                        // output itself is literal. Retain the complete native closure.
                        if let Some(closure) = &native_closure {
                            if !closure.origins().is_empty() {
                                rendered_output.secret_path_sources.push(SecretPathSource {
                                    path: String::new(),
                                    source: SecretSource::Bound(
                                        attune_common::secret_provenance::SecretProvenance {
                                            origins: closure.origins().to_vec(),
                                            templates: vec![],
                                        },
                                    ),
                                });
                            }
                        }
                    }
                    let (value, secrets) = if let Some(plan) = prepared_output {
                        prepare_receipted_workflow_output(
                            conn,
                            plan,
                            binding.output.as_ref(),
                            rendered_output.value,
                            encryption_key.ok_or_else(|| {
                                anyhow::anyhow!("Native output encryption is unavailable")
                            })?,
                        )
                        .await?
                    } else {
                        prepare_bound_workflow_output(binding.output.as_ref(), rendered_output)?
                    };
                    if value.get("output_validation_warning").is_some() {
                        warn!(execution_id = parent_execution.id, "Workflow output did not conform to its stored schema; successful status retained");
                    }
                    let prepared = if !secrets.is_empty() {
                        let key = encryption_key.ok_or_else(|| {
                            anyhow::anyhow!("Workflow output encryption is not configured")
                        })?;
                        prepare_secret_values(secrets, key)?
                    } else {
                        Vec::new()
                    };
                    if prepared_output.is_some()
                        && serde_json::to_vec(&prepared)?.len() > 1024 * 1024
                    {
                        return Err(anyhow::anyhow!(
                            "Native output ciphertext exceeds its byte bound"
                        ));
                    }
                    ExecutionSecretValueRepository::replace_entity_with_conn(
                        &mut *conn,
                        ENTITY_EXECUTION_RESULT,
                        parent_execution.id,
                        &prepared,
                    )
                    .await?;
                    Some(value)
                } else if let Some(output) = prepared_failure_output {
                    let key = encryption_key.ok_or_else(|| {
                        anyhow::anyhow!("Native failure output encryption is unavailable")
                    })?;
                    let (actual, sources) = output.record(conn, &failed_tasks, key).await?;
                    let (value, secrets) =
                        classify_workflow_result(actual, binding.output.as_ref(), &sources)?;
                    let fields = prepare_secret_values(secrets, key)?;
                    if serde_json::to_vec(&fields)?.len() > 1024 * 1024 {
                        return Err(anyhow::anyhow!(
                            "Native failure ciphertext exceeds its byte bound"
                        ));
                    }
                    ExecutionSecretValueRepository::replace_entity_with_conn(
                        &mut *conn,
                        ENTITY_EXECUTION_RESULT,
                        parent_execution.id,
                        &fields,
                    )
                    .await?;
                    Some(value)
                } else {
                    let mut controls = wf_ctx.native_control_sources();
                    if let Some(closure) = &native_closure {
                        if !closure.origins().is_empty() {
                            controls.push(SecretPathSource {
                                path: String::new(),
                                source: SecretSource::Bound(
                                    attune_common::secret_provenance::SecretProvenance {
                                        origins: closure.origins().to_vec(),
                                        templates: vec![],
                                    },
                                ),
                            });
                        }
                    }
                    if !controls.is_empty() {
                        let (value, secrets) = classify_workflow_result(
                            build_workflow_result_payload(false, error_msg.as_deref(), None),
                            binding.output.as_ref(),
                            &controls,
                        )?;
                        let key = encryption_key.ok_or_else(|| {
                            anyhow::anyhow!("Workflow output encryption is not configured")
                        })?;
                        ExecutionSecretValueRepository::replace_entity_with_conn(
                            &mut *conn,
                            ENTITY_EXECUTION_RESULT,
                            parent_execution.id,
                            &prepare_secret_values(secrets, key)?,
                        )
                        .await?;
                        Some(value)
                    } else {
                        None
                    }
                };

                if prepared_success_output.is_some() && native_closure.is_some() {
                    attune_common::repositories::runtime_read::RuntimeReadRepository::close_execution(
                    conn,
                    parent_execution.id,
                )
                .await?;
                }
                let completed_execution = Self::complete_workflow_with_conn(
                    &mut *conn,
                    parent_execution.id,
                    workflow_execution_id,
                    !has_failures,
                    error_msg.as_deref(),
                    output_map_result,
                    encryption_key,
                )
                .await?;
                pending_completed_execution =
                    Self::workflow_completion_publication(conn, &completed_execution).await?;
            }

            if let Some(closure) = &native_closure {
                closure.ensure_fresh_on(conn).await?;
            }
            if let Some(output) = prepared_success_output {
                output.ensure_fresh_on(conn).await?;
            }
            if let Some(item_index) = item_index.filter(|_| tracked_items.is_some()) {
                let requests: Vec<_> = pending_messages
                    .iter()
                    .map(|pending| pending.execution_id)
                    .collect();
                WorkflowRecoveryRepository::record_item_completion_publications(
                    conn,
                    workflow_execution_id,
                    task_name,
                    item_index,
                    execution.id,
                    &requests,
                )
                .await?;
            }
            Ok(WorkflowAdvanceOutcome {
                execution_requests: pending_messages,
                completed_children: pending_completed_children,
                completed_execution: pending_completed_execution,
            })
        })
    }

    /// Count child executions that are still in progress for a workflow.
    #[allow(dead_code)]
    async fn count_running_workflow_children(
        pool: &PgPool,
        workflow_execution_id: i64,
        completed_tasks: &[String],
        failed_tasks: &[String],
    ) -> Result<usize> {
        // Query child executions that reference this workflow_execution and
        // are not yet in a terminal state. We use the workflow_task JSONB
        // field to filter.
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT workflow_task->>'task_name' as task_name \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND status NOT IN ('completed', 'failed', 'timeout', 'cancelled')",
        )
        .bind(workflow_execution_id.to_string())
        .fetch_all(pool)
        .await?;

        let count = rows
            .iter()
            .filter(|(tn,)| !completed_tasks.contains(tn) && !failed_tasks.contains(tn))
            .count();

        Ok(count)
    }

    async fn count_running_workflow_children_with_conn(
        conn: &mut PgConnection,
        workflow_execution_id: i64,
        completed_tasks: &[String],
        failed_tasks: &[String],
    ) -> Result<usize> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT workflow_task->>'task_name' as task_name \
             FROM execution \
             WHERE workflow_task->>'workflow_execution' = $1::text \
               AND status NOT IN ('completed', 'failed', 'timeout', 'cancelled')",
        )
        .bind(workflow_execution_id.to_string())
        .fetch_all(&mut *conn)
        .await?;

        let count = rows
            .iter()
            .filter(|(tn,)| !completed_tasks.contains(tn) && !failed_tasks.contains(tn))
            .count();

        Ok(count)
    }

    fn should_halt_workflow_advancement(
        workflow_status: ExecutionStatus,
        parent_status: ExecutionStatus,
        child_status: ExecutionStatus,
        logical_outcome: bool,
    ) -> bool {
        matches!(
            workflow_status,
            ExecutionStatus::Canceling | ExecutionStatus::Cancelled
        ) || matches!(
            parent_status,
            ExecutionStatus::Canceling | ExecutionStatus::Cancelled
        ) || (!logical_outcome
            && matches!(
                child_status,
                ExecutionStatus::Canceling | ExecutionStatus::Cancelled
            ))
    }

    /// Finalize a cancelled workflow by updating the parent `execution` record
    /// to `Cancelled`.  The `workflow_execution` record is already `Cancelled`
    /// (set by `cancel_workflow_children`); this only touches the parent.
    #[allow(dead_code)]
    async fn finalize_cancelled_workflow(
        pool: &PgPool,
        parent_execution_id: i64,
        workflow_execution_id: i64,
    ) -> Result<()> {
        info!(
            "Finalizing cancelled workflow: parent execution {} (workflow_execution {})",
            parent_execution_id, workflow_execution_id
        );

        let update = UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            result: Some(serde_json::json!({
                "error": "Workflow cancelled",
                "succeeded": false,
            })),
            ..Default::default()
        };
        ExecutionRepository::update_if_status(
            pool,
            parent_execution_id,
            ExecutionStatus::Canceling,
            update,
        )
        .await?;

        Ok(())
    }

    async fn finalize_cancelled_workflow_with_conn(
        conn: &mut PgConnection,
        parent_execution_id: i64,
        workflow_execution_id: i64,
    ) -> Result<Option<Execution>> {
        info!(
            "Finalizing cancelled workflow: parent execution {} (workflow_execution {})",
            parent_execution_id, workflow_execution_id
        );

        let update = UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            result: Some(serde_json::json!({
                "error": "Workflow cancelled",
                "succeeded": false,
            })),
            ..Default::default()
        };
        let execution = ExecutionRepository::update_if_status(
            &mut *conn,
            parent_execution_id,
            ExecutionStatus::Canceling,
            update,
        )
        .await?;

        Ok(execution)
    }

    async fn complete_workflow_with_conn(
        conn: &mut PgConnection,
        parent_execution_id: i64,
        workflow_execution_id: i64,
        success: bool,
        error_message: Option<&str>,
        result_override: Option<JsonValue>,
        encryption_key: Option<&str>,
    ) -> Result<Execution> {
        let status = if success {
            ExecutionStatus::Completed
        } else {
            ExecutionStatus::Failed
        };

        info!(
            "Completing workflow_execution {} with status {:?} (parent execution {})",
            workflow_execution_id, status, parent_execution_id
        );

        let failure_policy = if !success {
            Some(
                attune_common::repositories::schema_contract::SchemaContractRepository::find(
                    conn,
                    attune_common::repositories::schema_contract::BindingOwner::Execution,
                    parent_execution_id,
                )
                .await?
                .ok_or_else(|| anyhow::anyhow!("Workflow output binding is unavailable"))?
                .output_policy
                .error,
            )
        } else {
            None
        };
        let protected_error = failure_policy
            == Some(attune_common::output_policy::OutputVisibility::Secret)
            || result_override.as_ref().is_some_and(|value| {
                attune_common::secret_values::is_redaction_marker(value)
                    || value
                        .get("error")
                        .is_some_and(attune_common::secret_values::is_redaction_marker)
            });
        WorkflowExecutionRepository::update(
            &mut *conn,
            workflow_execution_id,
            attune_common::repositories::workflow::UpdateWorkflowExecutionInput {
                current_tasks: Some(vec![]),
                completed_tasks: None,
                failed_tasks: None,
                skipped_tasks: None,
                variables: None,
                status: Some(status),
                error_message: error_message.map(|message| {
                    if protected_error {
                        "[REDACTED]".to_owned()
                    } else {
                        message.to_owned()
                    }
                }),
                paused: None,
                pause_reason: None,
            },
        )
        .await?;

        let parent = ExecutionRepository::find_by_id(&mut *conn, parent_execution_id).await?;
        if let Some(mut parent) = parent {
            parent.status = status;
            let mut result = build_workflow_result_payload(success, error_message, result_override);
            if !success {
                protect_workflow_error_channel(
                    conn,
                    parent.id,
                    &mut result,
                    failure_policy.expect("failure policy is loaded"),
                    encryption_key,
                )
                .await?;
            }
            parent.result = Some(result);
            return ExecutionRepository::update(&mut *conn, parent.id, parent.into())
                .await
                .map_err(Into::into);
        }
        Err(anyhow::anyhow!(
            "Parent execution {} not found for workflow_execution {}",
            parent_execution_id,
            workflow_execution_id
        ))
    }

    // -----------------------------------------------------------------------
    // Regular action scheduling helpers
    // -----------------------------------------------------------------------

    /// Get the action associated with an execution
    async fn get_action_for_execution(
        pool: &PgPool,
        metadata_caches: &SchedulerMetadataCaches,
        execution: &Execution,
    ) -> Result<Action> {
        if let Some(snapshot) = execution.executable_snapshot.as_ref() {
            return Ok(snapshot.executable.action.clone());
        }
        let started = Instant::now();
        // Try to get action by ID first
        if let Some(action_id) = execution.action {
            if let Some(action) = metadata_caches.cached_action_by_id(action_id).await {
                debug!(
                    entity = "action",
                    operation = "find_for_execution",
                    caller = "executor.scheduler",
                    cache_hit = true,
                    cache_key = "id",
                    execution_id = execution.id,
                    latency_ms = started.elapsed().as_millis() as u64,
                    "metadata read"
                );
                return Ok(action);
            }
            if let Some(action) = ActionRepository::find_by_id(pool, action_id).await? {
                metadata_caches.cache_action(&action).await;
                debug!(
                    entity = "action",
                    operation = "find_for_execution",
                    caller = "executor.scheduler",
                    cache_hit = false,
                    cache_key = "id",
                    execution_id = execution.id,
                    latency_ms = started.elapsed().as_millis() as u64,
                    "metadata read"
                );
                return Ok(action);
            }
        }

        // Fall back to action_ref
        if let Some(action) = metadata_caches
            .cached_action_by_ref(&execution.action_ref)
            .await
        {
            debug!(
                entity = "action",
                operation = "find_for_execution",
                caller = "executor.scheduler",
                cache_hit = true,
                cache_key = "ref",
                execution_id = execution.id,
                latency_ms = started.elapsed().as_millis() as u64,
                "metadata read"
            );
            return Ok(action);
        }

        let action = ActionRepository::find_by_ref(pool, &execution.action_ref)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Action not found for execution: {}", execution.id))?;
        metadata_caches.cache_action(&action).await;
        debug!(
            entity = "action",
            operation = "find_for_execution",
            caller = "executor.scheduler",
            cache_hit = false,
            cache_key = "ref",
            execution_id = execution.id,
            latency_ms = started.elapsed().as_millis() as u64,
            "metadata read"
        );
        Ok(action)
    }

    /// Select an appropriate worker for the execution
    ///
    /// Uses round-robin selection among compatible, active, and healthy workers
    /// to distribute load evenly across the worker pool.
    #[allow(dead_code)]
    pub async fn select_worker(
        pool: &PgPool,
        action: &Action,
        round_robin_counter: &AtomicUsize,
    ) -> Result<attune_common::models::Worker> {
        Self::select_worker_for_action_execution(pool, action, None, round_robin_counter, None)
            .await
    }

    async fn select_worker_for_action_execution(
        pool: &PgPool,
        action: &Action,
        execution: Option<&Execution>,
        round_robin_counter: &AtomicUsize,
        recorded_evidence: Option<&RecordedRolloutReadiness>,
    ) -> Result<attune_common::models::Worker> {
        let pack = PackRepository::find_by_id(pool, action.pack)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Pack '{}' not found for action", action.pack_ref))?;
        let placement = Self::effective_placement(&pack, action, execution)?;
        // Get runtime requirements for the action
        let runtime = if let Some(runtime) = execution
            .and_then(|value| value.executable_snapshot.as_ref())
            .and_then(|snapshot| snapshot.executable.runtime.clone())
        {
            Some(runtime)
        } else if let Some(runtime_id) = action.runtime {
            if execution.is_some() {
                RuntimeRepository::find_by_id_including_retired(pool, runtime_id).await?
            } else {
                RuntimeRepository::find_by_id(pool, runtime_id).await?
            }
        } else {
            None
        };

        use attune_common::repositories::runtime_preparation::{
            can_consume, RuntimePreparationRepository,
        };
        use attune_common::runtime_lifecycle::PreparationTarget;
        let preparation_target = match runtime.as_ref() {
            Some(runtime) => match runtime.parsed_execution_config().lifecycle {
                Some(recipe) => PreparationTarget::for_action(action, runtime, &recipe)?,
                None => None,
            },
            None => None,
        };
        let installed = if let Some(target) = preparation_target {
            let snapshot = execution
                .and_then(|execution| execution.executable_snapshot.as_ref())
                .ok_or_else(|| {
                    anyhow::anyhow!("Installed recipe action requires a pinned release")
                })?;
            Some(
                RuntimePreparationRepository::ready_for(
                    pool,
                    snapshot.release.id,
                    &snapshot.release.digest,
                    &target,
                )
                .await?,
            )
        } else {
            None
        };

        // Find available action workers (role = 'action')
        let require_delegated = if let Some(execution) =
            execution.filter(|_| recorded_evidence.is_none())
        {
            let mut connection = pool.acquire().await?;
            if attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut connection, execution.id).await? {
                return Err(anyhow::anyhow!("Recorded worker selection requires current rollout evidence"));
            }
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::find(
                &mut connection,
                execution.id,
            )
            .await?
            .mode
                == "delegated"
        } else {
            false
        };
        let workers: Vec<_> = WorkerRepository::find_execution_workers(pool)
            .await?
            .into_iter()
            .filter(|worker| {
                recorded_evidence.is_none_or(|evidence| {
                    Self::worker_boot(worker)
                        .is_some_and(|boot| evidence.matches_worker(worker.id, boot, Utc::now()))
                })
            })
            .filter(|worker| Self::worker_supports_launch(worker, action.launch.as_ref()))
            .filter(|worker| {
                !require_delegated
                    || worker
                        .capabilities
                        .as_ref()
                        .and_then(|caps| {
                            caps.get(
                                attune_common::execution_authority::DELEGATED_EXECUTION_CAPABILITY,
                            )
                        })
                        .and_then(JsonValue::as_bool)
                        == Some(true)
            })
            .collect();
        if recorded_evidence.is_some() && workers.is_empty() {
            return Err(
                MqError::Timeout("No current recorded action-worker registration".into()).into(),
            );
        }
        if action.launch.is_some() && workers.is_empty() {
            return Err(anyhow::anyhow!("No compatible workers advertise action_cli_arguments_v1 and the required execution authority"));
        }
        if require_delegated && workers.is_empty() {
            return Err(anyhow::anyhow!(
                "No compatible workers found with delegated execution authority v1 completion readiness"
            ));
        }

        if workers.is_empty() {
            return Err(anyhow::anyhow!("No action workers available"));
        }

        // Filter workers by runtime compatibility if runtime is specified
        let runtime_compatible_workers: Vec<_> = if let Some(ref runtime) = runtime {
            workers
                .into_iter()
                .filter(|w| match &installed {
                    Some(ready) => can_consume(w, ready),
                    None => Self::worker_supports_runtime(w, runtime),
                })
                .filter(|w| {
                    Self::worker_supports_runtime_constraint(
                        w,
                        runtime,
                        action.runtime_version_constraint.as_deref(),
                    )
                })
                .filter(|w| {
                    Self::worker_supports_required_runtimes(w, &action.required_worker_runtimes)
                })
                .collect()
        } else {
            workers
                .into_iter()
                .filter(|w| {
                    Self::worker_supports_required_runtimes(w, &action.required_worker_runtimes)
                })
                .collect()
        };

        let compatible_workers: Vec<_> = runtime_compatible_workers
            .into_iter()
            .filter(|w| Self::worker_satisfies_placement(w, action, &placement))
            .collect();

        if compatible_workers.is_empty() {
            let runtime_name = runtime.as_ref().map(|r| r.name.as_str()).unwrap_or("any");
            let version_constraint = action
                .runtime_version_constraint
                .as_deref()
                .unwrap_or("none");
            let required_runtimes = if action.required_worker_runtime_constraints().is_empty() {
                "none".to_string()
            } else {
                action
                    .required_worker_runtime_constraints()
                    .into_iter()
                    .map(|(runtime, constraint)| format!("{} {}", runtime, constraint))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(anyhow::anyhow!(
                "No compatible workers found for action: {} (requires runtime: {}, version constraint: {}, required worker runtimes: {}, worker placement: {})",
                action.r#ref,
                runtime_name,
                version_constraint,
                required_runtimes,
                Self::placement_description(&placement),
            ));
        }

        // Filter by worker status (only active workers)
        let active_workers: Vec<_> = compatible_workers
            .into_iter()
            .filter(|w| {
                w.status == Some(attune_common::models::enums::WorkerStatus::Active) && !w.cordoned
            })
            .collect();

        if active_workers.is_empty() {
            return Err(anyhow::anyhow!("No active, uncordoned workers available"));
        }

        // Filter by heartbeat freshness (only workers with recent heartbeats)
        let fresh_workers: Vec<_> = active_workers
            .into_iter()
            .filter(Self::is_worker_heartbeat_fresh)
            .collect();

        if fresh_workers.is_empty() {
            warn!("No workers with fresh heartbeats available. All active workers have stale heartbeats.");
            return Err(anyhow::anyhow!(
                "No workers with fresh heartbeats available (heartbeat older than {} seconds)",
                DEFAULT_HEARTBEAT_INTERVAL * HEARTBEAT_STALENESS_MULTIPLIER
            ));
        }

        let max_preference_score = fresh_workers
            .iter()
            .map(|worker| Self::worker_preference_score(worker, &placement))
            .max()
            .unwrap_or(0);
        let preferred_workers: Vec<_> = fresh_workers
            .into_iter()
            .filter(|worker| {
                Self::worker_preference_score(worker, &placement) == max_preference_score
            })
            .collect();

        // Round-robin selection: distribute executions evenly across the best
        // scoring workers after hard placement constraints are enforced.
        let count = round_robin_counter.fetch_add(1, Ordering::Relaxed);
        let index = count % preferred_workers.len();
        let selected = preferred_workers
            .into_iter()
            .nth(index)
            .expect("Worker list should not be empty");

        info!(
            "Selected worker {} (id={}) via round-robin (index {} of best-scoring workers, placement score {})",
            selected.name, selected.id, index, max_preference_score
        );

        Ok(selected)
    }

    /// Select an appropriate worker for a persisted execution using the same
    /// action lookup and worker selection path as normal scheduling.
    #[allow(dead_code)]
    pub async fn select_worker_for_execution(
        pool: &PgPool,
        execution_id: i64,
        round_robin_counter: &AtomicUsize,
    ) -> Result<attune_common::models::Worker> {
        let execution = ExecutionRepository::find_by_id(pool, execution_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Execution not found: {}", execution_id))?;
        let metadata_caches = SchedulerMetadataCaches::new();
        let action = Self::get_action_for_execution(pool, &metadata_caches, &execution).await?;
        Self::select_worker_for_action_execution(
            pool,
            &action,
            Some(&execution),
            round_robin_counter,
            None,
        )
        .await
    }

    fn worker_boot(worker: &attune_common::models::Worker) -> Option<uuid::Uuid> {
        worker
            .meta
            .as_ref()?
            .get("registration_incarnation")?
            .as_str()?
            .parse()
            .ok()
    }

    async fn assign_worker_for_dispatch(
        pool: &PgPool,
        execution: i64,
        worker: &attune_common::models::Worker,
        recorded: bool,
        identity: Option<&RecordedConsumerIdentity>,
        update: UpdateExecutionInput,
    ) -> Result<(Option<Execution>, Option<uuid::Uuid>, bool)> {
        use attune_common::{
            execution_authority::consumer_contract::ConsumerRole,
            repositories::{
                manager_assignment::ManagerAssignmentRepository,
                manager_runtime::ManagerRuntimeRepository,
            },
        };

        let mut tx = pool.begin().await?;
        if !ManagerRuntimeRepository::retain_placement(&mut tx, worker).await? {
            return Err(anyhow::anyhow!(
                "Worker placement evidence changed during scheduling"
            ));
        }
        let proof = if recorded {
            let boot = Self::worker_boot(worker)
                .ok_or_else(|| anyhow::anyhow!("Recorded worker registration is missing"))?;
            let identity = identity
                .ok_or_else(|| anyhow::anyhow!("Recorded executor identity is unavailable"))?;
            let evidence = identity
                .require_current(&mut tx, ConsumerRole::Executor)
                .await?;
            if !evidence.matches_worker(worker.id, boot, Utc::now()) {
                return Err(anyhow::anyhow!(
                    "Recorded worker registration is no longer current"
                ));
            }
            Some((identity, boot))
        } else {
            None
        };

        let assigned = ExecutionRepository::update_if_status(
            &mut *tx,
            execution,
            ExecutionStatus::Scheduling,
            update,
        )
        .await?;
        let mut via_manager = false;
        if let Some(execution) = &assigned {
            if let Some((identity, boot)) = proof {
                let current = identity
                    .require_current(&mut tx, ConsumerRole::Executor)
                    .await?;
                let registration = WorkerRepository::find_by_id(&mut *tx, worker.id).await?;
                if !current.matches_worker(worker.id, boot, Utc::now())
                    || registration.is_none_or(|current| {
                        current.cordoned || Self::worker_boot(&current) != Some(boot)
                    })
                {
                    return Err(anyhow::anyhow!(
                        "Recorded worker registration is no longer current"
                    ));
                }
            }
            via_manager =
                ManagerAssignmentRepository::offer_if_bound(&mut tx, execution, 30).await?;
        }
        tx.commit().await?;
        Ok((assigned, proof.map(|(_, boot)| boot), via_manager))
    }

    /// Select an active, fresh worker that supports the runtimes required to
    /// execute a pack's test suite.
    ///
    /// `required_runtimes` are runtime names/aliases derived from the pack's
    /// test runner config (e.g. `["python"]` for unittest/pytest runners).
    /// When empty, any active worker is acceptable.
    pub(crate) async fn select_worker_for_pack_test(
        pool: &PgPool,
        required_runtimes: &[String],
        required_recipe_digests: &[String],
        placement: WorkerPlacement,
        round_robin_counter: &AtomicUsize,
        manager_only: bool,
    ) -> Result<attune_common::models::Worker> {
        let workers = WorkerRepository::find_pack_workers(pool, manager_only).await?;
        if workers.is_empty() {
            return Err(anyhow::anyhow!("No action workers available"));
        }

        let normalized_required: Vec<String> = required_runtimes
            .iter()
            .map(|name| normalize_runtime_name(name))
            .collect();

        let capable_workers: Vec<_> = workers
            .into_iter()
            .filter(|worker| Self::worker_admits_test_recipes(worker, required_recipe_digests))
            .filter(|w| {
                w.status == Some(attune_common::models::enums::WorkerStatus::Active) && !w.cordoned
            })
            .filter(|w| {
                if normalized_required.is_empty() {
                    return true;
                }
                let Some(capabilities) = w.capabilities.as_ref() else {
                    return false;
                };
                let Some(runtimes) = capabilities.get("runtimes").and_then(|r| r.as_array()) else {
                    return false;
                };
                let advertised: Vec<String> = runtimes
                    .iter()
                    .filter_map(|value| value.as_str())
                    .map(normalize_runtime_name)
                    .collect();
                normalized_required
                    .iter()
                    .all(|required| advertised.contains(required))
            })
            .filter(Self::is_worker_heartbeat_fresh)
            .filter(|worker| {
                let labels = worker_labels_from_capabilities(worker.capabilities.as_ref());
                let taints = worker_taints_from_capabilities(worker.capabilities.as_ref());
                worker_matches_all_placements(&labels, &taints, std::slice::from_ref(&placement))
            })
            .collect();

        if capable_workers.is_empty() {
            let required = if normalized_required.is_empty() {
                "any".to_string()
            } else {
                normalized_required.join(", ")
            };
            return Err(anyhow::anyhow!(
                "No active workers satisfy recipe admission, placement, and required pack-test runtimes: {}",
                required
            ));
        }

        let count = round_robin_counter.fetch_add(1, Ordering::Relaxed);
        let index = count % capable_workers.len();
        Ok(capable_workers[index].clone())
    }

    fn worker_admits_test_recipes(
        worker: &attune_common::models::Worker,
        digests: &[String],
    ) -> bool {
        digests.iter().all(|digest| {
            attune_common::repositories::runtime_preparation::worker_admits(worker, digest)
        })
    }

    fn effective_placement(
        pack: &attune_common::models::Pack,
        action: &Action,
        execution: Option<&Execution>,
    ) -> Result<EffectiveWorkerPlacement> {
        let execution_selector = execution
            .and_then(|execution| execution.worker_selector.as_ref())
            .map(parse_worker_selector)
            .transpose()?;
        let execution_tolerations = execution
            .and_then(|execution| execution.worker_tolerations.as_ref())
            .map(parse_worker_tolerations)
            .transpose()?;
        let execution_affinity = execution
            .and_then(|execution| execution.worker_affinity.as_ref())
            .map(parse_worker_affinity)
            .transpose()?;
        let constraints = vec![
            WorkerPlacement {
                selector: pack.worker_selector_labels(),
                tolerations: pack.worker_toleration_specs(),
                affinity: pack.worker_affinity_spec(),
            },
            WorkerPlacement {
                selector: execution_selector.unwrap_or_else(|| action.worker_selector_labels()),
                tolerations: execution_tolerations
                    .unwrap_or_else(|| action.worker_toleration_specs()),
                affinity: execution_affinity.unwrap_or_else(|| action.worker_affinity_spec()),
            },
        ];
        Ok(EffectiveWorkerPlacement { constraints })
    }

    fn worker_satisfies_placement(
        worker: &attune_common::models::Worker,
        action: &Action,
        placement: &EffectiveWorkerPlacement,
    ) -> bool {
        let labels = worker_labels_from_capabilities(worker.capabilities.as_ref());
        let taints = worker_taints_from_capabilities(worker.capabilities.as_ref());

        let matches = worker_matches_all_placements(&labels, &taints, &placement.constraints);
        if !matches {
            debug!(
                "Worker {} rejected by placement constraints for action {}",
                worker.name, action.r#ref
            );
        }
        matches
    }

    fn worker_preference_score(
        worker: &attune_common::models::Worker,
        placement: &EffectiveWorkerPlacement,
    ) -> i32 {
        let labels = worker_labels_from_capabilities(worker.capabilities.as_ref());
        preferred_affinity_score_all(&labels, &placement.constraints)
    }

    fn placement_description(placement: &EffectiveWorkerPlacement) -> String {
        if placement.constraints.iter().all(|constraint| {
            constraint.selector.is_empty()
                && constraint.tolerations.is_empty()
                && constraint.affinity.is_empty()
        }) {
            return "none".to_string();
        }
        format!(
            "{} inherited placement constraint groups",
            placement.constraints.len()
        )
    }

    /// Check if a worker supports a given runtime
    ///
    fn worker_supports_launch(
        worker: &attune_common::models::Worker,
        launch: Option<&attune_common::pack_format::LaunchSpec>,
    ) -> bool {
        launch.is_none()
            || worker
                .capabilities
                .as_ref()
                .and_then(|capabilities| {
                    capabilities.get(attune_common::action_cli::WORKER_CAPABILITY)
                })
                .and_then(JsonValue::as_bool)
                == Some(true)
    }

    /// This checks the worker's capabilities.runtimes array against the runtime's aliases.
    /// If aliases are missing, fall back to the runtime's canonical name.
    fn worker_supports_runtime(worker: &attune_common::models::Worker, runtime: &Runtime) -> bool {
        if runtime.execution_config.get("lifecycle").is_some() {
            return attune_common::runtime_lifecycle::capability_for(
                worker.capabilities.as_ref(),
                runtime,
            )
            .is_some();
        }
        let runtime_names = Self::runtime_capability_names(runtime);

        // Try to parse capabilities and check runtimes array
        if let Some(ref capabilities) = worker.capabilities {
            if let Some(runtimes) = capabilities.get("runtimes") {
                if let Some(runtime_array) = runtimes.as_array() {
                    // Check if any runtime in the array matches via aliases
                    for runtime_value in runtime_array {
                        if let Some(runtime_str) = runtime_value.as_str() {
                            if runtime_names
                                .iter()
                                .any(|candidate| candidate.eq_ignore_ascii_case(runtime_str))
                                || runtime_aliases_contain(&runtime.aliases, runtime_str)
                            {
                                debug!(
                                    "Worker {} supports runtime '{}' via capabilities (matched '{}', candidates: {:?})",
                                    worker.name, runtime.name, runtime_str, runtime_names
                                );
                                return true;
                            }
                        }
                    }
                }
            }
        }

        debug!(
            "Worker {} does not support runtime '{}' (candidates: {:?})",
            worker.name, runtime.name, runtime_names
        );
        false
    }

    fn worker_supports_required_runtimes(
        worker: &attune_common::models::Worker,
        required_runtimes: &JsonValue,
    ) -> bool {
        let constraints = required_runtimes.as_object().cloned().unwrap_or_default();

        if constraints.is_empty() {
            return true;
        }

        let advertised_runtimes: HashSet<String> = worker
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.get("runtimes"))
            .and_then(|runtimes| runtimes.as_array())
            .into_iter()
            .flatten()
            .filter_map(|runtime| runtime.as_str())
            .map(normalize_runtime_name)
            .collect();

        let Some(capabilities) = worker.capabilities.as_ref() else {
            return false;
        };

        for (runtime_name, constraint) in constraints {
            let Some(constraint) = constraint.as_str() else {
                warn!(
                    "Required worker runtime constraint for '{}' is not a string during scheduling",
                    runtime_name
                );
                return false;
            };

            let normalized_runtime_name = normalize_runtime_name(&runtime_name);
            if !advertised_runtimes.contains(&normalized_runtime_name) {
                return false;
            }

            if constraint.trim() == "*" {
                continue;
            }

            let mut advertised_versions = Self::worker_runtime_versions(
                capabilities,
                std::slice::from_ref(&normalized_runtime_name),
            );
            advertised_versions.extend(attune_common::runtime_lifecycle::versions_matching_names(
                capabilities,
                std::slice::from_ref(&normalized_runtime_name),
            ));

            if advertised_versions.is_empty() {
                debug!(
                    "Worker {} does not advertise versions for required runtime '{}' and constraint '{}'",
                    worker.name,
                    runtime_name,
                    constraint,
                );
                return false;
            }

            let matches = advertised_versions.iter().any(|version| match matches_constraint(version, constraint) {
                Ok(result) => result,
                Err(e) => {
                    warn!(
                        "Invalid required runtime version constraint '{}' for runtime '{}' against worker {} version '{}': {}",
                        constraint,
                        runtime_name,
                        worker.name,
                        version,
                        e,
                    );
                    false
                }
            });

            if !matches {
                debug!(
                    "Worker {} does not satisfy required runtime version '{}' for runtime '{}'",
                    worker.name, constraint, runtime_name,
                );
                return false;
            }
        }

        true
    }

    fn worker_supports_runtime_constraint(
        worker: &attune_common::models::Worker,
        runtime: &Runtime,
        constraint: Option<&str>,
    ) -> bool {
        let Some(constraint) = constraint.filter(|constraint| !constraint.trim().is_empty()) else {
            return true;
        };

        let Some(capabilities) = worker.capabilities.as_ref() else {
            debug!(
                "Worker {} has no capabilities; cannot satisfy runtime constraint '{}' for runtime '{}'",
                worker.name,
                constraint,
                runtime.name,
            );
            return false;
        };

        let candidate_runtime_names: Vec<String> = Self::runtime_capability_names(runtime)
            .into_iter()
            .map(|name| normalize_runtime_name(&name))
            .collect();

        let advertised_versions = if runtime.execution_config.get("lifecycle").is_some() {
            attune_common::runtime_lifecycle::available_versions(Some(capabilities), runtime)
        } else {
            Self::worker_runtime_versions(capabilities, &candidate_runtime_names)
        };

        if advertised_versions.is_empty() {
            debug!(
                "Worker {} does not advertise compatible runtime versions for runtime '{}' and constraint '{}'",
                worker.name,
                runtime.name,
                constraint,
            );
            return false;
        }

        for version in advertised_versions {
            match matches_constraint(&version, constraint) {
                Ok(true) => {
                    debug!(
                        "Worker {} satisfies runtime constraint '{}' for runtime '{}' via version '{}'",
                        worker.name,
                        constraint,
                        runtime.name,
                        version,
                    );
                    return true;
                }
                Ok(false) => continue,
                Err(e) => {
                    warn!(
                        "Invalid runtime version comparison for worker {} runtime '{}' version '{}' constraint '{}': {}",
                        worker.name,
                        runtime.name,
                        version,
                        constraint,
                        e,
                    );
                }
            }
        }

        debug!(
            "Worker {} does not satisfy runtime constraint '{}' for runtime '{}'",
            worker.name, constraint, runtime.name,
        );
        false
    }

    fn worker_runtime_versions(
        capabilities: &JsonValue,
        candidate_runtime_names: &[String],
    ) -> Vec<String> {
        let mut versions = Vec::new();

        let Some(capabilities_obj) = capabilities.as_object() else {
            return versions;
        };

        if let Some(runtime_versions) = capabilities_obj.get(RUNTIME_VERSIONS_CAPABILITY_KEY) {
            if let Some(runtime_versions_obj) = runtime_versions.as_object() {
                for runtime_name in candidate_runtime_names {
                    if let Some(version_values) = runtime_versions_obj.get(runtime_name) {
                        if let Some(version_array) = version_values.as_array() {
                            versions.extend(
                                version_array
                                    .iter()
                                    .filter_map(|value| value.as_str().map(ToOwned::to_owned)),
                            );
                        }
                    }
                }
            }
        }

        if versions.is_empty() {
            if let Some(detected_interpreters) = capabilities_obj.get("detected_interpreters") {
                if let Some(interpreters) = detected_interpreters.as_array() {
                    for interpreter in interpreters {
                        let Some(name) = interpreter.get("name").and_then(|value| value.as_str())
                        else {
                            continue;
                        };

                        if !candidate_runtime_names
                            .iter()
                            .any(|candidate| candidate == &normalize_runtime_name(name))
                        {
                            continue;
                        }

                        if let Some(version) =
                            interpreter.get("version").and_then(|value| value.as_str())
                        {
                            versions.push(version.to_string());
                        }
                    }
                }
            }
        }

        versions.sort();
        versions.dedup();
        versions
    }

    fn runtime_capability_names(runtime: &Runtime) -> Vec<String> {
        let mut names: Vec<String> = runtime
            .aliases
            .iter()
            .map(|alias| alias.to_ascii_lowercase())
            .filter(|alias| !alias.is_empty())
            .collect();

        let runtime_name = runtime.name.to_ascii_lowercase();
        if !runtime_name.is_empty() && !names.iter().any(|name| name == &runtime_name) {
            names.push(runtime_name);
        }

        names
    }

    fn is_unschedulable_error(error: &anyhow::Error) -> bool {
        let message = error.to_string();
        message.starts_with("No compatible workers found")
            || message.starts_with("No action workers available")
            || message.starts_with("No active workers available")
            || message.starts_with("No workers with fresh heartbeats available")
    }

    fn is_policy_cancellation_error(error: &anyhow::Error) -> bool {
        let message = error.to_string();
        message.contains("Policy violation:")
            || message.starts_with("Queue full for action ")
            || message.starts_with("Queue timeout for execution ")
    }

    async fn release_acquired_policy_slot(
        policy_enforcer: &PolicyEnforcer,
        pool: &PgPool,
        publisher: &Publisher,
        execution_id: i64,
    ) -> Result<()> {
        let release = match policy_enforcer.release_execution_slot(execution_id).await {
            Ok(release) => release,
            Err(release_err) => {
                warn!(
                    "Failed to release acquired policy slot for execution {} after scheduling error: {}",
                    execution_id, release_err
                );
                return Err(release_err);
            }
        };

        let Some(release) = release else {
            return Ok(());
        };

        if let Some(next_execution_id) = release.next_execution_id {
            if let Err(republish_err) =
                Self::republish_execution_requested(pool, publisher, next_execution_id).await
            {
                warn!(
                    "Failed to republish deferred execution {} after releasing slot from execution {}: {}",
                    next_execution_id, execution_id, republish_err
                );
                if let Err(restore_err) = policy_enforcer
                    .restore_execution_slot(execution_id, &release)
                    .await
                {
                    warn!(
                        "Failed to restore policy slot for execution {} after republish error: {}",
                        execution_id, restore_err
                    );
                }
                return Err(republish_err);
            }
        }

        Ok(())
    }

    async fn remove_queued_policy_execution(
        policy_enforcer: &PolicyEnforcer,
        pool: &PgPool,
        publisher: &Publisher,
        execution_id: i64,
    ) {
        let removal = match policy_enforcer.remove_queued_execution(execution_id).await {
            Ok(removal) => removal,
            Err(remove_err) => {
                warn!(
                    "Failed to remove queued policy execution {} during scheduler cleanup: {}",
                    execution_id, remove_err
                );
                return;
            }
        };

        let Some(removal) = removal else {
            return;
        };

        if let Some(next_execution_id) = removal.next_execution_id {
            if let Err(republish_err) =
                Self::republish_execution_requested(pool, publisher, next_execution_id).await
            {
                warn!(
                    "Failed to republish successor {} after removing queued execution {}: {}",
                    next_execution_id, execution_id, republish_err
                );
                if let Err(restore_err) = policy_enforcer.restore_queued_execution(&removal).await {
                    warn!(
                        "Failed to restore queued execution {} after republish error: {}",
                        execution_id, restore_err
                    );
                }
            }
        }
    }

    async fn republish_execution_requested(
        pool: &PgPool,
        publisher: &Publisher,
        execution_id: i64,
    ) -> Result<()> {
        let execution = ExecutionRepository::find_by_id(pool, execution_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Execution {} not found", execution_id))?;

        let action_id = execution
            .action
            .ok_or_else(|| anyhow::anyhow!("Execution {} has no action", execution_id))?;
        let payload = ExecutionRequestedPayload {
            execution_id,
            action_id: Some(action_id),
            action_ref: execution.action_ref.clone(),
            parent_id: execution.parent,
            enforcement_id: execution.enforcement,
            config: execution.config.clone(),
            release_id: execution.pack_release,
            release_digest: execution.pack_release_digest.clone(),
        };

        let envelope = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
            .with_source("executor-scheduler");

        publisher.publish_envelope(&envelope).await?;

        debug!(
            "Republished deferred ExecutionRequested for execution {}",
            execution_id
        );

        Ok(())
    }

    async fn fail_unschedulable_execution(
        pool: &PgPool,
        publisher: &Publisher,
        envelope: &MessageEnvelope<ExecutionRequestedPayload>,
        execution_id: i64,
        action_id: i64,
        action_ref: &str,
        error_message: &str,
    ) -> Result<()> {
        let completed_at = Utc::now();
        let result = serde_json::json!({
            "error": "Execution is unschedulable",
            "message": error_message,
            "action_ref": action_ref,
            "failed_by": "execution_scheduler",
            "failed_at": completed_at.to_rfc3339(),
        });

        let updated = ExecutionRepository::update_if_status(
            pool,
            execution_id,
            ExecutionStatus::Scheduling,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Failed),
                result: Some(result.clone()),
                ..Default::default()
            },
        )
        .await?;

        if updated.is_none() {
            warn!(
                "Skipping unschedulable failure for execution {} because it already left Scheduling",
                execution_id
            );
            return Ok(());
        }

        let completed = MessageEnvelope::new(
            MessageType::ExecutionCompleted,
            ExecutionCompletedPayload {
                execution_id,
                action_id,
                action_ref: action_ref.to_string(),
                status: "failed".to_string(),
                result: Some(result),
                completed_at,
            },
        )
        .with_correlation_id(envelope.correlation_id)
        .with_source("attune-executor");

        publisher.publish_envelope(&completed).await?;

        warn!(
            "Execution {} marked failed as unschedulable: {}",
            execution_id, error_message
        );

        Ok(())
    }

    async fn cancel_execution_for_policy_violation(
        pool: &PgPool,
        publisher: &Publisher,
        envelope: &MessageEnvelope<ExecutionRequestedPayload>,
        execution_id: i64,
        action_id: i64,
        action_ref: &str,
        error_message: &str,
    ) -> Result<()> {
        let completed_at = Utc::now();
        let result = serde_json::json!({
            "error": "Execution cancelled by policy",
            "message": error_message,
            "action_ref": action_ref,
            "cancelled_by": "execution_scheduler",
            "cancelled_at": completed_at.to_rfc3339(),
        });

        let updated = ExecutionRepository::update_if_status(
            pool,
            execution_id,
            ExecutionStatus::Scheduling,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                result: Some(result.clone()),
                ..Default::default()
            },
        )
        .await?;

        if updated.is_none() {
            warn!(
                "Skipping policy cancellation for execution {} because it already left Scheduling",
                execution_id
            );
            return Ok(());
        }

        let completed = MessageEnvelope::new(
            MessageType::ExecutionCompleted,
            ExecutionCompletedPayload {
                execution_id,
                action_id,
                action_ref: action_ref.to_string(),
                status: "cancelled".to_string(),
                result: Some(result),
                completed_at,
            },
        )
        .with_correlation_id(envelope.correlation_id)
        .with_source("attune-executor");

        publisher.publish_envelope(&completed).await?;

        warn!(
            "Execution {} cancelled due to policy violation: {}",
            execution_id, error_message
        );

        Ok(())
    }

    async fn revert_scheduled_execution(
        pool: &PgPool,
        execution_id: i64,
        policy_enforcer: &PolicyEnforcer,
        publisher: &Publisher,
    ) -> Result<()> {
        match ExecutionRepository::revert_scheduled_to_requested(pool, execution_id).await? {
            Some(_) => {
                Self::release_acquired_policy_slot(policy_enforcer, pool, publisher, execution_id)
                    .await?;
            }
            None => {
                let execution = ExecutionRepository::find_by_id(pool, execution_id).await?;
                let should_release_slot = match execution.as_ref().map(|execution| execution.status)
                {
                    Some(
                        ExecutionStatus::Running
                        | ExecutionStatus::Completed
                        | ExecutionStatus::Timeout
                        | ExecutionStatus::Abandoned,
                    ) => false,
                    Some(
                        ExecutionStatus::Requested
                        | ExecutionStatus::Scheduling
                        | ExecutionStatus::Scheduled
                        | ExecutionStatus::Failed
                        | ExecutionStatus::Canceling
                        | ExecutionStatus::Cancelled,
                    ) => true,
                    None => true,
                };

                if should_release_slot {
                    Self::release_acquired_policy_slot(
                        policy_enforcer,
                        pool,
                        publisher,
                        execution_id,
                    )
                    .await?;
                }

                warn!(
                    "Execution {} left Scheduled before scheduler could revert it after publish failure",
                    execution_id
                );
            }
        }

        Ok(())
    }

    async fn revert_scheduling_claim(pool: &PgPool, execution_id: i64) -> Result<()> {
        if !attune_common::repositories::execution_admission::ExecutionAdmissionRepository::revert_prestart_workflow(pool, execution_id).await?
        {
            debug!(
                "Execution {} left Scheduling before claim revert after workflow-start error",
                execution_id
            );
        }

        Ok(())
    }

    async fn cleanup_unclaimable_execution(
        policy_enforcer: &PolicyEnforcer,
        pool: &PgPool,
        publisher: &Publisher,
        execution_id: i64,
    ) -> Result<()> {
        let execution = ExecutionRepository::find_by_id(pool, execution_id).await?;
        match execution.as_ref().map(|execution| execution.status) {
            Some(ExecutionStatus::Requested | ExecutionStatus::Scheduling) => {}
            _ => {
                Self::remove_queued_policy_execution(
                    policy_enforcer,
                    pool,
                    publisher,
                    execution_id,
                )
                .await;
            }
        }

        Ok(())
    }

    /// Check if a worker's heartbeat is fresh enough to schedule work
    ///
    /// A worker is considered fresh if its last heartbeat is within
    /// HEARTBEAT_STALENESS_MULTIPLIER * HEARTBEAT_INTERVAL seconds.
    fn is_worker_heartbeat_fresh(worker: &attune_common::models::Worker) -> bool {
        let Some(last_heartbeat) = worker.last_heartbeat else {
            warn!(
                "Worker {} has no heartbeat recorded, considering stale",
                worker.name
            );
            return false;
        };

        let now = Utc::now();
        let age = now.signed_duration_since(last_heartbeat);
        let max_age =
            Duration::from_secs(DEFAULT_HEARTBEAT_INTERVAL * HEARTBEAT_STALENESS_MULTIPLIER);

        let is_fresh = age.to_std().unwrap_or(Duration::MAX) <= max_age;

        if !is_fresh {
            warn!(
                "Worker {} heartbeat is stale: last seen {} seconds ago (max: {} seconds)",
                worker.name,
                age.num_seconds(),
                max_age.as_secs()
            );
        } else {
            debug!(
                "Worker {} heartbeat is fresh: last seen {} seconds ago",
                worker.name,
                age.num_seconds()
            );
        }

        is_fresh
    }

    /// Queue execution to a specific worker
    #[allow(clippy::too_many_arguments)] // The payload fields stay explicit at the MQ boundary.
    async fn queue_to_worker(
        publisher: &Publisher,
        execution_id: &i64,
        worker_id: &i64,
        action_ref: &str,
        config: &Option<JsonValue>,
        scheduled_attempt_updated_at: DateTime<Utc>,
        recorded_worker_boot: Option<uuid::Uuid>,
        release_id: Option<i64>,
        release_digest: Option<String>,
    ) -> Result<()> {
        debug!("Queuing execution {} to worker {}", execution_id, worker_id);

        // Create payload for worker
        let payload = ExecutionScheduledPayload {
            execution_id: *execution_id,
            worker_id: *worker_id,
            action_ref: action_ref.to_string(),
            config: config.clone(),
            scheduled_attempt_updated_at,
            recorded_worker_boot,
            release_id,
            release_digest,
        };

        let envelope =
            MessageEnvelope::new(MessageType::ExecutionRequested, payload).with_source("executor");

        // Publish to worker-specific queue with routing key
        let routing_key = format!("execution.dispatch.worker.{}", worker_id);
        let exchange = "attune.executions";

        publisher
            .publish_envelope_with_routing(&envelope, exchange, &routing_key)
            .await?;

        info!(
            "Published execution.scheduled message to worker {} (routing key: {})",
            worker_id, routing_key
        );

        Ok(())
    }
}

#[cfg(test)]
mod native_failure_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn concrete_restore_helpers_keep_send_futures_without_a_database() {
        fn assert_send<T: Send>(_: T) {}
        let _connection: fn(&mut PgConnection) = |connection| {
            assert_send(ExecutionScheduler::restore_secret_entity(
                connection,
                None,
                ENTITY_EXECUTION_CONFIG,
                1,
                serde_json::json!({}),
                1,
            ));
        };
        let _pool: fn(&PgPool) = |pool| {
            assert_send(ExecutionScheduler::restore_secret_entity_from_pool(
                pool,
                None,
                ENTITY_EXECUTION_CONFIG,
                1,
                serde_json::json!({}),
                1,
            ));
        };
    }

    #[test]
    fn failure_payload_preserves_preclassified_fields_and_channel_metadata() {
        let protected = serde_json::json!({"succeeded":false,"error":attune_common::secret_values::redaction_marker(),"output_channels":{"error":{"policy":"secret","original":{"execution_id":42,"channel":"error"}}}});
        let result = build_workflow_result_payload(
            false,
            Some("private-original-error"),
            Some(protected.clone()),
        );
        assert_eq!(result, protected);
        assert!(!result.to_string().contains("private-original-error"));
    }

    #[test]
    fn native_generic_closure_provides_origins_without_classifying_public_outputs() {
        let origin = attune_common::secret_provenance::SecretOrigin::Entity {
            entity_type: attune_common::repositories::runtime_read::ENTITY_RUNTIME_READ.into(),
            entity_id: 17,
            path: String::new(),
        };
        let mut rendered = RenderedJson::plain(
            serde_json::json!({"decision":"literal branch result","token":"secret"}),
        );
        rendered.secret_path_sources.push(SecretPathSource {
            path: String::new(),
            source: SecretSource::Bound(attune_common::secret_provenance::SecretProvenance {
                origins: vec![origin.clone()],
                templates: vec![],
            }),
        });
        let contract = attune_common::value_schema::compile_inline("test.native.generic", attune_common::value_schema::SchemaContext::FlatDocument,
            &serde_json::json!({"decision":{"type":"string"},"token":{"type":"string","secret":true}})).unwrap();
        let (value, secrets) = prepare_bound_workflow_output(Some(&contract), rendered).unwrap();
        assert_eq!(value["decision"], "literal branch result");
        assert!(attune_common::secret_values::is_redaction_marker(
            &value["token"]
        ));
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].json_path, "/token");
        let provenance: attune_common::secret_provenance::SecretProvenance =
            serde_json::from_str(secrets[0].source_ref.as_deref().unwrap()).unwrap();
        assert!(provenance.origins.contains(&origin));
    }

    #[test]
    fn bound_workflow_outputs_keep_top_level_shape_and_redact_declared_secrets() {
        let contract = attune_common::value_schema::compile_inline("test.workflow", attune_common::value_schema::SchemaContext::FlatDocument,
            &serde_json::json!({"token": {"type": "string", "secret": true}, "count": {"type": "integer"}})).unwrap();
        let (value, secrets) = prepare_bound_workflow_output(
            Some(&contract),
            RenderedJson::plain(serde_json::json!({"token": "workflow-private", "count": 1})),
        )
        .unwrap();
        assert_eq!(value["succeeded"], true);
        assert_eq!(value["count"], 1);
        assert!(attune_common::secret_values::is_redaction_marker(
            &value["token"]
        ));
        assert_eq!(secrets[0].json_path, "/token");
        assert!(value.get("data").is_none());
        let (value, secrets) = prepare_bound_workflow_output(
            Some(&contract),
            RenderedJson::plain(
                serde_json::json!({"token": "workflow-private", "count": "invalid"}),
            ),
        )
        .unwrap();
        assert_eq!(value["count"], "invalid");
        assert_eq!(value["succeeded"], true);
        assert!(value.get("output_validation_warning").is_some());
        assert_eq!(secrets[0].json_path, "/token");
        let (value, _) = prepare_bound_workflow_output(
            None,
            RenderedJson::plain(serde_json::json!({"count": "unrestricted"})),
        )
        .unwrap();
        assert_eq!(value["count"], "unrestricted");
    }

    #[test]
    fn bound_workflow_parameters_are_validated_without_new_defaults() {
        use attune_common::value_schema::{
            compile, Limits, RegistryView, SchemaContext, SourceIdentity,
        };
        let source = SourceIdentity::Released {
            component_ref: "demo.action".into(),
            release_id: 1,
            release_digest: "a".repeat(64),
        };
        let input = compile(
            source.clone(),
            SchemaContext::FlatDocument,
            &serde_json::json!({
                "optional": {"type": "string", "default": "bound-default"},
                "value": {"type": "integer", "required": true}
            }),
            &RegistryView::new(),
            Limits::default(),
        )
        .unwrap();
        let output = compile(
            source,
            SchemaContext::FlatDocument,
            &serde_json::json!({}),
            &RegistryView::new(),
            Limits::default(),
        )
        .unwrap();
        let binding = attune_common::repositories::schema_contract::ActionSchemaBinding {
            input,
            output_policy: attune_common::output_policy::OutputPolicy::default()
                .resolve(Some(&output), attune_common::models::OutputFormat::Json)
                .unwrap(),
            output_format: attune_common::models::OutputFormat::Json,
            output: Some(output),
            static_actions: Default::default(),
        };
        let parameters = serde_json::json!({"value": 7});
        assert_eq!(
            super::validate_bound_workflow_parameters(parameters.clone(), &binding).unwrap(),
            parameters
        );
        assert!(super::validate_bound_workflow_parameters(
            serde_json::json!({"value": "invalid"}),
            &binding
        )
        .is_err());
    }
    use super::*;
    use crate::workflow::graph::TaskNode;
    use attune_common::workflow::TaskType;
    use attune_common::{
        config::Config,
        models::{
            enums::{
                ActionReferenceVisibility, WorkQueueBatchMode, WorkQueueItemStatus,
                WorkQueueUpdateStrategy,
            },
            inquiry::{InquiryResponseOption, InquiryResponseOptionStyle},
            Action, Execution, Inquiry, Worker, WorkerRole, WorkerStatus, WorkerType,
        },
        repositories::{
            action::{ActionRepository, CreateActionInput},
            execution::{CreateExecutionInput, ExecutionRepository, UpdateExecutionInput},
            identity::{CreateIdentityInput, IdentityRepository},
            inquiry::{CreateWorkflowInquiryInput, InquiryRepository, UpdateInquiryInput},
            pack::{CreatePackInput, PackRepository},
            pack_release::{CreatePackReleaseInput, PackReleaseRepository},
            work_queue::{
                CreateWorkQueueInput, CreateWorkQueueItemInput, UpdateWorkQueueItemInput,
                WorkQueueItemRepository, WorkQueueRepository,
            },
            workflow::{
                CreateWorkflowDefinitionInput, CreateWorkflowExecutionInput,
                WorkflowDefinitionRepository, WorkflowExecutionRepository,
            },
            workflow_task_wait::WorkflowTaskWaitRepository,
            Create, FindById, Update,
        },
        test_database::TestDatabase,
    };
    use chrono::{Duration as ChronoDuration, Utc};
    use std::collections::{BTreeMap, HashMap};

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/cache_partition_ordering/mod.rs"
    ));

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/adhoc_workflow_delegation_fixture/mod.rs"
    ));

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/session_cancellation/mod.rs"
    ));

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/workflow_child_inputs/mod.rs"
    ));

    struct InquirySchedulerFixture {
        database: TestDatabase,
        parent: Execution,
        request: Execution,
        workflow_execution_id: i64,
        inquiry: Inquiry,
        graph: TaskGraph,
        guarded_task: TaskNode,
        context: WorkflowContext,
        queue_id: i64,
        queue_ref: String,
    }

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/inquiry_scheduler_fixture/mod.rs"
    ));
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/receipt_lifetime_regressions/mod.rs"
    ));

    impl InquirySchedulerFixture {
        async fn create() -> Self {
            let manifest_dir = env!("CARGO_MANIFEST_DIR");
            let config = Config::load_from_file(&format!("{manifest_dir}/../../config.test.yaml"))
                .expect("load test config");
            let database = TestDatabase::create(&config.database)
                .await
                .expect("create isolated test database")
                .with_cleanup_on_drop();
            let pool = database.pool();

            let pack = PackRepository::create(
                pool,
                CreatePackInput {
                    r#ref: "scheduler_inquiry_it".to_string(),
                    label: "Scheduler inquiry integration".to_string(),
                    description: None,
                    version: "1.0.0".to_string(),
                    conf_schema: serde_json::json!({}),
                    config: serde_json::json!({}),
                    meta: serde_json::json!({}),
                    tags: Vec::new(),
                    runtime_deps: Vec::new(),
                    dependencies: Vec::new(),
                    is_standard: false,
                    installers: serde_json::json!({}),
                },
            )
            .await
            .expect("create test pack");

            let workflow_source = r#"
version: "1.0.0"
tasks:
  - name: request
    action: scheduler_inquiry_it.request
    next:
      - do: [guarded]
        when: "{{ succeeded() }}"
  - name: guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      inquiry: "{{ task.request.inquiry_id }}"
    next:
      - do: [timeout_handler]
        when: "{{ timed_out() }}"
  - name: execution_completed_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      execution: "{{ task.request.execution_completed }}"
  - name: execution_failed_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      execution: "{{ task.request.execution_failed }}"
    next:
      - do: [failure_handler]
        when: "{{ failed() }}"
  - name: execution_timeout_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      execution: "{{ task.request.execution_timeout }}"
    next:
      - do: [timeout_handler]
        when: "{{ timed_out() }}"
  - name: execution_cancelled_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      execution: "{{ task.request.execution_cancelled }}"
    next:
      - do: [failure_handler]
        when: "{{ cancelled() }}"
      - do: [timeout_handler]
        when: "{{ failed() }}"
  - name: queue_completed_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      work_queue_item: "{{ task.request.queue_completed }}"
  - name: queue_skipped_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      work_queue_item: "{{ task.request.queue_skipped }}"
  - name: queue_failed_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      work_queue_item: "{{ task.request.queue_failed }}"
  - name: queue_cancelled_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      work_queue_item: "{{ task.request.queue_cancelled }}"
    next:
      - do: [failure_handler]
        when: "{{ cancelled() }}"
      - do: [timeout_handler]
        when: "{{ failed() }}"
  - name: unrelated_execution_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      execution: "{{ task.request.unrelated_execution }}"
  - name: unrelated_queue_guarded
    action: scheduler_inquiry_it.guarded
    wait_for:
      work_queue_item: "{{ task.request.unrelated_queue }}"
  - name: timeout_handler
    action: scheduler_inquiry_it.timeout_handler
  - name: failure_handler
    action: scheduler_inquiry_it.failure_handler
"#;
            let workflow = attune_common::workflow::parse_workflow_yaml(workflow_source)
                .expect("parse test workflow");
            let graph = TaskGraph::from_workflow(&workflow).expect("build test task graph");
            let workflow_definition = WorkflowDefinitionRepository::create(
                pool,
                CreateWorkflowDefinitionInput {
                    r#ref: "scheduler_inquiry_it.workflow".to_string(),
                    pack: pack.id,
                    pack_ref: pack.r#ref.clone(),
                    label: "Scheduler inquiry integration".to_string(),
                    description: None,
                    version: "1.0.0".to_string(),
                    param_schema: None,
                    out_schema: None,
                    definition: serde_json::to_value(&workflow).expect("serialize workflow"),
                    tags: Vec::new(),
                },
            )
            .await
            .expect("create workflow definition");

            async fn create_action(pool: &PgPool, pack_id: i64, name: &str) -> Action {
                ActionRepository::create(
                    pool,
                    CreateActionInput {
                        launch: None,
                        parameter_delivery: None,
                        parameter_format: None,
                        output_policy: Default::default(),
                        output_format: Default::default(),
                        r#ref: format!("scheduler_inquiry_it.{name}"),
                        pack: pack_id,
                        pack_ref: "scheduler_inquiry_it".to_string(),
                        label: name.to_string(),
                        description: None,
                        entrypoint: Some(format!("{name}.sh")),
                        runtime: None,
                        enabled: true,
                        runtime_version_constraint: None,
                        required_worker_runtimes: serde_json::json!({}),
                        worker_selector: serde_json::json!({}),
                        worker_tolerations: serde_json::json!([]),
                        worker_affinity: serde_json::json!({}),
                        param_schema: None,
                        out_schema: None,
                        is_adhoc: false,
                        accesses_mcp: false,
                        default_execution_permission_set_refs: Vec::new(),
                        reference_visibility: Default::default(),
                        reference_allowed_pack_refs: Vec::new(),
                        log_retention_policy: None,
                        log_retention_limit: None,
                        stdout_log_inline_max_bytes: None,
                        artifact_retention_policy: None,
                        artifact_retention_limit: None,
                        timeout_seconds: None,
                    },
                )
                .await
                .unwrap_or_else(|error| panic!("create action {name}: {error}"))
            }

            let workflow_action = create_action(pool, pack.id, "workflow").await;
            let request_action = create_action(pool, pack.id, "request").await;
            let guarded_action = create_action(pool, pack.id, "guarded").await;
            let timeout_action = create_action(pool, pack.id, "timeout_handler").await;
            let failure_action = create_action(pool, pack.id, "failure_handler").await;

            let queue = WorkQueueRepository::create(
                pool,
                CreateWorkQueueInput {
                    r#ref: "scheduler_inquiry_it.wait_targets".to_string(),
                    pack: Some(pack.id),
                    pack_ref: Some(pack.r#ref.clone()),
                    is_adhoc: false,
                    label: "Scheduler wait targets".to_string(),
                    description: None,
                    enabled: true,
                    accepting_new_items: true,
                    dispatch_action: Some(guarded_action.id),
                    dispatch_action_ref: guarded_action.r#ref.clone(),
                    default_priority: 0,
                    allow_pending_update: false,
                    update_strategy: WorkQueueUpdateStrategy::Replace,
                    batch_mode: WorkQueueBatchMode::Single,
                    item_schema: serde_json::json!({}),
                    action_params: serde_json::json!({}),
                    trace_tag_template: None,
                    permission_set_refs: None,
                    config: serde_json::json!({}),
                    reference_visibility: ActionReferenceVisibility::Public,
                    reference_allowed_pack_refs: Vec::new(),
                },
            )
            .await
            .expect("create wait target queue");

            let (parent, workflow_execution_id, request) =
                create_admitted_inquiry_fixture_executions(
                    pool,
                    &pack,
                    &[
                        workflow_action,
                        request_action,
                        guarded_action,
                        timeout_action,
                        failure_action,
                    ],
                    &workflow_definition,
                    &graph,
                    queue.id,
                )
                .await
                .expect("create admitted workflow and authored request child");
            let mut connection = pool.acquire().await.expect("acquire inquiry connection");
            let inquiry = InquiryRepository::create_workflow_inquiry_idempotent(
                &mut connection,
                CreateWorkflowInquiryInput {
                    created_by_execution: request.id,
                    purpose: "approval".to_string(),
                    prompt: "Approve?".to_string(),
                    response_schema: None,
                    response_options: vec![InquiryResponseOption {
                        r#ref: "approve".to_string(),
                        label: "Approve".to_string(),
                        style: InquiryResponseOptionStyle::Positive,
                        response: serde_json::json!({"approved": true}),
                    }],
                    assigned_to: None,
                    timeout_seconds: Some(3600),
                },
            )
            .await
            .expect("create workflow inquiry");
            drop(connection);
            let request = ExecutionRepository::update(
                pool,
                request.id,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Completed),
                    result: Some(serde_json::json!({"inquiry_id": inquiry.id})),
                    ..Default::default()
                },
            )
            .await
            .expect("persist inquiry-producing result");

            let mut context = WorkflowContext::new(serde_json::json!({}), HashMap::new());
            context.set_task_result("request", serde_json::json!({"inquiry_id": inquiry.id}));
            let guarded_task = graph
                .get_task("guarded")
                .expect("guarded task exists")
                .clone();

            Self {
                database,
                parent,
                request,
                workflow_execution_id,
                inquiry,
                graph,
                guarded_task,
                context,
                queue_id: queue.id,
                queue_ref: queue.r#ref,
            }
        }

        fn task(&self, name: &str) -> TaskNode {
            self.graph.get_task(name).expect("test task exists").clone()
        }

        async fn context_with_request_result(&self, result: JsonValue) -> WorkflowContext {
            ExecutionRepository::update(
                self.database.pool(),
                self.request.id,
                UpdateExecutionInput {
                    result: Some(result.clone()),
                    ..Default::default()
                },
            )
            .await
            .expect("persist wait target result");
            let mut context = WorkflowContext::new(serde_json::json!({}), HashMap::new());
            context.set_task_result("request", result);
            context
        }

        async fn create_execution(&self, status: ExecutionStatus, owned: bool) -> Execution {
            let execution = accept_inquiry_fixture_action(
                self.database.pool(),
                self.request
                    .executable_snapshot
                    .as_ref()
                    .expect("request snapshot")
                    .executable
                    .action
                    .pack,
                self.request.action.expect("request action id"),
                &self.request.action_ref,
                if owned {
                    InquiryFixtureSource::Execution(self.parent.id)
                } else {
                    InquiryFixtureSource::Human(self.parent.executor.expect("fixture requester"))
                },
                Vec::new(),
                serde_json::json!({}),
            )
            .await
            .expect("accept independent or nested wait target execution");
            ExecutionRepository::update(
                self.database.pool(),
                execution.id,
                UpdateExecutionInput {
                    status: Some(status),
                    result: Some(serde_json::json!({"target": true})),
                    ..Default::default()
                },
            )
            .await
            .expect("set accepted wait target outcome")
        }

        async fn create_queue_item(&self, status: WorkQueueItemStatus, requester: i64) -> i64 {
            WorkQueueItemRepository::create(
                self.database.pool(),
                CreateWorkQueueItemInput {
                    queue: self.queue_id,
                    queue_ref: self.queue_ref.clone(),
                    item_key: None,
                    priority: 0,
                    status,
                    payload: serde_json::json!({}),
                    metadata: serde_json::json!({}),
                    trace_tag: None,
                    enqueue_source: "scheduler-test".to_string(),
                    requested_by_identity: None,
                    requested_by_execution: Some(requester),
                    requested_by_enforcement: None,
                    leased_execution: None,
                    lease_token: None,
                    lease_expires_at: None,
                    attempt_count: 0,
                    last_error: (status == WorkQueueItemStatus::Failed)
                        .then(|| serde_json::json!({"message": "failed"})),
                    ack_summary: (status != WorkQueueItemStatus::Failed)
                        .then(|| serde_json::json!({"processed": true})),
                },
            )
            .await
            .expect("create wait target queue item")
            .id
        }

        async fn activate_task(
            &self,
            task_name: &str,
            context: &WorkflowContext,
        ) -> anyhow::Result<WorkflowPublications> {
            let task = self.task(task_name);
            let mut transaction = self.database.pool().begin().await?;
            let mut pending = WorkflowPublications::default();
            ExecutionScheduler::activate_workflow_task_with_conn(
                &mut transaction,
                &AtomicUsize::new(0),
                &self.parent,
                &self.workflow_execution_id,
                &task,
                context,
                Some(INQUIRY_SCHEDULER_INPUT_KEY),
                Some("request"),
                &mut pending,
                &mut Vec::new(),
            )
            .await?;
            transaction.commit().await?;
            Ok(pending)
        }

        async fn wait(&self, task_name: &str) -> attune_common::models::WorkflowTaskWait {
            WorkflowTaskWaitRepository::find_by_workflow_task(
                self.database.pool(),
                self.workflow_execution_id,
                task_name,
            )
            .await
            .expect("load task wait")
            .expect("task wait exists")
        }

        async fn advance_terminal_wait(&self, task_name: &str) -> WorkflowAdvanceOutcome {
            let mut transaction = self
                .database
                .pool()
                .begin()
                .await
                .expect("begin terminal wait advancement");
            let wait = WorkflowTaskWaitRepository::find_by_workflow_task(
                &mut *transaction,
                self.workflow_execution_id,
                task_name,
            )
            .await
            .expect("load terminal wait")
            .expect("terminal wait exists");
            let prepared = Box::pin(NativeWaitCheckpoint::prepare(
                &mut transaction,
                &wait,
                Some(INQUIRY_SCHEDULER_INPUT_KEY),
            ))
            .await
            .expect("prepare terminal wait before workflow locks");
            let outcome = ExecutionScheduler::advance_resolved_task_wait_with_conn(
                &mut transaction,
                &AtomicUsize::new(0),
                Some(INQUIRY_SCHEDULER_INPUT_KEY),
                &self.parent,
                self.workflow_execution_id,
                task_name,
                prepared,
            )
            .await
            .expect("advance terminal task wait");
            transaction
                .commit()
                .await
                .expect("commit terminal wait advancement");
            outcome
        }

        async fn activate_guarded(&self) -> WorkflowPublications {
            self.activate_task(&self.guarded_task.name, &self.context)
                .await
                .expect("activate guarded task")
        }

        async fn task_children(&self, task_name: &str) -> Vec<Execution> {
            ExecutionRepository::find_by_parent(self.database.pool(), self.parent.id)
                .await
                .expect("list workflow children")
                .into_iter()
                .filter(|execution| {
                    execution
                        .workflow_task
                        .as_ref()
                        .is_some_and(|task| task.task_name == task_name)
                })
                .collect()
        }

        async fn guarded_children(&self) -> Vec<Execution> {
            self.task_children("guarded").await
        }
    }

    #[tokio::test]
    async fn empty_workflow_child_input_uses_empty_map_for_absent_parent_config() {
        let fixture = InquirySchedulerFixture::create().await;
        let pool = fixture.database.pool();
        let task = &fixture.guarded_task;
        let mut results = Vec::new();
        for explicit_null in [false, true] {
            let mut tx = pool.begin().await.unwrap();
            let result: Result<()> = async {
                CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation)
                    .await?;
                attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
                    .await?;
                anyhow::ensure!(task.input == serde_json::json!({}), "use the actual authored empty input");
                let (child, binding) =
                    create_uninitialized_inquiry_fixture_child(&mut tx, &fixture, task).await?;
                // These are renderer arguments only. Neither the sealed root nor
                // the accepted request child is changed in the database.
                let mut renderer_parent = fixture.parent.clone();
                renderer_parent.config = if explicit_null { Some(JsonValue::Null) } else { None };
                let rendered = ExecutionScheduler::render_workflow_task_input(
                    &renderer_parent,
                    &JsonValue::Null,
                    task,
                    &binding,
                    &fixture.context,
true,
)?;
                let expected = if explicit_null { JsonValue::Null } else { serde_json::json!({}) };
                anyhow::ensure!(rendered.supplied == expected, "renderer must preserve absence versus explicit null");
                anyhow::ensure!(rendered.value == expected, "managed rendering must defer schema acceptance");
                let contract = attune_common::value_schema::CompiledContract::new(&binding.input)?;
                contract.validate(&serde_json::json!({}))?;
                let null_error = match contract.validate(&JsonValue::Null) {
                    Err(error) => error,
                    Ok(()) => anyhow::bail!("the actual attached flat contract must reject root null"),
                };
                anyhow::ensure!(
                    null_error.code == attune_common::value_schema::ErrorCode::InvalidValue
                        && null_error.path.is_empty(),
                    "null must violate the root flat-object contract"
                );
                // This is the production persistence entry used by task dispatch.
                // It calls workflow_child_defaults before config initialization
                // and seals only the newly accepted child on the positive path.
                let persisted = ExecutionScheduler::persist_execution_config_secrets_with_conn(
                    &mut tx,
                    Some(INQUIRY_SCHEDULER_INPUT_KEY),
                    child.id,
                    &rendered.supplied,
                    rendered.secret_inputs,
                )
                .await;
                if explicit_null {
                    match persisted {
                        Err(error) => anyhow::ensure!(
                            matches!(
                                error.downcast_ref::<attune_common::Error>(),
                                Some(attune_common::Error::Validation(message))
                                    if message == "Invalid admitted input value"
                            ),
                            "explicit null must fail final input validation, not admission or permission checks"
                        ),
                        Ok(_) => anyhow::bail!("explicit null must not initialize accepted child inputs"),
                    }
                    let unchanged = ExecutionRepository::find_by_id(&mut *tx, child.id)
                        .await?
                        .ok_or_else(|| anyhow::anyhow!("admitted child disappeared"))?;
                    anyhow::ensure!(unchanged.config.is_none(), "rejected null must leave config uninitialized");
                } else {
                    let accepted = persisted?;
                    anyhow::ensure!(accepted.config == Some(serde_json::json!({})), "absent parameters must initialize an empty map");
                    let fence = attune_common::repositories::accepted_input::AcceptedInputRepository::revalidate_execution(
                        &mut tx,
                        child.id,
                        INQUIRY_SCHEDULER_INPUT_KEY,
                    )
                    .await?;
                    fence.ensure_fresh_on(&mut tx).await?;
                }
                Ok(())
            }
            .await;
            tx.rollback()
                .await
                .expect("roll back the entire fresh child admission and input case");
            results.push(result);
        }
        fixture.database.cleanup().await.unwrap();
        for result in results {
            result.expect("absent-versus-null child input contract");
        }
    }

    #[tokio::test]
    async fn child_input_resolution_does_not_wait_for_queued_schema_reclamation() {
        use attune_common::repositories::schema_type::SchemaTypeRepository;
        let fixture = InquirySchedulerFixture::create().await;
        let pool = fixture.database.pool();
        let task = &fixture.guarded_task;
        let snapshot = ExecutionScheduler::workflow_task_snapshot(
            pool,
            &fixture.parent,
            task.action.as_deref().expect("fixture task action"),
            &task.name,
        )
        .await
        .unwrap();
        let mut child = pool.begin().await.unwrap();
        SchemaTypeRepository::lock_selection(&mut child)
            .await
            .unwrap();
        let mut cleanup = pool.begin().await.unwrap();
        let cleanup_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *cleanup)
            .await
            .unwrap();
        let cleanup_task = tokio::spawn(async move {
            SchemaTypeRepository::lock_reclamation(&mut cleanup)
                .await
                .unwrap();
            cleanup.rollback().await.unwrap();
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE pid = $1 AND locktype = 'advisory' AND NOT granted)")
                    .bind(cleanup_pid).fetch_one(pool).await.unwrap();
                if waiting { break; }
                tokio::task::yield_now().await;
            }
        }).await.expect("reclamation must be queued behind child admission");
        let resolved = tokio::time::timeout(
            Duration::from_secs(5),
            ExecutionScheduler::resolve_child_task_input(
                &mut child,
                &fixture.parent,
                task,
                &snapshot,
                &fixture.context,
                None,
            ),
        )
        .await;
        child.rollback().await.unwrap();
        cleanup_task.await.unwrap();
        fixture.database.cleanup().await.unwrap();
        resolved
            .expect("child input resolution must reuse its admitted connection")
            .expect("resolve fixture task input");
    }

    #[tokio::test]
    async fn rendered_workflow_permissions_cannot_exceed_executor_authority_in_single_or_fanout_tasks(
    ) {
        use attune_common::repositories::execution_admission::ExecutionAdmissionRepository as Admission;
        use attune_common::repositories::identity::{
            CreatePermissionAssignmentInput, IdentityRepository, PermissionAssignmentRepository,
            UpdateIdentityInput,
        };
        let fixture = WorkflowDelegationFixture::create()
            .await
            .expect("create independently authored ad-hoc fixture");
        let pool = fixture.database.pool();
        let parent = fixture.parent.clone();
        let context = fixture.context.clone();
        for task_name in ["restricted_single", "restricted_fanout"] {
            let task = fixture.graph.get_task(task_name).expect("authored task");
            let mut transaction = pool.begin().await.expect("begin dispatch");
            CacheEntryRepository::protect_transaction(
                &mut transaction,
                CacheTransactionMode::PinMutation,
            )
            .await
            .unwrap();
            Admission::validate_legacy_origin(
                &mut transaction,
                parent.id,
                fixture.identity_id,
                &parent.action_ref,
                &parent.permission_set_refs,
            )
            .await
            .expect("bind active ad-hoc owner and source selection");
            let mut messages = WorkflowPublications::default();
            let mut completions = Vec::new();
            let error = ExecutionScheduler::dispatch_workflow_task_with_conn(
                &mut transaction,
                &AtomicUsize::new(0),
                &parent,
                &fixture.workflow_execution_id,
                task,
                &context,
                None,
                None,
                &mut messages,
                &mut completions,
            )
            .await
            .expect_err("reject rendered permission escalation");
            assert!(error.to_string().contains("exceed"), "{error}");
            assert!(messages.is_empty());
            assert!(completions.is_empty());
            transaction
                .rollback()
                .await
                .expect("roll back denied dispatch");
        }
        assert!(ExecutionRepository::find_by_parent(pool, parent.id)
            .await
            .unwrap()
            .is_empty());
        PermissionAssignmentRepository::create(
            pool,
            CreatePermissionAssignmentInput {
                identity: fixture.identity_id,
                permset: fixture.permission_set_id,
            },
        )
        .await
        .expect("grant legitimate owner authority");
        // Expanding the owner's IAM does not expand an already admitted source.
        let mut unchanged = pool.begin().await.unwrap();
        CacheEntryRepository::protect_transaction(
            &mut unchanged,
            CacheTransactionMode::PinMutation,
        )
        .await
        .unwrap();
        assert!(ExecutionScheduler::dispatch_workflow_task_with_conn(
            &mut unchanged,
            &AtomicUsize::new(0),
            &parent,
            &fixture.workflow_execution_id,
            fixture.graph.get_task("permitted_single").unwrap(),
            &context,
            None,
            None,
            &mut WorkflowPublications::default(),
            &mut Vec::new(),
        )
        .await
        .is_err());
        unchanged.rollback().await.unwrap();
        fixture.cleanup().await.unwrap();
        // A new invocation explicitly selects and covers the named ceiling.
        let fixture = WorkflowDelegationFixture::create_with_selection(true)
            .await
            .unwrap();
        let pool = fixture.database.pool();
        let parent = fixture.parent.clone();
        let context = fixture.context.clone();
        let task = fixture
            .graph
            .get_task("permitted_single")
            .expect("authored task");
        let mut transaction = pool.begin().await.unwrap();
        CacheEntryRepository::protect_transaction(
            &mut transaction,
            CacheTransactionMode::PinMutation,
        )
        .await
        .unwrap();
        Admission::validate_legacy_origin(
            &mut transaction,
            parent.id,
            fixture.identity_id,
            &parent.action_ref,
            &parent.permission_set_refs,
        )
        .await
        .expect("retain the same ad-hoc source after live owner grant");
        let mut messages = WorkflowPublications::default();
        ExecutionScheduler::dispatch_workflow_task_with_conn(
            &mut transaction,
            &AtomicUsize::new(0),
            &parent,
            &fixture.workflow_execution_id,
            task,
            &context,
            None,
            None,
            &mut messages,
            &mut Vec::new(),
        )
        .await
        .expect("allow covered child authority");
        transaction
            .commit()
            .await
            .expect("commit permitted dispatch");
        let children = ExecutionRepository::find_by_parent(pool, parent.id)
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(
            children[0].permission_set_refs,
            vec![ADHOC_WORKFLOW_PERMISSION_REF]
        );
        assert_eq!(children[0].executor, Some(fixture.identity_id));
        assert_eq!(children[0].parent, Some(parent.id));
        assert_eq!(children[0].config, parent.config);
        assert!(
            children[0]
                .executable_snapshot
                .as_ref()
                .unwrap()
                .executable
                .action
                .is_adhoc
        );
        assert_eq!(messages.len(), 1);
        let mut publication = pool.begin().await.unwrap();
        PreparedWorkflowInputPublications::prepare(&mut publication, &messages, None)
            .await
            .expect("reopen the delegated child under its live owner")
            .ensure_fresh_on(&mut publication)
            .await
            .unwrap();
        publication.rollback().await.unwrap();

        let mut revoked = pool.begin().await.unwrap();
        IdentityRepository::update(
            &mut *revoked,
            fixture.identity_id,
            UpdateIdentityInput {
                frozen: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(
            PreparedWorkflowInputPublications::prepare(&mut revoked, &messages, None)
                .await
                .is_err(),
            "a retained delegated child must still check its live owner"
        );
        revoked.rollback().await.unwrap();
        let mut selection = pool.begin().await.unwrap();
        let running_child = ExecutionRepository::update(
            &mut *selection,
            children[0].id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Running),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        Admission::validate_legacy_origin(
            &mut selection,
            running_child.id,
            fixture.identity_id,
            &running_child.action_ref,
            &running_child.permission_set_refs,
        )
        .await
        .expect("successful child retains its exact named-token source binding");
        attune_common::delegation::require_execution_refs_for_share(
            &mut selection,
            running_child.executor,
            &running_child.permission_set_refs,
        )
        .await
        .expect("active owner covers the child's selected named permissions");
        assert!(
            Admission::validate_legacy_origin(
                &mut selection,
                running_child.id,
                fixture.identity_id,
                &running_child.action_ref,
                &["standard".into()],
            )
            .await
            .is_err(),
            "a token cannot substitute a different permission selection"
        );
        selection.commit().await.unwrap();
        fixture
            .cleanup()
            .await
            .expect("clean workflow fixture and code release");
    }

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/adhoc_workflow_delegation_fixture/retry.rs"
    ));

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/adhoc_workflow_delegation_fixture/recovery.rs"
    ));

    #[tokio::test]
    async fn cancelled_workflow_child_cancels_workflow_and_parent() {
        let fixture = InquirySchedulerFixture::create().await;
        let child = ExecutionRepository::update(
            fixture.database.pool(),
            fixture.request.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                result: Some(serde_json::json!({"error": "cancelled by user"})),
                ..Default::default()
            },
        )
        .await
        .expect("cancel workflow child");

        let mut transaction = fixture
            .database
            .pool()
            .begin()
            .await
            .expect("begin workflow advancement");
        let outcome = ExecutionScheduler::advance_workflow_serialized(
            &mut transaction,
            &AtomicUsize::new(0),
            Some(INQUIRY_SCHEDULER_INPUT_KEY),
            &child,
            &SchedulerMetadataCaches::new(),
        )
        .await
        .expect("advance cancelled workflow child");
        assert!(
            outcome.completed_execution.is_none(),
            "ordinary roots keep their notification behavior"
        );
        transaction
            .commit()
            .await
            .expect("commit workflow advancement");

        let workflow = WorkflowExecutionRepository::find_by_id(
            fixture.database.pool(),
            fixture.workflow_execution_id,
        )
        .await
        .expect("load workflow execution")
        .expect("workflow execution exists");
        let parent = ExecutionRepository::find_by_id(fixture.database.pool(), fixture.parent.id)
            .await
            .expect("load parent execution")
            .expect("parent execution exists");
        assert_eq!(workflow.status, ExecutionStatus::Cancelled);
        assert_eq!(parent.status, ExecutionStatus::Cancelled);

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn queued_root_workflow_completion_is_published_and_replayable() {
        use attune_common::repositories::work_queue::{
            CreateWorkQueueDispatchInput, UpdateWorkQueueDispatchInput, WorkQueueDispatchRepository,
        };
        let fixture = InquirySchedulerFixture::create().await;
        let queue = WorkQueueRepository::find_by_ref(
            fixture.database.pool(),
            "scheduler_inquiry_it.wait_targets",
        )
        .await
        .unwrap()
        .unwrap();
        let dispatch = WorkQueueDispatchRepository::create(
            fixture.database.pool(),
            CreateWorkQueueDispatchInput {
                id: None,
                queue: queue.id,
                queue_ref: queue.r#ref,
                execution: fixture.parent.id,
                status: attune_common::models::WorkQueueDispatchStatus::Dispatched,
                leased_item_count: 1,
            },
        )
        .await
        .unwrap();
        let child = ExecutionRepository::update(
            fixture.database.pool(),
            fixture.request.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                result: Some(serde_json::json!({"error":"cancelled"})),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for _ in 0..2 {
            let mut tx = fixture.database.begin().await.unwrap();
            let outcome = ExecutionScheduler::advance_workflow_serialized(
                &mut tx,
                &AtomicUsize::new(0),
                Some(INQUIRY_SCHEDULER_INPUT_KEY),
                &child,
                &SchedulerMetadataCaches::new(),
            )
            .await
            .unwrap();
            let completed = outcome
                .completed_execution
                .expect("queued native root completion");
            assert_eq!(completed.execution_id, fixture.parent.id);
            assert_eq!(completed.status, ExecutionStatus::Cancelled);
            // This owning inquiry fixture is recorded. Completion publication
            // must preserve its selected mode rather than treating it as human
            // delegation; delegated producer closure has separate boundary tests.
            assert_eq!(
                attune_common::repositories::execution_admission::ExecutionAdmissionRepository::selected_authority(
                    &mut tx, fixture.parent.id).await.unwrap(),
                attune_common::repositories::execution_runtime_admission::ExistingExecutionAuthority::Recorded,
            );
            assert!(attune_common::repositories::delegated_execution::DelegatedExecutionRepository::require_closed_output(
                &mut tx, fixture.parent.id).await.is_err());
            tx.commit().await.unwrap();
        }
        WorkQueueDispatchRepository::update(
            fixture.database.pool(),
            dispatch.id,
            UpdateWorkQueueDispatchInput {
                status: Some(attune_common::models::WorkQueueDispatchStatus::Cancelled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let mut tx = fixture.database.begin().await.unwrap();
        let outcome = ExecutionScheduler::advance_workflow_serialized(
            &mut tx,
            &AtomicUsize::new(0),
            Some(INQUIRY_SCHEDULER_INPUT_KEY),
            &child,
            &SchedulerMetadataCaches::new(),
        )
        .await
        .unwrap();
        assert!(
            outcome.completed_execution.is_none(),
            "consumed root controls are not republished"
        );
        tx.rollback().await.unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn inquiry_wait_release_is_idempotent_and_republishes_requested_child() {
        let fixture = InquirySchedulerFixture::create().await;

        let pending = fixture.activate_guarded().await;
        assert!(pending.is_empty());
        assert!(fixture.guarded_children().await.is_empty());
        let wait = WorkflowTaskWaitRepository::find_by_workflow_task(
            fixture.database.pool(),
            fixture.workflow_execution_id,
            "guarded",
        )
        .await
        .expect("load pending wait")
        .expect("pending wait persisted");
        assert_eq!(wait.state, WorkflowTaskWaitState::Waiting);

        let responder = IdentityRepository::create(
            fixture.database.pool(),
            CreateIdentityInput {
                login: "scheduler-inquiry-responder".to_string(),
                display_name: Some("Scheduler inquiry responder".to_string()),
                attributes: serde_json::json!({}),
                password_hash: None,
            },
        )
        .await
        .expect("create responder");
        InquiryRepository::respond_pending(
            fixture.database.pool(),
            fixture.inquiry.id,
            serde_json::json!({"approved": true}),
            responder.id,
            None,
        )
        .await
        .expect("respond to inquiry")
        .expect("pending inquiry accepted response");

        let first_publication = fixture.activate_guarded().await;
        let duplicate_publication = fixture.activate_guarded().await;
        let children = fixture.guarded_children().await;
        assert_eq!(children.len(), 1, "duplicate release created another child");
        assert_eq!(first_publication.len(), 1);
        assert_eq!(duplicate_publication.len(), 1);
        assert_eq!(first_publication[0].execution_id, children[0].id);
        assert_eq!(duplicate_publication[0].execution_id, children[0].id);

        let mut transaction = fixture
            .database
            .pool()
            .begin()
            .await
            .expect("begin restart reconciliation");
        let mut replayed = WorkflowPublications::default();
        ExecutionScheduler::collect_reconcilable_workflow_messages_with_conn(
            &mut transaction,
            &fixture.parent,
            fixture.workflow_execution_id,
            &mut replayed,
            &mut Vec::new(),
        )
        .await
        .expect("collect lost post-commit publication");
        transaction.commit().await.expect("commit reconciliation");
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].execution_id, children[0].id);

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn inquiry_timeout_follows_timed_out_transition_without_guarded_child() {
        let fixture = InquirySchedulerFixture::create().await;
        assert!(fixture.activate_guarded().await.is_empty());

        InquiryRepository::update(
            fixture.database.pool(),
            fixture.inquiry.id,
            UpdateInquiryInput {
                status: Some(InquiryStatus::Timeout),
                ..Default::default()
            },
        )
        .await
        .expect("mark inquiry timed out");
        let wait = WorkflowTaskWaitRepository::find_by_workflow_task(
            fixture.database.pool(),
            fixture.workflow_execution_id,
            "guarded",
        )
        .await
        .expect("load wait")
        .expect("wait exists");
        WorkflowTaskWaitRepository::transition_waiting(
            fixture.database.pool(),
            wait.id,
            WorkflowTaskWaitState::TimedOut,
            Some(serde_json::json!({
                "code": "inquiry_timeout",
                "inquiry_id": fixture.inquiry.id,
                "status": "timeout"
            })),
        )
        .await
        .expect("transition wait")
        .expect("waiting transition won");

        let mut transaction = fixture
            .database
            .pool()
            .begin()
            .await
            .expect("begin timeout");
        let wait = WorkflowTaskWaitRepository::find_by_workflow_task(
            &mut *transaction,
            fixture.workflow_execution_id,
            "guarded",
        )
        .await
        .expect("load timed-out wait")
        .expect("timed-out wait exists");
        let prepared = Box::pin(NativeWaitCheckpoint::prepare(
            &mut transaction,
            &wait,
            Some(INQUIRY_SCHEDULER_INPUT_KEY),
        ))
        .await
        .expect("prepare timeout before workflow locks");
        let outcome = ExecutionScheduler::advance_resolved_task_wait_with_conn(
            &mut transaction,
            &AtomicUsize::new(0),
            Some(INQUIRY_SCHEDULER_INPUT_KEY),
            &fixture.parent,
            fixture.workflow_execution_id,
            "guarded",
            prepared,
        )
        .await
        .expect("advance timed-out wait");
        transaction
            .commit()
            .await
            .expect("commit timeout advancement");

        assert!(fixture.guarded_children().await.is_empty());
        assert_eq!(outcome.execution_requests.len(), 1);
        assert_eq!(
            outcome.execution_requests[0].action_ref,
            "scheduler_inquiry_it.timeout_handler"
        );
        let workflow = WorkflowExecutionRepository::find_by_id(
            fixture.database.pool(),
            fixture.workflow_execution_id,
        )
        .await
        .expect("load workflow execution")
        .expect("workflow execution exists");
        assert!(workflow.completed_tasks.contains(&"guarded".to_string()));
        assert!(!workflow.failed_tasks.contains(&"guarded".to_string()));

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn completed_owned_execution_wait_is_idempotent_across_activation_and_reconciliation() {
        let fixture = InquirySchedulerFixture::create().await;
        let target = fixture
            .create_execution(ExecutionStatus::Completed, true)
            .await;
        let context = fixture
            .context_with_request_result(serde_json::json!({
                "execution_completed": target.id
            }))
            .await;

        let first = fixture
            .activate_task("execution_completed_guarded", &context)
            .await
            .expect("activate completed execution wait");
        let duplicate = fixture
            .activate_task("execution_completed_guarded", &context)
            .await
            .expect("repeat completed execution wait activation");
        let children = fixture.task_children("execution_completed_guarded").await;

        assert_eq!(
            fixture.wait("execution_completed_guarded").await.state,
            WorkflowTaskWaitState::Released
        );
        assert_eq!(
            children.len(),
            1,
            "duplicate activation created another child"
        );
        assert_eq!(first.len(), 1);
        assert_eq!(duplicate.len(), 1);
        assert_eq!(first[0].execution_id, children[0].id);
        assert_eq!(duplicate[0].execution_id, children[0].id);

        let reconcilable =
            WorkflowTaskWaitRepository::find_resolvable(fixture.database.pool(), 100)
                .await
                .expect("find restart reconciliation work");
        assert!(reconcilable.iter().any(|wait| {
            wait.workflow_execution == fixture.workflow_execution_id
                && wait.task_name == "execution_completed_guarded"
        }));

        let mut transaction = fixture
            .database
            .pool()
            .begin()
            .await
            .expect("begin request reconciliation");
        let mut replayed = WorkflowPublications::default();
        ExecutionScheduler::collect_reconcilable_workflow_messages_with_conn(
            &mut transaction,
            &fixture.parent,
            fixture.workflow_execution_id,
            &mut replayed,
            &mut Vec::new(),
        )
        .await
        .expect("collect requested child after restart");
        transaction
            .commit()
            .await
            .expect("commit request reconciliation");
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].execution_id, children[0].id);

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn failed_and_timed_out_execution_waits_take_logical_transitions_without_children() {
        let fixture = InquirySchedulerFixture::create().await;
        let failed = fixture
            .create_execution(ExecutionStatus::Failed, true)
            .await;
        let timed_out = fixture
            .create_execution(ExecutionStatus::Timeout, true)
            .await;
        let context = fixture
            .context_with_request_result(serde_json::json!({
                "execution_failed": failed.id,
                "execution_timeout": timed_out.id
            }))
            .await;

        assert!(fixture
            .activate_task("execution_failed_guarded", &context)
            .await
            .expect("activate failed execution wait")
            .is_empty());
        assert!(fixture
            .activate_task("execution_timeout_guarded", &context)
            .await
            .expect("activate timed-out execution wait")
            .is_empty());
        assert_eq!(
            fixture.wait("execution_failed_guarded").await.state,
            WorkflowTaskWaitState::Failed
        );
        assert_eq!(
            fixture.wait("execution_timeout_guarded").await.state,
            WorkflowTaskWaitState::TimedOut
        );
        assert!(fixture
            .task_children("execution_failed_guarded")
            .await
            .is_empty());
        assert!(fixture
            .task_children("execution_timeout_guarded")
            .await
            .is_empty());

        let failed_outcome = fixture
            .advance_terminal_wait("execution_failed_guarded")
            .await;
        let timeout_outcome = fixture
            .advance_terminal_wait("execution_timeout_guarded")
            .await;
        assert!(failed_outcome
            .execution_requests
            .iter()
            .any(|request| request.action_ref == "scheduler_inquiry_it.failure_handler"));
        assert!(timeout_outcome
            .execution_requests
            .iter()
            .any(|request| request.action_ref == "scheduler_inquiry_it.timeout_handler"));

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn cancelled_targets_take_cancelled_transitions_without_children() {
        for (task_name, target_key, target_kind) in [
            (
                "execution_cancelled_guarded",
                "execution_cancelled",
                "execution",
            ),
            ("queue_cancelled_guarded", "queue_cancelled", "queue"),
        ] {
            let fixture = InquirySchedulerFixture::create().await;
            let target_id = if target_kind == "execution" {
                fixture
                    .create_execution(ExecutionStatus::Cancelled, true)
                    .await
                    .id
            } else {
                fixture
                    .create_queue_item(WorkQueueItemStatus::Cancelled, fixture.parent.id)
                    .await
            };
            let context = fixture
                .context_with_request_result(serde_json::json!({(target_key): target_id}))
                .await;

            assert!(fixture
                .activate_task(task_name, &context)
                .await
                .expect("activate cancelled target wait")
                .is_empty());
            assert!(fixture.task_children(task_name).await.is_empty());
            let outcome = fixture.advance_terminal_wait(task_name).await;
            assert!(outcome
                .execution_requests
                .iter()
                .any(|request| request.action_ref == "scheduler_inquiry_it.failure_handler"));
            assert!(!outcome
                .execution_requests
                .iter()
                .any(|request| request.action_ref == "scheduler_inquiry_it.timeout_handler"));

            fixture
                .database
                .cleanup()
                .await
                .expect("clean test database");
        }
    }

    #[tokio::test]
    async fn terminal_owned_queue_items_release_only_completed_waits() {
        let fixture = InquirySchedulerFixture::create().await;
        let completed = fixture
            .create_queue_item(WorkQueueItemStatus::Completed, fixture.parent.id)
            .await;
        let skipped = fixture
            .create_queue_item(WorkQueueItemStatus::Skipped, fixture.parent.id)
            .await;
        let failed = fixture
            .create_queue_item(WorkQueueItemStatus::Failed, fixture.parent.id)
            .await;
        let context = fixture
            .context_with_request_result(serde_json::json!({
                "queue_completed": completed,
                "queue_skipped": skipped,
                "queue_failed": failed
            }))
            .await;

        assert_eq!(
            fixture
                .activate_task("queue_completed_guarded", &context)
                .await
                .expect("activate completed queue item wait")
                .len(),
            1
        );
        for task_name in ["queue_skipped_guarded", "queue_failed_guarded"] {
            assert!(fixture
                .activate_task(task_name, &context)
                .await
                .expect("activate unsuccessful queue item wait")
                .is_empty());
            assert_eq!(
                fixture.wait(task_name).await.state,
                WorkflowTaskWaitState::Failed
            );
            assert!(fixture.task_children(task_name).await.is_empty());
        }
        assert_eq!(
            fixture.wait("queue_completed_guarded").await.state,
            WorkflowTaskWaitState::Released
        );
        assert_eq!(
            fixture.task_children("queue_completed_guarded").await.len(),
            1
        );

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn parallel_terminal_waits_are_all_applied_before_workflow_finalization() {
        let fixture = InquirySchedulerFixture::create().await;
        let skipped = fixture
            .create_queue_item(WorkQueueItemStatus::Skipped, fixture.parent.id)
            .await;
        let failed = fixture
            .create_queue_item(WorkQueueItemStatus::Failed, fixture.parent.id)
            .await;
        let context = fixture
            .context_with_request_result(serde_json::json!({
                "queue_skipped": skipped,
                "queue_failed": failed
            }))
            .await;

        fixture
            .activate_task("queue_skipped_guarded", &context)
            .await
            .expect("activate skipped queue wait");
        fixture
            .activate_task("queue_failed_guarded", &context)
            .await
            .expect("activate failed queue wait");

        fixture.advance_terminal_wait("queue_skipped_guarded").await;
        let after_first = WorkflowExecutionRepository::find_by_id(
            fixture.database.pool(),
            fixture.workflow_execution_id,
        )
        .await
        .expect("load workflow after first terminal wait")
        .expect("workflow exists");
        assert!(!matches!(
            after_first.status,
            ExecutionStatus::Completed | ExecutionStatus::Failed
        ));

        fixture.advance_terminal_wait("queue_failed_guarded").await;
        let after_second = WorkflowExecutionRepository::find_by_id(
            fixture.database.pool(),
            fixture.workflow_execution_id,
        )
        .await
        .expect("load workflow after second terminal wait")
        .expect("workflow exists");
        assert!(after_second
            .failed_tasks
            .contains(&"queue_skipped_guarded".to_string()));
        assert!(after_second
            .failed_tasks
            .contains(&"queue_failed_guarded".to_string()));
        assert_eq!(after_second.status, ExecutionStatus::Failed);
        let parent = ExecutionRepository::find_by_id(fixture.database.pool(), fixture.parent.id)
            .await
            .expect("load parent after both terminal waits")
            .expect("parent exists");
        assert_eq!(parent.status, ExecutionStatus::Failed);

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn parallel_terminal_wait_progress_replays_without_effects_before_delivery_marker() {
        let fixture = InquirySchedulerFixture::create().await;
        let skipped = fixture
            .create_queue_item(WorkQueueItemStatus::Skipped, fixture.parent.id)
            .await;
        let failed = fixture
            .create_queue_item(WorkQueueItemStatus::Failed, fixture.parent.id)
            .await;
        let context = fixture
            .context_with_request_result(serde_json::json!({
                "queue_skipped": skipped,
                "queue_failed": failed
            }))
            .await;
        for task in ["queue_skipped_guarded", "queue_failed_guarded"] {
            fixture
                .activate_task(task, &context)
                .await
                .expect("register actual terminal wait");
        }
        let original_wait = fixture.wait("queue_skipped_guarded").await;
        let mut tx = fixture
            .database
            .pool()
            .begin()
            .await
            .expect("begin first progress");
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation)
            .await
            .expect("protect progress transaction");
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await
            .expect("lock schema selection");
        let mut first = Box::pin(NativeWaitCheckpoint::prepare(
            &mut tx,
            &original_wait,
            Some(INQUIRY_SCHEDULER_INPUT_KEY),
        ))
        .await
        .expect("prepare genuine wait progress")
        .expect("native progress plan");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(fixture.workflow_execution_id)
            .execute(&mut *tx)
            .await
            .expect("lock workflow");
        assert!(first
            .apply(&mut tx, INQUIRY_SCHEDULER_INPUT_KEY)
            .await
            .expect("apply progress")
            .is_empty());
        assert!(first.completions().is_empty());
        first
            .ensure_fresh_on(&mut tx)
            .await
            .expect("check first progress");
        tx.commit().await.expect("commit without delivery marker");
        first
            .ensure_fresh()
            .expect("check held progress after commit");
        drop(first);

        let saved_wait = fixture.wait("queue_skipped_guarded").await;
        assert_ne!(
            saved_wait
                .result
                .as_ref()
                .and_then(|value| value.get("_delivery_complete")),
            Some(&serde_json::json!(true))
        );
        let saved_workflow = WorkflowExecutionRepository::find_by_id(
            fixture.database.pool(),
            fixture.workflow_execution_id,
        )
        .await
        .expect("load progressed workflow")
        .expect("workflow exists");
        let saved_parent =
            ExecutionRepository::find_by_id(fixture.database.pool(), fixture.parent.id)
                .await
                .expect("load running parent")
                .expect("parent exists");
        assert_eq!(saved_workflow.status, ExecutionStatus::Running);
        assert_eq!(saved_parent.status, ExecutionStatus::Running);
        assert!(saved_workflow
            .failed_tasks
            .contains(&"queue_skipped_guarded".to_string()));

        let mut tx = fixture
            .database
            .pool()
            .begin()
            .await
            .expect("begin restart replay");
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation)
            .await
            .expect("protect replay transaction");
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await
            .expect("lock replay schema selection");
        let mut replay = Box::pin(NativeWaitCheckpoint::prepare(
            &mut tx,
            &saved_wait,
            Some(INQUIRY_SCHEDULER_INPUT_KEY),
        ))
        .await
        .expect("authenticate committed progress")
        .expect("native replay plan");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(fixture.workflow_execution_id)
            .execute(&mut *tx)
            .await
            .expect("lock replay workflow");
        assert!(replay
            .apply(&mut tx, INQUIRY_SCHEDULER_INPUT_KEY)
            .await
            .expect("apply no-effect replay")
            .is_empty());
        assert!(replay.completions().is_empty());
        replay
            .ensure_fresh_on(&mut tx)
            .await
            .expect("check replay custody");
        tx.commit().await.expect("commit replay");
        replay.ensure_fresh().expect("check replay after commit");
        assert_eq!(
            serde_json::to_value(fixture.wait("queue_skipped_guarded").await).unwrap(),
            serde_json::to_value(&saved_wait).unwrap()
        );
        assert_eq!(
            serde_json::to_value(
                WorkflowExecutionRepository::find_by_id(
                    fixture.database.pool(),
                    fixture.workflow_execution_id
                )
                .await
                .unwrap()
                .unwrap()
            )
            .unwrap(),
            serde_json::to_value(&saved_workflow).unwrap()
        );
        assert_eq!(
            serde_json::to_value(
                ExecutionRepository::find_by_id(fixture.database.pool(), fixture.parent.id)
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(&saved_parent).unwrap()
        );
        assert!(fixture
            .task_children("queue_skipped_guarded")
            .await
            .is_empty());
        drop(replay);
        // Leave the earlier marker absent while the different last Wait
        // produces the genuine canonical Failed root output.
        fixture.advance_terminal_wait("queue_failed_guarded").await;
        let final_parent =
            ExecutionRepository::find_by_id(fixture.database.pool(), fixture.parent.id)
                .await
                .expect("load final parent")
                .expect("parent exists");
        assert_eq!(final_parent.status, ExecutionStatus::Failed);
        let final_workflow = WorkflowExecutionRepository::find_by_id(
            fixture.database.pool(),
            fixture.workflow_execution_id,
        )
        .await
        .expect("load final workflow")
        .expect("workflow exists");
        let final_fields = ExecutionSecretValueRepository::find_stored_by_entity(
            fixture.database.pool(),
            ENTITY_EXECUTION_RESULT,
            fixture.parent.id,
        )
        .await
        .expect("capture final root ciphertext and receipt provenance");
        let mut tx = fixture
            .database
            .pool()
            .begin()
            .await
            .expect("begin terminal-root acknowledgement");
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::PinMutation)
            .await
            .expect("protect terminal-root replay");
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await
            .expect("lock terminal-root schema selection");
        let earlier_wait = fixture.wait("queue_skipped_guarded").await;
        let mut terminal_replay = Box::pin(NativeWaitCheckpoint::prepare(
            &mut tx,
            &earlier_wait,
            Some(INQUIRY_SCHEDULER_INPUT_KEY),
        ))
        .await
        .expect("authenticate final root and earlier own release")
        .expect("earlier progress acknowledgement");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(fixture.workflow_execution_id)
            .execute(&mut *tx)
            .await
            .expect("lock terminal-root replay");
        assert!(terminal_replay
            .apply(&mut tx, INQUIRY_SCHEDULER_INPUT_KEY)
            .await
            .expect("acknowledge without business effects")
            .is_empty());
        assert!(
            terminal_replay.completions().is_empty(),
            "earlier delivery must not republish the last root completion"
        );
        terminal_replay
            .ensure_fresh_on(&mut tx)
            .await
            .expect("check both original release fences");
        tx.commit()
            .await
            .expect("commit no-effect terminal acknowledgement");
        terminal_replay
            .ensure_fresh()
            .expect("check terminal acknowledgement after commit");
        drop(terminal_replay);
        assert_eq!(
            serde_json::to_value(fixture.wait("queue_skipped_guarded").await).unwrap(),
            serde_json::to_value(&earlier_wait).unwrap()
        );
        assert_eq!(
            serde_json::to_value(
                WorkflowExecutionRepository::find_by_id(
                    fixture.database.pool(),
                    fixture.workflow_execution_id
                )
                .await
                .unwrap()
                .unwrap()
            )
            .unwrap(),
            serde_json::to_value(&final_workflow).unwrap()
        );
        assert_eq!(
            serde_json::to_value(
                ExecutionRepository::find_by_id(fixture.database.pool(), fixture.parent.id)
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            serde_json::to_value(&final_parent).unwrap()
        );
        assert_eq!(
            ExecutionSecretValueRepository::find_stored_by_entity(
                fixture.database.pool(),
                ENTITY_EXECUTION_RESULT,
                fixture.parent.id
            )
            .await
            .unwrap(),
            final_fields
        );
        assert!(fixture
            .task_children("queue_skipped_guarded")
            .await
            .is_empty());
        WorkflowTaskWaitRepository::mark_terminal_delivery_complete(
            fixture.database.pool(),
            earlier_wait.id,
        )
        .await
        .expect("acknowledge only the earlier delivery metadata");
        assert_eq!(
            fixture
                .wait("queue_skipped_guarded")
                .await
                .result
                .as_ref()
                .and_then(|value| value.get("_delivery_complete")),
            Some(&serde_json::json!(true))
        );
        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn unrelated_execution_and_queue_requester_become_logical_prerequisite_failures() {
        let fixture = InquirySchedulerFixture::create().await;
        let unrelated = fixture
            .create_execution(ExecutionStatus::Completed, false)
            .await;
        let queue_item = fixture
            .create_queue_item(WorkQueueItemStatus::Completed, unrelated.id)
            .await;
        let context = fixture
            .context_with_request_result(serde_json::json!({
                "unrelated_execution": unrelated.id,
                "unrelated_queue": queue_item
            }))
            .await;

        for task_name in ["unrelated_execution_guarded", "unrelated_queue_guarded"] {
            let error = fixture
                .activate_task(task_name, &context)
                .await
                .expect_err("unrelated target must be rejected");
            let prerequisite = error
                .downcast_ref::<TaskWaitPrerequisiteError>()
                .expect("rejection is a logical prerequisite failure");
            let logical = ExecutionScheduler::task_wait_prerequisite_failure_execution(
                &fixture.parent,
                fixture.workflow_execution_id,
                prerequisite,
                Some("request".to_string()),
            );
            assert_eq!(logical.status, ExecutionStatus::Failed);
            assert_eq!(
                logical
                    .result
                    .as_ref()
                    .and_then(|result| result["code"].as_str()),
                Some("task_wait_reference_invalid")
            );
            assert_eq!(
                logical
                    .workflow_task
                    .as_ref()
                    .map(|task| task.task_name.as_str()),
                Some(task_name)
            );
            assert!(fixture.task_children(task_name).await.is_empty());
        }

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    #[tokio::test]
    async fn database_reconciliation_finds_and_processes_typed_waits() {
        let fixture = InquirySchedulerFixture::create().await;
        let execution = fixture
            .create_execution(ExecutionStatus::Running, true)
            .await;
        let queue_item = fixture
            .create_queue_item(WorkQueueItemStatus::Queued, fixture.request.id)
            .await;
        let context = fixture
            .context_with_request_result(serde_json::json!({
                "execution_completed": execution.id,
                "queue_completed": queue_item
            }))
            .await;

        for task_name in ["execution_completed_guarded", "queue_completed_guarded"] {
            assert!(fixture
                .activate_task(task_name, &context)
                .await
                .expect("persist waiting typed prerequisite")
                .is_empty());
            assert_eq!(
                fixture.wait(task_name).await.state,
                WorkflowTaskWaitState::Waiting
            );
        }

        ExecutionRepository::update(
            fixture.database.pool(),
            execution.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Completed),
                ..Default::default()
            },
        )
        .await
        .expect("complete execution target");
        WorkQueueItemRepository::update(
            fixture.database.pool(),
            queue_item,
            UpdateWorkQueueItemInput {
                status: Some(WorkQueueItemStatus::Completed),
                ..Default::default()
            },
        )
        .await
        .expect("complete queue item target");

        let reconcilable =
            WorkflowTaskWaitRepository::find_resolvable(fixture.database.pool(), 100)
                .await
                .expect("find typed waits after restart");
        for task_name in ["execution_completed_guarded", "queue_completed_guarded"] {
            assert!(reconcilable.iter().any(|wait| wait.task_name == task_name));
            assert_eq!(
                fixture
                    .activate_task(task_name, &context)
                    .await
                    .expect("process reconcilable typed wait")
                    .len(),
                1
            );
            assert_eq!(
                fixture.wait(task_name).await.state,
                WorkflowTaskWaitState::Released
            );
            assert_eq!(fixture.task_children(task_name).await.len(), 1);
        }

        fixture
            .database
            .cleanup()
            .await
            .expect("clean test database");
    }

    fn create_test_worker(name: &str, heartbeat_offset_secs: i64) -> Worker {
        let last_heartbeat = if heartbeat_offset_secs == 0 {
            None
        } else {
            Some(Utc::now() - ChronoDuration::seconds(heartbeat_offset_secs))
        };

        Worker {
            id: 1,
            name: name.to_string(),
            worker_type: WorkerType::Local,
            worker_role: WorkerRole::Action,
            runtime: None,
            host: Some("localhost".to_string()),
            port: Some(8080),
            status: Some(WorkerStatus::Active),
            capabilities: Some(serde_json::json!({
                "runtimes": ["shell", "python"]
            })),
            meta: None,
            last_heartbeat,
            cordoned: false,
            cordon_reason: None,
            cordoned_by: None,
            cordoned_at: None,
            created: Utc::now(),
            updated: Utc::now(),
        }
    }

    #[test]
    fn command_launch_requires_explicit_worker_capability() {
        let mut worker = create_test_worker("command-worker", 0);
        let launch =
            serde_json::from_value(serde_json::json!({"type":"command","program":"tool"})).unwrap();
        assert!(ExecutionScheduler::worker_supports_launch(&worker, None));
        assert!(!ExecutionScheduler::worker_supports_launch(
            &worker,
            Some(&launch)
        ));
        worker.capabilities = Some(serde_json::json!({"action_cli_arguments_v1":"true"}));
        assert!(!ExecutionScheduler::worker_supports_launch(
            &worker,
            Some(&launch)
        ));
        worker.capabilities = Some(serde_json::json!({"action_cli_arguments_v1":true}));
        assert!(ExecutionScheduler::worker_supports_launch(
            &worker,
            Some(&launch)
        ));
    }

    #[test]
    fn reconcile_authoritative_task_statuses_preserves_unhandled_parallel_failure() {
        let mut completed_tasks = vec!["success_1".to_string(), "success_2".to_string()];
        let mut failed_tasks = Vec::new();

        reconcile_authoritative_task_statuses(
            &mut completed_tasks,
            &mut failed_tasks,
            vec![
                (
                    "success_1".to_string(),
                    None,
                    ExecutionStatus::Completed,
                    None,
                    0,
                ),
                (
                    "failure".to_string(),
                    None,
                    ExecutionStatus::Failed,
                    None,
                    0,
                ),
                (
                    "success_2".to_string(),
                    None,
                    ExecutionStatus::Completed,
                    None,
                    0,
                ),
            ],
            |_| true,
        );

        assert!(completed_tasks.contains(&"success_1".to_string()));
        assert!(completed_tasks.contains(&"success_2".to_string()));
        assert!(failed_tasks.contains(&"failure".to_string()));
    }

    #[test]
    fn reconcile_authoritative_task_statuses_marks_handled_failure_completed() {
        let mut completed_tasks = Vec::new();
        let mut failed_tasks = vec!["validate".to_string()];

        reconcile_authoritative_task_statuses(
            &mut completed_tasks,
            &mut failed_tasks,
            vec![
                (
                    "validate".to_string(),
                    None,
                    ExecutionStatus::Failed,
                    None,
                    0,
                ),
                (
                    "repair".to_string(),
                    None,
                    ExecutionStatus::Completed,
                    Some("validate".to_string()),
                    0,
                ),
            ],
            |_| true,
        );

        assert!(completed_tasks.contains(&"validate".to_string()));
        assert!(completed_tasks.contains(&"repair".to_string()));
        assert!(!failed_tasks.contains(&"validate".to_string()));
    }

    #[test]
    fn test_heartbeat_freshness_with_recent_heartbeat() {
        // Worker with heartbeat 30 seconds ago (within limit)
        let worker = create_test_worker("test-worker", 30);
        assert!(
            ExecutionScheduler::is_worker_heartbeat_fresh(&worker),
            "Worker with 30s old heartbeat should be considered fresh"
        );
    }

    #[test]
    fn test_heartbeat_freshness_with_stale_heartbeat() {
        // Worker with heartbeat 100 seconds ago (beyond 3x30s = 90s limit)
        let worker = create_test_worker("test-worker", 100);
        assert!(
            !ExecutionScheduler::is_worker_heartbeat_fresh(&worker),
            "Worker with 100s old heartbeat should be considered stale"
        );
    }

    #[test]
    fn test_heartbeat_freshness_at_boundary() {
        // Worker with heartbeat exactly at the 90 second boundary
        let worker = create_test_worker("test-worker", 90);
        assert!(
            !ExecutionScheduler::is_worker_heartbeat_fresh(&worker),
            "Worker with 90s old heartbeat should be considered stale (at boundary)"
        );
    }

    #[test]
    fn test_heartbeat_freshness_with_no_heartbeat() {
        // Worker with no heartbeat recorded
        let worker = create_test_worker("test-worker", 0);
        assert!(
            !ExecutionScheduler::is_worker_heartbeat_fresh(&worker),
            "Worker with no heartbeat should be considered stale"
        );
    }

    #[test]
    fn test_heartbeat_freshness_with_very_recent() {
        // Worker with heartbeat 5 seconds ago
        let worker = create_test_worker("test-worker", 5);
        assert!(
            ExecutionScheduler::is_worker_heartbeat_fresh(&worker),
            "Worker with 5s old heartbeat should be considered fresh"
        );
    }

    #[test]
    fn test_scheduler_creation() {
        // This is a placeholder test
        // Real tests will require database and message queue setup
    }

    #[test]
    fn test_worker_supports_runtime_with_alias_match() {
        let worker = create_test_worker("test-worker", 5);
        let runtime = Runtime {
            id: 1,
            r#ref: "core.shell".to_string(),
            pack: None,
            pack_ref: Some("core".to_string()),
            description: Some("Shell runtime".to_string()),
            name: "Shell".to_string(),
            aliases: vec!["shell".to_string(), "bash".to_string()],
            distributions: serde_json::json!({}),
            installation: None,
            installers: serde_json::json!({}),
            execution_config: serde_json::json!({}),
            auto_detected: false,
            detection_config: serde_json::json!({}),
            retired_at: None,
            created: Utc::now(),
            updated: Utc::now(),
        };

        assert!(ExecutionScheduler::worker_supports_runtime(
            &worker, &runtime
        ));
    }

    #[test]
    fn recipe_candidate_placement_requires_every_exact_operator_admission() {
        let mut worker = create_test_worker("candidate-worker", 5);
        assert!(ExecutionScheduler::worker_admits_test_recipes(&worker, &[]));
        assert!(!ExecutionScheduler::worker_admits_test_recipes(
            &worker,
            &["a".repeat(64)]
        ));
        worker.capabilities = Some(serde_json::json!({"runtime_recipe_digests":["a".repeat(64)]}));
        assert!(ExecutionScheduler::worker_admits_test_recipes(
            &worker,
            &["a".repeat(64)]
        ));
        assert!(!ExecutionScheduler::worker_admits_test_recipes(
            &worker,
            &["a".repeat(64), "b".repeat(64)]
        ));
    }

    #[test]
    fn test_worker_supports_runtime_recipe_requires_exact_ref_and_digest() {
        use serde_json::json;
        let mut worker = create_test_worker("recipe-worker", 5);
        let recipe:attune_common::runtime_lifecycle::RuntimeRecipe=serde_json::from_value(json!({
            "tools":[{"name":"tool","binaries":["tool"],"version_pattern":"(?<version>[0-9]+)","primary":true}],
            "launch":{"command":["{tool_tool}","{source_file}"]}
        })).unwrap();
        let mut runtime:Runtime=serde_json::from_value(json!({
            "id":1,"ref":"example.fixed","pack":null,"pack_ref":"example","description":null,
            "name":"Shell","aliases":["shell"],"distributions":{},"installation":null,"installers":{},
            "execution_config":{"lifecycle":recipe},"auto_detected":false,"detection_config":{},
            "retired_at":null,"created":Utc::now(),"updated":Utc::now()
        })).unwrap();
        assert!(!ExecutionScheduler::worker_supports_runtime(
            &worker, &runtime
        ));
        worker.capabilities = Some(
            json!({"runtimes":["shell"],"runtime_toolchains":{"other.fixed":{"digest":recipe.digest().unwrap()}}}),
        );
        assert!(!ExecutionScheduler::worker_supports_runtime(
            &worker, &runtime
        ));
        worker.capabilities.as_mut().unwrap()["runtime_toolchains"]["example.fixed"] =
            json!({"digest":recipe.digest().unwrap()});
        assert!(ExecutionScheduler::worker_supports_runtime(
            &worker, &runtime
        ));
        let caps = worker.capabilities.as_mut().unwrap();
        caps["runtime_versions"] = json!({"shell":["99.0"]});
        caps["detected_interpreters"] = json!([{"name":"shell","version":"99.0"}]);
        caps["runtime_toolchains"]["example.fixed"]["versions"] = json!(["1.0"]);
        caps["runtime_toolchains"]["example.fixed"]["names"] = json!(["shell"]);
        assert!(!ExecutionScheduler::worker_supports_runtime_constraint(
            &worker,
            &runtime,
            Some(">=99")
        ));
        assert!(ExecutionScheduler::worker_supports_runtime_constraint(
            &worker,
            &runtime,
            Some("=1.0")
        ));
        assert!(ExecutionScheduler::worker_supports_required_runtimes(
            &worker,
            &json!({"shell":"=1.0"})
        ));
        runtime.execution_config["lifecycle"]["env"] = json!({"APP_REGION":"changed"});
        assert!(!ExecutionScheduler::worker_supports_runtime(
            &worker, &runtime
        ));
    }

    #[test]
    fn test_worker_supports_runtime_falls_back_to_runtime_name_when_aliases_missing() {
        let worker = create_test_worker("test-worker", 5);
        let runtime = Runtime {
            id: 1,
            r#ref: "core.shell".to_string(),
            pack: None,
            pack_ref: Some("core".to_string()),
            description: Some("Shell runtime".to_string()),
            name: "Shell".to_string(),
            aliases: vec![],
            distributions: serde_json::json!({}),
            installation: None,
            installers: serde_json::json!({}),
            execution_config: serde_json::json!({}),
            auto_detected: false,
            detection_config: serde_json::json!({}),
            retired_at: None,
            created: Utc::now(),
            updated: Utc::now(),
        };

        assert!(ExecutionScheduler::worker_supports_runtime(
            &worker, &runtime
        ));
    }

    #[test]
    fn test_worker_supports_runtime_constraint_with_matching_version() {
        let mut worker = create_test_worker("test-worker", 5);
        worker.capabilities = Some(serde_json::json!({
            "runtimes": ["python"],
            "runtime_versions": {
                "python": ["3.12", "3.11"]
            }
        }));

        let runtime = Runtime {
            id: 1,
            r#ref: "core.python".to_string(),
            pack: None,
            pack_ref: Some("core".to_string()),
            description: Some("Python runtime".to_string()),
            name: "Python".to_string(),
            aliases: vec!["python".to_string(), "python3".to_string()],
            distributions: serde_json::json!({}),
            installation: None,
            installers: serde_json::json!({}),
            execution_config: serde_json::json!({}),
            auto_detected: false,
            detection_config: serde_json::json!({}),
            retired_at: None,
            created: Utc::now(),
            updated: Utc::now(),
        };

        assert!(ExecutionScheduler::worker_supports_runtime_constraint(
            &worker,
            &runtime,
            Some(">=3.12"),
        ));
        assert!(!ExecutionScheduler::worker_supports_runtime_constraint(
            &worker,
            &runtime,
            Some(">=3.13"),
        ));
    }

    #[test]
    fn test_worker_supports_runtime_constraint_uses_normalized_runtime_keys() {
        let mut worker = create_test_worker("test-worker", 5);
        worker.capabilities = Some(serde_json::json!({
            "runtimes": ["node"],
            "runtime_versions": {
                "node": ["20"]
            }
        }));

        let runtime = Runtime {
            id: 1,
            r#ref: "core.nodejs".to_string(),
            pack: None,
            pack_ref: Some("core".to_string()),
            description: Some("Node.js runtime".to_string()),
            name: "Node.js".to_string(),
            aliases: vec![
                "node".to_string(),
                "nodejs".to_string(),
                "node.js".to_string(),
            ],
            distributions: serde_json::json!({}),
            installation: None,
            installers: serde_json::json!({}),
            execution_config: serde_json::json!({}),
            auto_detected: false,
            detection_config: serde_json::json!({}),
            retired_at: None,
            created: Utc::now(),
            updated: Utc::now(),
        };

        assert!(ExecutionScheduler::worker_supports_runtime_constraint(
            &worker,
            &runtime,
            Some(">=18"),
        ));
    }

    #[test]
    fn test_worker_supports_required_runtimes_with_alias_normalization() {
        let mut worker = create_test_worker("test-worker", 5);
        worker.capabilities = Some(serde_json::json!({
            "runtimes": ["shell", "node"]
        }));

        assert!(ExecutionScheduler::worker_supports_required_runtimes(
            &worker,
            &serde_json::json!({ "nodejs": "*" })
        ));
        assert!(!ExecutionScheduler::worker_supports_required_runtimes(
            &worker,
            &serde_json::json!({ "ruby": "*" })
        ));
    }

    #[test]
    fn test_worker_supports_required_runtimes_with_version_constraints() {
        let mut worker = create_test_worker("test-worker", 6);
        worker.capabilities = Some(serde_json::json!({
            "runtimes": ["shell", "node"],
            "runtime_versions": {
                "node": ["20.11.1"]
            }
        }));

        assert!(ExecutionScheduler::worker_supports_required_runtimes(
            &worker,
            &serde_json::json!({ "node": ">=20" })
        ));
        assert!(!ExecutionScheduler::worker_supports_required_runtimes(
            &worker,
            &serde_json::json!({ "node": "<20" })
        ));
    }

    #[test]
    fn test_worker_supports_runtime_constraint_falls_back_to_detected_interpreters() {
        let mut worker = create_test_worker("test-worker", 5);
        worker.capabilities = Some(serde_json::json!({
            "runtimes": ["python"],
            "detected_interpreters": [
                {
                    "name": "python",
                    "path": "/usr/local/bin/python3",
                    "version": "3.12.13"
                }
            ]
        }));

        let runtime = Runtime {
            id: 1,
            r#ref: "core.python".to_string(),
            pack: None,
            pack_ref: Some("core".to_string()),
            description: Some("Python runtime".to_string()),
            name: "Python".to_string(),
            aliases: vec!["python".to_string(), "python3".to_string()],
            distributions: serde_json::json!({}),
            installation: None,
            installers: serde_json::json!({}),
            execution_config: serde_json::json!({}),
            auto_detected: false,
            detection_config: serde_json::json!({}),
            retired_at: None,
            created: Utc::now(),
            updated: Utc::now(),
        };

        assert!(ExecutionScheduler::worker_supports_runtime_constraint(
            &worker,
            &runtime,
            Some(">=3.9"),
        ));
    }

    #[test]
    fn test_unschedulable_error_classification() {
        assert!(ExecutionScheduler::is_unschedulable_error(
            &anyhow::anyhow!(
                "No compatible workers found for action: core.sleep (requires runtime: Shell)"
            )
        ));
        assert!(!ExecutionScheduler::is_unschedulable_error(
            &anyhow::anyhow!("database temporarily unavailable")
        ));
    }

    #[test]
    fn test_policy_cancellation_error_classification() {
        assert!(ExecutionScheduler::is_policy_cancellation_error(
            &anyhow::anyhow!(
                "Policy violation: Concurrency limit exceeded: 1 running executions (limit: 1)"
            )
        ));
        assert!(ExecutionScheduler::is_policy_cancellation_error(
            &anyhow::anyhow!("Queue full for action 42: maximum 100 entries")
        ));
        assert!(ExecutionScheduler::is_policy_cancellation_error(
            &anyhow::anyhow!("Queue timeout for execution 99: waited 60 seconds")
        ));
        assert!(!ExecutionScheduler::is_policy_cancellation_error(
            &anyhow::anyhow!("rabbitmq publish failed")
        ));
    }

    #[test]
    fn test_concurrency_limit_dispatch_count() {
        // Verify the dispatch_count calculation used by dispatch_with_items_task
        let total = 20usize;
        let concurrency_limit = 3usize;
        let dispatch_count = total.min(concurrency_limit);
        assert_eq!(dispatch_count, 3);

        // No concurrency limit → default to serial (1 at a time)
        let concurrency_limit = 1usize;
        let dispatch_count = total.min(concurrency_limit);
        assert_eq!(dispatch_count, 1);

        // Concurrency exceeds total → dispatch all
        let concurrency_limit = 50usize;
        let dispatch_count = total.min(concurrency_limit);
        assert_eq!(dispatch_count, 20);
    }

    #[test]
    fn iteration_batch_size_changes_item_shape_independently() {
        let items = vec![
            serde_json::json!(1),
            serde_json::json!(2),
            serde_json::json!(3),
        ];
        assert_eq!(iteration_items(items.clone(), None), items);
        assert_eq!(
            iteration_items(items.clone(), Some(1)),
            vec![
                serde_json::json!(1),
                serde_json::json!(2),
                serde_json::json!(3)
            ]
        );
        assert_eq!(
            iteration_items(items, Some(2)),
            vec![serde_json::json!([1, 2]), serde_json::json!([3])]
        );
    }

    #[test]
    fn iteration_secret_sources_follow_item_and_batch_positions() {
        let sources = vec![SecretPathSource {
            path: "/3/token".into(),
            source: SecretSource::WorkflowParameter {
                execution_id: 42,
                path: "/items/3/token".into(),
            },
        }];
        assert!(iteration_item_sources(&sources, 2, None, true).is_empty());
        assert_eq!(
            iteration_item_sources(&sources, 3, None, true)[0].path,
            "/token"
        );
        assert_eq!(
            iteration_item_sources(&sources, 1, Some(2), true)[0].path,
            "/1/token"
        );
        assert!(iteration_item_sources(&sources, 0, Some(2), true).is_empty());
    }

    #[test]
    fn cache_item_matches_cache_entry_response_shape() {
        let item = cache_entry_item(CacheEntry {
            id: 99,
            generation: 7,
            external_id: "customer-1".to_string(),
            value: serde_json::json!({"enabled": true}),
            source_updated_at: None,
            source_checksum: Some("sha256:test".to_string()),
            size_bytes: 42,
            created: Utc::now(),
        });
        assert_eq!(
            item,
            serde_json::json!({
                "external_id": "customer-1",
                "value": {"enabled": true},
                "source_updated_at": null,
                "source_checksum": "sha256:test",
                "size_bytes": 42,
            })
        );
        assert!(item.get("id").is_none());
        assert!(item.get("generation").is_none());
        assert!(item.get("created").is_none());
    }

    #[test]
    fn standard_cache_read_is_scoped_and_fail_closed() {
        let pinned_actions_and_packs = [(10, 1), (20, 2)];
        assert!(standard_cache_read_allowed(
            true,
            pinned_actions_and_packs,
            &CacheOwnerScope::pack(1, Some("child".into())),
        ));
        assert!(standard_cache_read_allowed(
            true,
            pinned_actions_and_packs,
            &CacheOwnerScope::action(20, Some("workflow.run".into())),
        ));
        assert!(!standard_cache_read_allowed(
            true,
            pinned_actions_and_packs,
            &CacheOwnerScope::pack(3, Some("child".into())),
        ));
        assert!(!standard_cache_read_allowed(
            true,
            pinned_actions_and_packs,
            &CacheOwnerScope::action(30, Some("workflow.run".into())),
        ));
        assert!(!standard_cache_read_allowed(
            false,
            pinned_actions_and_packs,
            &CacheOwnerScope::action(10, Some("child.process".into())),
        ));
        assert!(!standard_cache_read_allowed(
            true,
            pinned_actions_and_packs,
            &CacheOwnerScope::system(),
        ));
    }

    #[test]
    fn cache_iteration_authorization_uses_identity_attributes() {
        let grant: Grant = serde_json::from_value(serde_json::json!({
            "resource": "caches",
            "actions": ["read"],
            "constraints": {
                "owner_types": ["pack"],
                "owner_refs": ["salesforce"],
                "refs": ["customers"],
                "attributes": {"department": "sales"}
            }
        }))
        .unwrap();
        let context = cache_iteration_authorization_context(
            42,
            serde_json::json!({"department": "sales"}),
            OwnerType::Pack,
            Some("salesforce"),
            "customers",
        );

        assert!(grant.allows(Resource::Caches, RbacAction::Read, &context));
    }

    #[test]
    fn cache_read_permissions_must_be_delegated_by_parent() {
        let standard = attune_common::auth::jwt::STANDARD_EXECUTION_ACCESS_REF.to_string();
        let delegated = vec!["cache.reader".to_string(), standard.clone()];
        assert!(cache_permission_refs_are_delegated(
            &["cache.reader".to_string()],
            &delegated,
        ));
        assert!(cache_permission_refs_are_delegated(
            std::slice::from_ref(&standard),
            &delegated
        ));
        assert!(!cache_permission_refs_are_delegated(&[standard], &[]));
        assert!(!cache_permission_refs_are_delegated(
            &["cache.admin".to_string()],
            &delegated,
        ));
        assert!(!cache_permission_refs_are_delegated(
            &["cache.reader".to_string(), "cache.admin".to_string()],
            &delegated,
        ));
    }

    #[test]
    fn cache_freshness_matches_api_age_and_state_semantics() {
        let now = Utc::now();
        assert!(!cache_generation_is_stale(
            CacheGenerationState::Active,
            Some(now - chrono::Duration::milliseconds(10_999)),
            10,
            now,
        ));
        assert!(cache_generation_is_stale(
            CacheGenerationState::Active,
            Some(now - chrono::Duration::seconds(11)),
            10,
            now,
        ));
        assert!(!cache_generation_is_stale(
            CacheGenerationState::Active,
            None,
            10,
            now,
        ));
        assert!(cache_generation_is_stale(
            CacheGenerationState::Retired,
            Some(now),
            0,
            now,
        ));
    }

    #[test]
    fn cache_generation_selector_has_typed_logical_failures() {
        assert_eq!(
            parse_cache_generation_selector("ACTIVE"),
            Ok(CacheGenerationSelector::Active)
        );
        assert_eq!(
            parse_cache_generation_selector("42"),
            Ok(CacheGenerationSelector::Explicit(42))
        );
        assert_eq!(
            parse_cache_generation_selector("latest"),
            Err(CacheIterationInitializationFailure::InvalidGeneration)
        );
    }

    #[test]
    fn cache_iteration_initialization_failure_codes_are_bounded() {
        let failures = [
            CacheIterationInitializationFailure::SelectorRendering,
            CacheIterationInitializationFailure::OwnerResolution,
            CacheIterationInitializationFailure::NamespaceResolution,
            CacheIterationInitializationFailure::PermissionResolution,
            CacheIterationInitializationFailure::NotAuthorized,
            CacheIterationInitializationFailure::NoActiveGeneration,
            CacheIterationInitializationFailure::InvalidGeneration,
            CacheIterationInitializationFailure::GenerationNotReadable,
            CacheIterationInitializationFailure::StaleGeneration,
        ];
        let codes = failures.map(CacheIterationInitializationFailure::code);
        assert!(codes.iter().all(|code| {
            code.bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        }));
        assert_eq!(
            codes.into_iter().collect::<HashSet<_>>().len(),
            failures.len()
        );
    }

    #[test]
    fn synthetic_cache_iteration_failure_result_is_sanitized() {
        let result = cache_iteration_terminal_result(WorkflowCacheIterationState::Failed);
        assert_eq!(
            result,
            serde_json::json!({
                "cache_iteration": {"state": "failed"}
            })
        );
        assert!(!result.to_string().contains("error"));
        assert!(!result.to_string().contains("reason"));
    }

    #[test]
    fn failed_synthetic_cache_iteration_drives_failed_outcome_without_pin() {
        assert_eq!(
            cache_iteration_outcome_without_state(ExecutionStatus::Failed).unwrap(),
            TaskOutcome::Failed
        );
        assert!(cache_iteration_outcome_without_state(ExecutionStatus::Completed).is_err());
    }

    #[test]
    fn cache_iteration_materialization_counts_one_total_child_payload() {
        let first = serde_json::json!({"value": "one"});
        let second = serde_json::json!({"value": "two"});
        let first_increment = cache_iteration_item_increment(&first, 0, true).unwrap();
        let second_increment = cache_iteration_item_increment(&second, 1, true).unwrap();
        assert_eq!(
            first_increment + second_increment,
            serde_json::to_vec(&serde_json::json!([first, second]))
                .unwrap()
                .len()
        );
        assert_eq!(
            cache_iteration_item_increment(&serde_json::json!({"value": 1}), 0, false).unwrap(),
            serde_json::to_vec(&serde_json::json!({"value": 1}))
                .unwrap()
                .len()
        );
    }

    #[test]
    fn cache_iteration_budget_does_not_consume_rejected_cursor_entry() {
        let entry = |external_id: &str| CacheEntry {
            id: 1,
            generation: 7,
            external_id: external_id.to_string(),
            value: serde_json::json!({"payload": "large-enough"}),
            source_updated_at: None,
            source_checksum: None,
            size_bytes: 12,
            created: Utc::now(),
        };
        let first = entry("first");
        let first_item = cache_entry_item(first.clone());
        let budget = cache_iteration_item_increment(&first_item, 0, true).unwrap();
        let mut entries = Vec::new();
        let mut cursor = None;
        let mut materialized_bytes = 0;

        assert!(try_materialize_cache_iteration_entry(
            &mut entries,
            &mut cursor,
            &mut materialized_bytes,
            first,
            true,
            budget,
        )
        .unwrap());
        assert!(!try_materialize_cache_iteration_entry(
            &mut entries,
            &mut cursor,
            &mut materialized_bytes,
            entry("second"),
            true,
            budget,
        )
        .unwrap());
        assert_eq!(cursor.as_deref(), Some("first"));
        assert_eq!(entries.len(), 1);
        assert_eq!(materialized_bytes, budget);
    }

    #[test]
    fn test_free_slots_calculation() {
        // Simulates the free-slots logic in advance_workflow
        let concurrency_limit = 3usize;

        // 2 in-flight → 1 free slot
        let in_flight = 2usize;
        let free = concurrency_limit.saturating_sub(in_flight);
        assert_eq!(free, 1);

        // 0 in-flight → 3 free slots
        let in_flight = 0usize;
        let free = concurrency_limit.saturating_sub(in_flight);
        assert_eq!(free, 3);

        // 3 in-flight → 0 free slots
        let in_flight = 3usize;
        let free = concurrency_limit.saturating_sub(in_flight);
        assert_eq!(free, 0);
    }

    #[test]
    fn test_extract_workflow_params_flat_format() {
        let config = Some(serde_json::json!({"n": 5, "name": "test"}));
        let params = extract_workflow_params(&config);
        assert_eq!(params, serde_json::json!({"n": 5, "name": "test"}));
    }

    #[test]
    fn test_extract_workflow_params_none() {
        let params = extract_workflow_params(&None);
        assert_eq!(params, serde_json::json!({}));
    }

    #[test]
    fn test_extract_workflow_params_non_object() {
        let config = Some(serde_json::json!("not an object"));
        let params = extract_workflow_params(&config);
        assert_eq!(params, serde_json::json!({}));
    }

    #[test]
    fn test_extract_workflow_params_empty_object() {
        let config = Some(serde_json::json!({}));
        let params = extract_workflow_params(&config);
        assert_eq!(params, serde_json::json!({}));
    }

    #[test]
    fn test_normalize_workflow_permission_set_refs_accepts_string() {
        let refs = ExecutionScheduler::normalize_workflow_permission_set_refs(
            "agent",
            serde_json::json!(" core.agent "),
        )
        .unwrap();
        assert_eq!(refs, vec!["core.agent"]);
    }

    #[test]
    fn test_normalize_workflow_permission_set_refs_accepts_array_and_dedupes() {
        let refs = ExecutionScheduler::normalize_workflow_permission_set_refs(
            "agent",
            serde_json::json!(["core.agent", "core.agent", "core.reader", ""]),
        )
        .unwrap();
        assert_eq!(refs, vec!["core.agent", "core.reader"]);
    }

    #[test]
    fn test_normalize_workflow_permission_set_refs_rejects_non_string_items() {
        let err = ExecutionScheduler::normalize_workflow_permission_set_refs(
            "agent",
            serde_json::json!(["core.agent", 5]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("array of strings"));
    }

    #[test]
    fn test_extract_workflow_params_with_parameters_key() {
        // A "parameters" key is just a regular parameter — not unwrapped
        let config = Some(serde_json::json!({
            "parameters": {"n": 5},
            "context": {"rule": "test"}
        }));
        let params = extract_workflow_params(&config);
        // Returns the whole object as-is — "parameters" is treated as a normal key
        assert_eq!(
            params,
            serde_json::json!({"parameters": {"n": 5}, "context": {"rule": "test"}})
        );
    }

    #[test]
    fn test_workflow_delay_context_formats_workflow_child() {
        let execution = attune_common::models::Execution {
            id: 42,
            action: Some(7),
            action_ref: "python_example.simulate_work".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            config: None,
            env_vars: None,
            parent: Some(5),
            enforcement: None,
            executor: None,
            permission_set_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status: ExecutionStatus::Requested,
            trace_tag: None,
            result: None,
            retry_count: 0,
            max_retries: None,
            retry_reason: None,
            original_execution: None,
            started_at: None,
            timeout_seconds: None,
            stdout_log_inline_max_bytes: 0,
            workflow_task: Some(attune_common::models::execution::WorkflowTaskMetadata {
                workflow_execution: 9,
                task_name: "merge_results".to_string(),
                triggered_by: Some("run_linter".to_string()),
                task_index: None,
                task_batch: None,
                retry_count: 0,
                max_retries: 0,
                next_retry_at: None,
                timeout_seconds: None,
                timed_out: false,
                duration_ms: None,
                started_at: None,
                completed_at: None,
            }),
            created: Utc::now(),
            updated: Utc::now(),
        };

        let context = ExecutionScheduler::workflow_delay_context(&execution).unwrap();
        assert!(context.contains("merge_results"));
        assert!(context.contains("execution 42"));
        assert!(context.contains("workflow_execution 9"));
        assert!(context.contains("python_example.simulate_work"));
        assert!(context.contains("triggered by 'run_linter'"));
    }

    #[test]
    fn test_workflow_delay_context_ignores_non_workflow_execution() {
        let execution = attune_common::models::Execution {
            id: 42,
            action: Some(7),
            action_ref: "core.echo".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            config: None,
            env_vars: None,
            parent: None,
            enforcement: None,
            executor: None,
            permission_set_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status: ExecutionStatus::Requested,
            trace_tag: None,
            result: None,
            retry_count: 0,
            max_retries: None,
            retry_reason: None,
            original_execution: None,
            started_at: None,
            timeout_seconds: None,
            stdout_log_inline_max_bytes: 0,
            workflow_task: None,
            created: Utc::now(),
            updated: Utc::now(),
        };

        assert!(ExecutionScheduler::workflow_delay_context(&execution).is_none());
    }

    #[test]
    fn test_reconcile_authoritative_task_statuses_backfills_join_predecessors() {
        let mut completed_tasks = vec!["security_scan".to_string()];
        let mut failed_tasks = Vec::new();

        reconcile_authoritative_task_statuses(
            &mut completed_tasks,
            &mut failed_tasks,
            vec![
                (
                    "build_artifacts".to_string(),
                    None,
                    ExecutionStatus::Completed,
                    None,
                    0,
                ),
                (
                    "run_linter".to_string(),
                    None,
                    ExecutionStatus::Completed,
                    None,
                    0,
                ),
                (
                    "security_scan".to_string(),
                    None,
                    ExecutionStatus::Completed,
                    None,
                    0,
                ),
                // Incomplete with_items children must not make the parent task look done.
                (
                    "process_items".to_string(),
                    Some(0),
                    ExecutionStatus::Completed,
                    None,
                    0,
                ),
                (
                    "process_items".to_string(),
                    Some(1),
                    ExecutionStatus::Running,
                    None,
                    0,
                ),
            ],
            |_| true,
        );

        assert!(completed_tasks.contains(&"build_artifacts".to_string()));
        assert!(completed_tasks.contains(&"run_linter".to_string()));
        assert!(completed_tasks.contains(&"security_scan".to_string()));
        assert!(!completed_tasks.contains(&"process_items".to_string()));
        assert!(failed_tasks.is_empty());
    }

    #[test]
    fn test_reconcile_authoritative_task_statuses_backfills_failures() {
        let mut completed_tasks = Vec::new();
        let mut failed_tasks = Vec::new();

        reconcile_authoritative_task_statuses(
            &mut completed_tasks,
            &mut failed_tasks,
            vec![
                (
                    "build_artifacts".to_string(),
                    None,
                    ExecutionStatus::Failed,
                    None,
                    0,
                ),
                (
                    "security_scan".to_string(),
                    None,
                    ExecutionStatus::Timeout,
                    None,
                    0,
                ),
                (
                    "process_items".to_string(),
                    Some(1),
                    ExecutionStatus::Failed,
                    None,
                    0,
                ),
            ],
            |_| true,
        );

        assert!(failed_tasks.contains(&"build_artifacts".to_string()));
        assert!(failed_tasks.contains(&"security_scan".to_string()));
        assert!(failed_tasks.contains(&"process_items".to_string()));
        assert!(completed_tasks.is_empty());
    }

    #[test]
    fn test_reconcile_authoritative_task_statuses_uses_latest_retry_attempt() {
        let mut completed_tasks = Vec::new();
        let mut failed_tasks = vec!["flaky_task".to_string()];

        reconcile_authoritative_task_statuses(
            &mut completed_tasks,
            &mut failed_tasks,
            vec![
                (
                    "flaky_task".to_string(),
                    None,
                    ExecutionStatus::Failed,
                    None,
                    0,
                ),
                (
                    "flaky_task".to_string(),
                    None,
                    ExecutionStatus::Failed,
                    None,
                    1,
                ),
                (
                    "flaky_task".to_string(),
                    None,
                    ExecutionStatus::Completed,
                    None,
                    2,
                ),
            ],
            |_| true,
        );

        assert!(completed_tasks.contains(&"flaky_task".to_string()));
        assert!(!failed_tasks.contains(&"flaky_task".to_string()));
    }

    #[test]
    fn test_scheduling_persists_selected_worker() {
        let mut execution = attune_common::models::Execution {
            id: 42,
            action: Some(7),
            action_ref: "core.sleep".to_string(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
            config: None,
            env_vars: None,
            parent: None,
            enforcement: None,
            executor: None,
            permission_set_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            worker: None,
            status: ExecutionStatus::Requested,
            trace_tag: None,
            result: None,
            retry_count: 0,
            max_retries: None,
            retry_reason: None,
            original_execution: None,
            started_at: None,
            timeout_seconds: None,
            stdout_log_inline_max_bytes: 0,
            workflow_task: None,
            created: Utc::now(),
            updated: Utc::now(),
        };

        execution.status = ExecutionStatus::Scheduled;
        execution.worker = Some(99);

        let update: UpdateExecutionInput = execution.into();
        assert_eq!(update.status, Some(ExecutionStatus::Scheduled));
        assert_eq!(update.worker, Some(99));
    }

    #[test]
    fn test_workflow_advancement_halts_for_any_cancellation_state() {
        assert!(ExecutionScheduler::should_halt_workflow_advancement(
            ExecutionStatus::Running,
            ExecutionStatus::Canceling,
            ExecutionStatus::Completed,
            false,
        ));
        assert!(ExecutionScheduler::should_halt_workflow_advancement(
            ExecutionStatus::Cancelled,
            ExecutionStatus::Running,
            ExecutionStatus::Failed,
            false,
        ));
        assert!(ExecutionScheduler::should_halt_workflow_advancement(
            ExecutionStatus::Running,
            ExecutionStatus::Running,
            ExecutionStatus::Cancelled,
            false,
        ));
        assert!(!ExecutionScheduler::should_halt_workflow_advancement(
            ExecutionStatus::Running,
            ExecutionStatus::Running,
            ExecutionStatus::Failed,
            false,
        ));
        assert!(!ExecutionScheduler::should_halt_workflow_advancement(
            ExecutionStatus::Running,
            ExecutionStatus::Running,
            ExecutionStatus::Cancelled,
            true,
        ));
    }

    fn test_task_node(name: &str, timeout: Option<JsonValue>) -> TaskNode {
        TaskNode {
            name: name.to_string(),
            task_type: TaskType::Action,
            action: Some("core.echo".to_string()),
            input: serde_json::json!({}),
            permission_set_refs: None,
            trace_tag_template: None,
            worker_selector: None,
            worker_tolerations: None,
            worker_affinity: None,
            when: None,
            wait_for: None,
            with_items: None,
            iterate_cache: None,
            batch_size: None,
            concurrency: None,
            retry: None,
            timeout,
            transitions: Vec::new(),
            sub_tasks: None,
            inbound_tasks: HashSet::new(),
            join: None,
        }
    }

    #[test]
    fn test_resolve_workflow_task_timeout_no_timeout_is_none() {
        let task = test_task_node("no_timeout", None);
        let wf_ctx = WorkflowContext::new(serde_json::json!({}), HashMap::new());
        assert_eq!(
            ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).unwrap(),
            None
        );
    }

    #[test]
    fn test_resolve_workflow_task_timeout_literal_number() {
        let task = test_task_node("literal", Some(serde_json::json!(300)));
        let wf_ctx = WorkflowContext::new(serde_json::json!({}), HashMap::new());
        assert_eq!(
            ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).unwrap(),
            Some(300)
        );
    }

    #[test]
    fn test_resolve_workflow_task_timeout_literal_null_is_none() {
        let task = test_task_node("null_literal", Some(serde_json::json!(null)));
        let wf_ctx = WorkflowContext::new(serde_json::json!({}), HashMap::new());
        assert_eq!(
            ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).unwrap(),
            None
        );
    }

    #[test]
    fn test_resolve_workflow_task_timeout_template_to_number() {
        let task = test_task_node(
            "templated_number",
            Some(serde_json::json!(
                "{{ parameters.start_task_timeout_seconds }}"
            )),
        );
        let wf_ctx = WorkflowContext::new(
            serde_json::json!({ "start_task_timeout_seconds": 300 }),
            HashMap::new(),
        );
        assert_eq!(
            ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).unwrap(),
            Some(300)
        );
    }

    #[test]
    fn test_resolve_workflow_task_timeout_template_to_string_integer() {
        let task = test_task_node(
            "templated_string",
            Some(serde_json::json!(
                "{{ parameters.monitor_task_timeout_seconds }}"
            )),
        );
        let wf_ctx = WorkflowContext::new(
            serde_json::json!({ "monitor_task_timeout_seconds": "3900" }),
            HashMap::new(),
        );
        assert_eq!(
            ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).unwrap(),
            Some(3900)
        );
    }

    #[test]
    fn test_resolve_workflow_task_timeout_template_to_null_is_none() {
        let task = test_task_node(
            "templated_null",
            Some(serde_json::json!("{{ parameters.unset_timeout }}")),
        );
        let wf_ctx =
            WorkflowContext::new(serde_json::json!({ "unset_timeout": null }), HashMap::new());
        assert_eq!(
            ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).unwrap(),
            None
        );
    }

    #[test]
    fn test_resolve_workflow_task_timeout_rejects_non_integer() {
        let cases = [
            serde_json::json!(3.5),
            serde_json::json!(true),
            serde_json::json!({}),
            serde_json::json!("{{ parameters.not_a_number }}"),
        ];
        let wf_ctx =
            WorkflowContext::new(serde_json::json!({ "not_a_number": "abc" }), HashMap::new());
        for timeout in cases {
            let task = test_task_node("bad_timeout", Some(timeout));
            let result = ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx);
            assert!(
                result.is_err(),
                "expected non-integer timeout to fail; got {:?}",
                result
            );
        }
    }

    #[test]
    fn test_resolve_workflow_task_timeout_rejects_negative() {
        let task = test_task_node("negative", Some(serde_json::json!(-5)));
        let wf_ctx = WorkflowContext::new(serde_json::json!({}), HashMap::new());
        let error = ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).unwrap_err();
        assert!(
            error.to_string().contains("non-negative"),
            "unexpected error: {}",
            error
        );
    }

    #[test]
    fn test_resolve_workflow_task_timeout_rejects_template_to_negative() {
        let task = test_task_node(
            "templated_negative",
            Some(serde_json::json!("{{ parameters.negative_timeout }}")),
        );
        let wf_ctx = WorkflowContext::new(
            serde_json::json!({ "negative_timeout": -5 }),
            HashMap::new(),
        );
        assert!(ExecutionScheduler::resolve_workflow_task_timeout(&task, &wf_ctx).is_err());
    }
}
