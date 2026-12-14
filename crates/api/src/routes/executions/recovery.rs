//! Preview and admit a linked recovery, with a transaction-held Access policy.
use super::*;
use crate::{
    dto::execution::{
        PinnedWorkflowTask, WorkflowRecoveryConfirmRequest, WorkflowRecoveryLineage,
        WorkflowRecoveryPreview, WorkflowRecoveryPreviewRequest, WorkflowRecoveryResponse,
    },
    receipt_disclosure::retain_access_iam_on,
};
use attune_common::{
    audit::{AuditCategory, AuditEventBuilder, AuditOutcome, AuditRepository},
    models::Execution,
    repositories::{
        accepted_input::AcceptedInputRepository,
        cache::{CacheEntryRepository, CacheTransactionMode},
        execution::ExecutionAuthorizationRow,
        execution_admission::ExecutionAdmissionRepository,
        iam_ownership::IamOwnershipRepository,
        pack_release::PackReleaseRepository,
        runtime_target::{ComponentTarget, RuntimeTarget, RuntimeTargetRepository},
        schema_type::SchemaTypeRepository,
        workflow_recovery::{
            RecoveryAdmission, RecoveryCandidate, RecoveryEvidence, RecoveryProofError,
            RecoveryUnavailable, WorkflowRecoveryRepository as Recovery, MAX_STATEMENTS,
            MAX_STATEMENT_BYTES,
        },
    },
    workflow::graph::TaskGraph,
};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

const PREVIEW_LIFETIME: i64 = 300;

#[utoipa::path(
    post, path = "/api/v1/executions/{id}/workflow-recovery/preview", tag = "executions",
    operation_id = "preview_workflow_recovery",
    params(("id" = i64, Path, description = "Source workflow execution")),
    request_body = WorkflowRecoveryPreviewRequest,
    responses((status = 200, description = "Recovery preview", body = inline(ApiResponse<WorkflowRecoveryPreview>)),
              (status = 403, description = "Source workflow is unavailable to this identity"),
              (status = 404, description = "Execution not found")),
    security(("bearer_auth" = []))
)]
pub(crate) async fn preview(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
    Json(request): Json<WorkflowRecoveryPreviewRequest>,
) -> ApiResult<impl IntoResponse> {
    let actor = access_identity(&user)?;
    validate_statements(&request.reconciliation)?;
    let mut tx = state.db.begin().await?;
    SchemaTypeRepository::lock_selection(&mut tx).await?;
    CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::Read).await?;
    let snapshot = retain_access_iam_on(&mut tx, actor).await?;
    let mut visibility = ExecutionVisibilityCache::default();
    let source = Recovery::find_source_for_update(&mut tx, id)
        .await?
        .ok_or_else(missing_execution)?;
    can_read(&state, &user, &snapshot, &mut visibility, &mut tx, &source).await?;
    let response = if Recovery::admission(&mut tx, id).await?.is_some() {
        unavailable(RecoveryUnavailable::AlreadyAdmitted)
    } else if source.status == ExecutionStatus::Canceling {
        unavailable(RecoveryUnavailable::CancellationPending)
    } else if !matches!(
        source.status,
        ExecutionStatus::Failed | ExecutionStatus::Cancelled
    ) {
        unavailable(RecoveryUnavailable::NotFailed)
    } else {
        match readable_evidence(&state, &user, &snapshot, &mut visibility, &mut tx, &source).await?
        {
            Err(reason) => unavailable(reason),
            Ok(evidence) => {
                match Box::pin(Recovery::prove_with_input_key(
                    &mut tx,
                    source,
                    evidence,
                    request.task.as_deref(),
                    &request.reconciliation,
                    state.config.security.encryption_key.as_deref(),
                ))
                .await
                {
                    Ok(candidate) => {
                        let can_confirm = can_recover_source(
                            &state,
                            &user,
                            &snapshot,
                            &mut visibility,
                            &mut tx,
                            &candidate.source,
                        )
                        .await?
                            && owner_can_execute(&state, &mut tx, &candidate).await?;
                        let reconciliation_required = !candidate.required_reconciliation.is_empty();
                        let token = (can_confirm && !reconciliation_required)
                            .then(|| preview_token(&state, actor, &candidate));
                        let active_release_id = visible_active_release(
                            &state,
                            &user,
                            &snapshot,
                            &mut tx,
                            &candidate.snapshot.executable.action,
                        )
                        .await?;
                        let reused_input_paths = candidate
                            .source
                            .config
                            .as_ref()
                            .and_then(JsonValue::as_object)
                            .into_iter()
                            .flatten()
                            .take(64)
                            .map(|(key, _)| {
                                format!("/{}", key.replace('~', "~0").replace('/', "~1"))
                            })
                            .collect();
                        WorkflowRecoveryPreview {
                            unavailable_reason: if !can_confirm {
                                Some(RecoveryUnavailable::AuthorityUnavailable)
                            } else {
                                reconciliation_required
                                    .then_some(RecoveryUnavailable::ReconciliationRequired)
                            },
                            preview_token: token,
                            idempotency_key: (can_confirm && !reconciliation_required)
                                .then(uuid::Uuid::new_v4),
                            queue_lease_expires_at: candidate.queue_lease_expires_at(),
                            selected_task: Some(candidate.selected),
                            workflow_release_id: Some(candidate.snapshot.release.id),
                            workflow_release_digest: Some(candidate.snapshot.release.digest),
                            active_release_id,
                            reused_input_paths,
                            tasks: candidate
                                .tasks
                                .into_iter()
                                .filter(|task| !candidate.pruned_tasks.contains(&task.task))
                                .collect(),
                            retry_count: Some(candidate.retry_count),
                            uncertain_attempts: candidate.uncertain,
                            reconciliation_challenges: candidate.required_reconciliation,
                        }
                    }
                    Err(RecoveryProofError::Unavailable(reason)) => unavailable(reason),
                    Err(RecoveryProofError::Repository(error)) => return Err(error.into()),
                }
            }
        }
    };
    tx.commit().await?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(ApiResponse::new(response)),
    ))
}

