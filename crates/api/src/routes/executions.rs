//! Execution management API routes
mod recorded;
pub(crate) mod recovery;

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    routing::get,
    Json, Router,
};
use chrono::Utc;
use serde_json::Value as JsonValue;
use sqlx::{Postgres, QueryBuilder};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
mod streams;

use attune_common::blob_store::ByteRange;
use attune_common::dashboard_spec::DashboardLauncher;
use attune_common::models::enums::ActionReferenceVisibility;
use attune_common::models::enums::ExecutionStatus;
use attune_common::models::enums::LogStreamBackend;
use attune_common::models::enums::RetentionPolicyType;
use attune_common::models::log_stream::{LogSegment, LogStream};
use attune_common::models::WorkflowTaskWaitTarget;
use attune_common::mq::{
    ExecutionCancelRequestedPayload, ExecutionRequestedPayload, MessageEnvelope, MessageType,
    Publisher,
};
use attune_common::observability::SharedGraphTransactionTrace;
use attune_common::repositories::{
    action::ActionRepository,
    artifact::{ArtifactRepository, ArtifactVersionRepository},
    dashboard::DashboardRepository,
    delegated_execution::DelegatedExecutionRepository,
    executable_snapshot::ExecutableSnapshotRepository,
    execution::{
        CreateExecutionInput, ExecutionRepository, ExecutionSearchFilters, ExecutionSearchResult,
        ExecutionWithRefs, UpdateExecutionInput,
    },
    log_stream::LogStreamRepository,
    maintenance::MaintenanceRepository,
    work_queue::{WorkQueueItemRepository, WorkQueueRepository},
    workflow::{WorkflowDefinitionRepository, WorkflowExecutionRepository},
    FindById, FindByRef, Update, WorkflowCacheIterationRepository, WorkflowTaskWaitRepository,
};
use attune_common::scheduling::{
    parse_worker_affinity, parse_worker_selector, parse_worker_tolerations,
};
use attune_common::secret_values::{
    prepare_secret_values, redacted_paths, ENTITY_EXECUTION_CONFIG, ENTITY_EXECUTION_RESULT,
};
use attune_common::trace_tag::manual_trace_tag;
use attune_common::workflow::{CancellationPolicy, WorkflowDefinition};

use crate::{
    auth::{
        jwt::{Claims, TokenType},
        middleware::{AuthenticatedUser, RequireAuth},
    },
    authz::{AuthorizationCheck, AuthorizationSnapshot},
    dto::{
        common::{PaginatedResponse, PaginationParams},
        execution::{
            CreateExecutionRequest, ExecutionDetailQueryParams, ExecutionQueryParams,
            ExecutionRescheduleResponse, ExecutionResponse, ExecutionSummary,
            WorkflowCacheIterationResponse, WorkflowTaskWaitResponse,
        },
        ApiResponse,
    },
    execution_log_streams::{AdmissionError, LimitExceeded},
    log_stream_wakeups::LogStreamSubscription,
    middleware::{ApiError, ApiResult},
    state::AppState,
};
use attune_common::rbac::{
    Action, AuthorizationContext, ExecutionScopeConstraint, Grant, GrantConstraints,
    OwnerConstraint, Resource,
};

const LOG_STREAM_DISCOVERY_RECONCILIATION_INTERVAL: Duration = Duration::from_secs(1);
const LOG_STREAM_RECONCILIATION_INTERVAL: Duration = Duration::from_secs(15);
// Shared-file appends bypass the database, so they need a tighter bounded stat/read cycle.
const SHARED_FILE_LOG_STREAM_RECONCILIATION_INTERVAL: Duration = Duration::from_secs(1);
const LOG_STREAM_TERMINAL_GRACE: Duration = Duration::from_secs(2);
const LOG_STREAM_READ_CHUNK_SIZE: usize = 1024 * 1024;

/// Create a new execution (manual execution)
///
/// This endpoint allows directly executing an action without a trigger or rule.
/// The execution is queued and will be picked up by the executor service.
#[utoipa::path(
    post,
    path = "/api/v1/executions/execute",
    tag = "executions",
    request_body = CreateExecutionRequest,
    responses(
        (status = 201, description = "Execution created and queued", body = ExecutionResponse),
        (status = 404, description = "Action not found"),
        (status = 400, description = "Invalid request"),
        (status = 403, description = "Caller cannot execute or cover the selected grants"),
        (status = 501, description = "Execution sponsorship or protected output services are not ready"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_execution(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Json(request): Json<CreateExecutionRequest>,
) -> ApiResult<impl IntoResponse> {
    admit_execution(state, user, request, None).await
}

pub(super) struct DashboardLaunchAdmission {
    pub dashboard: attune_common::models::Dashboard,
    pub card_id: String,
    pub launcher: DashboardLauncher,
}

pub(super) fn admit_execution(
    state: Arc<AppState>,
    user: AuthenticatedUser,
    request: CreateExecutionRequest,
    dashboard_launch: Option<DashboardLaunchAdmission>,
) -> futures::future::BoxFuture<
    'static,
    ApiResult<(StatusCode, Json<ApiResponse<ExecutionResponse>>)>,
> {
    Box::pin(admit_execution_inner(
        state,
        user,
        request,
        dashboard_launch,
    ))
}

async fn admit_execution_inner(
    state: Arc<AppState>,
    user: AuthenticatedUser,
    request: CreateExecutionRequest,
    dashboard_launch: Option<DashboardLaunchAdmission>,
) -> ApiResult<(StatusCode, Json<ApiResponse<ExecutionResponse>>)> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Err(ApiError::Forbidden(
            "Execution creation requires an access or execution credential".into(),
        ));
    }
    // Validate that the action exists
    let action = ActionRepository::find_by_ref(&state.db, &request.action_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Action '{}' not found", request.action_ref)))?;
    if !action.enabled || action.retired_at.is_some() {
        return Err(ApiError::BadRequest(format!(
            "Action '{}' is disabled",
            request.action_ref
        )));
    }

    let authz = state.authorization_service();
    let recorded_credential = user
        .claims
        .admitted_execution_credential()
        .map_err(|_| ApiError::Unauthorized("Invalid recorded execution credential".into()))?;
    // Interactive/ad-hoc delegation uses IAM. Recorded credentials are checked
    // inside creation's transaction and never flattened into human grants.
    let authz_snapshot = if recorded_credential.is_some() {
        None
    } else {
        authz.load_snapshot(&user).await?
    };

    // When the request is authenticated with an execution-scoped token (e.g.,
    // an MCP client invoked from inside a running execution), automatically
    // attribute the new execution as a child of the originating execution.
    // The execution_id is encoded in the JWT claims at token-mint time and
    // cannot be forged or overridden by the caller.
    let parent_from_token = if user.claims.token_type == TokenType::Execution {
        user.claims
            .metadata
            .as_ref()
            .and_then(|m| m.get("execution_id"))
            .and_then(|v| v.as_i64())
    } else {
        None
    };
    let parent_execution = if let Some(parent_id) = parent_from_token {
        ExecutionRepository::find_by_id(&state.db, parent_id).await?
    } else {
        None
    };
    if user.claims.token_type == TokenType::Execution {
        let parent = parent_execution
            .as_ref()
            .ok_or_else(|| ApiError::Unauthorized("Originating execution is unavailable".into()))?;
        if parent.status != ExecutionStatus::Running {
            return Err(ApiError::Forbidden(
                "Originating execution is not running".into(),
            ));
        }
    }

    // Preserve requester attribution separately from the recorded runtime
    // sponsor. An execution caller must have a real originating row.
    let executor_identity = match user.claims.token_type {
        TokenType::Access => user.identity_id().ok(),
        TokenType::Execution => parent_execution.as_ref().and_then(|p| p.executor),
        _ => None,
    };

    // Selection is server-owned. Keep code, contracts, parameters, and encrypted
    // values in one creation transaction; requests have no revision selector.
    let trace = SharedGraphTransactionTrace::new("api.execution_create");
    // The traced admission carries several repository futures. Keep its state
    // out of the caller's polling frame on the default service stack.
    let operation = Box::pin(async {
        let mut tx = state.db.begin().await?;
        trace.begun();
        trace.stage("selection_admission");
        attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx)
            .await?;
        if let Some(launch) = &dashboard_launch {
            let shown = &launch.dashboard;
            let current = DashboardRepository::find_by_id_for_share(&mut tx, shown.id)
                .await?
                .filter(|dashboard| dashboard.enabled)
                .ok_or_else(|| ApiError::NotFound("Dashboard is unavailable".into()))?;
            if current.revision != shown.revision || current.updated != shown.updated {
                return Err(ApiError::Conflict(
                    "Dashboard changed. Reload it before launching.".into(),
                ));
            }
        }
        trace.stage("authority");
        let recorded_authority = user.recorded_runtime_authority(&mut tx).await?;
        if let Some(authority) = &recorded_authority {
            attune_common::repositories::runtime_read::RuntimeReadRepository::require_untainted(
                &mut tx,
                authority.credential_binding().admission_id,
            )
            .await?;
        }
        let action = ActionRepository::find_by_refs_for_share(
            &mut tx,
            std::slice::from_ref(&request.action_ref),
        )
        .await?
        .into_iter()
        .find(|current| current.id == action.id && current.enabled)
        .ok_or_else(|| ApiError::Forbidden("Action changed or is no longer enabled".into()))?;
        if let Some(authority) = &recorded_authority {
            use attune_common::repositories::runtime_target::{
                ComponentTarget, RuntimeTarget, RuntimeTargetRepository,
            };
            let target = RuntimeTargetRepository::resolve(
                &mut tx,
                RuntimeTarget::Component(ComponentTarget::Action, action.id),
                authority.authority().owner.sponsor_identity_id,
            )
            .await?;
            if !target
                .as_ref()
                .is_some_and(|target| authority.allows_new_effect(target, Action::Execute))
            {
                return Err(ApiError::Forbidden(
                    "Originating execution cannot invoke this action".into(),
                ));
            }
            let parent = parent_execution
                .as_ref()
                .and_then(|parent| parent.executable_snapshot.as_ref())
                .ok_or_else(|| {
                    ApiError::Forbidden("Originating executable is unavailable".into())
                })?;
            attune_common::action_visibility::ensure_action_reference_allowed(
                &action,
                Some(&parent.executable.action.pack_ref),
                "execution",
                authority.authority().binding.action_ref(),
            )?;
        } else {
            let identity_id = user
                .identity_id()
                .map_err(|_| ApiError::Unauthorized("Invalid user identity".into()))?;
            let target =
                attune_common::repositories::runtime_target::RuntimeTargetRepository::resolve(
                    &mut tx,
                    attune_common::repositories::runtime_target::RuntimeTarget::Component(
                        attune_common::repositories::runtime_target::ComponentTarget::Action,
                        action.id,
                    ),
                    identity_id,
                )
                .await?
                .ok_or_else(|| ApiError::NotFound("Action is unavailable".into()))?;
            let context = target.context().clone();
            authz.authorize_with_snapshot(
                &user,
                authz_snapshot.as_ref(),
                AuthorizationCheck {
                    resource: Resource::Actions,
                    action: Action::Execute,
                    context,
                },
            )?;
        }
        if recorded_credential.is_some() {
            return Err(ApiError::NotImplemented("Recorded execution sponsorship is unavailable until coordinated consumer readiness".into()));
        }
        if state.config.security.encryption_key.is_none() {
            return Err(ApiError::NotImplemented(
                "Delegated execution output encryption is unavailable".into(),
            ));
        }
        trace.stage("snapshot_and_contract");
        let snapshot = if recorded_credential.is_some() {
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::resolve_current_snapshot(
            &mut tx, action.pack,
            attune_common::repositories::runtime_target::RuntimeTarget::Component(attune_common::repositories::runtime_target::ComponentTarget::Action, action.id),
            &attune_common::runtime_authority::InvocationBinding::Action { action_ref: action.r#ref.clone() },
        ).await?
        } else {
            ExecutableSnapshotRepository::resolve_for_action(&mut *tx, action.id).await?
        };
        let action = &snapshot.executable.action;
        let binding = if recorded_credential.is_some() {
            attune_common::repositories::schema_contract::SchemaContractRepository::materialize_action_pair(&mut tx, &snapshot).await?
        } else {
            attune_common::repositories::schema_contract::SchemaContractRepository::materialize_action(
            &mut tx, &snapshot,
        )
        .await?
        };
        let input_contract = attune_common::value_schema::CompiledContract::new(&binding.input)
            .map_err(|error| ApiError::BadRequest(format!("Invalid input contract: {error}")))?;
        if let Some(launch) = &dashboard_launch {
            launch
                .launcher
                .validate_inputs(&binding.input)
                .map_err(ApiError::UnprocessableEntity)?;
        }
        let permission_set_refs = request
            .permission_set_refs
            .clone()
            .unwrap_or_else(|| action.default_execution_permission_set_refs.clone());
        let recorded_parent = if let Some(parent) = parent_from_token {
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::is_recorded(&mut tx, parent)
            .await?
        } else {
            false
        };
        if let Some(parent) = &parent_execution {
            if recorded_parent && recorded_credential.is_none() {
                return Err(ApiError::Unauthorized(
                    "Originating execution requires its recorded credential".into(),
                ));
            }
            if !recorded_parent {
                let delegated = attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate(&mut tx,parent.id).await?;
                let claimed_action = user
                    .claims
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("action_ref"))
                    .and_then(serde_json::Value::as_str);
                let claimed_refs = user
                    .claims
                    .metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("permission_set_refs"))
                    .and_then(serde_json::Value::as_array)
                    .and_then(|refs| {
                        refs.iter()
                            .map(serde_json::Value::as_str)
                            .collect::<Option<std::collections::BTreeSet<_>>>()
                    });
                let selected_refs = parent
                    .permission_set_refs
                    .iter()
                    .map(String::as_str)
                    .collect::<std::collections::BTreeSet<_>>();
                if delegated.mode != "delegated"
                    || parent.executor != user.identity_id().ok()
                    || claimed_action != Some(parent.action_ref.as_str())
                    || selected_refs.is_empty()
                    || claimed_refs.as_ref() != Some(&selected_refs)
                {
                    return Err(ApiError::Unauthorized(
                        "Originating execution credential does not match its source".into(),
                    ));
                }
                attune_common::repositories::execution_admission::ExecutionAdmissionRepository::validate_legacy_origin(&mut tx, parent.id, user.identity_id().map_err(|_| ApiError::Unauthorized("Invalid originating identity".into()))?, claimed_action.ok_or_else(|| ApiError::Unauthorized("Missing originating action".into()))?, &selected_refs.iter().map(|reference| (*reference).to_string()).collect::<Vec<_>>()).await?;
            }
        }
        trace.stage("execution_admission");
        let admission = if recorded_parent {
            use attune_common::{
                repositories::execution_admission::ExecutionAdmissionRepository,
                runtime_authority::{HumanAttribution, InvocationBinding, RequestAttribution},
            };
            let attribution = match parent_from_token {
                Some(execution_id) => RequestAttribution::ParentExecution { execution_id },
                None => RequestAttribution::Human {
                    actor: HumanAttribution {
                        identity_id: user
                            .identity_id()
                            .map_err(|_| ApiError::Unauthorized("Invalid requester".into()))?,
                        login: user.login().into(),
                    },
                },
            };
            Some(
                ExecutionAdmissionRepository::select(
                    &mut tx,
                    action.pack,
                    InvocationBinding::Action {
                        action_ref: action.r#ref.clone(),
                    },
                    &snapshot,
                    &permission_set_refs,
                    attribution,
                    attune_common::repositories::runtime_target::RuntimeTarget::Component(
                        attune_common::repositories::runtime_target::ComponentTarget::Action,
                        action.id,
                    ),
                )
                .await?,
            )
        } else {
            None
        };
        if admission.is_none()
            && !permission_set_refs.is_empty()
            && !authz
                .can_delegate_permission_sets_on(&mut tx, &user, &permission_set_refs)
                .await?
        {
            return Err(ApiError::Forbidden(
                "Cannot execute action with permission sets beyond current access".to_string(),
            ));
        }

        trace.stage("request_validation");
        if let Some(worker_selector) = &request.worker_selector {
            parse_worker_selector(worker_selector)
                .map_err(|e| ApiError::BadRequest(format!("Invalid worker_selector: {e}")))?;
        }
        if let Some(worker_tolerations) = &request.worker_tolerations {
            parse_worker_tolerations(worker_tolerations)
                .map_err(|e| ApiError::BadRequest(format!("Invalid worker_tolerations: {e}")))?;
        }
        if let Some(worker_affinity) = &request.worker_affinity {
            parse_worker_affinity(worker_affinity)
                .map_err(|e| ApiError::BadRequest(format!("Invalid worker_affinity: {e}")))?;
        }
        request.validate_environment()?;
        if let Some(limit) = request.artifact_retention_limit {
            if limit <= 0 {
                return Err(ApiError::BadRequest(
                    "artifact_retention_limit must be greater than zero".to_string(),
                ));
            }
        }

        if let Some(timeout) = request.timeout_seconds {
            if timeout <= 0 {
                return Err(ApiError::BadRequest(
                    "timeout_seconds must be greater than zero".to_string(),
                ));
            }
        }

        // Snapshot the resolved execution timeout: explicit request override ->
        // action default -> app-level default_execution_timeout_seconds.
        let timeout_seconds = Some(
            request
                .timeout_seconds
                .or(action.timeout_seconds)
                .unwrap_or(state.config.default_execution_timeout_seconds as i32),
        );
        let inherited_trace_tag = parent_execution
            .as_ref()
            .and_then(|parent| parent.trace_tag.clone());
        let manual_trace_fallback = if inherited_trace_tag.is_none()
            && user.claims.token_type == TokenType::Access
        {
            Some(
                manual_trace_tag(user.login(), Utc::now().timestamp_millis()).map_err(|e| {
                    ApiError::InternalServerError(format!("Failed to build manual trace tag: {e}"))
                })?,
            )
        } else {
            None
        };

        let artifact_retention_policy = request
            .artifact_retention_policy
            .or(action.artifact_retention_policy)
            .or(Some(RetentionPolicyType::Versions));
        let artifact_retention_limit = request
            .artifact_retention_limit
            .or(action.artifact_retention_limit)
            .or(Some(5));

        // Create execution input
        let execution_input = CreateExecutionInput {
            action: Some(action.id),
            action_ref: action.r#ref.clone(),
            // Input permits require an admitted row. Keep this provisional row
            // credential-bound but value-free until rendering finishes in this tx.
            config: None,
            env_vars: request.env_vars.as_ref().map(|env_vars| {
                serde_json::to_value(env_vars).expect("string environment map must serialize")
            }),
            parent: parent_from_token,
            enforcement: None,
            executor: executor_identity,
            permission_set_refs,
            artifact_retention_policy,
            artifact_retention_limit,
            worker_selector: request.worker_selector.clone(),
            worker_tolerations: request.worker_tolerations.clone(),
            worker_affinity: request.worker_affinity.clone(),
            worker: None,
            status: ExecutionStatus::Requested,
            trace_tag: inherited_trace_tag.or(manual_trace_fallback),
            timeout_seconds,
            result: None,
            workflow_task: None, // Non-workflow execution
        };

        // Insert into database
        trace.stage("execution_creation");
        let mut created_execution =
            ExecutionRepository::create_pinned(&mut *tx, execution_input, &snapshot).await?;
        let mut initial_admission = None;
        if let Some(admission) = &admission {
            let record = admission
                .attach(
                    &mut tx,
                    attune_common::repositories::runtime_authority::RuntimeOwner::Execution(
                        created_execution.id,
                    ),
                )
                .await?;
            initial_admission = Some(record.id);
            if let Some(parent) = parent_from_token {
                attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::copy(&mut tx, "execution", parent, "execution", created_execution.id).await?;
                attune_common::repositories::rule_authority::RuleAuthorityRepository::copy_execution(
                &mut tx,
                parent,
                created_execution.id,
            )
            .await?;
            } else if user.claims.token_type == TokenType::Access {
                attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::capture_human(&mut tx, "execution", created_execution.id, executor_identity.ok_or_else(|| ApiError::Unauthorized("Input requester unavailable".into()))?).await?;
            }
        }
        attune_common::repositories::schema_contract::SchemaContractRepository::attach(
            &mut tx,
            attune_common::repositories::schema_contract::BindingOwner::Execution,
            created_execution.id,
            &binding,
        )
        .await?;
        if admission.is_none() {
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::select(
                &mut tx,
                created_execution.id,
                parent_from_token,
            )
            .await?;
        }
        trace.stage("input_materialization");
        let supplied = request
            .parameters
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        let defaults = input_contract.apply_defaults(&supplied).map_err(|error| {
            ApiError::BadRequest(format!("Invalid execution parameters: {error}"))
        })?;
        let (config, declared_sources) = if admission.is_some() {
            attune_common::repositories::declared_input_materialization::DeclaredInputMaterializationRepository::action_defaults(
            &mut tx, created_execution.id, &supplied, defaults, state.config.security.encryption_key.as_deref(),
        ).await?
        } else {
            (defaults, Vec::new())
        };
        input_contract.validate(&config).map_err(|error| {
            ApiError::BadRequest(format!("Invalid execution parameters: {error}"))
        })?;
        attune_common::secret_values::validate_contract_secret_destination_paths(
            &config,
            &input_contract,
            &declared_sources
                .iter()
                .map(|source| source.path.clone())
                .collect::<Vec<_>>(),
        )?;
        let (redacted, inputs) = attune_common::secret_values::merge_contract_secret_redactions(
            config,
            &declared_sources,
            &input_contract,
        )?;
        let prepared_secrets = if inputs.is_empty() {
            Vec::new()
        } else {
            prepare_secret_values(
                inputs,
                state
                    .config
                    .security
                    .encryption_key
                    .as_deref()
                    .ok_or_else(|| {
                        ApiError::InternalServerError(
                            "Execution input encryption is unavailable".into(),
                        )
                    })?,
            )?
        };
        let config = (!redacted.is_null()
            && !redacted.as_object().is_some_and(|value| value.is_empty()))
        .then_some(redacted);
        // All source/target/receipt/schema fences remain held. No supplied string
        // has been evaluated as a declaration, and no plaintext row was committed.
        created_execution = ExecutionRepository::initialize_config_with_conn(
            &mut tx,
            created_execution.id,
            initial_admission,
            &snapshot,
            config,
            &prepared_secrets,
        )
        .await?;
        let input_receipts = if admission.is_some() {
            attune_common::repositories::declared_input_materialization::DeclaredInputMaterializationRepository::seal_execution_inputs(
            &mut tx, created_execution.id,
            state.config.security.encryption_key.as_deref().ok_or_else(|| ApiError::InternalServerError("Accepted input receipt encryption is unavailable".into()))?,
        ).await?
        } else {
            Vec::new()
        };
        trace.stage("final_freshness");
        if let Some(authority) = &recorded_authority {
            authority.ensure_fresh_on(&mut tx).await?;
        }
        if let Some(admission) = &admission {
            admission.ensure_fresh_on(&mut tx).await?;
        }
        for receipt in &input_receipts {
            receipt.ensure_fresh_on(&mut tx).await?;
        }
        if let Some(launch) = &dashboard_launch {
            use attune_common::audit::{
                event_type::execution::DASHBOARD_LAUNCH_ADMITTED, AuditCategory, AuditEventBuilder,
                AuditOutcome, AuditRepository,
            };
            let mut event = AuditEventBuilder::new(
                AuditCategory::Execution,
                DASHBOARD_LAUNCH_ADMITTED,
                AuditOutcome::Success,
            )
            .resource("executions")
            .resource_id(created_execution.id)
            .resource_ref(created_execution.action_ref.clone())
            .actor_login(user.login())
            .actor_token_type("access")
            .with_details(serde_json::json!({
                "dashboard": {
                    "id": launch.dashboard.id,
                    "revision": launch.dashboard.revision,
                    "card_id": launch.card_id,
                },
            }));
            if let Some(identity) = executor_identity {
                event = event.actor_identity(identity);
            }
            AuditRepository::insert(&mut *tx, event.build()).await?;
        }
        use attune_common::audit::{
            event_type::execution::REQUESTED, AuditCategory, AuditEventBuilder, AuditOutcome,
            AuditRepository,
        };
        let mut request_audit =
            AuditEventBuilder::new(AuditCategory::Execution, REQUESTED, AuditOutcome::Success)
                .resource("executions")
                .resource_id(created_execution.id)
                .resource_ref(created_execution.action_ref.clone())
                .actor_login(user.login())
                .actor_token_type(format!("{:?}", user.claims.token_type).to_lowercase())
                .with_details(serde_json::json!({
                    "action_ref": created_execution.action_ref,
                    "action_id": action.id,
                    "parent_execution_id": parent_from_token,
                    "executor_identity": executor_identity,
                }));
        if let Ok(id) = user.identity_id() {
            request_audit = request_audit.actor_identity(id);
        }
        // Manual workflow roots can later prove their source even if a queue
        // dispatch record has aged out independently of its own execution.
        let request_audit =
            if action.workflow_def.is_some() && user.claims.token_type == TokenType::Access {
                AuditRepository::insert(&mut *tx, request_audit.build()).await?;
                None
            } else {
                Some(request_audit.build())
            };
        trace.stage("commit");
        tx.commit().await?;
        trace.committed();
        for receipt in &input_receipts {
            receipt.ensure_fresh()?;
        }
        if let Some(authority) = &recorded_authority {
            authority.effect_fence().ensure_fresh()?;
        }
        if let Some(admission) = &admission {
            admission.effect_fence().ensure_fresh()?;
        }

        // Publish ExecutionRequested message to queue
        let payload = ExecutionRequestedPayload {
            execution_id: created_execution.id,
            action_id: Some(action.id),
            action_ref: action.r#ref.clone(),
            parent_id: parent_from_token,
            enforcement_id: None,
            config: created_execution.config.clone(),
            release_id: created_execution.pack_release,
            release_digest: created_execution.pack_release_digest.clone(),
        };

        let message = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
            .with_source("api-service")
            .with_correlation_id(uuid::Uuid::new_v4());

        let published = if let Some(publisher) = state.get_publisher().await {
            match publisher.publish_envelope(&message).await {
                Ok(()) => true,
                Err(error) if dashboard_launch.is_some() => {
                    tracing::warn!(execution_id = created_execution.id, %error,
                        "Could not confirm dispatch for admitted dashboard launch");
                    false
                }
                Err(error) => {
                    return Err(ApiError::InternalServerError(format!(
                        "Failed to publish message: {}",
                        error
                    )))
                }
            }
        } else {
            false
        };

        let mut response = ExecutionResponse::from(created_execution);
        response.schema_binding = Some(
            serde_json::json!({"input_digest":binding.input.semantic_digest().map_err(|_| ApiError::InternalServerError("Invalid execution rendering contract".into()))?,"input":binding.input,"output":binding.output,"output_policy":binding.output_policy,"output_format":binding.output_format}),
        );

        if let Some(event) = request_audit {
            state.audit_emitter.emit(event);
        }

        for receipt in &input_receipts {
            receipt.ensure_fresh()?;
        }
        if let Some(authority) = &recorded_authority {
            authority.effect_fence().ensure_fresh()?;
        }
        if let Some(admission) = &admission {
            admission.effect_fence().ensure_fresh()?;
        }
        let response = if dashboard_launch.is_some() && !published {
            ApiResponse::with_message(
                response,
                "Queue dispatch is unconfirmed. Check the execution status before trying again.",
            )
        } else {
            ApiResponse::new(response)
        };
        Ok((StatusCode::CREATED, Json(response)))
    });
    let result: ApiResult<_> = trace.observe(operation).await;
    trace.operation_result(match &result {
        Ok(_) => "success",
        Err(error) if error.status_code().is_client_error() => "rejected",
        Err(_) => "error",
    });
    result
}

/// List all executions with pagination and optional filters
#[utoipa::path(
    get,
    path = "/api/v1/executions",
    tag = "executions",
    params(ExecutionQueryParams),
    responses(
        (status = 200, description = "List of executions", body = PaginatedResponse<ExecutionSummary>),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_executions(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Query(query): Query<ExecutionQueryParams>,
) -> ApiResult<impl IntoResponse> {
    let request_started = Instant::now();

    // Load identity attributes + effective grants once and reuse them for
    // both the collection-access check and the visibility-scoped search
    // below, instead of fetching them separately for each.
    let authz_snapshot = if recorded::active(&user)? {
        None
    } else {
        state.authorization_service().load_snapshot(&user).await?
    };
    authorize_execution_collection_access(&user, authz_snapshot.as_ref(), Action::Read).await?;

    let filters = ExecutionSearchFilters {
        status: query.status,
        action_ref: query.action_ref.clone(),
        pack_name: query.pack_name.clone(),
        rule_ref: query.rule_ref.clone(),
        trigger_ref: query.trigger_ref.clone(),
        trace_tag: query.trace_tag.clone(),
        executor: query.executor,
        result_contains: query.result_contains.clone(),
        enforcement: query.enforcement,
        parent: query.parent,
        top_level_only: query.top_level_only == Some(true),
        include_total: query.include_total == Some(true),
        limit: query.limit(),
        offset: query.offset(),
    };
    let pagination_params = PaginationParams {
        page: query.page,
        page_size: query.per_page,
    };
    let result = search_authorized_executions(
        &state,
        &user,
        authz_snapshot.as_ref(),
        &filters,
        Action::Read,
    )
    .await?;
    let items: Vec<ExecutionSummary> = result
        .rows
        .into_iter()
        .map(ExecutionSummary::from)
        .collect();
    let response = if let Some(total) = result.total {
        PaginatedResponse::new(items, &pagination_params, total)
    } else {
        PaginatedResponse::without_totals(items, &pagination_params, result.has_next)
    };

    let elapsed = request_started.elapsed();
    if elapsed > Duration::from_millis(1500) {
        tracing::warn!(
            elapsed_ms = elapsed.as_millis(),
            include_total = query.include_total.unwrap_or(false),
            page = query.page,
            per_page = query.per_page,
            constrained = true,
            "slow list_executions request"
        );
    }

    Ok((StatusCode::OK, Json(response)))
}

fn grants_include_execution_action(grants: &[Grant], action: Action) -> bool {
    grants
        .iter()
        .any(|grant| grant.resource == Resource::Executions && grant.actions.contains(&action))
}

fn has_unconstrained_execution_access(grants: &[Grant], action: Action) -> bool {
    grants.iter().any(|grant| {
        grant.resource == Resource::Executions
            && grant.actions.contains(&action)
            && grant.constraints.is_none()
    })
}

async fn authorize_execution_collection_access(
    user: &AuthenticatedUser,
    snapshot: Option<&AuthorizationSnapshot>,
    action: Action,
) -> Result<(), ApiError> {
    if recorded::active(user)? {
        return Ok(());
    }
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Ok(());
    }

    let Some(snapshot) = snapshot else {
        return Err(ApiError::Unauthorized(
            "Invalid authentication subject in token".to_string(),
        ));
    };

    if matches!(action, Action::Read) && user.claims.token_type == TokenType::Access {
        return Ok(());
    }

    if grants_include_execution_action(&snapshot.grants, action) {
        return Ok(());
    }

    Err(ApiError::Forbidden(format!(
        "Insufficient permissions: executions:{}",
        match action {
            Action::Read => "read",
            Action::Create => "create",
            Action::Install => "install",
            Action::Configure => "configure",
            Action::Update => "update",
            Action::Delete => "delete",
            Action::Execute => "execute",
            Action::Cancel => "cancel",
            Action::Recover => "recover",
            Action::Respond => "respond",
            Action::Manage => "manage",
            Action::Decrypt => "decrypt",
            Action::Use => "use",
        }
    )))
}

#[derive(Debug, Clone)]
struct ExecutionVisibilityGrant {
    managing_pack_id: Option<i64>,
    pack_refs: Option<Vec<String>>,
    refs: Option<Vec<String>>,
    ids: Option<Vec<i64>>,
    owner: Option<OwnerConstraint>,
    execution_scope: Option<ExecutionScopeConstraint>,
}

#[derive(Debug, sqlx::FromRow)]
struct ExecutionStatusCountRow {
    status: ExecutionStatus,
    count: i64,
}

fn execution_ref_filter_like_pattern(filter: &str) -> Option<String> {
    if !filter.contains('*') {
        return None;
    }

    let mut pattern = String::with_capacity(filter.len());
    for ch in filter.chars() {
        match ch {
            '*' => pattern.push('%'),
            '\\' => pattern.push_str(r"\\"),
            '%' => pattern.push_str(r"\%"),
            '_' => pattern.push_str(r"\_"),
            ch => pattern.push(ch),
        }
    }

    Some(pattern)
}

fn execution_grant_constraints_supported(constraints: &GrantConstraints) -> bool {
    constraints.pack_owner.is_none()
        && constraints.pack_state.is_none()
        && constraints.owner_types.is_none()
        && constraints.owner_refs.is_none()
        && constraints.visibility.is_none()
        && constraints.encrypted.is_none()
}

fn grant_attributes_match(
    constraints: &GrantConstraints,
    identity_attributes: &HashMap<String, serde_json::Value>,
) -> bool {
    let Some(expected) = &constraints.attributes else {
        return true;
    };
    expected
        .iter()
        .all(|(key, value)| identity_attributes.get(key) == Some(value))
}

fn collect_execution_visibility_grants(
    grants: &[Grant],
    action: Action,
    identity_attributes: &HashMap<String, serde_json::Value>,
) -> Vec<ExecutionVisibilityGrant> {
    grants
        .iter()
        .filter(|grant| grant.resource == Resource::Executions && grant.actions.contains(&action))
        .filter_map(|grant| {
            let Some(constraints) = &grant.constraints else {
                return Some(ExecutionVisibilityGrant {
                    managing_pack_id: None,
                    pack_refs: None,
                    refs: None,
                    ids: None,
                    owner: None,
                    execution_scope: None,
                });
            };

            if !execution_grant_constraints_supported(constraints)
                || !grant_attributes_match(constraints, identity_attributes)
            {
                return None;
            }

            Some(ExecutionVisibilityGrant {
                managing_pack_id: constraints.managing_pack_id,
                pack_refs: constraints.pack_refs.clone(),
                refs: constraints.refs.clone(),
                ids: constraints.ids.clone(),
                owner: constraints.owner,
                execution_scope: constraints.execution_scope,
            })
        })
        .collect()
}

fn push_root_visibility_predicate(
    qb: &mut QueryBuilder<'_, Postgres>,
    grants: &[ExecutionVisibilityGrant],
    identity_id: i64,
    include_public_actions: bool,
) {
    qb.push("(");
    let mut has_clause = false;

    for grant in grants {
        if has_clause {
            qb.push(" OR ");
        }
        has_clause = true;
        qb.push("(TRUE");

        if let Some(pack) = grant.managing_pack_id {
            qb.push(" AND ")
                .push(attune_common::repositories::iam_ownership::execution_pack(
                    "root",
                ))
                .push(" = ")
                .push_bind(pack);
        }

        if let Some(pack_refs) = &grant.pack_refs {
            if pack_refs.is_empty() {
                qb.push(" AND FALSE");
            } else {
                qb.push(" AND split_part(root.action_ref, '.', 1) = ANY(");
                qb.push_bind(pack_refs.clone());
                qb.push(")");
            }
        }
        if let Some(refs) = &grant.refs {
            if refs.is_empty() {
                qb.push(" AND FALSE");
            } else {
                qb.push(" AND root.action_ref = ANY(");
                qb.push_bind(refs.clone());
                qb.push(")");
            }
        }
        if let Some(ids) = &grant.ids {
            if ids.is_empty() {
                qb.push(" AND FALSE");
            } else {
                qb.push(" AND root.id = ANY(");
                qb.push_bind(ids.clone());
                qb.push(")");
            }
        }

        if let Some(owner) = grant.owner {
            match owner {
                OwnerConstraint::SelfOnly => {
                    qb.push(" AND root.executor = ");
                    qb.push_bind(identity_id);
                }
                OwnerConstraint::Any => {}
                OwnerConstraint::None => {
                    qb.push(" AND root.executor IS NULL");
                }
            }
        }

        if matches!(
            grant.execution_scope,
            Some(ExecutionScopeConstraint::SelfOnly | ExecutionScopeConstraint::Descendants)
        ) {
            qb.push(" AND root.executor = ");
            qb.push_bind(identity_id);
        }

        qb.push(")");
    }

    if include_public_actions {
        if has_clause {
            qb.push(" OR ");
        }
        has_clause = true;
        qb.push(
            "EXISTS (\
                SELECT 1 \
                FROM action a \
                WHERE a.ref = root.action_ref \
                  AND a.reference_visibility = ",
        );
        qb.push_bind(ActionReferenceVisibility::Public);
        qb.push(")");
    }

    if !has_clause {
        qb.push("FALSE");
    }

    qb.push(")");
}