#[utoipa::path(
    post, path = "/api/v1/executions/{id}/workflow-recovery", tag = "executions",
    operation_id = "confirm_workflow_recovery",
    params(("id" = i64, Path, description = "Source workflow execution")),
    request_body = WorkflowRecoveryConfirmRequest,
    responses((status = 201, description = "Recovery admitted", body = inline(ApiResponse<WorkflowRecoveryResponse>)),
              (status = 200, description = "Previously admitted recovery", body = inline(ApiResponse<WorkflowRecoveryResponse>)),
              (status = 403, description = "Recovery authority is unavailable"),
              (status = 409, description = "Preview is stale, or source already has a recovery")),
    security(("bearer_auth" = []))
)]
pub(crate) async fn confirm(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
    Json(mut request): Json<WorkflowRecoveryConfirmRequest>,
) -> ApiResult<(StatusCode, Json<ApiResponse<WorkflowRecoveryResponse>>)> {
    let actor = access_identity(&user)?;
    validate_statements(&request.reconciliation)?;
    if request.task.len() > 255
        || request.preview_token.len() > 128
        || request.acknowledged_attempts.len() > 256
    {
        return Err(ApiError::BadRequest(
            "Recovery confirmation exceeds its bounds".into(),
        ));
    }
    request.acknowledged_attempts.sort_unstable();
    request.acknowledged_attempts.dedup();
    let digest = hex::encode(Sha256::digest(
        serde_json::to_vec(&request)
            .map_err(|_| ApiError::BadRequest("Invalid recovery confirmation".into()))?,
    ));
    let mut tx = state.db.begin().await?;
    let may_pin_cache = Recovery::may_pin_cache(&mut tx, id).await?;
    if may_pin_cache {
        CacheEntryRepository::protect_recovery_pin(&mut tx).await?;
    } else {
        SchemaTypeRepository::lock_selection(&mut tx).await?;
        CacheEntryRepository::protect_transaction(&mut tx, CacheTransactionMode::Read).await?;
    }
    let snapshot = retain_access_iam_on(&mut tx, actor).await?;
    let mut visibility = ExecutionVisibilityCache::default();

    if let Some(admission) = Recovery::admission(&mut tx, id).await? {
        let response = replay(
            &state,
            &user,
            &snapshot,
            &mut visibility,
            &mut tx,
            admission,
            request.idempotency_key,
            &digest,
        )
        .await?;
        tx.commit().await?;
        return Ok(response);
    }
    let source = Recovery::find_source_for_update(&mut tx, id).await?;
    if let Some(admission) = Recovery::admission(&mut tx, id).await? {
        let response = replay(
            &state,
            &user,
            &snapshot,
            &mut visibility,
            &mut tx,
            admission,
            request.idempotency_key,
            &digest,
        )
        .await?;
        tx.commit().await?;
        return Ok(response);
    }
    let source = source.ok_or_else(missing_execution)?;
    can_read(&state, &user, &snapshot, &mut visibility, &mut tx, &source).await?;
    if state.config.security.encryption_key.is_none()
        || !can_recover_source(&state, &user, &snapshot, &mut visibility, &mut tx, &source).await?
    {
        return Err(no_authority());
    }
    if !matches!(
        source.status,
        ExecutionStatus::Failed | ExecutionStatus::Cancelled
    ) {
        return Err(stale_preview());
    }
    let evidence =
        match readable_evidence(&state, &user, &snapshot, &mut visibility, &mut tx, &source).await?
        {
            Ok(evidence) => evidence,
            Err(RecoveryUnavailable::EvidenceNotVisible) => return Err(no_authority()),
            Err(_) => return Err(stale_preview()),
        };
    let candidate = match Box::pin(Recovery::prove_with_input_key(
        &mut tx,
        source,
        evidence,
        Some(&request.task),
        &request.reconciliation,
        state.config.security.encryption_key.as_deref(),
    ))
    .await
    {
        Ok(candidate) => candidate,
        Err(RecoveryProofError::Unavailable(RecoveryUnavailable::AuthorityUnavailable)) => {
            return Err(no_authority())
        }
        Err(RecoveryProofError::Unavailable(_)) => return Err(stale_preview()),
        Err(RecoveryProofError::Repository(error)) => return Err(error.into()),
    };
    if !owner_can_execute(&state, &mut tx, &candidate).await? {
        return Err(no_authority());
    }
    if !candidate.required_reconciliation.is_empty() {
        return Err(stale_preview());
    }
    verify_token(&state, actor, &candidate, &request.preview_token)?;
    ensure_reconciliation_fresh(&candidate)?;
    let required = candidate.required_acknowledgements();
    if required != request.acknowledged_attempts {
        return Err(ApiError::BadRequest(
            "Acknowledge each uncertain attempt of the tasks being retried".into(),
        ));
    }

    let encryption_key = state
        .config
        .security
        .encryption_key
        .as_deref()
        .ok_or_else(no_authority)?;
    let execution = Recovery::admit_with_input_key(
        &mut tx,
        &candidate,
        actor,
        request.idempotency_key,
        &digest,
        &required,
        Some(encryption_key),
    )
    .await?;
    AuditRepository::insert(&mut *tx, AuditEventBuilder::new(
        AuditCategory::Execution, "execution.workflow_recovery_admitted", AuditOutcome::Success,
    ).resource("executions").resource_id(execution.id).resource_ref(execution.action_ref.clone())
        .actor_identity(actor).actor_login(user.login()).actor_token_type("access")
        .with_details(serde_json::json!({
            "source_execution": id, "source_status": candidate.source.status,
            "source_workflow": candidate.workflow,
            "execution_owner": execution.executor,
            "recorded_sponsor": candidate.recorded_sponsor(),
            "rule_occurrence": candidate.rule_origin.as_ref().map(|origin| serde_json::json!({
                "rule_id": origin.rule, "rule_ref": origin.rule_ref,
                "enforcement_id": origin.enforcement, "trigger_ref": origin.trigger_ref,
            })),
            "selected_task": candidate.selected, "selected_attempt": candidate.selected_attempt,
            "additional_start_tasks": candidate.additional_start_tasks,
            "release_id": candidate.snapshot.release.id, "release_digest": candidate.snapshot.release.digest,
            "reused_attempts": candidate.tasks.iter().filter_map(|task| task.reused_execution_id).collect::<Vec<_>>(),
            "reused_transition_attempts": candidate.tasks.iter().filter_map(|task| task.transition_execution_id.map(|attempt| (&task.task, attempt))).collect::<std::collections::BTreeMap<_, _>>(),
            "reused_item_attempts": candidate.reused_item_attempts(),
            "acknowledged_attempts": required,
            "verified_external_outcomes": candidate.reconciled,
        })).build()).await?;
    let recorded = candidate.recorded_sponsor().is_some();
    if recorded {
        AcceptedInputRepository::revalidate_execution(&mut tx, execution.id, encryption_key)
            .await?;
    }
    candidate.ensure_cache_start_readable(&mut tx).await?;
    if !Recovery::queue_start_allowed(&mut tx, execution.id).await? {
        return Err(ApiError::Conflict(
            "Queue lease is no longer available for recovery".into(),
        ));
    }
    ensure_reconciliation_fresh(&candidate)?;
    tx.commit().await?;

    if let Some(publisher) = state.get_publisher().await {
        let envelope = MessageEnvelope::new(
            MessageType::ExecutionRequested,
            ExecutionRequestedPayload {
                execution_id: execution.id,
                action_id: execution.action,
                action_ref: execution.action_ref.clone(),
                parent_id: None,
                enforcement_id: None,
                config: execution.config.clone(),
                release_id: execution.pack_release,
                release_digest: execution.pack_release_digest.clone(),
            },
        )
        .with_source("api-service")
        .with_correlation_id(uuid::Uuid::new_v4());
        let publish = async {
            if recorded {
                use attune_common::repositories::requested_execution_publication::RequestedExecutionPublicationRepository;
                let mut tx = state.db.begin().await?;
                let Some(prepared) = RequestedExecutionPublicationRepository::prepare(
                    &mut tx,
                    &execution,
                    encryption_key,
                )
                .await?
                else {
                    return Ok::<(), ApiError>(());
                };
                prepared.lock_target(&mut tx).await?;
                prepared
                    .publish_bounded(&mut tx, publisher.publish_envelope(&envelope))
                    .await?;
                tx.commit().await?;
            } else {
                publisher
                    .publish_envelope(&envelope)
                    .await
                    .map_err(attune_common::Error::from)?;
            }
            Ok(())
        };
        if let Err(error) = publish.await {
            tracing::warn!(execution_id = execution.id, %error, "Recovery admitted with publication unconfirmed");
        }
    }
    Ok(admitted(StatusCode::CREATED, execution.id))
}