fn append_execution_search_filters(
    qb: &mut QueryBuilder<'_, Postgres>,
    filters: &ExecutionSearchFilters,
) {
    let mut has_where = false;
    macro_rules! push_condition {
        ($sql:expr, $value:expr) => {{
            if !has_where {
                qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
            }
            qb.push($sql);
            qb.push_bind($value);
        }};
    }

    macro_rules! push_like_condition {
        ($sql:expr, $value:expr) => {{
            if !has_where {
                qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
            }
            qb.push($sql);
            qb.push_bind($value);
            qb.push(r" ESCAPE '\'");
        }};
    }

    macro_rules! push_raw_condition {
        ($sql:expr) => {{
            if !has_where {
                qb.push(" WHERE ");
                has_where = true;
            } else {
                qb.push(" AND ");
            }
            qb.push($sql);
        }};
    }

    if let Some(status) = &filters.status {
        push_condition!("e.status = ", *status);
    }
    if let Some(action_ref) = &filters.action_ref {
        if let Some(pattern) = execution_ref_filter_like_pattern(action_ref) {
            push_like_condition!("e.action_ref LIKE ", pattern);
        } else {
            push_condition!("e.action_ref = ", action_ref.clone());
        }
    }
    if let Some(pack_name) = &filters.pack_name {
        push_condition!("split_part(e.action_ref, '.', 1) = ", pack_name.clone());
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
        if let Some(pattern) = execution_ref_filter_like_pattern(rule_ref) {
            push_like_condition!("enf.rule_ref LIKE ", pattern);
        } else {
            push_condition!("enf.rule_ref = ", rule_ref.clone());
        }
    }
    if let Some(trigger_ref) = &filters.trigger_ref {
        if let Some(pattern) = execution_ref_filter_like_pattern(trigger_ref) {
            push_like_condition!("enf.trigger_ref LIKE ", pattern);
        } else {
            push_condition!("enf.trigger_ref = ", trigger_ref.clone());
        }
    }
    if let Some(trace_tag) = &filters.trace_tag {
        push_condition!("e.trace_tag = ", trace_tag.clone());
    }
    if let Some(search) = &filters.result_contains {
        push_condition!(
            "LOWER(e.result::text) LIKE ",
            format!("%{}%", search.to_lowercase())
        );
    }

    // Keep `has_where` as a true state variable for macros without unused-assignment warnings.
    let _ = has_where;
}

async fn search_authorized_executions(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    snapshot: Option<&AuthorizationSnapshot>,
    filters: &ExecutionSearchFilters,
    action: Action,
) -> Result<ExecutionSearchResult, ApiError> {
    if recorded::active(user)? {
        return recorded::search(state, user, filters, action).await;
    }
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return ExecutionRepository::search(&state.db, filters)
            .await
            .map_err(Into::into);
    }

    let Some(snapshot) = snapshot else {
        return Err(ApiError::Unauthorized(
            "Invalid authentication subject in token".to_string(),
        ));
    };
    let identity_id = snapshot.identity_id;
    let identity_attributes = &snapshot.identity_attributes;
    let grants = &snapshot.grants;
    let include_public_actions =
        user.claims.token_type == TokenType::Access && matches!(action, Action::Read);

    if has_unconstrained_execution_access(grants, action) {
        return ExecutionRepository::search(&state.db, filters)
            .await
            .map_err(Into::into);
    }

    let visibility_grants =
        collect_execution_visibility_grants(grants, action, identity_attributes);
    if visibility_grants.is_empty() && !include_public_actions {
        return Ok(ExecutionSearchResult {
            rows: Vec::new(),
            total: if filters.include_total { Some(0) } else { None },
            has_next: false,
        });
    }

    let prefixed_select = attune_common::repositories::execution::SELECT_COLUMNS
        .split(", ")
        .map(|col| format!("e.{col}"))
        .collect::<Vec<_>>()
        .join(", ");
    let select_clause =
        format!("{prefixed_select}, enf.rule_ref AS rule_ref, enf.trigger_ref AS trigger_ref");

    let cte_prefix = "WITH RECURSIVE visible_roots AS (\
            SELECT root.id \
            FROM execution root \
            WHERE root.parent IS NULL AND ";
    let cte_suffix = "), visible_execs AS (\
            SELECT id FROM visible_roots \
            UNION ALL \
            SELECT child.id FROM execution child \
            INNER JOIN visible_execs visible ON child.parent = visible.id\
        ) ";

    let mut data_qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(cte_prefix);
    push_root_visibility_predicate(
        &mut data_qb,
        &visibility_grants,
        identity_id,
        include_public_actions,
    );
    data_qb.push(cte_suffix);
    data_qb.push(format!(
        "SELECT {select_clause} \
         FROM execution e \
         INNER JOIN visible_execs ve ON ve.id = e.id \
         LEFT JOIN enforcement enf ON e.enforcement = enf.id"
    ));
    append_execution_search_filters(&mut data_qb, filters);
    data_qb.push(" ORDER BY e.created DESC");
    data_qb.push(" LIMIT ");
    let query_limit = if filters.include_total {
        filters.limit
    } else {
        filters.limit.saturating_add(1)
    };
    data_qb.push_bind(query_limit as i64);
    data_qb.push(" OFFSET ");
    data_qb.push_bind(filters.offset as i64);
    let mut rows: Vec<ExecutionWithRefs> = data_qb.build_query_as().fetch_all(&state.db).await?;

    let total = if filters.include_total {
        let mut count_qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(cte_prefix);
        push_root_visibility_predicate(
            &mut count_qb,
            &visibility_grants,
            identity_id,
            include_public_actions,
        );
        count_qb.push(cte_suffix);
        count_qb.push(
            "SELECT COUNT(*) AS total \
             FROM execution e \
             INNER JOIN visible_execs ve ON ve.id = e.id \
             LEFT JOIN enforcement enf ON e.enforcement = enf.id",
        );
        append_execution_search_filters(&mut count_qb, filters);
        let (total,) = count_qb
            .build_query_as::<(i64,)>()
            .fetch_one(&state.db)
            .await?;
        Some(total.max(0) as u64)
    } else {
        None
    };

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

async fn load_authorized_execution_status_counts(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    snapshot: Option<&AuthorizationSnapshot>,
) -> Result<Vec<ExecutionStatusCountRow>, ApiError> {
    if recorded::active(user)? {
        return recorded::status_counts(state, user).await;
    }
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return sqlx::query_as::<_, ExecutionStatusCountRow>(
            "SELECT status, COUNT(*)::BIGINT AS count FROM execution GROUP BY status",
        )
        .fetch_all(&state.db)
        .await
        .map_err(Into::into);
    }

    let Some(snapshot) = snapshot else {
        return Err(ApiError::Unauthorized(
            "Invalid authentication subject in token".to_string(),
        ));
    };
    let identity_id = snapshot.identity_id;
    let identity_attributes = &snapshot.identity_attributes;
    let grants = &snapshot.grants;
    let include_public_actions = user.claims.token_type == TokenType::Access;

    if has_unconstrained_execution_access(grants, Action::Read) {
        return sqlx::query_as::<_, ExecutionStatusCountRow>(
            "SELECT status, COUNT(*)::BIGINT AS count FROM execution GROUP BY status",
        )
        .fetch_all(&state.db)
        .await
        .map_err(Into::into);
    }

    let visibility_grants =
        collect_execution_visibility_grants(grants, Action::Read, identity_attributes);
    if visibility_grants.is_empty() && !include_public_actions {
        return Ok(Vec::new());
    }

    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(
        "WITH RECURSIVE visible_roots AS (\
            SELECT root.id \
            FROM execution root \
            WHERE root.parent IS NULL AND ",
    );
    push_root_visibility_predicate(
        &mut qb,
        &visibility_grants,
        identity_id,
        include_public_actions,
    );
    qb.push(
        "), visible_execs AS (\
            SELECT id FROM visible_roots \
            UNION ALL \
            SELECT child.id FROM execution child \
            INNER JOIN visible_execs visible ON child.parent = visible.id\
        ) \
        SELECT e.status, COUNT(*)::BIGINT AS count \
        FROM execution e \
        INNER JOIN visible_execs ve ON ve.id = e.id \
        GROUP BY e.status",
    );

    qb.build_query_as::<ExecutionStatusCountRow>()
        .fetch_all(&state.db)
        .await
        .map_err(Into::into)
}

/// Get a single execution by ID
#[utoipa::path(
    get,
    path = "/api/v1/executions/{id}",
    tag = "executions",
    params(
        ("id" = i64, Path, description = "Execution ID"),
        ExecutionDetailQueryParams
    ),
    responses(
        (status = 200, description = "Execution details", body = inline(ApiResponse<ExecutionResponse>)),
        (status = 404, description = "Execution not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_execution(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
    Query(query): Query<ExecutionDetailQueryParams>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        return recorded::detail(&state, &user, id, query.include_secret_values).await;
    }
    let execution = ExecutionRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?;
    // Load identity attributes + effective grants once, and memoize the
    // (potentially recursive) visibility-anchor and ancestor-chain lookups,
    // so that the Read and conditional Decrypt authorization checks below
    // share all of them instead of each independently reloading
    // identity/grants and recomputing the anchor/ancestor chain.
    let authz_snapshot = state.authorization_service().load_snapshot(&user).await?;
    let mut visibility_cache = ExecutionVisibilityCache::default();

    authorize_execution_access(
        &state,
        &user,
        &execution,
        Action::Read,
        authz_snapshot.as_ref(),
        &mut visibility_cache,
    )
    .await?;

    let reveal_paths = if query.include_secret_values {
        authorize_execution_access(
            &state,
            &user,
            &execution,
            Action::Decrypt,
            authz_snapshot.as_ref(),
            &mut visibility_cache,
        )
        .await?;
        redacted_paths(&execution.config.clone().unwrap_or(serde_json::Value::Null))
    } else {
        Vec::new()
    };

    let mut response = ExecutionResponse::from(execution.clone());
    response.log_delivery = Some(
        attune_common::repositories::log_delivery::LogDeliveryRepository::availability(
            &mut *state.db.acquire().await?,
            &execution,
        )
        .await?,
    );
    if let Some(binding) =
        attune_common::repositories::schema_contract::SchemaContractRepository::find(
            &mut *state.db.acquire().await?,
            attune_common::repositories::schema_contract::BindingOwner::Execution,
            execution.id,
        )
        .await?
    {
        binding.validate()?;
        response.schema_binding = Some(
            serde_json::json!({"input_digest":binding.input.semantic_digest().map_err(|_| ApiError::InternalServerError("Invalid execution rendering contract".into()))?,"input":binding.input,"output":binding.output,"output_policy":binding.output_policy,"output_format":binding.output_format}),
        );
    }
    if query.include_secret_values {
        response.config = crate::secret_disclosure::reveal_authorized(
            &state,
            &user,
            response.config,
            ENTITY_EXECUTION_CONFIG,
            execution.id,
        )
        .await?;
        response.result = crate::secret_disclosure::reveal_authorized(
            &state,
            &user,
            response.result,
            ENTITY_EXECUTION_RESULT,
            execution.id,
        )
        .await?;
        response.revealed_output_channels =
            reveal_output_channels(&state, &user, &execution).await?;
        emit_execution_secret_disclosure_audit(&state, &user, &execution, reveal_paths);
    }

    let response = ApiResponse::new(response);

    Ok((
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(response),
    )
        .into_response())
}

/// Restore original channel bodies into a separate response projection.
async fn reveal_output_channels(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    execution: &attune_common::models::Execution,
) -> ApiResult<Option<JsonValue>> {
    let Some(result) = execution.result.as_ref() else {
        return Ok(None);
    };
    let channels =
        attune_common::output_classification::output_channel_projections(result, execution.id)
            .map_err(|_| ApiError::InternalServerError("Invalid stored output channels".into()))?;
    if channels.is_empty() {
        return Ok(None);
    }
    let slots = channels
        .keys()
        .map(|channel| {
            (
                channel.as_str().to_string(),
                attune_common::secret_values::redaction_marker(),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    let value = crate::secret_disclosure::reveal_authorized(
        state,
        user,
        Some(JsonValue::Object(slots)),
        attune_common::output_classification::ENTITY_EXECUTION_OUTPUT_CHANNEL,
        execution.id,
    )
    .await?;
    Ok(value.map(|mut value| {
        if let Some(slots) = value.as_object_mut() {
            slots.retain(|_, value| !attune_common::secret_values::is_redaction_marker(value));
        }
        value
    }))
}

/// List safe workflow cache iteration status for an execution.
#[utoipa::path(
    get,
    path = "/api/v1/executions/{id}/workflow-cache-iterations",
    tag = "executions",
    params(("id" = i64, Path, description = "Execution ID")),
    responses(
        (status = 200, description = "Workflow cache iteration status", body = inline(ApiResponse<Vec<WorkflowCacheIterationResponse>>)),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Execution is not visible to the caller"),
        (status = 404, description = "Execution not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_workflow_cache_iterations(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        let mut tx = state.db.begin().await?;
        crate::recorded_consumers::authorize_target(
            &mut tx,
            &user,
            attune_common::repositories::runtime_target::RuntimeTarget::Execution(id),
            Action::Read,
        )
        .await?;
        let iterations = WorkflowCacheIterationRepository::list_by_execution(&mut *tx, id).await?;
        let mut response: Vec<WorkflowCacheIterationResponse> = iterations
            .into_iter()
            .map(WorkflowCacheIterationResponse::from)
            .collect();
        for iteration in &mut response {
            iteration.error_summary = None;
        }
        return Ok((StatusCode::OK, Json(ApiResponse::new(response))));
    }
    let execution = ExecutionRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {id} not found")))?;

    let authz_snapshot = state.authorization_service().load_snapshot(&user).await?;
    authorize_execution_access(
        &state,
        &user,
        &execution,
        Action::Read,
        authz_snapshot.as_ref(),
        &mut ExecutionVisibilityCache::default(),
    )
    .await?;

    let iterations: Vec<WorkflowCacheIterationResponse> =
        WorkflowCacheIterationRepository::list_by_execution(&state.db, id)
            .await?
            .into_iter()
            .map(WorkflowCacheIterationResponse::from)
            .collect();

    Ok((StatusCode::OK, Json(ApiResponse::new(iterations))))
}

/// List safe workflow task wait metadata for an execution.
#[utoipa::path(
    get,
    path = "/api/v1/executions/{id}/workflow-task-waits",
    tag = "executions",
    params(("id" = i64, Path, description = "Execution ID")),
    responses(
        (status = 200, description = "Workflow task wait metadata", body = inline(ApiResponse<Vec<WorkflowTaskWaitResponse>>)),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Execution is not visible to the caller"),
        (status = 404, description = "Execution not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_workflow_task_waits(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        let mut tx = state.db.begin().await?;
        crate::recorded_consumers::authorize_target(
            &mut tx,
            &user,
            attune_common::repositories::runtime_target::RuntimeTarget::Execution(id),
            Action::Read,
        )
        .await?;
        let waits = WorkflowTaskWaitRepository::list_by_execution(&mut *tx, id).await?;
        let response: Vec<WorkflowTaskWaitResponse> = waits
            .into_iter()
            .map(|wait| WorkflowTaskWaitResponse::try_from_wait(wait, false, None))
            .collect::<attune_common::Result<_>>()?;
        return Ok((StatusCode::OK, Json(ApiResponse::new(response))));
    }
    let execution = ExecutionRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {id} not found")))?;

    let authz_snapshot = state.authorization_service().load_snapshot(&user).await?;
    authorize_execution_access(
        &state,
        &user,
        &execution,
        Action::Read,
        authz_snapshot.as_ref(),
        &mut ExecutionVisibilityCache::default(),
    )
    .await?;

    let wait_rows = WorkflowTaskWaitRepository::list_by_execution(&state.db, id).await?;
    let mut waits = Vec::with_capacity(wait_rows.len());
    for wait in wait_rows {
        let target = wait.target()?;
        let (target_visible, work_queue_ref) = match target {
            WorkflowTaskWaitTarget::Inquiry(_) => (true, None),
            WorkflowTaskWaitTarget::Execution(target_id) => {
                let visible = if let Some(target_execution) =
                    ExecutionRepository::find_by_id(&state.db, target_id).await?
                {
                    match authorize_execution_access(
                        &state,
                        &user,
                        &target_execution,
                        Action::Read,
                        authz_snapshot.as_ref(),
                        &mut ExecutionVisibilityCache::default(),
                    )
                    .await
                    {
                        Ok(()) => true,
                        Err(error) if error.status_code() == StatusCode::FORBIDDEN => false,
                        Err(error) => return Err(error),
                    }
                } else {
                    false
                };
                (visible, None)
            }
            WorkflowTaskWaitTarget::WorkQueueItem(item_id) => {
                let Some(item) = WorkQueueItemRepository::find_by_id(&state.db, item_id).await?
                else {
                    waits.push(WorkflowTaskWaitResponse::try_from_wait(wait, false, None)?);
                    continue;
                };
                let Some(queue) =
                    WorkQueueRepository::find_by_ref(&state.db, &item.queue_ref).await?
                else {
                    waits.push(WorkflowTaskWaitResponse::try_from_wait(wait, false, None)?);
                    continue;
                };
                let visible = match super::work_queues::authorize_queue_item_action(
                    &state,
                    &user,
                    Action::Read,
                    &queue,
                )
                .await
                {
                    Ok(()) => match super::work_queues::ensure_queue_item_visibility(
                        &state,
                        &user,
                        Action::Read,
                        &queue,
                    )
                    .await
                    {
                        Ok(()) => true,
                        Err(error) if error.status_code() == StatusCode::FORBIDDEN => false,
                        Err(error) => return Err(error),
                    },
                    Err(error) if error.status_code() == StatusCode::FORBIDDEN => false,
                    Err(error) => return Err(error),
                };
                (visible, visible.then_some(item.queue_ref))
            }
        };
        waits.push(WorkflowTaskWaitResponse::try_from_wait(
            wait,
            target_visible,
            work_queue_ref,
        )?);
    }

    Ok((StatusCode::OK, Json(ApiResponse::new(waits))))
}

/// List executions by status
#[utoipa::path(
    get,
    path = "/api/v1/executions/status/{status}",
    tag = "executions",
    params(
        ("status" = String, Path, description = "Execution status (requested, scheduling, scheduled, running, completed, failed, canceling, cancelled, timeout, abandoned)"),
        PaginationParams
    ),
    responses(
        (status = 200, description = "List of executions with specified status", body = PaginatedResponse<ExecutionSummary>),
        (status = 400, description = "Invalid status"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_executions_by_status(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(status_str): Path<String>,
    Query(pagination): Query<PaginationParams>,
) -> ApiResult<impl IntoResponse> {
    // Load identity attributes + effective grants once and reuse them for
    // both the collection-access check and the visibility-scoped search
    // below, instead of fetching them separately for each.
    let authz_snapshot = if recorded::active(&user)? {
        None
    } else {
        state.authorization_service().load_snapshot(&user).await?
    };
    authorize_execution_collection_access(&user, authz_snapshot.as_ref(), Action::Read).await?;

    // Parse status from string
    let status = match status_str.to_lowercase().as_str() {
        "requested" => attune_common::models::enums::ExecutionStatus::Requested,
        "scheduling" => attune_common::models::enums::ExecutionStatus::Scheduling,
        "scheduled" => attune_common::models::enums::ExecutionStatus::Scheduled,
        "running" => attune_common::models::enums::ExecutionStatus::Running,
        "completed" => attune_common::models::enums::ExecutionStatus::Completed,
        "failed" => attune_common::models::enums::ExecutionStatus::Failed,
        "canceling" => attune_common::models::enums::ExecutionStatus::Canceling,
        "cancelled" => attune_common::models::enums::ExecutionStatus::Cancelled,
        "timeout" => attune_common::models::enums::ExecutionStatus::Timeout,
        "abandoned" => attune_common::models::enums::ExecutionStatus::Abandoned,
        _ => {
            return Err(ApiError::BadRequest(format!(
                "Invalid execution status: {}",
                status_str
            )))
        }
    };

    let filters = ExecutionSearchFilters {
        status: Some(status),
        include_total: true,
        limit: pagination.limit(),
        offset: pagination.offset(),
        ..Default::default()
    };

    let result = search_authorized_executions(
        &state,
        &user,
        authz_snapshot.as_ref(),
        &filters,
        Action::Read,
    )
    .await?;
    let total = result.total.unwrap_or(0);
    let paginated_executions: Vec<ExecutionSummary> = result
        .rows
        .into_iter()
        .map(ExecutionSummary::from)
        .collect();

    let response = PaginatedResponse::new(paginated_executions, &pagination, total);

    Ok((StatusCode::OK, Json(response)))
}

/// List executions by enforcement ID
#[utoipa::path(
    get,
    path = "/api/v1/enforcements/{enforcement_id}/executions",
    tag = "executions",
    params(
        ("enforcement_id" = i64, Path, description = "Enforcement ID"),
        PaginationParams
    ),
    responses(
        (status = 200, description = "List of executions for enforcement", body = PaginatedResponse<ExecutionSummary>),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_executions_by_enforcement(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(enforcement_id): Path<i64>,
    Query(pagination): Query<PaginationParams>,
) -> ApiResult<impl IntoResponse> {
    // Load identity attributes + effective grants once and reuse them for
    // both the collection-access check and the visibility-scoped search
    // below, instead of fetching them separately for each.
    let authz_snapshot = if recorded::active(&user)? {
        None
    } else {
        state.authorization_service().load_snapshot(&user).await?
    };
    authorize_execution_collection_access(&user, authz_snapshot.as_ref(), Action::Read).await?;

    let filters = ExecutionSearchFilters {
        enforcement: Some(enforcement_id),
        include_total: true,
        limit: pagination.limit(),
        offset: pagination.offset(),
        ..Default::default()
    };

    let result = search_authorized_executions(
        &state,
        &user,
        authz_snapshot.as_ref(),
        &filters,
        Action::Read,
    )
    .await?;
    let total = result.total.unwrap_or(0);
    let paginated_executions: Vec<ExecutionSummary> = result
        .rows
        .into_iter()
        .map(ExecutionSummary::from)
        .collect();

    let response = PaginatedResponse::new(paginated_executions, &pagination, total);

    Ok((StatusCode::OK, Json(response)))
}

/// Get execution statistics
#[utoipa::path(
    get,
    path = "/api/v1/executions/stats",
    tag = "executions",
    responses(
        (status = 200, description = "Execution statistics", body = inline(Object)),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_execution_stats(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
) -> ApiResult<impl IntoResponse> {
    // Load identity attributes + effective grants once and reuse them for
    // both the collection-access check and the visibility-scoped status
    // count query below, instead of fetching them separately for each.
    let authz_snapshot = if recorded::active(&user)? {
        None
    } else {
        state.authorization_service().load_snapshot(&user).await?
    };
    authorize_execution_collection_access(&user, authz_snapshot.as_ref(), Action::Read).await?;

    let rows =
        load_authorized_execution_status_counts(&state, &user, authz_snapshot.as_ref()).await?;
    let mut completed: i64 = 0;
    let mut failed: i64 = 0;
    let mut running: i64 = 0;
    let mut pending: i64 = 0;
    let mut cancelled: i64 = 0;
    let mut timeout: i64 = 0;
    let mut abandoned: i64 = 0;
    let mut total: i64 = 0;
    for row in rows {
        total += row.count;
        match row.status {
            ExecutionStatus::Completed => completed += row.count,
            ExecutionStatus::Failed => failed += row.count,
            ExecutionStatus::Running => running += row.count,
            ExecutionStatus::Requested
            | ExecutionStatus::Scheduling
            | ExecutionStatus::Scheduled => pending += row.count,
            ExecutionStatus::Cancelled | ExecutionStatus::Canceling => cancelled += row.count,
            ExecutionStatus::Timeout => timeout += row.count,
            ExecutionStatus::Abandoned => abandoned += row.count,
        }
    }
    let stats = serde_json::json!({
        "total": total,
        "completed": completed,
        "failed": failed,
        "running": running,
        "pending": pending,
        "cancelled": cancelled,
        "timeout": timeout,
        "abandoned": abandoned,
    });

    let response = ApiResponse::new(stats);

    Ok((StatusCode::OK, Json(response)))
}

/// Cancel a running execution
///
/// This endpoint requests cancellation of an execution. The execution must be in a
/// cancellable state (requested, scheduling, scheduled, running, or canceling).
/// For running executions, the worker will send SIGINT to the process, then SIGTERM
/// after a 10-second grace period if it hasn't stopped.
///
/// **Workflow cascading**: When a workflow (parent) execution is cancelled, all of
/// its incomplete child task executions are also cancelled. Children that haven't
/// reached a worker yet are set to Cancelled immediately; children that are running
/// receive a cancel MQ message so their worker can gracefully stop the process.
/// The workflow_execution record is also marked as Cancelled to prevent the
/// scheduler from dispatching any further tasks.
#[utoipa::path(
    post,
    path = "/api/v1/executions/{id}/cancel",
    tag = "executions",
    params(
        ("id" = i64, Path, description = "Execution ID")
    ),
    responses(
        (status = 200, description = "Cancellation requested", body = inline(ApiResponse<ExecutionResponse>)),
        (status = 403, description = "Caller is not authorized to cancel the execution"),
        (status = 404, description = "Execution not found"),
        (status = 409, description = "Execution is not in a cancellable state"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn cancel_execution(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(recorded::cancel(&state, &user, id).await?)),
        ));
    }
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Err(ApiError::Forbidden(
            "Only access and execution tokens can cancel executions".to_string(),
        ));
    }

    // Load the execution
    let execution = ExecutionRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?;
    let authz_snapshot = state.authorization_service().load_snapshot(&user).await?;

    authorize_execution_access(
        &state,
        &user,
        &execution,
        Action::Cancel,
        authz_snapshot.as_ref(),
        &mut ExecutionVisibilityCache::default(),
    )
    .await?;

    let workflow_execution = WorkflowExecutionRepository::find_by_execution(&state.db, id).await?;

    if matches!(
        execution.status,
        ExecutionStatus::Canceling | ExecutionStatus::Cancelled
    ) && workflow_execution.as_ref().is_some_and(|workflow| {
        !matches!(
            workflow.status,
            ExecutionStatus::Completed
                | ExecutionStatus::Failed
                | ExecutionStatus::Cancelled
                | ExecutionStatus::Timeout
                | ExecutionStatus::Abandoned
        )
    }) {
        let workflow = workflow_execution.as_ref().unwrap();
        WorkflowExecutionRepository::cancel_with_prerequisites(
            &state.db,
            workflow.id,
            "Cancelled: parent workflow execution was cancelled",
            None,
        )
        .await?;
    }

    // Check if the execution is in a cancellable state
    let cancellable = matches!(
        execution.status,
        ExecutionStatus::Requested
            | ExecutionStatus::Scheduling
            | ExecutionStatus::Scheduled
            | ExecutionStatus::Running
            | ExecutionStatus::Canceling
    ) || (execution.status == ExecutionStatus::Cancelled
        && workflow_execution.is_some());

    if !cancellable {
        return Err(ApiError::Conflict(format!(
            "Execution {} is in status '{}' and cannot be cancelled",
            id,
            format!("{:?}", execution.status).to_lowercase()
        )));
    }

    let publisher = state.get_publisher().await;

    if matches!(
        execution.status,
        ExecutionStatus::Canceling | ExecutionStatus::Cancelled
    ) {
        cancel_workflow_children(&state.db, publisher.as_deref(), id).await;
        let repaired = ExecutionRepository::find_by_id(&state.db, id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?;
        let response = ApiResponse::new(ExecutionResponse::from(repaired));
        return Ok((StatusCode::OK, Json(response)));
    }

    // For executions that haven't reached a worker yet, cancel immediately
    if matches!(
        execution.status,
        ExecutionStatus::Requested | ExecutionStatus::Scheduling | ExecutionStatus::Scheduled
    ) {
        let result = serde_json::json!({"error": "Cancelled by user before execution started"});
        let updated = if let Some(workflow) = &workflow_execution {
            WorkflowExecutionRepository::cancel_with_prerequisites(
                &state.db,
                workflow.id,
                "Cancelled: parent workflow execution was cancelled",
                Some((ExecutionStatus::Cancelled, Some(result))),
            )
            .await?;
            ExecutionRepository::find_by_id(&state.db, id)
                .await?
                .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?
        } else {
            ExecutionRepository::update_if_status(
                &state.db,
                id,
                execution.status,
                UpdateExecutionInput {
                    status: Some(ExecutionStatus::Cancelled),
                    result: Some(result),
                    ..Default::default()
                },
            )
            .await?
            .ok_or_else(|| {
                ApiError::Conflict(format!(
                    "Execution {} completed while cancellation was being requested",
                    id
                ))
            })?
        };
        publish_status_change_to_executor(
            publisher.as_deref(),
            &execution,
            ExecutionStatus::Cancelled,
            "api-service",
        )
        .await;
        cancel_workflow_children(&state.db, publisher.as_deref(), id).await;

        let response = ApiResponse::new(ExecutionResponse::from(updated));
        return Ok((StatusCode::OK, Json(response)));
    }

    // For running executions, set status to Canceling and send cancel message to the worker
    let updated = if let Some(workflow) = &workflow_execution {
        WorkflowExecutionRepository::cancel_with_prerequisites(
            &state.db,
            workflow.id,
            "Cancelled: parent workflow execution was cancelled",
            Some((ExecutionStatus::Canceling, None)),
        )
        .await?;
        ExecutionRepository::find_by_id(&state.db, id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?
    } else {
        ExecutionRepository::update_if_status(
            &state.db,
            id,
            execution.status,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Canceling),
                ..Default::default()
            },
        )
        .await?
        .ok_or_else(|| {
            ApiError::Conflict(format!(
                "Execution {} completed while cancellation was being requested",
                id
            ))
        })?
    };
    publish_status_change_to_executor(
        publisher.as_deref(),
        &execution,
        ExecutionStatus::Canceling,
        "api-service",
    )
    .await;

    // Send cancel request to the worker via MQ
    if let Some(worker_id) = execution.worker {
        send_cancel_to_worker(publisher.as_deref(), id, worker_id).await;
    } else {
        tracing::warn!(
            "Execution {} has no worker assigned; marked as canceling but no MQ message sent",
            id
        );
    }

    cancel_workflow_children(&state.db, publisher.as_deref(), id).await;

    let response = ApiResponse::new(ExecutionResponse::from(updated));
    Ok((StatusCode::OK, Json(response)))
}

/// Republish a Requested execution's scheduler message.
///
/// This is a recovery control for executions that are still `requested` after
/// their original `ExecutionRequested` message may have been consumed during a
/// transient scheduler failure. It does not restart running work.
#[utoipa::path(
    post,
    path = "/api/v1/executions/{id}/reschedule",
    tag = "executions",
    params(
        ("id" = i64, Path, description = "Execution ID")
    ),
    responses(
        (status = 200, description = "Execution request republished", body = inline(ApiResponse<ExecutionRescheduleResponse>)),
        (status = 404, description = "Execution not found"),
        (status = 409, description = "Execution is not eligible for reschedule"),
        (status = 501, description = "Recorded execution scheduling requires coordinated runtime readiness"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn reschedule_execution(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        attune_common::execution_authority::RecordedConsumerReadiness::default()
            .require_ready()
            .map_err(|_| {
                ApiError::NotImplemented(
                    "Recorded execution rescheduling requires coordinated runtime readiness".into(),
                )
            })?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(
                recorded::reschedule(&state, &user, id).await?,
            )),
        ));
    }
    let execution = ExecutionRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?;

    authorize_execution_access(
        &state,
        &user,
        &execution,
        Action::Cancel,
        None,
        &mut ExecutionVisibilityCache::default(),
    )
    .await?;

    if execution.status != ExecutionStatus::Requested {
        return Err(ApiError::Conflict(format!(
            "Execution {} is in status '{}' and cannot be rescheduled; only requested executions are eligible",
            id,
            format!("{:?}", execution.status).to_lowercase()
        )));
    }

    let mut authority_conn = state.db.acquire().await?;
    let authority=attune_common::repositories::execution_runtime_admission::ExecutionAdmissionRepository::existing_authority(&mut authority_conn,id).await?;
    if authority==attune_common::repositories::execution_runtime_admission::ExistingExecutionAuthority::Recorded {
        return Err(ApiError::NotImplemented("Recorded execution scheduling requires coordinated readiness".into()));
    }
    drop(authority_conn);
    let Some(publisher) = state.get_publisher().await else {
        return Err(ApiError::InternalServerError(
            "Message queue publisher is unavailable; execution was not republished".to_string(),
        ));
    };

    use attune_common::repositories::requested_execution_publication::RequestedExecutionPublicationRepository as Requested;
    let key = state
        .config
        .security
        .encryption_key
        .as_deref()
        .ok_or_else(|| {
            ApiError::InternalServerError("Requested input encryption unavailable".into())
        })?;
    let mut tx = state.db.begin().await?;
    // Current human Cancel rights authorize the operation, never the target's
    // original input ceiling. Prepare that independent proof before target locks.
    let prepared = Requested::prepare(&mut tx, &execution, key)
        .await?
        .ok_or_else(|| ApiError::Conflict("Execution is not eligible for reschedule".into()))?;
    prepared.lock_target(&mut tx).await?;
    let attempt = MaintenanceRepository::mark_execution_reschedule_attempt(
        &mut *tx,
        id,
        "api-service",
        "manual execution reschedule requested",
        state
            .config
            .maintenance
            .execution_reschedule_max_attempts,
        state
            .config
            .maintenance
            .execution_reschedule_grace_seconds,
        true,
    )
    .await?
    .ok_or_else(|| {
        ApiError::Conflict(format!(
            "Execution {} is not eligible for reschedule because it is no longer requested, is admission-queued, or has reached the reschedule attempt limit",
            id
        ))
    })?;

    let payload = ExecutionRequestedPayload {
        execution_id: attempt.execution_id,
        action_id: attempt.action_id,
        action_ref: attempt.action_ref.clone(),
        parent_id: attempt.parent_id,
        enforcement_id: attempt.enforcement_id,
        config: attempt.config.clone(),
        release_id: execution.pack_release,
        release_digest: execution.pack_release_digest.clone(),
    };
    let message = MessageEnvelope::new(MessageType::ExecutionRequested, payload)
        .with_source("api-service")
        .with_correlation_id(uuid::Uuid::new_v4());

    if let Err(error) = prepared
        .publish_bounded(&mut tx, publisher.publish_envelope(&message))
        .await
    {
        tx.rollback().await?;
        return Err(error.into());
    }
    tx.commit().await?;

    emit_execution_reschedule_audit(&state, &user, &execution, &attempt);

    let current = ExecutionRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?;
    let response = ApiResponse::new(ExecutionRescheduleResponse {
        message: "Execution request republished; pending scheduling".to_string(),
        attempt_count: attempt.attempt_count,
        last_attempt_at: attempt.last_attempt_at,
        execution: ExecutionResponse::from(current),
    });
    Ok((StatusCode::OK, Json(response)))
}

fn emit_execution_reschedule_audit(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    execution: &attune_common::models::Execution,
    attempt: &attune_common::repositories::maintenance::ExecutionRescheduleAttempt,
) {
    use attune_common::audit::{AuditCategory, AuditEventBuilder, AuditOutcome};

    let mut builder = AuditEventBuilder::new(
        AuditCategory::Execution,
        "execution.reschedule_requested",
        AuditOutcome::Success,
    )
    .resource("executions")
    .resource_id(execution.id)
    .resource_ref(execution.action_ref.clone())
    .actor_login(user.login().to_string())
    .actor_token_type(format!("{:?}", user.claims.token_type).to_lowercase())
    .with_details(serde_json::json!({
        "execution_id": execution.id,
        "action_ref": execution.action_ref,
        "attempt_count": attempt.attempt_count,
        "last_attempt_at": attempt.last_attempt_at,
        "source": attempt.last_source,
        "reason": attempt.last_reason,
    }));
    if let Ok(id) = user.identity_id() {
        builder = builder.actor_identity(id);
    }
    state.audit_emitter.emit(builder.build());
}

/// Send a cancel MQ message to a specific worker for a specific execution.
async fn send_cancel_to_worker(publisher: Option<&Publisher>, execution_id: i64, worker_id: i64) {
    let payload = ExecutionCancelRequestedPayload {
        execution_id,
        worker_id,
    };

    let envelope = MessageEnvelope::new(MessageType::ExecutionCancelRequested, payload)
        .with_source("api-service")
        .with_correlation_id(uuid::Uuid::new_v4());

    if let Some(publisher) = publisher {
        let routing_key = format!("execution.cancel.worker.{}", worker_id);
        let exchange = "attune.executions";
        if let Err(e) = publisher
            .publish_envelope_with_routing(&envelope, exchange, &routing_key)
            .await
        {
            tracing::error!(
                "Failed to publish cancel request for execution {}: {}",
                execution_id,
                e
            );
        }
    } else {
        tracing::warn!(
            "No MQ publisher available to send cancel request for execution {}",
            execution_id
        );
    }
}

async fn publish_status_change_to_executor(
    publisher: Option<&Publisher>,
    execution: &attune_common::models::Execution,
    new_status: ExecutionStatus,
    source: &str,
) -> bool {
    let Some(publisher) = publisher else {
        return false;
    };

    let new_status = match new_status {
        ExecutionStatus::Requested => "requested",
        ExecutionStatus::Scheduling => "scheduling",
        ExecutionStatus::Scheduled => "scheduled",
        ExecutionStatus::Running => "running",
        ExecutionStatus::Completed => "completed",
        ExecutionStatus::Failed => "failed",
        ExecutionStatus::Canceling => "canceling",
        ExecutionStatus::Cancelled => "cancelled",
        ExecutionStatus::Timeout => "timeout",
        ExecutionStatus::Abandoned => "abandoned",
    };

    let payload = attune_common::mq::ExecutionStatusChangedPayload {
        execution_id: execution.id,
        action_ref: execution.action_ref.clone(),
        previous_status: format!("{:?}", execution.status).to_lowercase(),
        new_status: new_status.to_string(),
        changed_at: Utc::now(),
    };

    let envelope = MessageEnvelope::new(MessageType::ExecutionStatusChanged, payload)
        .with_source(source)
        .with_correlation_id(uuid::Uuid::new_v4());

    if let Err(e) = publisher.publish_envelope(&envelope).await {
        tracing::error!(
            "Failed to publish status change for execution {} to executor: {}",
            execution.id,
            e
        );
        return false;
    }

    true
}

/// Resolve the [`CancellationPolicy`] for a workflow parent execution.
///
/// Looks up the `workflow_execution` → `workflow_definition` chain and
/// deserialises the stored definition to extract the policy.  Returns
/// [`CancellationPolicy::AllowFinish`] (the default) when any lookup
/// step fails so that the safest behaviour is used as a fallback.
async fn resolve_cancellation_policy(
    db: &sqlx::PgPool,
    parent_execution_id: i64,
) -> CancellationPolicy {
    if let Ok(Some(policy)) = recovery::pinned_cancellation_policy(db, parent_execution_id).await {
        return policy;
    }
    let wf_exec =
        match WorkflowExecutionRepository::find_by_execution(db, parent_execution_id).await {
            Ok(Some(wf)) => wf,
            _ => return CancellationPolicy::default(),
        };

    let wf_def =
        match WorkflowDefinitionRepository::find_by_id_including_retired(db, wf_exec.workflow_def)
            .await
        {
            Ok(Some(def)) => def,
            _ => return CancellationPolicy::default(),
        };

    // Deserialise the stored JSON definition to extract the policy field.
    match serde_json::from_value::<WorkflowDefinition>(wf_def.definition) {
        Ok(def) => def.cancellation_policy,
        Err(e) => {
            tracing::warn!(
                "Failed to deserialise workflow definition for workflow_def {}: {}. \
                 Falling back to AllowFinish cancellation policy.",
                wf_exec.workflow_def,
                e
            );
            CancellationPolicy::default()
        }
    }
}

/// Cancel all incomplete child executions of a workflow parent execution.
///
/// This handles the workflow cascade: when a workflow execution is cancelled,
/// its child task executions must also be cancelled to prevent further work.
/// Additionally, the `workflow_execution` record is marked Cancelled so the
/// scheduler's `advance_workflow` will short-circuit and not dispatch new tasks.
///
/// Behaviour depends on the workflow's [`CancellationPolicy`]:
///
/// - **`AllowFinish`** (default): Children in pre-running states (Requested,
///   Scheduling, Scheduled) are set to Cancelled immediately.  Running children
///   are left alone and will complete naturally; `advance_workflow` sees the
///   cancelled `workflow_execution` and will not dispatch further tasks.
///
/// - **`CancelRunning`**: Pre-running children are cancelled as above.
///   Running children also receive a cancel MQ message so their worker can
///   gracefully stop the process (SIGINT → SIGTERM → SIGKILL).
async fn cancel_workflow_children(
    db: &sqlx::PgPool,
    publisher: Option<&Publisher>,
    parent_execution_id: i64,
) {
    // Determine the cancellation policy from the workflow definition.
    let policy = resolve_cancellation_policy(db, parent_execution_id).await;

    cancel_workflow_children_with_policy(db, publisher, parent_execution_id, policy).await;
}

/// Inner implementation that carries the resolved [`CancellationPolicy`]
/// through recursive calls so that nested child workflows inherit the
/// top-level policy.
async fn cancel_workflow_children_with_policy(
    db: &sqlx::PgPool,
    publisher: Option<&Publisher>,
    parent_execution_id: i64,
    policy: CancellationPolicy,
) {
    if let Ok(Some(workflow)) =
        WorkflowExecutionRepository::find_by_execution(db, parent_execution_id).await
    {
        if let Err(error) = WorkflowExecutionRepository::cancel_with_prerequisites(
            db,
            workflow.id,
            "Cancelled: parent workflow execution was cancelled",
            None,
        )
        .await
        {
            tracing::error!(
                "Failed to cancel workflow_execution {} prerequisites: {}",
                workflow.id,
                error
            );
            return;
        }
    }

    // Find all child executions that are still incomplete
    let children: Vec<attune_common::models::Execution> = match sqlx::query_as::<
        _,
        attune_common::models::Execution,
    >(&format!(
        "SELECT {} FROM execution WHERE parent = $1 AND status NOT IN ('completed', 'failed', 'timeout', 'cancelled', 'abandoned')",
        attune_common::repositories::execution::SELECT_COLUMNS
    ))
    .bind(parent_execution_id)
    .fetch_all(db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(
                "Failed to fetch child executions for parent {}: {}",
                parent_execution_id,
                e
            );
            return;
        }
    };

    if !children.is_empty() {
        tracing::info!(
            "Cascading cancellation from execution {} to {} child execution(s) (policy: {:?})",
            parent_execution_id,
            children.len(),
            policy,
        );
    }

    for child in &children {
        let child_id = child.id;

        if matches!(
            child.status,
            ExecutionStatus::Requested | ExecutionStatus::Scheduling | ExecutionStatus::Scheduled
        ) {
            // Pre-running: cancel immediately in DB (both policies)
            let update = UpdateExecutionInput {
                status: Some(ExecutionStatus::Cancelled),
                result: Some(serde_json::json!({
                    "error": "Cancelled: parent workflow execution was cancelled"
                })),
                ..Default::default()
            };
            if let Err(e) = ExecutionRepository::update(db, child_id, update).await {
                tracing::error!("Failed to cancel child execution {}: {}", child_id, e);
            } else {
                tracing::info!("Cancelled pre-running child execution {}", child_id);
            }
        } else if matches!(
            child.status,
            ExecutionStatus::Running | ExecutionStatus::Canceling
        ) {
            match policy {
                CancellationPolicy::CancelRunning => {
                    // Running: set to Canceling and send MQ message to the worker
                    if child.status != ExecutionStatus::Canceling {
                        let update = UpdateExecutionInput {
                            status: Some(ExecutionStatus::Canceling),
                            ..Default::default()
                        };
                        if let Err(e) = ExecutionRepository::update(db, child_id, update).await {
                            tracing::error!(
                                "Failed to set child execution {} to canceling: {}",
                                child_id,
                                e
                            );
                        }
                    }

                    if let Some(worker_id) = child.worker {
                        send_cancel_to_worker(publisher, child_id, worker_id).await;
                    }
                }
                CancellationPolicy::AllowFinish => {
                    // Running tasks are allowed to complete naturally.
                    // advance_workflow will see the cancelled workflow_execution
                    // and will not dispatch any further tasks.
                    tracing::info!(
                        "AllowFinish policy: leaving running child execution {} alone",
                        child_id
                    );
                }
            }
        }

        // Recursively cancel grandchildren (nested workflows)
        // Use Box::pin to allow the recursive async call
        Box::pin(cancel_workflow_children_with_policy(
            db, publisher, child_id, policy,
        ))
        .await;
    }

    // If no children are still running (all were pre-running or were
    // cancelled), finalize the parent execution as Cancelled immediately.
    // Without this, the parent would stay stuck in "Canceling" because no
    // task completion would trigger advance_workflow to finalize it.
    let still_running: Vec<attune_common::models::Execution> = match sqlx::query_as::<
        _,
        attune_common::models::Execution,
    >(&format!(
        "SELECT {} FROM execution WHERE parent = $1 AND status IN ('running', 'canceling', 'scheduling', 'scheduled', 'requested')",
        attune_common::repositories::execution::SELECT_COLUMNS
    ))
    .bind(parent_execution_id)
    .fetch_all(db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(
                "Failed to check remaining children for parent {}: {}",
                parent_execution_id,
                e
            );
            return;
        }
    };

    if still_running.is_empty() {
        // No children left in flight — finalize the parent execution now.
        let update = UpdateExecutionInput {
            status: Some(ExecutionStatus::Cancelled),
            result: Some(serde_json::json!({
                "error": "Workflow cancelled",
                "succeeded": false,
            })),
            ..Default::default()
        };
        match ExecutionRepository::update_if_status(
            db,
            parent_execution_id,
            ExecutionStatus::Canceling,
            update,
        )
        .await
        {
            Ok(Some(_)) => tracing::info!(
                "Finalized parent execution {} as Cancelled (no running children remain)",
                parent_execution_id
            ),
            Ok(None) => tracing::debug!(
                "Parent execution {} left Canceling before cancellation finalization",
                parent_execution_id
            ),
            Err(e) => tracing::error!(
                "Failed to finalize parent execution {} as Cancelled: {}",
                parent_execution_id,
                e
            ),
        }
    }
}