#[utoipa::path(
    get, path = "/api/v1/executions/{id}/workflow-recovery", tag = "executions",
    operation_id = "get_workflow_recovery_lineage",
    params(("id" = i64, Path, description = "Workflow execution")),
    responses((status = 200, description = "Pinned task topology and visible recovery lineage", body = inline(ApiResponse<WorkflowRecoveryLineage>)),
              (status = 403, description = "Workflow is unavailable to this identity"),
              (status = 404, description = "Execution not found")),
    security(("bearer_auth" = []))
)]
pub(crate) async fn lineage(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    let actor = access_identity(&user)?;
    let mut tx = state.db.begin().await?;
    let snapshot = retain_access_iam_on(&mut tx, actor).await?;
    let mut visibility = ExecutionVisibilityCache::default();
    let execution = ExecutionRepository::find_by_id(&mut *tx, id)
        .await?
        .ok_or_else(missing_execution)?;
    can_read(
        &state,
        &user,
        &snapshot,
        &mut visibility,
        &mut tx,
        &execution,
    )
    .await?;
    let mut response = WorkflowRecoveryLineage {
        tasks: pinned_tasks(&execution),
        recovered_from: None,
        recovered_by: None,
        selected_task: None,
        reused_tasks: Vec::new(),
    };
    if let Some(incoming) = Recovery::predecessor(&mut tx, id).await? {
        if visible_neighbor(
            &state,
            &user,
            &snapshot,
            &mut visibility,
            &mut tx,
            incoming.source_execution,
        )
        .await?
        {
            response.recovered_from = Some(incoming.source_execution);
        }
        response.selected_task = Some(incoming.selected_task);
        response.reused_tasks = incoming.reused_tasks;
    }
    if let Some(outgoing) = Recovery::admission(&mut tx, id).await? {
        if visible_neighbor(
            &state,
            &user,
            &snapshot,
            &mut visibility,
            &mut tx,
            outgoing.execution,
        )
        .await?
        {
            response.recovered_by = Some(outgoing.execution);
            if response.selected_task.is_none() {
                response.selected_task = Some(outgoing.selected_task);
                response.reused_tasks = outgoing.reused_tasks;
            }
        }
    }
    tx.commit().await?;
    Ok((
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(ApiResponse::new(response)),
    ))
}