/// Create execution routes
/// Stream execution updates via Server-Sent Events
///
/// This endpoint streams real-time updates for execution status changes.
/// Optionally filter by execution_id to watch a specific execution.
///
#[utoipa::path(
    get,
    path = "/api/v1/executions/stream",
    tag = "executions",
    params(
        ("execution_id" = Option<i64>, Query, description = "Optional execution ID to filter updates")
    ),
    responses(
        (status = 200, description = "SSE stream of execution updates", content_type = "text/event-stream"),
        (status = 401, description = "Unauthorized"),
    )
)]
pub async fn stream_execution_updates(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(params): Query<StreamExecutionParams>,
    user: Result<RequireAuth, crate::auth::middleware::AuthError>,
) -> Result<axum::response::Response, ApiError> {
    let authenticated_user = authenticate_execution_stream_user(&state, &headers, user)?;
    validate_execution_updates_stream_user(&authenticated_user, params.execution_id)?;
    streams::updates(state, authenticated_user, params.execution_id).await
}

#[derive(serde::Deserialize)]
pub struct StreamExecutionLogParams {
    pub offset: Option<u64>,
}

#[derive(Clone, Copy)]
enum ExecutionLogStream {
    Stdout,
    Stderr,
}

impl ExecutionLogStream {
    fn parse(name: &str) -> Result<Self, ApiError> {
        match name {
            "stdout" => Ok(Self::Stdout),
            "stderr" => Ok(Self::Stderr),
            _ => Err(ApiError::BadRequest(format!(
                "Unsupported log stream '{}'. Expected 'stdout' or 'stderr'.",
                name
            ))),
        }
    }