fn pinned_tasks(execution: &Execution) -> Option<Vec<PinnedWorkflowTask>> {
    let pinned = execution
        .executable_snapshot
        .as_ref()?
        .executable
        .workflow_definition
        .as_ref()?;
    let definition: WorkflowDefinition = serde_json::from_value(pinned.definition.clone()).ok()?;
    let graph = TaskGraph::from_workflow(&definition).ok()?;
    let mut tasks = Vec::with_capacity(graph.nodes.len());
    for name in definition.tasks.iter().map(|task| task.name.as_str()) {
        let node = graph.nodes.get(name)?;
        tasks.push(PinnedWorkflowTask {
            name: name.to_owned(),
            action: node
                .action
                .as_ref()
                .filter(|action| !action.contains("{{"))
                .cloned(),
            successors: node
                .transitions
                .iter()
                .flat_map(|edge| edge.do_tasks.iter().cloned())
                .collect(),
        });
    }
    Some(tasks)
}

pub(super) async fn pinned_cancellation_policy(
    pool: &sqlx::PgPool,
    execution: i64,
) -> ApiResult<Option<CancellationPolicy>> {
    let mut conn = pool.acquire().await?;
    if Recovery::predecessor(&mut conn, execution).await?.is_none() {
        return Ok(None);
    }
    let pinned = ExecutionRepository::find_by_id(&mut *conn, execution)
        .await?
        .and_then(|execution| execution.executable_snapshot)
        .and_then(|snapshot| snapshot.executable.workflow_definition)
        .and_then(|definition| {
            serde_json::from_value::<WorkflowDefinition>(definition.definition).ok()
        });
    Ok(Some(
        pinned.map_or_else(CancellationPolicy::default, |definition| {
            definition.cancellation_policy
        }),
    ))
}