    fn artifact_ref(self, action_ref: &str) -> String {
        format!("{action_ref}.{}.log", self.as_str())
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

enum ExecutionLogTailState {
    WaitingForStream {
        execution_id: i64,
        terminal_since: Option<tokio::time::Instant>,
        execution_updates: broadcast::Receiver<String>,
    },
    SendInitial {
        execution_id: i64,
        session: ExecutionLogReadSession,
        offset: u64,
        validate_offset: bool,
        subscriptions: ExecutionLogSubscriptions,
    },
    Tail {
        execution_id: i64,
        session: ExecutionLogReadSession,
        offset: u64,
        validate_offset: bool,
        terminal_since: Option<tokio::time::Instant>,
        subscriptions: ExecutionLogSubscriptions,
    },
    Finished,
}

struct ExecutionLogSubscriptions {
    log_stream: LogStreamSubscription,
    execution_updates: broadcast::Receiver<String>,
}

#[derive(Debug, Eq, PartialEq)]
enum ExecutionLogWakeup {
    LogStream,
    ExecutionTerminal,
    Reconciliation,
    Shutdown,
    LeaseLost,
}

struct ExecutionLogReadSession {
    stream: LogStream,
    segments: Vec<LogSegment>,
}

impl ExecutionLogReadSession {
    fn new(stream: LogStream) -> Self {
        Self {
            stream,
            segments: Vec::new(),
        }
    }
}

enum ExecutionLogRead {
    Chunk { content: String, cursor: u64 },
    Idle { sealed: bool, total_bytes: u64 },
}

#[derive(serde::Serialize)]
struct ExecutionLogPublicError {
    code: &'static str,
    message: &'static str,
    retryable: bool,
}

#[derive(Debug, thiserror::Error)]
enum ExecutionLogReadError {
    #[error("execution log producer attempt changed")]
    AttemptReplaced,
    #[error(transparent)]
    Repository(#[from] attune_common::error::Error),
    #[error(transparent)]
    Stream(#[from] super::internal_files::LogStreamReadError),
    #[error(transparent)]
    Blob(#[from] attune_common::blob_store::BlobStoreError),
    #[error("log cursor {offset} is beyond the current stream length {total_bytes}")]
    OffsetBeyondEnd { offset: u64, total_bytes: u64 },
    #[error("log cursor {0} splits a UTF-8 code point")]
    SplitUtf8CodePoint(u64),
    #[error("log stream returned {actual} bytes for a {expected}-byte range")]
    ShortRead { expected: usize, actual: usize },
}

/// Stream stdout/stderr for an execution as SSE.
///
/// This tails the stream backend selected when the worker allocates its log
/// artifacts. The stream may not exist yet while allocation is pending.
/// An explicit `offset` query parameter takes precedence over `Last-Event-ID`.
#[utoipa::path(
    get,
    path = "/api/v1/executions/{id}/logs/{stream}/stream",
    tag = "executions",
    params(
        ("id" = i64, Path, description = "Execution ID"),
        ("stream" = String, Path, description = "Log stream name: stdout or stderr"),
        ("offset" = Option<u64>, Query, description = "Resume from this byte offset; takes precedence over Last-Event-ID"),
        ("Last-Event-ID" = Option<u64>, Header, description = "Resume from this byte offset when offset is omitted"),
    ),
    responses(
        (status = 200, description = "SSE stream of execution log content", content_type = "text/event-stream"),
        (status = 401, description = "Unauthorized"),
        (status = 429, description = "Execution log stream limit reached"),
        (status = 404, description = "Execution not found"),
    ),
)]
pub async fn stream_execution_log(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((id, stream_name)): Path<(i64, String)>,
    Query(params): Query<StreamExecutionLogParams>,
    user: Result<RequireAuth, crate::auth::middleware::AuthError>,
) -> Result<axum::response::Response, ApiError> {
    let authenticated_user = authenticate_execution_stream_user(&state, &headers, user)?;
    validate_execution_log_stream_user(&authenticated_user, id)?;
    let identity_id = authenticated_user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid authentication token".to_string()))?;
    let permit = state
        .execution_log_streams
        .acquire(&state.db, identity_id)
        .await
        .map_err(|error| match error {
            AdmissionError::Limit(LimitExceeded::Global) => ApiError::TooManyRequests(
                "The API execution log stream limit is full; retry after another stream closes"
                    .to_string(),
            ),
            AdmissionError::Limit(LimitExceeded::Identity) => ApiError::TooManyRequests(
                "This identity has reached its execution log stream limit; close another stream or retry later"
                    .to_string(),
            ),
            AdmissionError::Repository(error) => {
                tracing::error!(%error, "Execution log stream admission failed");
                ApiError::RetryableDatabaseError
            }
        })?;
    let lease_lost = permit.lease_lost_token();

    let is_retry = params.offset.is_some() || headers.contains_key("last-event-id");
    let start_offset = resolve_execution_log_offset(params.offset, &headers)?;
    if is_retry {
        state.execution_log_streams.record_retry();
    }
    if crate::recorded_consumers::is_recorded(&authenticated_user)? {
        return streams::protected_log(
            state,
            authenticated_user,
            id,
            stream_name,
            start_offset,
            permit,
        )
        .await;
    }

    // Subscribe before any stream or terminal-status read. A racing update is
    // either visible in the read or remains queued for the following wait.
    let execution_updates = state.broadcast_tx.subscribe();
    state.execution_log_streams.record_tail_database_query();
    let execution = ExecutionRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Execution with ID {} not found", id)))?;
    authorize_execution_log_stream(&state, &authenticated_user, &execution, &stream_name).await?;

    let stream_name = ExecutionLogStream::parse(&stream_name)?;
    let artifact_ref = stream_name.artifact_ref(&execution.action_ref);
    if attune_common::repositories::runtime_read::RuntimeReadRepository::source_admission(
        &state.db, id,
    )
    .await?
    .is_some()
    {
        return streams::protected_log(
            state,
            authenticated_user,
            id,
            stream_name.as_str().to_owned(),
            start_offset,
            permit,
        )
        .await;
    }
    let version =
        if let Some(artifact) = ArtifactRepository::find_by_ref(&state.db, &artifact_ref).await? {
            ArtifactVersionRepository::find_execution_log(
                &state.db,
                artifact.id,
                id,
                stream_name.as_str(),
            )
            .await?
        } else {
            None
        };
    // Use the existing version's framing when a producer has allocated it.
    // Before allocation, delegated workers will write protected frames.
    let protected = match version {
        Some(version) => version.meta.as_ref().is_some_and(|meta| {
            meta.get("log_encoding").is_some() || meta.get("encrypted_log_manifest").is_some()
        }),
        None => DelegatedExecutionRepository::uses_delegated_log_delivery(&state.db, id).await?,
    };
    if protected {
        return streams::protected_log(
            state,
            authenticated_user,
            id,
            stream_name.as_str().to_owned(),
            start_offset,
            permit,
        )
        .await;
    }
    let stream_state = Arc::clone(&state);

    let empty_stream_name = stream_name.as_str();
    let initial_state = ExecutionLogTailState::WaitingForStream {
        execution_id: id,
        terminal_since: None,
        execution_updates,
    };
    let stream = futures::stream::unfold(initial_state, move |state| {
        let stream_state = Arc::clone(&stream_state);
        let artifact_ref = artifact_ref.clone();
        let lease_lost = lease_lost.clone();
        async move {
            if stream_state
                .execution_log_streams
                .shutdown_token()
                .is_cancelled()
                && !matches!(state, ExecutionLogTailState::Finished)
            {
                return Some((
                    Ok::<Event, std::convert::Infallible>(execution_log_error_event(
                        "server_shutting_down",
                        "The API is restarting; reconnect using the last event ID",
                        true,
                    )),
                    ExecutionLogTailState::Finished,
                ));
            }
            if lease_lost.is_cancelled() && !matches!(state, ExecutionLogTailState::Finished) {
                return Some((
                    Ok(execution_log_error_event(
                        "stream_lease_lost",
                        "The stream admission lease expired; reconnect using the last event ID",
                        true,
                    )),
                    ExecutionLogTailState::Finished,
                ));
            }
            match state {
                ExecutionLogTailState::Finished => None,
                ExecutionLogTailState::WaitingForStream {
                    execution_id,
                    terminal_since,
                    mut execution_updates,
                } => {
                    match resolve_execution_log_stream(
                        &stream_state,
                        execution_id,
                        &artifact_ref,
                        stream_name,
                    )
                    .await
                    {
                        Ok(Some(stream)) => {
                            // Subscribe before the first authoritative read. A commit racing
                            // with that read is then either visible in the read or leaves a
                            // pending watch generation for the subsequent wait.
                            let subscriptions = ExecutionLogSubscriptions {
                                log_stream: stream_state.log_stream_wakeups.subscribe(stream.id),
                                execution_updates,
                            };
                            Some((
                                Ok(Event::default().event("waiting").data("Log stream found")),
                                ExecutionLogTailState::SendInitial {
                                    execution_id,
                                    session: ExecutionLogReadSession::new(stream),
                                    offset: start_offset,
                                    validate_offset: true,
                                    subscriptions,
                                },
                            ))
                        }
                        Ok(None) => {
                            let (terminal, empty, inline) = execution_log_terminal_state(
                                &stream_state,
                                execution_id,
                                empty_stream_name,
                            )
                            .await;
                            if inline {
                                return Some((
                                    Ok(execution_log_inline_event(start_offset)),
                                    ExecutionLogTailState::Finished,
                                ));
                            }
                            if empty {
                                let event = if start_offset == 0 {
                                    Event::default()
                                        .id("0")
                                        .event("done")
                                        .data("Log stream is empty")
                                } else {
                                    execution_log_error_event(
                                        "offset_beyond_end",
                                        "Log cursor is beyond the empty stream",
                                        false,
                                    )
                                };
                                return Some((Ok(event), ExecutionLogTailState::Finished));
                            }
                            let now = tokio::time::Instant::now();
                            let (terminal_since, expired) =
                                advance_terminal_grace(terminal, terminal_since, now);
                            if expired {
                                return Some((
                                    Ok(execution_log_error_event(
                                        "log_stream_missing",
                                        "Execution finished before the log stream was created",
                                        false,
                                    )),
                                    ExecutionLogTailState::Finished,
                                ));
                            }
                            let wait_for_terminal = wait_for_execution_terminal_update(
                                &mut execution_updates,
                                execution_id,
                                execution_log_wait_timeout(
                                    LOG_STREAM_DISCOVERY_RECONCILIATION_INTERVAL,
                                    terminal_since,
                                    now,
                                ),
                            );
                            tokio::select! {
                                _ = stream_state.execution_log_streams.shutdown_token().cancelled_owned() => {}
                                _ = lease_lost.cancelled() => {}
                                _ = wait_for_terminal => {}
                            }
                            stream_state.execution_log_streams.record_wakeup();
                            if stream_state
                                .execution_log_streams
                                .shutdown_token()
                                .is_cancelled()
                            {
                                return Some((
                                    Ok(execution_log_error_event(
                                        "server_shutting_down",
                                        "The API is restarting; reconnect using the last event ID",
                                        true,
                                    )),
                                    ExecutionLogTailState::Finished,
                                ));
                            }
                            if lease_lost.is_cancelled() {
                                return Some((
                                    Ok(execution_log_error_event(
                                        "stream_lease_lost",
                                        "The stream admission lease expired; reconnect using the last event ID",
                                        true,
                                    )),
                                    ExecutionLogTailState::Finished,
                                ));
                            }
                            Some((
                                Ok(Event::default()
                                    .event("waiting")
                                    .data("Waiting for log output")),
                                ExecutionLogTailState::WaitingForStream {
                                    execution_id,
                                    terminal_since,
                                    execution_updates,
                                },
                            ))
                        }
                        Err(error) => Some((
                            Ok(execution_log_internal_error_event(&error)),
                            ExecutionLogTailState::Finished,
                        )),
                    }
                }
                ExecutionLogTailState::SendInitial {
                    execution_id,
                    mut session,
                    offset,
                    validate_offset,
                    subscriptions,
                } => {
                    match read_execution_log_chunk(
                        &stream_state,
                        &mut session,
                        offset,
                        LOG_STREAM_READ_CHUNK_SIZE,
                        validate_offset,
                    )
                    .await
                    {
                        Ok(ExecutionLogRead::Chunk { content, cursor }) => Some((
                            Ok(Event::default()
                                .id(cursor.to_string())
                                .event("content")
                                .data(content)),
                            ExecutionLogTailState::SendInitial {
                                execution_id,
                                session,
                                offset: cursor,
                                validate_offset: false,
                                subscriptions,
                            },
                        )),
                        Ok(ExecutionLogRead::Idle {
                            sealed,
                            total_bytes,
                        }) if execution_log_is_complete(sealed, offset, total_bytes) => Some((
                            Ok(Event::default().event("done").data("Log stream sealed")),
                            ExecutionLogTailState::Finished,
                        )),
                        Ok(ExecutionLogRead::Idle { .. }) => Some((
                            Ok(Event::default().comment("initial-catchup-complete")),
                            ExecutionLogTailState::Tail {
                                execution_id,
                                session,
                                offset,
                                validate_offset: false,
                                terminal_since: None,
                                subscriptions,
                            },
                        )),
                        Err(error) => Some((
                            Ok(execution_log_read_error_event(&error)),
                            ExecutionLogTailState::Finished,
                        )),
                    }
                }
                ExecutionLogTailState::Tail {
                    execution_id,
                    mut session,
                    offset,
                    validate_offset,
                    terminal_since,
                    mut subscriptions,
                } => {
                    match read_execution_log_chunk(
                        &stream_state,
                        &mut session,
                        offset,
                        LOG_STREAM_READ_CHUNK_SIZE,
                        validate_offset,
                    )
                    .await
                    {
                        Ok(ExecutionLogRead::Chunk { content, cursor }) => Some((
                            Ok(Event::default()
                                .id(cursor.to_string())
                                .event("append")
                                .data(content)),
                            ExecutionLogTailState::Tail {
                                execution_id,
                                session,
                                offset: cursor,
                                validate_offset: false,
                                terminal_since: None,
                                subscriptions,
                            },
                        )),
                        Ok(ExecutionLogRead::Idle {
                            sealed,
                            total_bytes,
                        }) if execution_log_is_complete(sealed, offset, total_bytes) => Some((
                            Ok(Event::default().event("done").data("Log stream sealed")),
                            ExecutionLogTailState::Finished,
                        )),
                        Ok(ExecutionLogRead::Idle { .. }) => {
                            let terminal =
                                execution_log_execution_terminal(&stream_state, execution_id).await
                                && attune_common::repositories::artifact::ArtifactVersionRepository::log_finalization_incomplete(&stream_state.db,session.stream.artifact_version).await.ok().flatten().unwrap_or(true);
                            let now = tokio::time::Instant::now();
                            let (terminal_since, expired) =
                                advance_terminal_grace(terminal, terminal_since, now);
                            if expired {
                                stream_state
                                    .execution_log_streams
                                    .record_log_unavailable(true);
                                return Some((
                                    Ok(execution_log_error_event(
                                        "log_stream_incomplete",
                                        "Execution finished before the log stream was sealed",
                                        false,
                                    )),
                                    ExecutionLogTailState::Finished,
                                ));
                            }
                            let wakeup = wait_for_execution_log_wakeup(
                                &mut subscriptions,
                                execution_id,
                                execution_log_wait_timeout(
                                    log_stream_reconciliation_interval(session.stream.backend),
                                    terminal_since,
                                    now,
                                ),
                                stream_state.execution_log_streams.shutdown_token(),
                                lease_lost.clone(),
                            )
                            .await;
                            stream_state.execution_log_streams.record_wakeup();
                            if wakeup == ExecutionLogWakeup::Shutdown {
                                return Some((
                                    Ok(execution_log_error_event(
                                        "server_shutting_down",
                                        "The API is restarting; reconnect using the last event ID",
                                        true,
                                    )),
                                    ExecutionLogTailState::Finished,
                                ));
                            }
                            if wakeup == ExecutionLogWakeup::LeaseLost {
                                return Some((
                                    Ok(execution_log_error_event(
                                        "stream_lease_lost",
                                        "The stream admission lease expired; reconnect using the last event ID",
                                        true,
                                    )),
                                    ExecutionLogTailState::Finished,
                                ));
                            }
                            Some((
                                Ok(Event::default().comment(match wakeup {
                                    ExecutionLogWakeup::LogStream => "log-stream-changed",
                                    ExecutionLogWakeup::ExecutionTerminal => "execution-terminal",
                                    ExecutionLogWakeup::Reconciliation => "log-stream-reconciled",
                                    ExecutionLogWakeup::Shutdown => unreachable!(),
                                    ExecutionLogWakeup::LeaseLost => unreachable!(),
                                })),
                                ExecutionLogTailState::Tail {
                                    execution_id,
                                    session,
                                    offset,
                                    validate_offset: false,
                                    terminal_since,
                                    subscriptions,
                                },
                            ))
                        }
                        Err(error) => Some((
                            Ok(execution_log_read_error_event(&error)),
                            ExecutionLogTailState::Finished,
                        )),
                    }
                }
            }
        }
    });

    let stream =
        streams::guard_legacy_log(stream, state, authenticated_user, id, stream_name, permit);
    Ok((
        [("x-accel-buffering", "no")],
        Sse::new(stream).keep_alive(KeepAlive::default()),
    )
        .into_response())
}

async fn resolve_execution_log_stream(
    state: &Arc<AppState>,
    execution_id: i64,
    artifact_ref: &str,
    channel: ExecutionLogStream,
) -> attune_common::Result<Option<attune_common::models::log_stream::LogStream>> {
    state.execution_log_streams.record_tail_database_query();
    if let Some(artifact) = ArtifactRepository::find_by_ref(&state.db, artifact_ref).await? {
        state.execution_log_streams.record_tail_database_query();
        if let Some(version) = ArtifactVersionRepository::find_execution_log(
            &state.db,
            artifact.id,
            execution_id,
            channel.as_str(),
        )
        .await?
        {
            state.execution_log_streams.record_tail_database_query();
            return LogStreamRepository::find_by_artifact_version(&state.db, version.id).await;
        }
    }

    Ok(None)
}

async fn read_execution_log_chunk(
    state: &Arc<AppState>,
    session: &mut ExecutionLogReadSession,
    offset: u64,
    max_bytes: usize,
    validate_offset: bool,
) -> Result<ExecutionLogRead, ExecutionLogReadError> {
    state.execution_log_streams.record_tail_database_query();
    session.stream = LogStreamRepository::find_by_id_in_pool(&state.db, session.stream.id).await?;
    // A late allocation must never send framed ciphertext through the legacy
    // plaintext-offset transport. Reconnecting selects the protected decoder.
    let version = ArtifactVersionRepository::find_current_execution_log_version(
        &state.db,
        session.stream.artifact_version,
    )
    .await?
    .ok_or(ExecutionLogReadError::AttemptReplaced)?;
    if version.meta.as_ref().is_some_and(|meta| {
        meta.get("log_encoding").is_some() || meta.get("encrypted_log_manifest").is_some()
    }) {
        return Err(ExecutionLogReadError::AttemptReplaced);
    }
    let shared_snapshot = if session.stream.backend == LogStreamBackend::SharedFile {
        Some(super::internal_files::resolve_shared_file_log_snapshot(state, &session.stream).await?)
    } else {
        None
    };
    let total_bytes = match &shared_snapshot {
        Some(snapshot) => snapshot.size,
        None => u64::try_from(session.stream.total_bytes)
            .map_err(|_| super::internal_files::LogStreamReadError::NegativeStreamSize)?,
    };
    validate_execution_log_cursor(offset, total_bytes, &[], None)?;
    if max_bytes == 0 || (offset == total_bytes && (!validate_offset || offset == 0)) {
        return Ok(ExecutionLogRead::Idle {
            sealed: session.stream.sealed,
            total_bytes,
        });
    }
    let end = offset.saturating_add(max_bytes as u64).min(total_bytes);
    let range_start = if validate_offset {
        offset.saturating_sub(3)
    } else {
        offset
    };
    let range = ByteRange::new(range_start, end)?;
    let mut reader = if session.stream.backend == LogStreamBackend::ObjectSegments {
        load_execution_log_segments(state, session, range).await?;
        super::internal_files::stream_log_segments(
            state,
            session.segments.clone(),
            Some(range),
            true,
        )?
    } else {
        super::internal_files::stream_shared_file_log(
            &state.config.artifacts_dir,
            session.stream.sealed,
            shared_snapshot.expect("shared file snapshot"),
            Some(range),
        )
        .await?
    };
    let expected = (end - range_start) as usize;
    let mut bytes = Vec::with_capacity(expected);
    while bytes.len() < expected {
        let Some(chunk) = futures::StreamExt::next(&mut reader).await else {
            break;
        };
        bytes.extend_from_slice(&chunk?);
    }
    if bytes.len() != expected {
        return Err(ExecutionLogReadError::ShortRead {
            expected,
            actual: bytes.len(),
        });
    }
    let bytes_before_offset = (offset - range_start) as usize;
    let (before, bytes) = bytes.split_at(bytes_before_offset);
    if validate_offset {
        validate_execution_log_cursor(offset, total_bytes, before, bytes.first().copied())?;
    }
    let consumed = complete_utf8_prefix_len(bytes, session.stream.sealed && end == total_bytes);
    if consumed == 0 {
        return Ok(ExecutionLogRead::Idle {
            sealed: session.stream.sealed,
            total_bytes,
        });
    }
    let cursor = offset + consumed as u64;
    session.segments.retain(|segment| {
        u64::try_from(segment.byte_end).is_ok_and(|segment_end| segment_end > cursor)
    });
    Ok(ExecutionLogRead::Chunk {
        content: String::from_utf8_lossy(&bytes[..consumed]).into_owned(),
        cursor,
    })
}

async fn load_execution_log_segments(
    state: &AppState,
    session: &mut ExecutionLogReadSession,
    range: ByteRange,
) -> Result<(), ExecutionLogReadError> {
    let covered_end = session
        .segments
        .iter()
        .filter_map(|segment| {
            let end = u64::try_from(segment.byte_end).ok()?;
            (end > range.start).then_some(end)
        })
        .max()
        .unwrap_or(range.start);
    if covered_end >= range.end {
        return Ok(());
    }
    let query_start = i64::try_from(covered_end)
        .map_err(|_| super::internal_files::LogStreamReadError::SizeOverflow)?;
    let query_end = i64::try_from(range.end)
        .map_err(|_| super::internal_files::LogStreamReadError::SizeOverflow)?;
    state.execution_log_streams.record_tail_database_query();
    let new_segments = LogStreamRepository::segments_in_byte_range(
        &state.db,
        session.stream.id,
        query_start,
        query_end,
    )
    .await?;
    session.segments.extend(new_segments);
    session.segments.sort_by_key(|segment| segment.sequence);
    session.segments.dedup_by_key(|segment| segment.sequence);
    Ok(())
}

fn resolve_execution_log_offset(
    explicit_offset: Option<u64>,
    headers: &HeaderMap,
) -> Result<u64, ApiError> {
    if let Some(offset) = explicit_offset {
        return Ok(offset);
    }
    headers
        .get("last-event-id")
        .map(|value| {
            value
                .to_str()
                .map_err(|_| {
                    ApiError::BadRequest(
                        "Last-Event-ID must be an unsigned byte offset".to_string(),
                    )
                })?
                .parse::<u64>()
                .map_err(|_| {
                    ApiError::BadRequest(
                        "Last-Event-ID must be an unsigned byte offset".to_string(),
                    )
                })
        })
        .transpose()
        .map(|offset| offset.unwrap_or(0))
}

fn execution_log_is_complete(sealed: bool, cursor: u64, total_bytes: u64) -> bool {
    sealed && cursor == total_bytes
}

async fn execution_log_execution_terminal(state: &AppState, execution_id: i64) -> bool {
    execution_log_terminal_state(state, execution_id, "")
        .await
        .0
}

async fn execution_log_terminal_state(
    state: &AppState,
    execution_id: i64,
    stream: &str,
) -> (bool, bool, bool) {
    state.execution_log_streams.record_tail_database_query();
    let execution = ExecutionRepository::find_by_id(&state.db, execution_id)
        .await
        .ok()
        .flatten();
    execution.map_or((false, false, false), |execution| {
        let terminal = matches!(
            execution.status,
            ExecutionStatus::Completed
                | ExecutionStatus::Failed
                | ExecutionStatus::Cancelled
                | ExecutionStatus::Timeout
                | ExecutionStatus::Abandoned
        );
        (
            terminal,
            attune_common::runtime_log_completion::execution_stream_is_empty(&execution, stream),
            attune_common::runtime_log_completion::execution_stdout_is_inline(&execution, stream),
        )
    })
}

fn execution_log_inline_event(offset: u64) -> Event {
    if offset == 0 {
        Event::default()
            .id("0")
            .event("inline")
            .data("Stored in execution result")
    } else {
        execution_log_error_event(
            "inline_stdout_offset_beyond_end",
            "Inline stdout has no log cursor",
            false,
        )
    }
}

fn execution_log_attempt_replaced_event() -> Event {
    Event::default()
        .id("0")
        .event("attempt_replaced")
        .data("Execution log producer changed")
}

pub(crate) fn advance_terminal_grace(
    terminal: bool,
    terminal_since: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> (Option<tokio::time::Instant>, bool) {
    if !terminal {
        return (None, false);
    }
    let terminal_since = terminal_since.unwrap_or(now);
    (
        Some(terminal_since),
        now.duration_since(terminal_since) >= LOG_STREAM_TERMINAL_GRACE,
    )
}

fn log_stream_reconciliation_interval(backend: LogStreamBackend) -> Duration {
    match backend {
        LogStreamBackend::ObjectSegments => LOG_STREAM_RECONCILIATION_INTERVAL,
        LogStreamBackend::SharedFile => SHARED_FILE_LOG_STREAM_RECONCILIATION_INTERVAL,
    }
}

fn execution_log_wait_timeout(
    reconciliation_interval: Duration,
    terminal_since: Option<tokio::time::Instant>,
    now: tokio::time::Instant,
) -> Duration {
    terminal_since
        .map(|since| {
            (since + LOG_STREAM_TERMINAL_GRACE)
                .saturating_duration_since(now)
                .min(reconciliation_interval)
        })
        .unwrap_or(reconciliation_interval)
}

fn is_terminal_execution_update(payload: &str, execution_id: i64) -> bool {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()
        .is_some_and(|value| {
            value.get("entity_type").and_then(|value| value.as_str()) == Some("execution")
                && value.get("entity_id").and_then(|value| value.as_i64()) == Some(execution_id)
                && matches!(
                    value.get("status").and_then(|value| value.as_str()),
                    Some("completed" | "failed" | "cancelled" | "timeout" | "abandoned")
                )
        })
}

async fn wait_for_execution_terminal_update(
    updates: &mut broadcast::Receiver<String>,
    execution_id: i64,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match tokio::time::timeout(remaining, updates.recv()).await {
            Ok(Ok(payload)) if is_terminal_execution_update(&payload, execution_id) => return true,
            Ok(Ok(_)) => {}
            // We cannot safely attribute skipped messages to this execution.
            // Reconcile immediately instead of treating lag as a match.
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => return false,
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return false,
        }
    }
}

async fn wait_for_execution_log_wakeup(
    subscriptions: &mut ExecutionLogSubscriptions,
    execution_id: i64,
    timeout: Duration,
    shutdown: tokio_util::sync::CancellationToken,
    lease_lost: tokio_util::sync::CancellationToken,
) -> ExecutionLogWakeup {
    tokio::select! {
        _ = shutdown.cancelled() => ExecutionLogWakeup::Shutdown,
        _ = lease_lost.cancelled() => ExecutionLogWakeup::LeaseLost,
        notified = subscriptions.log_stream.wait(timeout) => {
            if notified {
                ExecutionLogWakeup::LogStream
            } else {
                ExecutionLogWakeup::Reconciliation
            }
        }
        terminal = wait_for_execution_terminal_update(
            &mut subscriptions.execution_updates,
            execution_id,
            timeout,
        ) => {
            if terminal {
                ExecutionLogWakeup::ExecutionTerminal
            } else {
                ExecutionLogWakeup::Reconciliation
            }
        }
    }
}

fn execution_log_error_payload(
    code: &'static str,
    message: &'static str,
    retryable: bool,
) -> String {
    serde_json::to_string(&ExecutionLogPublicError {
        code,
        message,
        retryable,
    })
    .expect("static log stream error serializes")
}

fn execution_log_error_event(code: &'static str, message: &'static str, retryable: bool) -> Event {
    Event::default()
        .event("error")
        .data(execution_log_error_payload(code, message, retryable))
}

fn execution_log_internal_error_event(_: &attune_common::error::Error) -> Event {
    execution_log_error_event(
        "log_stream_unavailable",
        "Log stream metadata is temporarily unavailable",
        true,
    )
}

fn execution_log_read_error_event(error: &ExecutionLogReadError) -> Event {
    match error {
        ExecutionLogReadError::AttemptReplaced => execution_log_attempt_replaced_event(),
        ExecutionLogReadError::OffsetBeyondEnd { .. }
        | ExecutionLogReadError::SplitUtf8CodePoint(_) => execution_log_error_event(
            "invalid_log_cursor",
            "The requested log cursor is invalid",
            false,
        ),
        _ => execution_log_error_event(
            "log_stream_read_failed",
            "The log stream could not be read",
            true,
        ),
    }
}

fn validate_execution_log_cursor(
    offset: u64,
    total_bytes: u64,
    bytes_before_offset: &[u8],
    byte_at_offset: Option<u8>,
) -> Result<(), ExecutionLogReadError> {
    if offset > total_bytes {
        return Err(ExecutionLogReadError::OffsetBeyondEnd {
            offset,
            total_bytes,
        });
    }
    let previous_bytes_end_midpoint =
        complete_utf8_prefix_len(bytes_before_offset, false) != bytes_before_offset.len();
    if previous_bytes_end_midpoint
        || byte_at_offset.is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
    {
        return Err(ExecutionLogReadError::SplitUtf8CodePoint(offset));
    }
    Ok(())
}

fn complete_utf8_prefix_len(bytes: &[u8], sealed: bool) -> usize {
    if sealed {
        return bytes.len();
    }
    let mut checked = 0;
    loop {
        match std::str::from_utf8(&bytes[checked..]) {
            Ok(_) => return bytes.len(),
            Err(error) => {
                checked += error.valid_up_to();
                match error.error_len() {
                    Some(invalid_len) => checked += invalid_len,
                    None => return checked,
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ExecutionVisibilityAnchorRow {
    id: i64,
    action_ref: String,
}

/// Memoizes the (potentially recursive) lookups used by
/// [`authorize_execution_access`] so that repeated Read/Decrypt checks
/// against the same execution within one request only hit the database
/// once for each of the tree anchor and the ancestor-executor chain.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExecutionVisibilityCache {
    managing_packs: HashMap<i64, Option<i64>>,
    lineages: HashMap<i64, Option<attune_common::repositories::execution::ExecutionLineageRow>>,
    ancestor_owners: HashMap<i64, Vec<i64>>,
    public_actions: HashMap<String, bool>,
}

impl ExecutionVisibilityCache {
    pub(crate) fn managing_pack(&self, execution: i64) -> Option<i64> {
        self.managing_packs.get(&execution).copied().flatten()
    }
    pub(crate) async fn load_ownership_on(
        &mut self,
        db: &mut sqlx::PgConnection,
        ids: &[i64],
    ) -> Result<(), ApiError> {
        let mut missing = ids
            .iter()
            .copied()
            .chain(ids.iter().filter_map(|id| {
                self.lineages
                    .get(id)
                    .and_then(Option::as_ref)
                    .map(|lineage| lineage.anchor_id)
            }))
            .filter(|id| !self.managing_packs.contains_key(id))
            .collect::<Vec<_>>();
        missing.sort_unstable();
        missing.dedup();
        for batch in missing.chunks(64) {
            let owners = attune_common::repositories::iam_ownership::IamOwnershipRepository::execution_packs(&mut *db, batch).await?;
            for id in batch {
                self.managing_packs.insert(*id, owners.get(id).copied());
            }
        }
        Ok(())
    }

    pub(crate) async fn load_public_actions_on(
        &mut self,
        db: &mut sqlx::PgConnection,
        refs: &[String],
    ) -> Result<(), ApiError> {
        let mut missing = refs
            .iter()
            .filter(|reference| !self.public_actions.contains_key(*reference))
            .cloned()
            .collect::<Vec<_>>();
        missing.sort_unstable();
        missing.dedup();
        for batch in missing.chunks(64) {
            let rows = ActionRepository::find_disclosure_visibility(&mut *db, batch).await?;
            for reference in batch {
                self.public_actions.insert(reference.clone(), false);
            }
            for (reference, visibility) in rows {
                self.public_actions
                    .insert(reference, visibility == ActionReferenceVisibility::Public);
            }
        }
        Ok(())
    }

    async fn public_action_on(
        &mut self,
        db: &mut sqlx::PgConnection,
        reference: &str,
    ) -> Result<bool, ApiError> {
        self.load_public_actions_on(db, &[reference.to_string()])
            .await?;
        Ok(self.public_actions.get(reference).copied().unwrap_or(false))
    }
    async fn ancestors_on(
        &mut self,
        db: &mut sqlx::PgConnection,
        execution: &attune_common::repositories::execution::ExecutionAuthorizationRow,
    ) -> Result<Vec<i64>, ApiError> {
        let Some(parent) = execution.parent else {
            return Ok(Vec::new());
        };
        if let Some(Some(row)) = self.lineages.get(&execution.id) {
            return Ok(row.ancestor_identity_ids.clone());
        }
        if let Some(ids) = self.ancestor_owners.get(&execution.id) {
            return Ok(ids.clone());
        }
        let ids = ExecutionRepository::find_ancestor_identity_ids(db, parent).await?;
        self.ancestor_owners.insert(execution.id, ids.clone());
        Ok(ids)
    }

    pub(crate) async fn load_on(
        &mut self,
        db: &mut sqlx::PgConnection,
        ids: &[i64],
    ) -> Result<(), ApiError> {
        let mut missing = ids
            .iter()
            .copied()
            .filter(|id| !self.lineages.contains_key(id))
            .collect::<Vec<_>>();
        missing.sort_unstable();
        missing.dedup();
        for batch in missing.chunks(64) {
            let rows = ExecutionRepository::find_authorization_lineages(&mut *db, batch).await?;
            for id in batch {
                self.lineages.insert(*id, None);
            }
            for row in rows {
                self.lineages.insert(row.execution_id, Some(row));
            }
        }
        let refs = ids
            .iter()
            .filter_map(|id| self.lineages.get(id).and_then(Option::as_ref))
            .map(|row| row.anchor_action_ref.clone())
            .collect::<Vec<_>>();
        self.load_public_actions_on(db, &refs).await?;
        Ok(())
    }

    async fn resolve_on(
        &mut self,
        db: &mut sqlx::PgConnection,
        execution: &attune_common::repositories::execution::ExecutionAuthorizationRow,
    ) -> Result<attune_common::repositories::execution::ExecutionLineageRow, ApiError> {
        if execution.parent.is_none() {
            return Ok(
                attune_common::repositories::execution::ExecutionLineageRow {
                    execution_id: execution.id,
                    anchor_id: execution.id,
                    anchor_action_ref: execution.action_ref.clone(),
                    ancestor_identity_ids: Vec::new(),
                    cyclic: false,
                },
            );
        }
        self.load_on(db, &[execution.id]).await?;
        let row = self
            .lineages
            .get(&execution.id)
            .and_then(Option::as_ref)
            .ok_or_else(|| ApiError::NotFound("Execution ancestry is unavailable".into()))?;
        if row.cyclic {
            return Err(ApiError::Forbidden("Execution ancestry is cyclic".into()));
        }
        Ok(row.clone())
    }
}

async fn authorize_execution_log_stream(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    execution: &attune_common::models::Execution,
    stream_name: &str,
) -> Result<(), ApiError> {
    if user.claims.token_type != TokenType::Access {
        state.authorization_service().effective_grants(user).await?;
    } else {
        authorize_execution_access(
            state,
            user,
            execution,
            Action::Read,
            None,
            &mut ExecutionVisibilityCache::default(),
        )
        .await?;
    }
    let channel = match ExecutionLogStream::parse(stream_name)? {
        ExecutionLogStream::Stdout => attune_common::output_classification::OutputChannel::Stdout,
        ExecutionLogStream::Stderr => attune_common::output_classification::OutputChannel::Stderr,
    };
    crate::secret_disclosure::authorize_runtime_log(state, user, execution, channel).await
}

/// Authorizes access to an execution for the given action.
///
/// `snapshot`, when provided, is a pre-loaded identity-attributes + effective-grants
/// snapshot (see `authz::AuthorizationSnapshot`) reused from the caller instead of being
/// reloaded from the database. `anchor_cache` memoizes the (potentially recursive)
/// visibility-anchor lookup so that repeated Read/Decrypt checks against the same
/// execution within one request only hit the database once.
pub(crate) async fn authorize_execution_access(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    execution: &attune_common::models::Execution,
    action: Action,
    snapshot: Option<&AuthorizationSnapshot>,
    visibility_cache: &mut ExecutionVisibilityCache,
) -> Result<(), ApiError> {
    authorize_execution_projection(
        state,
        user,
        &attune_common::repositories::execution::ExecutionAuthorizationRow::from(execution),
        action,
        snapshot,
        visibility_cache,
    )
    .await
}

pub(crate) async fn authorize_execution_projection(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    execution: &attune_common::repositories::execution::ExecutionAuthorizationRow,
    action: Action,
    snapshot: Option<&AuthorizationSnapshot>,
    visibility_cache: &mut ExecutionVisibilityCache,
) -> Result<(), ApiError> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Ok(());
    }
    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let loaded_snapshot = if snapshot.is_none() {
        authz.load_snapshot(user).await?
    } else {
        None
    };
    let snapshot = snapshot.or(loaded_snapshot.as_ref());
    let ctx = {
        let mut connection = state.db.acquire().await?;
        execution_projection_context_on(
            &mut connection,
            execution,
            action,
            snapshot,
            visibility_cache,
            identity_id,
        )
        .await?
    };
    let anchor_ref = ctx.target_ref.clone().unwrap_or_default();
    let check = AuthorizationCheck {
        resource: Resource::Executions,
        action,
        context: ctx,
    };
    let result = match snapshot {
        Some(snapshot) => authz.authorize_with_snapshot(user, Some(snapshot), check),
        None => authz.authorize(user, check).await,
    };
    if result.is_ok() {
        return Ok(());
    }
    if action == Action::Read && user.claims.token_type == TokenType::Access {
        let mut connection = state.db.acquire().await?;
        if visibility_cache
            .public_action_on(&mut connection, &anchor_ref)
            .await?
        {
            return Ok(());
        }
    }
    result
}

/// Transaction-aware projection check using the guard's retained Access IAM or
/// separate legacy execution caps, never recorded authority or a cached allow.
pub(crate) async fn authorize_execution_projection_on(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    execution: &attune_common::repositories::execution::ExecutionAuthorizationRow,
    action: Action,
    snapshot: &AuthorizationSnapshot,
    visibility_cache: &mut ExecutionVisibilityCache,
    connection: &mut sqlx::PgConnection,
) -> Result<(), ApiError> {
    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".into()))?;
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) || crate::recorded_consumers::is_recorded(user)?
        || identity_id != snapshot.identity_id
    {
        return Err(ApiError::Forbidden(
            "Current disclosure identity is required".into(),
        ));
    }
    let ctx = execution_projection_context_on(
        connection,
        execution,
        action,
        Some(snapshot),
        visibility_cache,
        identity_id,
    )
    .await?;
    let anchor_ref = ctx.target_ref.clone().unwrap_or_default();
    let result = state.authorization_service().authorize_with_snapshot(
        user,
        Some(snapshot),
        AuthorizationCheck {
            resource: Resource::Executions,
            action,
            context: ctx,
        },
    );
    if result.is_ok() {
        return Ok(());
    }
    if action == Action::Read
        && user.claims.token_type == TokenType::Access
        && visibility_cache
            .public_action_on(connection, &anchor_ref)
            .await?
    {
        return Ok(());
    }
    result
}

async fn execution_projection_context_on(
    connection: &mut sqlx::PgConnection,
    execution: &attune_common::repositories::execution::ExecutionAuthorizationRow,
    action: Action,
    snapshot: Option<&AuthorizationSnapshot>,
    visibility_cache: &mut ExecutionVisibilityCache,
    identity_id: i64,
) -> Result<AuthorizationContext, ApiError> {
    let mut ctx = AuthorizationContext::new(identity_id);
    let (anchor, ancestor_ids) = if matches!(action, Action::Read | Action::Decrypt) {
        let lineage = visibility_cache.resolve_on(connection, execution).await?;
        (
            ExecutionVisibilityAnchorRow {
                id: lineage.anchor_id,
                action_ref: lineage.anchor_action_ref,
            },
            lineage.ancestor_identity_ids,
        )
    } else {
        (
            ExecutionVisibilityAnchorRow {
                id: execution.id,
                action_ref: execution.action_ref.clone(),
            },
            visibility_cache.ancestors_on(connection, execution).await?,
        )
    };

    ctx.target_id = Some(anchor.id);
    if snapshot.is_some_and(|snapshot| {
        snapshot.grants.iter().any(|grant| {
            grant.resource == Resource::Executions
                && grant.actions.contains(&action)
                && grant
                    .constraints
                    .as_ref()
                    .is_some_and(|scope| scope.managing_pack_id.is_some())
        })
    }) {
        visibility_cache
            .load_ownership_on(connection, &[anchor.id])
            .await?;
        ctx.managing_pack_id = visibility_cache
            .managing_packs
            .get(&anchor.id)
            .copied()
            .flatten();
    }
    ctx.target_ref = Some(anchor.action_ref.clone());
    ctx.pack_ref = anchor
        .action_ref
        .split_once('.')
        .map(|(pack, _)| pack.to_string());

    // `owner`/`execution_scope` constraints ("self"/"descendants") are
    // evaluated against *this* execution's own executor and its full
    // ancestor chain, not the visibility anchor above. The anchor roots
    // pack_refs/refs/ids-based visibility at the top-level workflow action
    // (matching the bulk list endpoint), but "self"/"descendants" scoping
    // must stay keyed on who actually executed this execution (or one of
    // its ancestors), matching `history.rs`'s reference semantics. Using the
    // anchor's executor here would silently widen a "self"-scoped grant into
    // "descendants" for every workflow the identity happens to own.
    ctx.owner_identity_id = execution.executor;
    ctx.execution_owner_identity_id = execution.executor;
    ctx.execution_ancestor_identity_ids = ancestor_ids;

    Ok(ctx)
}

fn emit_execution_secret_disclosure_audit(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    execution: &attune_common::models::Execution,
    paths: Vec<String>,
) {
    use attune_common::audit::{event_type, AuditCategory, AuditEventBuilder, AuditOutcome};
    let mut builder = AuditEventBuilder::new(
        AuditCategory::Secret,
        event_type::secret::EXECUTION_VALUES_DECRYPTED,
        AuditOutcome::Success,
    )
    .resource("executions")
    .resource_id(execution.id)
    .resource_ref(execution.action_ref.clone())
    .actor_login(user.login().to_string())
    .actor_token_type(format!("{:?}", user.claims.token_type).to_lowercase())
    .with_details(serde_json::json!({
        "execution_id": execution.id,
        "action_ref": execution.action_ref,
        "paths": paths,
    }));
    if let Ok(id) = user.identity_id() {
        builder = builder.actor_identity(id);
    }
    state.audit_emitter.emit(builder.build());
}

fn authenticate_execution_stream_user(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    user: Result<RequireAuth, crate::auth::middleware::AuthError>,
) -> Result<AuthenticatedUser, ApiError> {
    match user {
        Ok(RequireAuth(user)) => Ok(user),
        Err(_) => {
            if let Some(user) = crate::auth::oidc::cookie_authenticated_user(headers, state)? {
                return Ok(user);
            }

            Err(ApiError::Unauthorized(
                "Missing authentication token".to_string(),
            ))
        }
    }
}

fn validate_execution_log_stream_user(
    user: &AuthenticatedUser,
    execution_id: i64,
) -> Result<(), ApiError> {
    let recorded = crate::recorded_consumers::is_recorded(user)?;
    if user.claims.token_type == TokenType::Execution && !recorded {
        validate_execution_token_scope(&user.claims, execution_id)?;
    }
    // Own-execution scope is not API opt-in. Check before leases or log backends.
    if user.claims.token_type == TokenType::Execution
        && crate::authz::execution_permission_set_refs(user).is_empty()
        && !crate::authz::execution_has_standard_access(user)
    {
        return Err(ApiError::Forbidden(
            "Execution log access requires explicit permission_set_refs".into(),
        ));
    }
    if recorded {
        return Ok(());
    }
    let claims = &user.claims;

    match claims.token_type {
        TokenType::Access | TokenType::Execution => Ok(()),
        TokenType::Sensor | TokenType::Refresh | TokenType::Worker => Err(ApiError::Unauthorized(
            "Invalid authentication token".to_string(),
        )),
    }
}

fn validate_execution_token_scope(claims: &Claims, execution_id: i64) -> Result<(), ApiError> {
    if claims.scope.as_deref() != Some("execution") {
        return Err(ApiError::Unauthorized(
            "Invalid authentication token".to_string(),
        ));
    }

    let token_execution_id = claims
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("execution_id"))
        .and_then(|value| value.as_i64())
        .ok_or_else(|| ApiError::Unauthorized("Invalid authentication token".to_string()))?;

    if token_execution_id != execution_id {
        return Err(ApiError::Forbidden(format!(
            "Execution token is not valid for execution {}",
            execution_id
        )));
    }

    Ok(())
}

fn validate_execution_updates_stream_user(
    user: &AuthenticatedUser,
    execution_id: Option<i64>,
) -> Result<(), ApiError> {
    if crate::recorded_consumers::is_recorded(user)? {
        return Ok(());
    }
    let claims = &user.claims;

    match claims.token_type {
        TokenType::Access => Ok(()),
        TokenType::Execution => {
            let execution_id = execution_id.ok_or_else(|| {
                ApiError::Forbidden(
                    "Execution tokens require an execution_id filter for update streams"
                        .to_string(),
                )
            })?;
            validate_execution_token_scope(claims, execution_id)
        }
        TokenType::Sensor | TokenType::Refresh | TokenType::Worker => Err(ApiError::Unauthorized(
            "Invalid authentication token".to_string(),
        )),
    }
}

#[derive(serde::Deserialize)]
pub struct StreamExecutionParams {
    pub execution_id: Option<i64>,
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/executions",
            get(list_executions).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionMetadata,
            )),
        )
        .route(
            "/executions/execute",
            axum::routing::post(create_execution).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionCreate,
            )),
        )
        .route(
            "/executions/stats",
            get(get_execution_stats).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionMetadata,
            )),
        )
        .route(
            "/executions/stream",
            get(stream_execution_updates).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionStream,
            )),
        )
        .route(
            "/executions/{id}/logs/{stream}/stream",
            get(stream_execution_log).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionStream,
            )),
        )
        .route(
            "/executions/{id}",
            get(get_execution).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionMetadata,
            )),
        )
        .route(
            "/executions/{id}/workflow-cache-iterations",
            get(list_workflow_cache_iterations).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionMetadata,
            )),
        )
        .route(
            "/executions/{id}/workflow-task-waits",
            get(list_workflow_task_waits).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionMetadata,
            )),
        )
        .route(
            "/executions/{id}/workflow-recovery/preview",
            axum::routing::post(recovery::preview),
        )
        .route(
            "/executions/{id}/workflow-recovery",
            get(recovery::lineage).post(recovery::confirm),
        )
        .route(
            "/executions/{id}/cancel",
            axum::routing::post(cancel_execution).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionControl,
            )),
        )
        .route(
            "/executions/{id}/reschedule",
            axum::routing::post(reschedule_execution).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionControl,
            )),
        )
        .route(
            "/executions/status/{status}",
            get(list_executions_by_status).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionMetadata,
            )),
        )
        .route(
            "/enforcements/{enforcement_id}/executions",
            get(list_executions_by_enforcement).layer(axum::Extension(
                crate::auth::middleware::RecordedRuntimeConsumer::ExecutionMetadata,
            )),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::jwt::{validate_token, JwtConfig};
    use attune_common::auth::jwt::{
        generate_execution_token, generate_execution_token_with_permission_sets,
    };
    use attune_common::rbac::{
        Action as RbacAction, ExecutionScopeConstraint, GrantConstraints, Resource as RbacResource,
    };
    use std::collections::HashMap;

    #[test]
    fn test_execution_routes_structure() {
        // Just verify the router can be constructed
        let _router = routes();
    }

    #[test]
    fn grants_include_execution_action_accepts_scoped_grants() {
        let grants = vec![Grant {
            resource: RbacResource::Executions,
            actions: vec![RbacAction::Read],
            constraints: Some(GrantConstraints {
                pack_refs: Some(vec!["python_example".to_string()]),
                ..Default::default()
            }),
        }];

        assert!(grants_include_execution_action(&grants, RbacAction::Read));
        assert!(!grants_include_execution_action(
            &grants,
            RbacAction::Cancel
        ));
    }

    #[test]
    fn collect_execution_visibility_grants_filters_unsupported_constraints() {
        let grants = vec![
            Grant {
                resource: RbacResource::Executions,
                actions: vec![RbacAction::Read],
                constraints: Some(GrantConstraints {
                    pack_refs: Some(vec!["python_example".to_string()]),
                    ..Default::default()
                }),
            },
            Grant {
                resource: RbacResource::Executions,
                actions: vec![RbacAction::Read],
                constraints: Some(GrantConstraints {
                    owner_refs: Some(vec!["forbidden".to_string()]),
                    ..Default::default()
                }),
            },
        ];
        let attrs = HashMap::new();
        let filtered = collect_execution_visibility_grants(&grants, RbacAction::Read, &attrs);
        assert_eq!(filtered.len(), 1);
        assert_eq!(
            filtered[0].pack_refs.as_deref(),
            Some(&["python_example".to_string()][..])
        );
    }

    #[test]
    fn collect_execution_visibility_grants_applies_attribute_constraints() {
        let grants = vec![Grant {
            resource: RbacResource::Executions,
            actions: vec![RbacAction::Read],
            constraints: Some(GrantConstraints {
                execution_scope: Some(ExecutionScopeConstraint::Descendants),
                attributes: Some(HashMap::from([(
                    "team".to_string(),
                    serde_json::json!("platform"),
                )])),
                ..Default::default()
            }),
        }];
        let mut attrs = HashMap::new();
        attrs.insert("team".to_string(), serde_json::json!("platform"));
        assert_eq!(
            collect_execution_visibility_grants(&grants, RbacAction::Read, &attrs).len(),
            1
        );

        attrs.insert("team".to_string(), serde_json::json!("other"));
        assert!(collect_execution_visibility_grants(&grants, RbacAction::Read, &attrs).is_empty());
    }

    #[test]
    fn execution_token_scope_must_match_requested_execution() {
        let jwt_config = JwtConfig {
            secret: "test_secret_key_for_testing".to_string(),
            access_token_expiration: 3600,
            refresh_token_expiration: 604800,
        };

        let token = generate_execution_token_with_permission_sets(
            42,
            123,
            "core.echo",
            &jwt_config,
            None,
            &["standard".into()],
        )
        .unwrap();
        let claims = validate_token(&token, &jwt_config).unwrap();
        let user = AuthenticatedUser::from_claims(claims);
        validate_execution_log_stream_user(&user, 123).unwrap();
        let err = validate_execution_log_stream_user(&user, 456).unwrap_err();
        assert!(matches!(err, ApiError::Forbidden(_)));
    }

    #[test]
    fn execution_log_stream_rejects_missing_or_empty_permission_refs() {
        let jwt_config = JwtConfig {
            secret: "test_secret_key_for_testing".to_string(),
            access_token_expiration: 3600,
            refresh_token_expiration: 604800,
        };
        let token = generate_execution_token(42, 123, "core.echo", &jwt_config, None).unwrap();
        let claims = validate_token(&token, &jwt_config).unwrap();
        let mut user = AuthenticatedUser::from_claims(claims);
        user.claims
            .metadata
            .as_mut()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("permission_set_refs");
        assert!(matches!(
            validate_execution_log_stream_user(&user, 123),
            Err(ApiError::Forbidden(_))
        ));
        for refs in [
            serde_json::json!([]),
            serde_json::json!(["", "  "]),
            serde_json::json!([null, 42]),
        ] {
            user.claims.metadata.as_mut().unwrap()["permission_set_refs"] = refs;
            assert!(matches!(
                validate_execution_log_stream_user(&user, 123),
                Err(ApiError::Forbidden(_))
            ));
        }
    }

    #[test]
    fn execution_log_ref_matches_worker_artifact_ref() {
        assert_eq!(
            ExecutionLogStream::Stdout.artifact_ref("core.echo"),
            "core.echo.stdout.log"
        );
    }

    #[test]
    fn execution_log_route_explicit_offset_takes_precedence() {
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", "41".parse().unwrap());

        assert_eq!(
            resolve_execution_log_offset(Some(17), &headers).unwrap(),
            17
        );
    }

    #[test]
    fn execution_log_route_resumes_from_last_event_id() {
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", "41".parse().unwrap());

        assert_eq!(resolve_execution_log_offset(None, &headers).unwrap(), 41);
    }

    #[test]
    fn execution_log_route_rejects_invalid_last_event_id() {
        let mut headers = HeaderMap::new();
        headers.insert("last-event-id", "not-a-cursor".parse().unwrap());

        assert!(matches!(
            resolve_execution_log_offset(None, &headers),
            Err(ApiError::BadRequest(_))
        ));
    }

    #[test]
    fn execution_log_completion_requires_sealed_stream_at_total_bytes() {
        assert!(execution_log_is_complete(true, 12, 12));
        assert!(!execution_log_is_complete(false, 12, 12));
        assert!(!execution_log_is_complete(true, 11, 12));
    }

    #[test]
    fn execution_log_cursor_rejects_offsets_beyond_end_and_inside_utf8() {
        assert!(matches!(
            validate_execution_log_cursor(13, 12, &[], None),
            Err(ExecutionLogReadError::OffsetBeyondEnd { .. })
        ));
        assert!(matches!(
            validate_execution_log_cursor(2, 12, &[], Some(0x82)),
            Err(ExecutionLogReadError::SplitUtf8CodePoint(2))
        ));
        assert!(validate_execution_log_cursor(12, 12, &[], None).is_ok());
        assert!(matches!(
            validate_execution_log_cursor(3, 3, &[0xe2, 0x82], None),
            Err(ExecutionLogReadError::SplitUtf8CodePoint(3))
        ));
    }

    #[test]
    fn execution_log_cursor_stops_before_split_utf8_code_point() {
        let bytes = [b'a', b'b', b'c', 0xe2, 0x82];

        assert_eq!(complete_utf8_prefix_len(&bytes, false), 3);
        assert_eq!(complete_utf8_prefix_len(&bytes, true), bytes.len());
    }

    #[test]
    fn execution_log_cursor_handles_invalid_bytes_before_split_utf8() {
        let bytes = [0xff, 0xe2, 0x82];

        assert_eq!(complete_utf8_prefix_len(&bytes, false), 1);
    }

    #[test]
    fn sealed_utf8_chunk_keeps_a_code_point_split_at_the_chunk_boundary() {
        let mut bytes = vec![b'a'; LOG_STREAM_READ_CHUNK_SIZE - 1];
        bytes.push(0xe2);

        assert_eq!(complete_utf8_prefix_len(&bytes, false), bytes.len() - 1);
        assert_eq!(complete_utf8_prefix_len(&bytes, true), bytes.len());
    }

    #[test]
    fn allocation_and_terminal_grace_have_distinct_outcomes() {
        let now = tokio::time::Instant::now();
        assert_eq!(advance_terminal_grace(false, Some(now), now), (None, false));
        assert_eq!(advance_terminal_grace(true, None, now), (Some(now), false));
        assert_eq!(
            advance_terminal_grace(true, Some(now), now + LOG_STREAM_TERMINAL_GRACE),
            (Some(now), true)
        );
    }

    #[test]
    fn reconciliation_is_bounded_by_backend_and_terminal_grace() {
        assert_eq!(
            log_stream_reconciliation_interval(LogStreamBackend::ObjectSegments),
            Duration::from_secs(15)
        );
        assert_eq!(
            log_stream_reconciliation_interval(LogStreamBackend::SharedFile),
            Duration::from_secs(1)
        );
        let now = tokio::time::Instant::now();
        assert_eq!(
            execution_log_wait_timeout(
                LOG_STREAM_RECONCILIATION_INTERVAL,
                Some(now),
                now + Duration::from_secs(1),
            ),
            Duration::from_secs(1)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_execution_update_wakes_before_object_reconciliation() {
        let started = tokio::time::Instant::now();
        let (updates, _) = broadcast::channel(8);
        let wakeups = crate::log_stream_wakeups::LogStreamWakeups::default();
        let mut subscriptions = ExecutionLogSubscriptions {
            log_stream: wakeups.subscribe(7),
            execution_updates: updates.subscribe(),
        };

        updates
            .send(r#"{"entity_type":"execution","entity_id":41,"status":"failed"}"#.into())
            .unwrap();
        updates
            .send(r#"{"entity_type":"execution","entity_id":42,"status":"completed"}"#.into())
            .unwrap();

        assert_eq!(
            wait_for_execution_log_wakeup(
                &mut subscriptions,
                42,
                Duration::from_secs(15),
                tokio_util::sync::CancellationToken::new(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await,
            ExecutionLogWakeup::ExecutionTerminal
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn log_notification_remains_an_immediate_wakeup() {
        let (updates, _) = broadcast::channel(8);
        let wakeups = crate::log_stream_wakeups::LogStreamWakeups::default();
        let mut subscriptions = ExecutionLogSubscriptions {
            log_stream: wakeups.subscribe(7),
            execution_updates: updates.subscribe(),
        };
        assert!(wakeups.wake(7));

        assert_eq!(
            wait_for_execution_log_wakeup(
                &mut subscriptions,
                42,
                Duration::from_secs(15),
                tokio_util::sync::CancellationToken::new(),
                tokio_util::sync::CancellationToken::new(),
            )
            .await,
            ExecutionLogWakeup::LogStream
        );
    }

    #[tokio::test]
    async fn shutdown_wakes_active_log_streams_for_reconnect() {
        let (updates, _) = broadcast::channel(8);
        let wakeups = crate::log_stream_wakeups::LogStreamWakeups::default();
        let mut subscriptions = ExecutionLogSubscriptions {
            log_stream: wakeups.subscribe(7),
            execution_updates: updates.subscribe(),
        };
        let shutdown = tokio_util::sync::CancellationToken::new();
        shutdown.cancel();

        assert_eq!(
            wait_for_execution_log_wakeup(
                &mut subscriptions,
                42,
                Duration::from_secs(15),
                shutdown,
                tokio_util::sync::CancellationToken::new(),
            )
            .await,
            ExecutionLogWakeup::Shutdown
        );
    }

    #[test]
    fn public_log_errors_are_typed_and_do_not_include_internal_details() {
        let payload = execution_log_error_payload(
            "log_stream_read_failed",
            "The log stream could not be read",
            true,
        );

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
            serde_json::json!({
                "code": "log_stream_read_failed",
                "message": "The log stream could not be read",
                "retryable": true
            })
        );
        assert!(!payload.contains("repository"));
        assert!(!payload.contains("/opt/attune"));
    }
}