fn access_identity(user: &AuthenticatedUser) -> ApiResult<i64> {
    if user.claims.token_type != TokenType::Access || crate::recorded_consumers::is_recorded(user)?
    {
        return Err(no_authority());
    }
    user.identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid access identity".into()))
}

async fn can_read(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    snapshot: &AuthorizationSnapshot,
    visibility: &mut ExecutionVisibilityCache,
    conn: &mut PgConnection,
    execution: &Execution,
) -> ApiResult<()> {
    authorize_execution_projection_on(
        state,
        user,
        &ExecutionAuthorizationRow::from(execution),
        Action::Read,
        snapshot,
        visibility,
        conn,
    )
    .await
}

async fn visible_neighbor(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    snapshot: &AuthorizationSnapshot,
    visibility: &mut ExecutionVisibilityCache,
    conn: &mut PgConnection,
    id: i64,
) -> ApiResult<bool> {
    let Some(execution) = ExecutionRepository::find_by_id(&mut *conn, id).await? else {
        return Ok(false);
    };
    match can_read(state, user, snapshot, visibility, conn, &execution).await {
        Ok(()) => Ok(true),
        Err(ApiError::Forbidden(_) | ApiError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn readable_evidence(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    snapshot: &AuthorizationSnapshot,
    visibility: &mut ExecutionVisibilityCache,
    conn: &mut PgConnection,
    source: &Execution,
) -> ApiResult<Result<RecoveryEvidence, RecoveryUnavailable>> {
    let evidence = match Recovery::evidence(conn, source).await {
        Ok(evidence) => evidence,
        Err(RecoveryProofError::Unavailable(reason)) => return Ok(Err(reason)),
        Err(RecoveryProofError::Repository(error)) => return Err(error.into()),
    };
    for execution in evidence.executions() {
        match can_read(state, user, snapshot, visibility, conn, execution).await {
            Ok(()) => (),
            Err(ApiError::Forbidden(_) | ApiError::NotFound(_)) => {
                return Ok(Err(RecoveryUnavailable::EvidenceNotVisible));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(Ok(evidence))
}

async fn can_recover_source(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    caller: &AuthorizationSnapshot,
    visibility: &mut ExecutionVisibilityCache,
    conn: &mut PgConnection,
    source: &Execution,
) -> ApiResult<bool> {
    if source.executor == Some(caller.identity_id) {
        match ExecutionAdmissionRepository::is_recorded(conn, source.id).await {
            Ok(false) => return Ok(true),
            Ok(true) => (),
            Err(attune_common::Error::PermissionDenied(_)) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    match authorize_execution_projection_on(
        state,
        user,
        &ExecutionAuthorizationRow::from(source),
        Action::Recover,
        caller,
        visibility,
        conn,
    )
    .await
    {
        Ok(()) => Ok(true),
        Err(ApiError::Forbidden(_) | ApiError::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

async fn owner_can_execute(
    state: &AppState,
    conn: &mut PgConnection,
    candidate: &RecoveryCandidate,
) -> ApiResult<bool> {
    if state.config.security.encryption_key.is_none() {
        return Ok(false);
    }
    let action = &candidate.snapshot.executable.action;
    let current =
        ActionRepository::find_by_refs_for_share(conn, std::slice::from_ref(&action.r#ref)).await?;
    if !current
        .iter()
        .any(|current| current.id == action.id && current.enabled && current.retired_at.is_none())
    {
        return Ok(false);
    }
    if candidate.recorded_sponsor().is_some() {
        // The operator was authorized on the source execution. The retained
        // admission and accepted input proof carry the pack's own authority.
        return Ok(true);
    }
    let Some(owner) = candidate.source.executor else {
        return Ok(false);
    };
    let Some(target) = RuntimeTargetRepository::resolve(
        conn,
        RuntimeTarget::Component(ComponentTarget::Action, action.id),
        owner,
    )
    .await?
    else {
        return Ok(false);
    };
    let owner_snapshot = match retain_access_iam_on(conn, owner).await {
        Ok(snapshot) => snapshot,
        Err(ApiError::Unauthorized(_) | ApiError::Forbidden(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    IamOwnershipRepository::lock_pack_owner_memberships(conn, owner).await?;
    let grants =
        IamOwnershipRepository::resolve_pack_owner_grants(conn, owner, owner_snapshot.grants, true)
            .await?;
    let mut context = target.context().clone();
    context.identity_id = owner;
    context.identity_attributes = owner_snapshot.identity_attributes;
    Ok(crate::authz::AuthorizationService::is_allowed(
        &grants,
        Resource::Actions,
        Action::Execute,
        &context,
    ))
}

async fn visible_active_release(
    state: &AppState,
    user: &AuthenticatedUser,
    caller: &AuthorizationSnapshot,
    conn: &mut PgConnection,
    action: &attune_common::models::Action,
) -> ApiResult<Option<i64>> {
    let Some(target) = RuntimeTargetRepository::resolve(
        conn,
        RuntimeTarget::Pack(action.pack),
        caller.identity_id,
    )
    .await?
    else {
        return Ok(None);
    };
    let check = AuthorizationCheck {
        resource: Resource::Packs,
        action: Action::Read,
        context: target.context().clone(),
    };
    match state
        .authorization_service()
        .authorize_with_snapshot(user, Some(caller), check)
    {
        Ok(()) => Ok(
            PackReleaseRepository::find_active_by_pack_ref(conn, &action.pack_ref)
                .await?
                .map(|release| release.id),
        ),
        Err(ApiError::Forbidden(_) | ApiError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn unavailable(reason: RecoveryUnavailable) -> WorkflowRecoveryPreview {
    WorkflowRecoveryPreview {
        unavailable_reason: Some(reason),
        preview_token: None,
        idempotency_key: None,
        selected_task: None,
        workflow_release_id: None,
        workflow_release_digest: None,
        active_release_id: None,
        queue_lease_expires_at: None,
        reused_input_paths: Vec::new(),
        tasks: Vec::new(),
        retry_count: None,
        uncertain_attempts: Vec::new(),
        reconciliation_challenges: Vec::new(),
    }
}

fn validate_statements(statements: &[String]) -> ApiResult<()> {
    if statements.len() > MAX_STATEMENTS
        || statements
            .iter()
            .any(|statement| statement.len() > MAX_STATEMENT_BYTES)
    {
        return Err(ApiError::BadRequest(
            "Reconciliation evidence exceeds its bounds".into(),
        ));
    }
    Ok(())
}

fn ensure_reconciliation_fresh(candidate: &RecoveryCandidate) -> ApiResult<()> {
    if candidate
        .reconciliation_expires_at
        .is_some_and(|expires| expires <= Utc::now().timestamp())
    {
        return Err(stale_preview());
    }
    Ok(())
}

fn preview_mac(
    state: &AppState,
    actor: i64,
    candidate: &RecoveryCandidate,
    expires: i64,
) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(state.jwt_config.secret.as_bytes())
        .expect("HMAC accepts any key size");
    mac.update(b"attune:workflow-recovery-preview:v1\0");
    mac.update(&actor.to_be_bytes());
    mac.update(&candidate.source.id.to_be_bytes());
    mac.update(&expires.to_be_bytes());
    mac.update(candidate.evidence_digest.as_bytes());
    mac
}

fn preview_token(state: &AppState, actor: i64, candidate: &RecoveryCandidate) -> String {
    let expires = Utc::now().timestamp() + PREVIEW_LIFETIME;
    let mac = preview_mac(state, actor, candidate, expires);
    format!("{expires}.{}", hex::encode(mac.finalize().into_bytes()))
}

fn verify_token(
    state: &AppState,
    actor: i64,
    candidate: &RecoveryCandidate,
    token: &str,
) -> ApiResult<()> {
    let (expires, signature) = token.split_once('.').ok_or_else(stale_preview)?;
    let expires = expires.parse::<i64>().map_err(|_| stale_preview())?;
    let now = Utc::now().timestamp();
    if expires <= now || expires > now + PREVIEW_LIFETIME {
        return Err(stale_preview());
    }
    let signature = hex::decode(signature).map_err(|_| stale_preview())?;
    preview_mac(state, actor, candidate, expires)
        .verify_slice(&signature)
        .map_err(|_| stale_preview())
}

#[allow(clippy::too_many_arguments)]
async fn replay(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    snapshot: &AuthorizationSnapshot,
    visibility: &mut ExecutionVisibilityCache,
    conn: &mut PgConnection,
    admission: RecoveryAdmission,
    key: uuid::Uuid,
    digest: &str,
) -> ApiResult<(StatusCode, Json<ApiResponse<WorkflowRecoveryResponse>>)> {
    if admission.actor != snapshot.identity_id
        || admission.idempotency_key != key
        || admission.request_digest != digest
    {
        let source = ExecutionRepository::find_by_id(&mut *conn, admission.source_execution)
            .await?
            .ok_or_else(missing_execution)?;
        can_read(state, user, snapshot, visibility, conn, &source).await?;
        return Err(ApiError::Conflict(
            "A recovery has already been admitted for this workflow".into(),
        ));
    }
    if !admission.recovery_retained {
        return Err(retired_recovery());
    }
    let execution = ExecutionRepository::find_by_id(&mut *conn, admission.execution)
        .await?
        .ok_or_else(retired_recovery)?;
    can_read(state, user, snapshot, visibility, conn, &execution).await?;
    Ok(admitted(StatusCode::OK, admission.execution))
}

fn admitted(
    status: StatusCode,
    execution_id: i64,
) -> (StatusCode, Json<ApiResponse<WorkflowRecoveryResponse>>) {
    (
        status,
        Json(ApiResponse::new(WorkflowRecoveryResponse { execution_id })),
    )
}

fn missing_execution() -> ApiError {
    ApiError::NotFound("Execution is unavailable".into())
}
fn stale_preview() -> ApiError {
    ApiError::Conflict(
        "Recovery evidence changed or the preview expired. Refresh the preview.".into(),
    )
}
fn no_authority() -> ApiError {
    ApiError::Forbidden("Workflow recovery authority is unavailable".into())
}
fn retired_recovery() -> ApiError {
    ApiError::Conflict("The admitted recovery has expired".into())
}
