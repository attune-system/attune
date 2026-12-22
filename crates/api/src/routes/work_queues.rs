//! Work queue definition and item API routes.
pub(crate) mod bulk_dispatch;
mod recorded;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use axum_extra::extract::Query as FormQuery;
use chrono::Utc;
use serde_json::{Map, Value as JsonValue};
use sqlx::PgConnection;
use validator::Validate;

use attune_common::{
    action_visibility::{
        ensure_action_reference_allowed, queue_reference_allowed, reference_allowed,
    },
    models::{
        key::Key, ActionReferenceVisibility, Pack, WorkQueue, WorkQueueBatchMode, WorkQueueConfig,
        WorkQueueItem, WorkQueueTunableValue,
    },
    rbac::{Action as RbacAction, AuthorizationContext, ExecutionScopeConstraint, Grant, Resource},
    repositories::{
        action::ActionRepository,
        execution::ExecutionRepository,
        iam_ownership::IamOwnershipRepository,
        identity::{IdentityRepository, PermissionSetRepository},
        key::KeyRepository,
        pack::PackRepository,
        recorded_consumer_observations::RecordedConsumerObservations,
        runtime_target::ComponentTarget,
        schema_type::SchemaTypeRepository,
        work_queue::{
            CreateWorkQueueInput, CreateWorkQueueItemInput, UpdateWorkQueueInput,
            UpdateWorkQueueItemInput, WorkQueueItemJsonPathSelector, WorkQueueItemRepository,
            WorkQueueItemSearchFilters, WorkQueueRepository, WorkQueueSearchFilters,
            WorkQueueVisibility,
        },
        Delete, FindById, FindByRef, Patch,
    },
    trace_tag::{manual_trace_tag, normalize_trace_tag},
};

use crate::{
    auth::{jwt::TokenType, middleware::AuthenticatedUser, middleware::RequireAuth},
    authz::{
        execution_standard_pack_refs, AuthorizationCheck, AuthorizationService,
        AuthorizationSnapshot,
    },
    dto::{
        common::{PaginatedResponse, PaginationParams},
        runtime::NullableStringPatch,
        work_queue::{
            ApplyWorkQueueItemsRequest, ApplyWorkQueueItemsResponse,
            BulkEnqueueWorkQueueItemsRequest, BulkEnqueueWorkQueueItemsResponse,
            BulkPermissionPreview, BulkPermissionPreviewRequest, CreateWorkQueueRequest,
            EnqueueWorkQueueItemRequest, PreviewWorkQueueItemsRequest,
            PreviewWorkQueueItemsResponse, ResolvedWorkQueueDispatchTuningResponse,
            UpdateWorkQueueItemRequest, UpdateWorkQueueRequest, WorkQueueItemBulkOperation,
            WorkQueueItemQueryParams, WorkQueueItemResponse, WorkQueueQueryParams,
            WorkQueueResponse, WorkQueueSummary,
        },
        ApiResponse, SuccessResponse,
    },
    middleware::{ApiError, ApiResult},
    state::AppState,
};

const API_ENQUEUE_SOURCE: &str = "api";
const QUEUE_LIST_FETCH_LIMIT: u32 = 10_000;

#[utoipa::path(
    get,
    path = "/api/v1/queues",
    tag = "queues",
    params(WorkQueueQueryParams),
    responses(
        (status = 200, description = "List of work queue definitions", body = PaginatedResponse<WorkQueueSummary>)
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_queues(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Query(query): Query<WorkQueueQueryParams>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        return Ok((
            StatusCode::OK,
            Json(recorded::queues(&state, &user, &query, None).await?),
        ));
    }
    let mut rows = WorkQueueRepository::search(
        &state.db,
        &WorkQueueSearchFilters {
            read_visibility: super::visibility::component_read_filter(&state, &user).await?,
            enabled: query.enabled,
            is_adhoc: query.is_adhoc,
            search: query.search.clone(),
            limit: QUEUE_LIST_FETCH_LIMIT,
            offset: 0,
            ..Default::default()
        },
    )
    .await?
    .rows;
    rows = filter_queue_read_access(&state, &user, rows).await?;
    rows = filter_visible_queues_for_discovery(
        &state,
        &user,
        rows,
        query.referencing_pack_ref.as_deref(),
    )
    .await?;
    let total = rows.len() as u64;
    let rows = paginate_rows(rows, query.page, query.per_page);

    Ok((
        StatusCode::OK,
        Json(PaginatedResponse::new(
            rows.into_iter().map(WorkQueueSummary::from).collect(),
            &PaginationParams {
                page: query.page,
                page_size: query.per_page,
            },
            total,
        )),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/packs/{pack_ref}/queues",
    tag = "queues",
    params(
        ("pack_ref" = String, Path, description = "Pack reference identifier"),
        WorkQueueQueryParams
    ),
    responses(
        (status = 200, description = "List of work queue definitions for a pack", body = PaginatedResponse<WorkQueueSummary>),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Pack not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_queues_by_pack(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(pack_ref): Path<String>,
    Query(query): Query<WorkQueueQueryParams>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        return Ok((
            StatusCode::OK,
            Json(recorded::queues(&state, &user, &query, Some(&pack_ref)).await?),
        ));
    }
    let pack = PackRepository::find_by_ref(&state.db, &pack_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pack '{}' not found", pack_ref)))?;

    let mut rows = WorkQueueRepository::search(
        &state.db,
        &WorkQueueSearchFilters {
            read_visibility: super::visibility::component_read_filter(&state, &user).await?,
            pack: Some(pack.id),
            enabled: query.enabled,
            is_adhoc: query.is_adhoc,
            search: query.search.clone(),
            limit: QUEUE_LIST_FETCH_LIMIT,
            offset: 0,
            ..Default::default()
        },
    )
    .await?
    .rows;
    rows = filter_queue_read_access(&state, &user, rows).await?;
    rows = filter_visible_queues_for_discovery(
        &state,
        &user,
        rows,
        query.referencing_pack_ref.as_deref(),
    )
    .await?;
    let total = rows.len() as u64;
    let rows = paginate_rows(rows, query.page, query.per_page);

    Ok((
        StatusCode::OK,
        Json(PaginatedResponse::new(
            rows.into_iter().map(WorkQueueSummary::from).collect(),
            &PaginationParams {
                page: query.page,
                page_size: query.per_page,
            },
            total,
        )),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/queues/{ref}",
    tag = "queues",
    params(
        ("ref" = String, Path, description = "Queue reference identifier"),
        WorkQueueQueryParams
    ),
    responses(
        (status = 200, description = "Work queue definition", body = ApiResponse<WorkQueueResponse>),
        (status = 404, description = "Queue not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_queue(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
    Query(query): Query<WorkQueueQueryParams>,
) -> ApiResult<impl IntoResponse> {
    let queue_not_found = || ApiError::NotFound(format!("Work queue '{}' not found", queue_ref));
    if recorded::active(&user)? {
        let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
            .await?
            .ok_or_else(queue_not_found)?;
        let mut tx = state.db.begin().await?;
        let effect_fence =
            recorded::fence(&mut tx, &user, &queue, None, false, RbacAction::Read).await?;
        let queue = WorkQueueRepository::find_by_id_for_share(&mut tx, queue.id)
            .await?
            .ok_or_else(|| ApiError::NotFound("Queue unavailable".into()))?;
        let mut response = recorded::queue_response(queue.clone());
        populate_manual_dispatch_status(&mut tx, &mut response).await?;
        response.bulk_readiness =
            WorkQueueItemRepository::bulk_backlog_readiness(&mut tx, &queue).await?;
        if let Some(fence) = effect_fence {
            fence.ensure_fresh_on(&mut tx).await?;
        }
        return Ok((StatusCode::OK, Json(ApiResponse::new(response))));
    }

    let (queue, manual_dispatch_pending) =
        WorkQueueRepository::find_by_ref_with_manual_dispatch(&state.db, &queue_ref)
            .await?
            .ok_or_else(queue_not_found)?;
    authorize_queue_action(&state, &user, RbacAction::Read, &queue)
        .await
        .map_err(|_| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;
    if !queue_visible_for_discovery(&state, &user, &queue, query.referencing_pack_ref.as_deref())
        .await?
    {
        return Err(ApiError::NotFound(format!(
            "Work queue '{}' not found",
            queue_ref
        )));
    }
    let resolved_dispatch_tuning = resolve_queue_dispatch_tuning(&state, &user, &queue).await?;
    let mut response =
        WorkQueueResponse::from_with_resolved_tuning(queue.clone(), resolved_dispatch_tuning);
    response.manual_dispatch_pending = manual_dispatch_pending;
    if response.manual_dispatch_pending || queue.config.pointer("/dispatch/bulk").is_some() {
        let mut tx = state.db.begin().await?;
        populate_manual_dispatch_status(&mut tx, &mut response).await?;
        response.bulk_readiness =
            WorkQueueItemRepository::bulk_backlog_readiness(&mut tx, &queue).await?;
    }
    Ok((StatusCode::OK, Json(ApiResponse::new(response))))
}

#[utoipa::path(
    post,
    path = "/api/v1/queues",
    tag = "queues",
    request_body = CreateWorkQueueRequest,
    responses(
        (status = 201, description = "Work queue created successfully", body = ApiResponse<WorkQueueResponse>),
        (status = 400, description = "Validation error"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Pack or dispatch action not found"),
        (status = 409, description = "Queue with same ref already exists")
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_queue(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Json(request): Json<CreateWorkQueueRequest>,
) -> ApiResult<impl IntoResponse> {
    request.validate()?;

    let (pack_id, pack_ref) = resolve_pack(&state, request.pack_ref.as_deref()).await?;
    let recorded = recorded::active(&user)?;
    if !recorded {
        authorize_queue_create(&state, &user, &request.r#ref, pack_ref.as_deref()).await?;
    }
    let mut tx = state.db.begin().await?;
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(&mut tx).await?;
    let action = lock_dispatch_action(&mut tx, None, &request.dispatch_action_ref).await?;
    if recorded {
        recorded::creation(&mut tx, &user, pack_id, &request.r#ref).await?;
    }
    let config = attune_common::queue_definition::validate_work_queue_config_for_batch_mode(
        request.batch_mode,
        &request.config,
    )?;
    attune_common::queue_definition::validate_queue_reference_visibility_config(
        request.reference_visibility.unwrap_or_default(),
        &request.reference_allowed_pack_refs,
    )?;

    if WorkQueueRepository::find_by_ref(&mut *tx, &request.r#ref)
        .await?
        .is_some()
    {
        return Err(ApiError::Conflict(format!(
            "Work queue with ref '{}' already exists",
            request.r#ref
        )));
    }

    let action = action.ok_or_else(|| {
        ApiError::NotFound(format!(
            "Action '{}' not found",
            request.dispatch_action_ref
        ))
    })?;
    if recorded {
        recorded::dispatch_target(&mut tx, &user, action.id).await?;
    }
    let trace_tag_template = request.trace_tag_template.clone();
    ensure_action_reference_allowed(&action, pack_ref.as_deref(), "work queue", &request.r#ref)?;
    validate_bulk_dispatch_target(
        &mut tx,
        &user,
        &config,
        &action.r#ref,
        pack_ref.as_deref(),
        &request.r#ref,
    )
    .await?;
    let effective_permission_set_refs = request
        .permission_set_refs
        .clone()
        .unwrap_or_else(|| action.default_execution_permission_set_refs.clone());
    if recorded && !effective_permission_set_refs.is_empty() {
        return Err(ApiError::Forbidden(
            "Recorded ad-hoc queue delegation requires an accepted delegation snapshot".into(),
        ));
    }
    if !effective_permission_set_refs.is_empty()
        && !state
            .authorization_service()
            .can_delegate_permission_sets_on(&mut tx, &user, &effective_permission_set_refs)
            .await?
    {
        return Err(ApiError::Forbidden(
            "Cannot create queue with execution permission sets beyond current access".to_string(),
        ));
    }

    let queue = WorkQueueRepository::create(
        &mut *tx,
        CreateWorkQueueInput {
            r#ref: request.r#ref,
            pack: pack_id,
            pack_ref,
            // API-created queues remain editable even when associated with a pack.
            is_adhoc: true,
            label: request.label,
            description: request.description,
            enabled: request.enabled,
            accepting_new_items: request.accepting_new_items,
            dispatch_action: Some(action.id),
            dispatch_action_ref: action.r#ref,
            default_priority: request.default_priority,
            allow_pending_update: request.allow_pending_update,
            update_strategy: request.update_strategy,
            batch_mode: request.batch_mode,
            item_schema: request.item_schema,
            action_params: request.action_params,
            trace_tag_template,
            permission_set_refs: request.permission_set_refs,
            config: request.config,
            reference_visibility: request.reference_visibility.unwrap_or_default(),
            reference_allowed_pack_refs: request.reference_allowed_pack_refs,
        },
    )
    .await?;
    validate_bulk_api_permissions(&mut tx, &queue).await?;
    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::with_message(
            if recorded {
                recorded::queue_response(queue)
            } else {
                WorkQueueResponse::from(queue)
            },
            "Work queue created successfully",
        )),
    ))
}

#[utoipa::path(
    put,
    path = "/api/v1/queues/{ref}",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    request_body = UpdateWorkQueueRequest,
    responses(
        (status = 200, description = "Work queue updated successfully", body = ApiResponse<WorkQueueResponse>),
        (status = 400, description = "Validation error"),
        (status = 403, description = "Insufficient permissions or pack-managed queue"),
        (status = 404, description = "Queue, pack, or dispatch action not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_queue(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
    Json(request): Json<UpdateWorkQueueRequest>,
) -> ApiResult<impl IntoResponse> {
    request.validate()?;

    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    let authorized_managing_pack = authorize_queue_update(&state, &user, &queue).await?;
    let mut transaction = state.db.begin().await?;
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_reclamation(
        &mut transaction,
    )
    .await?;
    // Enter graph admission before locking the dispatch action's pack, and
    // take that lock before recorded authorization can lock a queue row.
    let reference_changed = request.dispatch_action_ref.is_some() || request.pack_ref.is_some();
    let dispatch_target = if reference_changed || request.permission_set_refs == Some(None) {
        let (id, reference) = match request.dispatch_action_ref.as_deref() {
            Some(reference) => (None, reference),
            None => (queue.dispatch_action, queue.dispatch_action_ref.as_str()),
        };
        Some((
            reference,
            lock_dispatch_action(&mut transaction, id, reference).await?,
        ))
    } else {
        None
    };
    let effect_fence = recorded::fence(
        &mut transaction,
        &user,
        &queue,
        None,
        false,
        RbacAction::Update,
    )
    .await?;
    if recorded::active(&user)? && request.pack_ref.as_ref().is_some_and(|patch| !matches!(patch, NullableStringPatch::Set(reference) if queue.pack_ref.as_deref() == Some(reference.as_str()))) {
        return Err(ApiError::Forbidden(
            "Recorded queue ownership transfer is not supported".into(),
        ));
    }
    if recorded::active(&user)?
        && queue.is_adhoc
        && (request.dispatch_action_ref.is_some()
            || request.action_params.is_some()
            || request.item_schema.is_some()
            || request.config.is_some()
            || request.config_patch.is_some()
            || request.permission_set_refs.is_some())
        && !matches!(&request.permission_set_refs, Some(Some(refs)) if refs.is_empty())
        && queue
            .permission_set_refs
            .as_ref()
            .is_none_or(|refs| !refs.is_empty())
    {
        return Err(ApiError::Forbidden("Recorded ad-hoc definition edits require credential-free dispatch or an accepted delegation snapshot".into()));
    }

    if !queue.is_adhoc && request.pack_ref.as_ref().is_some_and(|patch| !matches!(patch, NullableStringPatch::Set(reference) if queue.pack_ref.as_deref() == Some(reference.as_str()))) {
        return Err(ApiError::Forbidden(
            "Managed queue ownership cannot change through a component edit".into(),
        ));
    }
    if request.config.is_some() && request.config_patch.is_some() {
        return Err(ApiError::BadRequest(
            "Supply either config or config_patch".into(),
        ));
    }
    let patched_config = request
        .config_patch
        .as_ref()
        .map(|patch| merge_patch_value(queue.config.clone(), &JsonValue::Object(patch.clone())));
    let next_config = request.config.as_ref().or(patched_config.as_ref());
    let metadata_changed = request.dispatch_action_ref.is_some()
        || request.batch_mode.is_some()
        || request.item_schema.is_some()
        || request.action_params.is_some()
        || request.trace_tag_template.is_some()
        || request.permission_set_refs.is_some()
        || next_config.is_some();
    // Managed readmission can issue durable external approvals from the editor's
    // live IAM. An execution token cannot spend its requester's personal grants.
    if metadata_changed && !queue.is_adhoc && user.claims.token_type != TokenType::Access {
        return Err(ApiError::Forbidden(
            "Managed queue behavior edits require an access token".into(),
        ));
    }

    let (pack_patch, pack_ref_patch, resolved_pack_ref) = match request.pack_ref.clone() {
        Some(NullableStringPatch::Set(pack_ref)) => {
            let (pack_id, resolved_pack_ref) = resolve_pack(&state, Some(&pack_ref)).await?;
            (
                pack_id.map(Patch::Set),
                resolved_pack_ref.clone().map(Patch::Set),
                resolved_pack_ref,
            )
        }
        Some(NullableStringPatch::Clear) => (Some(Patch::Clear), Some(Patch::Clear), None),
        None => (None, None, queue.pack_ref.clone()),
    };
    if !queue.is_adhoc && matches!(&pack_patch, Some(Patch::Set(pack)) if Some(*pack) != queue.pack)
    {
        return Err(ApiError::Forbidden(
            "Managed queue ownership cannot change through a component edit".into(),
        ));
    }

    if request.pack_ref.is_some() && !recorded::active(&user)? {
        let identity_id = requester_identity_id(&user)?;
        if let Some(identity_id) = identity_id {
            let mut ctx = AuthorizationContext::new(identity_id);
            ctx.target_id = Some(queue.id);
            ctx.target_ref = Some(queue.r#ref.clone());
            ctx.pack_ref = resolved_pack_ref.clone();
            ctx.managing_pack_id = authorized_managing_pack;
            authorize_queue_context_action(&state, &user, RbacAction::Update, ctx).await?;
        }
    }

    let mut dispatch_action_patch = None;
    let mut dispatch_action_ref = None;
    let mut inherited_permission_refs = None;
    if let Some((reference, action)) = dispatch_target {
        let action = action
            .ok_or_else(|| ApiError::NotFound(format!("Action '{}' not found", reference)))?;
        if request.dispatch_action_ref.is_some() {
            if recorded::active(&user)? {
                recorded::dispatch_target(&mut transaction, &user, action.id).await?;
            }
            dispatch_action_patch = Some(Patch::Set(action.id));
            dispatch_action_ref = Some(action.r#ref.clone());
        }
        if reference_changed {
            ensure_action_reference_allowed(
                &action,
                resolved_pack_ref.as_deref(),
                "work queue",
                &queue.r#ref,
            )?;
        }
        inherited_permission_refs = Some(action.default_execution_permission_set_refs);
    }

    let permission_refs_to_validate = match &request.permission_set_refs {
        Some(Some(refs)) => Some(refs.clone()),
        Some(None) => inherited_permission_refs,
        // Revalidate the effective permissions before rebinding dispatch.
        None if dispatch_action_ref.is_some() => queue
            .permission_set_refs
            .clone()
            .or(inherited_permission_refs),
        None => None,
    };
    if let Some(permission_refs_to_validate) = permission_refs_to_validate {
        if recorded::active(&user)? && !permission_refs_to_validate.is_empty() {
            return Err(ApiError::Forbidden(
                "Recorded queue delegation cannot be rebound through mutable IAM".into(),
            ));
        }
        if queue.is_adhoc
            && !permission_refs_to_validate.is_empty()
            && !state
                .authorization_service()
                .can_delegate_permission_sets_on(
                    &mut transaction,
                    &user,
                    &permission_refs_to_validate,
                )
                .await?
        {
            return Err(ApiError::Forbidden(
                "Cannot update queue with execution permission sets beyond current access"
                    .to_string(),
            ));
        }
    }

    let effective_batch_mode = request.batch_mode.unwrap_or(queue.batch_mode);
    let effective_config = next_config.unwrap_or(&queue.config);
    let config = attune_common::queue_definition::validate_work_queue_config_for_batch_mode(
        effective_batch_mode,
        effective_config,
    )?;
    if metadata_changed || reference_changed {
        validate_bulk_dispatch_target(
            &mut transaction,
            &user,
            &config,
            dispatch_action_ref
                .as_deref()
                .unwrap_or(&queue.dispatch_action_ref),
            resolved_pack_ref.as_deref(),
            &queue.r#ref,
        )
        .await?;
    }
    let effective_reference_visibility = request
        .reference_visibility
        .unwrap_or(queue.reference_visibility);
    let effective_reference_allowed_pack_refs = request
        .reference_allowed_pack_refs
        .clone()
        .unwrap_or_else(|| queue.reference_allowed_pack_refs.clone());
    attune_common::queue_definition::validate_queue_reference_visibility_config(
        effective_reference_visibility,
        &effective_reference_allowed_pack_refs,
    )?;

    let current = attune_common::repositories::managed_component_readmission::ManagedComponentReadmission::lock_queue(&mut transaction, queue.id).await?;
    ensure_queue_update_target(&mut transaction, &queue, &current, authorized_managing_pack)
        .await?;

    let ownership_changed = match &pack_patch {
        Some(Patch::Set(pack)) => queue.pack != Some(*pack),
        Some(Patch::Clear) => queue.pack.is_some(),
        None => false,
    };
    if queue.is_adhoc && (metadata_changed || ownership_changed) {
        attune_common::repositories::ad_hoc_queue_admission::AdHocQueueAdmissionRepository::require_drained(&mut transaction, queue.id).await?;
    }
    let visibility_rules_changed = request.reference_allowed_pack_refs.is_some();
    let queue = WorkQueueRepository::update(
        &mut *transaction,
        queue.id,
        UpdateWorkQueueInput {
            pack: pack_patch,
            pack_ref: pack_ref_patch,
            label: request.label,
            description: request.description.map(|patch| match patch {
                NullableStringPatch::Set(value) => Patch::Set(value),
                NullableStringPatch::Clear => Patch::Clear,
            }),
            enabled: request.enabled,
            accepting_new_items: request.accepting_new_items,
            dispatch_action: dispatch_action_patch,
            dispatch_action_ref,
            default_priority: request.default_priority,
            allow_pending_update: request.allow_pending_update,
            update_strategy: request.update_strategy,
            batch_mode: request.batch_mode,
            item_schema: request.item_schema,
            action_params: request.action_params,
            trace_tag_template: request.trace_tag_template.map(|template| match template {
                Some(template) => Patch::Set(template),
                None => Patch::Clear,
            }),
            permission_set_refs: request.permission_set_refs.map(|refs| match refs {
                Some(refs) => Patch::Set(refs),
                None => Patch::Clear,
            }),
            config: request.config.or(patched_config),
            reference_visibility: request.reference_visibility,
            reference_allowed_pack_refs: request.reference_allowed_pack_refs,
            ..Default::default()
        },
    )
    .await?;
    if metadata_changed
        || ownership_changed
        || request.reference_visibility.is_some()
        || visibility_rules_changed
    {
        validate_bulk_api_permissions(&mut transaction, &queue).await?;
    }
    if metadata_changed && !queue.is_adhoc {
        let editor = user
            .identity_id()
            .map_err(|_| ApiError::Unauthorized("Invalid user identity".into()))?;
        attune_common::repositories::managed_component_readmission::ManagedComponentReadmission::queue(&mut transaction, queue.id, editor).await?
            .ok_or_else(|| ApiError::Conflict("Managed queue admission is unavailable".into()))?;
    }
    let mut response = if recorded::active(&user)? {
        recorded::queue_response(queue)
    } else {
        WorkQueueResponse::from(queue)
    };
    populate_manual_dispatch_status(&mut transaction, &mut response).await?;
    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut transaction).await?;
    }
    transaction.commit().await?;

    Ok((
        StatusCode::OK,
        Json(ApiResponse::with_message(
            response,
            "Work queue updated successfully",
        )),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/queues/{ref}/step",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    responses(
        (status = 202, description = "One dispatch requested for the disabled queue", body = SuccessResponse),
        (status = 403, description = "Insufficient queue update permissions"),
        (status = 404, description = "Queue not found"),
        (status = 409, description = "Queue is enabled, unavailable, has no ready items, or already has a pending step")
    ),
    security(("bearer_auth" = []))
)]
pub async fn step_queue(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    request_manual_step(state, user, queue_ref, false).await
}

#[utoipa::path(
    post,
    path = "/api/v1/queues/{ref}/run-bulk",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    responses(
        (status = 202, description = "One bulk run requested for the disabled queue", body = SuccessResponse),
        (status = 403, description = "Insufficient queue update permissions"),
        (status = 404, description = "Queue not found"),
        (status = 409, description = "Queue or compatible bulk items are unavailable")
    ),
    security(("bearer_auth" = []))
)]
pub async fn run_bulk_queue(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    request_manual_step(state, user, queue_ref, true).await
}

async fn request_manual_step(
    state: Arc<AppState>,
    user: AuthenticatedUser,
    queue_ref: String,
    bulk: bool,
) -> ApiResult<impl IntoResponse> {
    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;
    let authorized_managing_pack = authorize_queue_update(&state, &user, &queue).await?;

    let mut tx = state.db.begin().await?;
    SchemaTypeRepository::lock_selection(&mut tx).await?;
    let effect_fence =
        recorded::fence(&mut tx, &user, &queue, None, false, RbacAction::Update).await?;
    let current = WorkQueueRepository::find_by_id_for_update(&mut tx, queue.id)
        .await?
        .filter(|queue| queue.retired_at.is_none())
        .ok_or_else(|| ApiError::NotFound("Queue unavailable".into()))?;
    ensure_queue_update_target(&mut tx, &queue, &current, authorized_managing_pack).await?;

    if current.enabled {
        return Err(ApiError::Conflict(
            "Disable processing before stepping this queue".into(),
        ));
    }
    if !WorkQueueRepository::manual_dispatch_access(&mut tx, &["SELECT", "INSERT"]).await? {
        return Err(ApiError::Conflict(
            "Manual dispatch is unavailable for this API database login".into(),
        ));
    }
    let Some(through_item) =
        WorkQueueItemRepository::latest_ready_item_id(&mut tx, queue.id).await?
    else {
        return Err(ApiError::Conflict("This queue has no ready items".into()));
    };
    if bulk {
        if !WorkQueueRepository::manual_bulk_access(&mut tx, &["SELECT", "INSERT"]).await? {
            return Err(ApiError::Conflict(
                "Manual bulk dispatch is unavailable for this API database login".into(),
            ));
        }
        if WorkQueueItemRepository::manual_bulk_readiness(&mut tx, &current, through_item).await?
            != Some(attune_common::repositories::work_queue::WorkQueueBulkReadiness::Ready)
        {
            return Err(ApiError::Conflict(
                "This queue has no compatible bulk run available".into(),
            ));
        }
    } else if WorkQueueRepository::manual_bulk_item_limit(&mut tx, queue.id)
        .await?
        .is_some()
    {
        return Err(ApiError::Conflict(
            "This queue already has a pending bulk run".into(),
        ));
    }
    if let Some(wait) = manual_dispatch_wait(&mut tx, current.is_adhoc, bulk).await? {
        let message = match wait {
            ManualDispatchWait::Rollout => {
                "Manual dispatch is waiting for coordinated runtime readiness"
            }
            ManualDispatchWait::Executor => {
                "No compatible executor is available for manual dispatch"
            }
        };
        return Err(ApiError::Conflict(message.into()));
    }
    let accepted = if bulk {
        WorkQueueRepository::request_manual_bulk(&mut tx, queue.id, through_item).await?
    } else {
        WorkQueueRepository::request_manual_dispatch(&mut tx, queue.id, through_item).await?
    };
    if !accepted {
        return Err(ApiError::Conflict(
            "This queue already has a pending step or is unavailable for manual dispatch".into(),
        ));
    }
    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut tx).await?;
    }
    tx.commit().await?;

    Ok((
        StatusCode::ACCEPTED,
        Json(SuccessResponse::new(if bulk {
            "Manual bulk dispatch requested"
        } else {
            "Manual queue dispatch requested"
        })),
    ))
}

async fn populate_manual_dispatch_status(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    response: &mut WorkQueueResponse,
) -> ApiResult<()> {
    if response.enabled || !WorkQueueRepository::manual_dispatch_access(tx, &["SELECT"]).await? {
        return Ok(());
    }
    response.manual_dispatch_pending =
        WorkQueueRepository::manual_dispatch_item_limit(&mut **tx, response.id)
            .await?
            .is_some();
    response.manual_bulk_pending = WorkQueueRepository::manual_bulk_item_limit(tx, response.id)
        .await?
        .is_some();
    response.manual_dispatch_pending |= response.manual_bulk_pending;
    if response.manual_dispatch_pending {
        populate_manual_dispatch_wait(tx, response).await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ManualDispatchWait {
    Rollout,
    Executor,
}

async fn manual_dispatch_wait(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    is_adhoc: bool,
    bulk: bool,
) -> ApiResult<Option<ManualDispatchWait>> {
    let recorded = if is_adhoc {
        None
    } else {
        let Some(ready) = RecordedConsumerObservations::inspect_current(tx).await? else {
            return Ok(Some(ManualDispatchWait::Rollout));
        };
        Some(ready)
    };
    let available = if bulk {
        WorkQueueRepository::manual_bulk_executor_available(tx, recorded.as_ref()).await?
    } else {
        WorkQueueRepository::manual_dispatch_executor_available(tx, recorded.as_ref()).await?
    };
    Ok((!available).then_some(ManualDispatchWait::Executor))
}

async fn populate_manual_dispatch_wait(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    response: &mut WorkQueueResponse,
) -> ApiResult<()> {
    let wait = manual_dispatch_wait(tx, response.is_adhoc, response.manual_bulk_pending).await?;
    response.manual_dispatch_waiting_for_rollout =
        matches!(wait, Some(ManualDispatchWait::Rollout));
    response.manual_dispatch_waiting_for_executor =
        matches!(wait, Some(ManualDispatchWait::Executor));
    Ok(())
}

#[utoipa::path(
    delete,
    path = "/api/v1/queues/{ref}",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    responses(
        (status = 200, description = "Work queue deleted successfully", body = SuccessResponse),
        (status = 403, description = "Insufficient permissions or pack-managed queue"),
        (status = 404, description = "Queue not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_queue(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    authorize_queue_action(&state, &user, RbacAction::Delete, &queue).await?;
    let mut tx = state.db.begin().await?;
    // F's evidence-preserving delete trigger requires exclusive graph entry.
    // Enter before source validation takes shared admission or target locks;
    // upgrading behind those locks is both rejected and an inversion risk.
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_reclamation(&mut tx)
        .await?;
    let effect_fence =
        recorded::fence(&mut tx, &user, &queue, None, false, RbacAction::Delete).await?;

    if !queue.is_adhoc {
        return Err(ApiError::Forbidden(
            "Pack-managed queues must be removed from pack queue definition files".to_string(),
        ));
    }

    let deleted = WorkQueueRepository::delete(&mut *tx, queue.id).await?;
    if !deleted {
        return Err(ApiError::NotFound(format!(
            "Work queue '{}' not found",
            queue_ref
        )));
    }
    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut tx).await?;
    }
    tx.commit().await?;

    Ok((
        StatusCode::OK,
        Json(SuccessResponse::new(format!(
            "Work queue '{}' deleted successfully",
            queue_ref
        ))),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/queues/{ref}/items",
    tag = "queues",
    params(
        ("ref" = String, Path, description = "Queue reference identifier"),
        WorkQueueItemQueryParams
    ),
    responses(
        (status = 200, description = "List of queue items", body = PaginatedResponse<WorkQueueItemResponse>),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_queue_items(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
    FormQuery(query): FormQuery<WorkQueueItemQueryParams>,
) -> ApiResult<impl IntoResponse> {
    if recorded::active(&user)? {
        return Ok((
            StatusCode::OK,
            Json(recorded::items(&state, &user, &queue_ref, &query).await?),
        ));
    }

    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    preflight_item(&state, &user, RbacAction::Read, &queue).await?;
    let mut tx = state.db.begin().await?;
    let effect_fence =
        recorded::fence(&mut tx, &user, &queue, None, true, RbacAction::Read).await?;

    let result = WorkQueueItemRepository::search_with_conn(
        &mut tx,
        &WorkQueueItemSearchFilters {
            queue: Some(queue.id),
            item_key: query.item_key.clone(),
            enqueue_source: query.enqueue_source.clone(),
            statuses: (!query.statuses.is_empty()).then_some(query.statuses.clone()),
            limit: query.limit(),
            offset: query.offset(),
            ..Default::default()
        },
    )
    .await?;
    let mut allowed = Vec::new();
    for item in result.rows {
        recorded::fence(
            &mut tx,
            &user,
            &queue,
            Some(item.id),
            true,
            RbacAction::Read,
        )
        .await?;
        if recorded::active(&user)? {
            if let Some(current) =
                WorkQueueItemRepository::find_by_queue_and_id(&mut *tx, queue.id, item.id).await?
            {
                allowed.push(current);
            }
        } else {
            allowed.push(item);
        }
    }
    let rows = queue_item_responses_with_execution_visibility(&state, &user, allowed).await?;
    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut tx).await?;
    }

    Ok((
        StatusCode::OK,
        Json(PaginatedResponse::new(
            rows,
            &PaginationParams {
                page: query.page,
                page_size: query.per_page,
            },
            result.total,
        )),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/queues/{ref}/items/{item_id}",
    tag = "queues",
    params(
        ("ref" = String, Path, description = "Queue reference identifier"),
        ("item_id" = i64, Path, description = "Queue item identifier"),
        crate::dto::work_queue::WorkQueueItemDetailQuery
    ),
    responses(
        (status = 200, description = "Queue item detail", body = ApiResponse<WorkQueueItemResponse>),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue or queue item not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_queue_item(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path((queue_ref, item_id)): Path<(String, i64)>,
    Query(query): Query<crate::dto::work_queue::WorkQueueItemDetailQuery>,
) -> ApiResult<impl IntoResponse> {
    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    preflight_item(&state, &user, RbacAction::Read, &queue).await?;

    let mut transaction = state.db.begin().await?;
    let effect_fence = recorded::fence(
        &mut transaction,
        &user,
        &queue,
        Some(item_id),
        true,
        RbacAction::Read,
    )
    .await?;
    let mut item = if recorded::active(&user)? {
        WorkQueueItemRepository::find_by_queue_and_id(&mut *transaction, queue.id, item_id).await?
    } else {
        WorkQueueItemRepository::find_by_id_for_update(&mut transaction, item_id).await?
    }
    .ok_or_else(|| ApiError::NotFound(format!("Queue item '{}' not found", item_id)))?;
    if item.queue != queue.id {
        return Err(ApiError::NotFound(
            "Queue item does not belong to this queue".into(),
        ));
    }
    if query.decrypt {
        if recorded::active(&user)? {
            recorded::payload_disclosure(&mut transaction, &user, &queue, &item).await?;
        }
        preflight_item(&state, &user, RbacAction::Decrypt, &queue).await?;
        item.payload =
            restore_queue_payload(&state, &user, &mut transaction, &queue, &item).await?;
    }
    let mut response = queue_item_response_with_execution_visibility(&state, &user, item).await?;
    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut transaction).await?;
    }
    transaction.commit().await?;
    if query.decrypt && !recorded::active(&user)? {
        response.ack_summary = crate::secret_disclosure::reveal_authorized(
            &state,
            &user,
            response.ack_summary,
            attune_common::repositories::work_queue_output::ENTITY_QUEUE_ITEM_ACK_SUMMARY,
            item_id,
        )
        .await?;
        response.last_error = crate::secret_disclosure::reveal_authorized(
            &state,
            &user,
            response.last_error,
            attune_common::repositories::work_queue_output::ENTITY_QUEUE_ITEM_LAST_ERROR,
            item_id,
        )
        .await?;
    }

    Ok((StatusCode::OK, Json(ApiResponse::new(response))))
}

#[utoipa::path(
    post,
    path = "/api/v1/queues/{ref}/items",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    request_body = EnqueueWorkQueueItemRequest,
    responses(
        (status = 200, description = "Pending queue item updated", body = ApiResponse<WorkQueueItemResponse>),
        (status = 201, description = "Queue item enqueued", body = ApiResponse<WorkQueueItemResponse>),
        (status = 400, description = "Validation error"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue not found"),
        (status = 409, description = "Pending item conflict"),
        (status = 501, description = "Queue sponsorship or protected delegated output is not ready"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn enqueue_queue_item(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
    Json(request): Json<EnqueueWorkQueueItemRequest>,
) -> ApiResult<impl IntoResponse> {
    request.validate()?;

    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    preflight_item(&state, &user, RbacAction::Create, &queue).await?;
    if !queue.accepting_new_items {
        return Err(ApiError::Conflict(format!(
            "Work queue '{}' is not accepting new items",
            queue_ref
        )));
    }
    let requested_by_identity = requester_identity_id(&user)?;
    let requested_by_execution = user.execution_id();
    let inherited_trace_tag = if request.trace_tag.is_none() {
        inherited_enqueue_trace_tag(&state, requested_by_execution).await?
    } else {
        None
    };
    let mut transaction = state.db.begin().await?;
    let result = enqueue_queue_item_in_transaction(
        &state,
        &mut transaction,
        &queue,
        &user,
        requested_by_identity,
        inherited_trace_tag.as_deref(),
        request,
    )
    .await?;
    transaction.commit().await?;

    let item = queue_item_response_with_execution_visibility(&state, &user, result.item).await?;
    let (status, message) = if result.created {
        (StatusCode::CREATED, "Queue item enqueued successfully")
    } else {
        (StatusCode::OK, "Pending queue item updated successfully")
    };

    Ok((status, Json(ApiResponse::with_message(item, message))))
}

#[utoipa::path(
    post,
    path = "/api/v1/queues/{ref}/items/bulk",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    request_body = BulkEnqueueWorkQueueItemsRequest,
    responses(
        (status = 200, description = "Queue items enqueued or pending items updated", body = ApiResponse<BulkEnqueueWorkQueueItemsResponse>),
        (status = 201, description = "Queue items enqueued", body = ApiResponse<BulkEnqueueWorkQueueItemsResponse>),
        (status = 400, description = "Validation error or configured bulk enqueue limit exceeded"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue not found"),
        (status = 409, description = "Queue is not accepting items or pending item conflict"),
        (status = 501, description = "Queue sponsorship or protected delegated output is not ready"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn bulk_enqueue_queue_items(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
    Json(request): Json<BulkEnqueueWorkQueueItemsRequest>,
) -> ApiResult<impl IntoResponse> {
    validate_bulk_enqueue_limit(
        request.items.len(),
        state.config.server.max_bulk_enqueue_items,
    )?;
    for item in &request.items {
        item.validate()?;
    }

    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    preflight_item(&state, &user, RbacAction::Create, &queue).await?;
    if !queue.accepting_new_items {
        return Err(ApiError::Conflict(format!(
            "Work queue '{}' is not accepting new items",
            queue_ref
        )));
    }
    let requested_by_identity = requester_identity_id(&user)?;
    let inherited_trace_tag = if request.items.iter().any(|item| item.trace_tag.is_none()) {
        inherited_enqueue_trace_tag(&state, user.execution_id()).await?
    } else {
        None
    };
    let mut transaction = state.db.begin().await?;
    let mut results = Vec::with_capacity(request.items.len());
    for item in request.items {
        results.push(
            enqueue_queue_item_in_transaction(
                &state,
                &mut transaction,
                &queue,
                &user,
                requested_by_identity,
                inherited_trace_tag.as_deref(),
                item,
            )
            .await?,
        );
    }
    transaction.commit().await?;

    let created_count = results.iter().filter(|result| result.created).count();
    let updated_count = results.len() - created_count;
    let items = queue_item_responses_with_execution_visibility(
        &state,
        &user,
        results.into_iter().map(|result| result.item).collect(),
    )
    .await?;
    let status = if updated_count == 0 {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };

    Ok((
        status,
        Json(ApiResponse::with_message(
            BulkEnqueueWorkQueueItemsResponse {
                created_count,
                updated_count,
                items,
            },
            "Queue items processed successfully",
        )),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/queues/{ref}/items/query/preview",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    request_body = PreviewWorkQueueItemsRequest,
    responses(
        (status = 200, description = "Preview queue items selected by a SQL/JSONPath selector", body = ApiResponse<PreviewWorkQueueItemsResponse>),
        (status = 400, description = "Validation error or invalid SQL/JSONPath selector"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn preview_queue_items_by_selector(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
    Json(request): Json<PreviewWorkQueueItemsRequest>,
) -> ApiResult<impl IntoResponse> {
    request.validate()?;
    validate_selector_request(&request.selector)?;

    if recorded::active(&user)? {
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(
                recorded::preview(&state, &user, &queue_ref, &request).await?,
            )),
        ));
    }

    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    preflight_item(&state, &user, RbacAction::Read, &queue).await?;
    let mut tx = state.db.begin().await?;
    recorded::fence(&mut tx, &user, &queue, None, true, RbacAction::Read).await?;

    let selector = selector_from_request(&request.selector);
    let result = map_selector_result(
        WorkQueueItemRepository::preview_selected_mutable_with_conn(
            &mut tx,
            queue.id,
            &selector,
            request.limit.min(100),
        )
        .await,
    )?;
    let mut checked = Vec::new();
    for item in result.rows {
        recorded::fence(
            &mut tx,
            &user,
            &queue,
            Some(item.id),
            true,
            RbacAction::Read,
        )
        .await?;
        if recorded::active(&user)? {
            if let Some(current) =
                WorkQueueItemRepository::find_by_queue_and_id(&mut *tx, queue.id, item.id).await?
            {
                checked.push(current);
            }
        } else {
            checked.push(item);
        }
    }
    let items = queue_item_responses_with_execution_visibility(&state, &user, checked).await?;

    Ok((
        StatusCode::OK,
        Json(ApiResponse::new(PreviewWorkQueueItemsResponse {
            matched_count: result.total,
            preview_count: items.len(),
            items,
        })),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v1/queues/{ref}/items/query/apply",
    tag = "queues",
    params(("ref" = String, Path, description = "Queue reference identifier")),
    request_body = ApplyWorkQueueItemsRequest,
    responses(
        (status = 200, description = "Bulk queue item operation applied", body = ApiResponse<ApplyWorkQueueItemsResponse>),
        (status = 409, description = "Bulk target selection changed; retry the operation"),
        (status = 400, description = "Validation error or invalid SQL/JSONPath selector"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue not found")
    ),
    security(("bearer_auth" = []))
)]
pub async fn apply_queue_items_by_selector(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(queue_ref): Path<String>,
    Json(request): Json<ApplyWorkQueueItemsRequest>,
) -> ApiResult<impl IntoResponse> {
    request.validate()?;
    validate_selector_request(&request.selector)?;
    validate_bulk_apply_request(&request)?;

    if recorded::active(&user)?
        && matches!(
            request.operation,
            WorkQueueItemBulkOperation::Cancel | WorkQueueItemBulkOperation::Reprioritize
        )
    {
        let result = recorded::bulk_metadata_apply(&state, &user, &queue_ref, &request).await?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::with_message(
                result,
                "Bulk queue item operation applied successfully",
            )),
        ));
    }

    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    let required_action = match request.operation {
        WorkQueueItemBulkOperation::Cancel => RbacAction::Delete,
        WorkQueueItemBulkOperation::PatchPayload | WorkQueueItemBulkOperation::Reprioritize => {
            RbacAction::Update
        }
    };
    preflight_item(&state, &user, required_action, &queue).await?;
    if recorded::active(&user)? {
        let result = recorded::bulk_apply(&state, &user, &queue, &request, required_action).await?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::with_message(
                result,
                "Bulk queue item operation applied successfully",
            )),
        ));
    }

    let selector = selector_from_request(&request.selector);
    let preview = map_selector_result(
        WorkQueueItemRepository::preview_selected_mutable(
            &state.db,
            queue.id,
            &selector,
            request.preview_limit.min(100),
        )
        .await,
    )?;
    let matched_count = preview.total;
    let preview_items =
        queue_item_responses_with_execution_visibility(&state, &user, preview.rows).await?;

    let affected_count = match request.operation {
        WorkQueueItemBulkOperation::Cancel => {
            let mut tx = state.db.begin().await?;
            let affected = map_selector_result(
                WorkQueueItemRepository::cancel_selected_mutable(&mut *tx, queue.id, &selector)
                    .await,
            )?;
            tx.commit().await?;
            affected
        }
        WorkQueueItemBulkOperation::Reprioritize => {
            let priority = request
                .priority
                .expect("priority is validated for reprioritize operations");
            let mut tx = state.db.begin().await?;
            let affected = map_selector_result(
                WorkQueueItemRepository::reprioritize_selected_mutable(
                    &mut *tx, queue.id, &selector, priority,
                )
                .await,
            )?;
            tx.commit().await?;
            affected
        }
        WorkQueueItemBulkOperation::PatchPayload => {
            let patch = request
                .payload_patch
                .as_ref()
                .expect("payload_patch is validated for patch operations");
            apply_payload_patch_to_selected_items(&state, &user, &queue, &selector, patch).await?
        }
    };

    let skipped_count = matched_count.saturating_sub(affected_count);
    emit_queue_items_bulk_audit(
        &state,
        &user,
        &queue,
        &request,
        matched_count,
        affected_count,
        skipped_count,
    );

    Ok((
        StatusCode::OK,
        Json(ApiResponse::with_message(
            ApplyWorkQueueItemsResponse {
                operation: request.operation,
                matched_count,
                affected_count,
                skipped_count,
                preview_count: preview_items.len(),
                items: preview_items,
            },
            "Bulk queue item operation applied successfully",
        )),
    ))
}

#[utoipa::path(
    put,
    path = "/api/v1/queues/{ref}/items/{item_id}",
    tag = "queues",
    params(
        ("ref" = String, Path, description = "Queue reference identifier"),
        ("item_id" = i64, Path, description = "Queue item identifier")
    ),
    request_body = UpdateWorkQueueItemRequest,
    responses(
        (status = 200, description = "Queue item updated", body = ApiResponse<WorkQueueItemResponse>),
        (status = 400, description = "Validation error"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue or queue item not found"),
        (status = 409, description = "Queue item is not mutable")
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_queue_item(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path((queue_ref, item_id)): Path<(String, i64)>,
    Json(request): Json<UpdateWorkQueueItemRequest>,
) -> ApiResult<impl IntoResponse> {
    request.validate()?;

    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    preflight_item(&state, &user, RbacAction::Update, &queue).await?;

    let mut transaction = state.db.begin().await?;
    let effect_fence = recorded::fence(
        &mut transaction,
        &user,
        &queue,
        Some(item_id),
        true,
        RbacAction::Update,
    )
    .await?;
    let payload_editors = if request.payload.is_some() {
        if queue.is_adhoc && recorded::active(&user)? {
            attune_common::repositories::ad_hoc_queue_admission::AdHocQueueAdmissionRepository::require_payload_binding(&mut transaction, item_id).await?;
        }
        let editors = queue_payload_editors(&mut transaction, &user).await?;
        lock_unchanged_input_edit_queue(&mut transaction, &queue).await?;
        Some(editors)
    } else {
        None
    };
    let item = WorkQueueItemRepository::find_by_id_for_update(&mut transaction, item_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Queue item '{}' not found", item_id)))?;

    if item.queue != queue.id {
        return Err(ApiError::NotFound(
            "Queue item does not belong to this queue".into(),
        ));
    }
    if !WorkQueueItemRepository::is_mutable_pending_status(item.status) {
        return Err(ApiError::Conflict(
            "Only queued or retry queue items can be updated".to_string(),
        ));
    }

    if let Some(editors) = &payload_editors {
        attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::authorize_queue_payload_edit(&mut transaction, item.id, editors).await?;
    }
    let prepared_payload = request
        .payload
        .as_ref()
        .map(|payload| {
            let binding = admitted_item_schema(&item)?;
            prepare_queue_payload(&state, &queue, &binding, payload)
        })
        .transpose()?;

    let updated = WorkQueueItemRepository::update_if_statuses(
        &mut *transaction,
        item.id,
        WorkQueueItemRepository::mutable_pending_statuses(),
        UpdateWorkQueueItemInput {
            item_key: request.item_key.map(|patch| match patch {
                NullableStringPatch::Set(value) => Patch::Set(value),
                NullableStringPatch::Clear => Patch::Clear,
            }),
            priority: request.priority,
            payload: prepared_payload
                .as_ref()
                .map(|(payload, _)| payload.clone()),
            metadata: request.metadata,
            ..Default::default()
        },
    )
    .await?
    .ok_or_else(|| {
        ApiError::Conflict("Queue item is no longer in a mutable pending state".to_string())
    })?;
    if let Some((_, secrets)) = prepared_payload {
        attune_common::repositories::execution_secret_value::ExecutionSecretValueRepository::replace_entity_with_conn(
            &mut transaction, attune_common::secret_values::ENTITY_QUEUE_ITEM_PAYLOAD, item.id, &secrets,
        ).await?;
        if let Some(proof) =
            managed_payload_edit_fence(&state, &mut transaction, &queue, &updated).await?
        {
            proof.ensure_fresh_on(&mut transaction).await?;
        }
    }
    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut transaction).await?;
    }
    transaction.commit().await?;

    Ok((
        StatusCode::OK,
        Json(ApiResponse::with_message(
            queue_item_response_with_execution_visibility(&state, &user, updated).await?,
            "Queue item updated successfully",
        )),
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v1/queues/{ref}/items/{item_id}",
    tag = "queues",
    params(
        ("ref" = String, Path, description = "Queue reference identifier"),
        ("item_id" = i64, Path, description = "Queue item identifier")
    ),
    responses(
        (status = 200, description = "Queue item deleted", body = SuccessResponse),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Queue or queue item not found"),
        (status = 409, description = "Queue item is not mutable")
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_queue_item(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path((queue_ref, item_id)): Path<(String, i64)>,
) -> ApiResult<impl IntoResponse> {
    let queue = WorkQueueRepository::find_by_ref(&state.db, &queue_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Work queue '{}' not found", queue_ref)))?;

    preflight_item(&state, &user, RbacAction::Delete, &queue).await?;
    let mut tx = state.db.begin().await?;
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_reclamation(&mut tx)
        .await?;
    let effect_fence = recorded::fence(
        &mut tx,
        &user,
        &queue,
        Some(item_id),
        true,
        RbacAction::Delete,
    )
    .await?;

    let item = WorkQueueItemRepository::find_by_queue_and_id(&mut *tx, queue.id, item_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Queue item '{}' not found", item_id)))?;

    if !WorkQueueItemRepository::is_mutable_pending_status(item.status) {
        return Err(ApiError::Conflict(
            "Only queued or retry queue items can be deleted".to_string(),
        ));
    }

    let deleted = WorkQueueItemRepository::delete_if_statuses(
        &mut *tx,
        item.id,
        WorkQueueItemRepository::mutable_pending_statuses(),
    )
    .await
    .map_err(map_queue_item_delete_error)?;
    if !deleted {
        return Err(ApiError::Conflict(
            "Queue item is no longer in a mutable pending state".to_string(),
        ));
    }
    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut tx).await?;
    }
    tx.commit().await?;

    Ok((
        StatusCode::OK,
        Json(SuccessResponse::new(format!(
            "Queue item '{}' deleted successfully",
            item_id
        ))),
    ))
}

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/queues", get(list_queues).post(create_queue))
        .route(
            "/queues/bulk-permissions/preview",
            axum::routing::post(preview_bulk_permissions),
        )
        .route(
            "/queue-dispatches/current/items",
            get(bulk_dispatch::list_items),
        )
        .route(
            "/queue-dispatches/current/items/{item_id}/outcome",
            axum::routing::put(bulk_dispatch::put_outcome),
        )
        .route(
            "/queues/{ref}",
            get(get_queue).put(update_queue).delete(delete_queue),
        )
        .route("/queues/{ref}/step", axum::routing::post(step_queue))
        .route(
            "/queues/{ref}/run-bulk",
            axum::routing::post(run_bulk_queue),
        )
        .route("/packs/{pack_ref}/queues", get(list_queues_by_pack))
        .route(
            "/queues/{ref}/items",
            get(list_queue_items).post(enqueue_queue_item),
        )
        .route(
            "/queues/{ref}/items/bulk",
            axum::routing::post(bulk_enqueue_queue_items),
        )
        .route(
            "/queues/{ref}/items/query/preview",
            axum::routing::post(preview_queue_items_by_selector),
        )
        .route(
            "/queues/{ref}/items/query/apply",
            axum::routing::post(apply_queue_items_by_selector),
        )
        .route(
            "/queues/{ref}/items/{item_id}",
            get(get_queue_item)
                .put(update_queue_item)
                .delete(delete_queue_item),
        )
        .route_layer(axum::Extension(
            crate::auth::middleware::RecordedRuntimeConsumer::QueueOperations,
        ))
}

fn map_queue_item_delete_error(error: attune_common::Error) -> ApiError {
    match error {
        attune_common::Error::InvalidState(message) => ApiError::Conflict(message),
        other => other.into(),
    }
}

struct EnqueueQueueItemResult {
    item: WorkQueueItem,
    created: bool,
}

fn admitted_item_schema(
    item: &attune_common::models::WorkQueueItem,
) -> ApiResult<attune_common::value_schema::ValueSchemaBinding> {
    Ok(item.payload_binding()?)
}

fn prepare_queue_payload(
    state: &AppState,
    queue: &WorkQueue,
    binding: &attune_common::value_schema::ValueSchemaBinding,
    payload: &JsonValue,
) -> ApiResult<(
    JsonValue,
    Vec<attune_common::secret_values::PreparedSecretValue>,
)> {
    let contract = attune_common::value_schema::CompiledContract::new(&binding.contract)
        .map_err(|_| ApiError::InternalServerError("Invalid queue payload contract".into()))?;
    let payload = contract
        .apply_defaults(payload)
        .map_err(|error| ApiError::ValidationError(format!("Invalid queue payload: {error}")))?;
    contract
        .validate(&payload)
        .map_err(|error| ApiError::ValidationError(format!("Invalid queue payload: {error}")))?;
    let (redacted, inputs) =
        attune_common::secret_values::merge_contract_secret_redactions(payload, &[], &contract)?;
    use attune_common::repositories::queue_configuration_input::MAX_MANAGED_QUEUE_PROTECTED_FIELDS;
    if !queue.is_adhoc && inputs.len() > MAX_MANAGED_QUEUE_PROTECTED_FIELDS {
        return Err(ApiError::ValidationError(format!(
            "A managed queue payload may contain at most {MAX_MANAGED_QUEUE_PROTECTED_FIELDS} protected fields"
        )));
    }
    let prepared = if inputs.is_empty() {
        Vec::new()
    } else {
        let encryption_key = state
            .config
            .security
            .encryption_key
            .as_deref()
            .ok_or_else(|| {
                ApiError::InternalServerError(
                    "Secret queue payloads require an encryption key".into(),
                )
            })?;
        attune_common::secret_values::prepare_secret_values(inputs, encryption_key)?
    };
    Ok((redacted, prepared))
}

async fn restore_queue_payload(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    connection: &mut PgConnection,
    queue: &WorkQueue,
    item: &attune_common::models::WorkQueueItem,
) -> ApiResult<JsonValue> {
    let secrets = attune_common::repositories::execution_secret_value::ExecutionSecretValueRepository::find_stored_by_entity(
        &mut *connection, attune_common::secret_values::ENTITY_QUEUE_ITEM_PAYLOAD, item.id,
    ).await?;
    if secrets.is_empty() {
        return Ok(item.payload.clone());
    }
    if recorded::active(user)? {
        recorded::payload_disclosure(connection, user, queue, item).await?;
    }
    preflight_item(state, user, RbacAction::Read, queue).await?;
    preflight_item(state, user, RbacAction::Decrypt, queue).await?;
    let encryption_key = state
        .config
        .security
        .encryption_key
        .as_deref()
        .ok_or_else(|| {
            ApiError::InternalServerError("Queue payload encryption key is unavailable".into())
        })?;
    Ok(attune_common::secret_values::restore_secret_values(
        item.payload.clone(),
        &secrets,
        encryption_key,
    )?)
}

async fn inherited_enqueue_trace_tag(
    state: &AppState,
    requested_by_execution: Option<i64>,
) -> ApiResult<Option<String>> {
    let Some(execution_id) = requested_by_execution else {
        return Ok(None);
    };

    Ok(ExecutionRepository::find_by_id(&state.db, execution_id)
        .await?
        .and_then(|execution| execution.trace_tag))
}

async fn lock_unchanged_input_edit_queue(
    connection: &mut PgConnection,
    authorized: &WorkQueue,
) -> ApiResult<()> {
    let current = WorkQueueRepository::find_by_id_for_share(connection, authorized.id)
        .await?
        .ok_or_else(|| ApiError::NotFound("Queue edit target is unavailable".into()))?;
    if current.r#ref != authorized.r#ref
        || current.pack != authorized.pack
        || current.pack_ref != authorized.pack_ref
        || current.reference_visibility != authorized.reference_visibility
        || current.reference_allowed_pack_refs != authorized.reference_allowed_pack_refs
    {
        return Err(ApiError::Conflict(
            "Queue ownership or visibility changed during authorization; retry the request".into(),
        ));
    }
    Ok(())
}

/// Validate the editing source before taking queue/item mutation locks. These
/// grants prove input delegation only and never replace the accepted snapshot.
async fn queue_payload_editors(
    connection: &mut PgConnection,
    user: &AuthenticatedUser,
) -> ApiResult<Vec<attune_common::delegation::DelegationAuthority>> {
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(connection)
        .await?;
    if let Some(authority) = user.recorded_runtime_authority(connection).await? {
        let grants = authority
            .authority()
            .grants
            .iter()
            .filter_map(|grant| match grant {
                attune_common::runtime_authority::AdmittedGrant::External { grant, .. } => {
                    Some(grant.clone())
                }
                attune_common::runtime_authority::AdmittedGrant::PackOwned { .. } => None,
            })
            .collect();
        // A naked local grant would lose its ownership envelope. Only already
        // validated absolute approvals can prove coverage of arbitrary historic
        // scopes here; local/standard-only proofs fail closed when insufficient.
        return Ok(vec![attune_common::delegation::DelegationAuthority::new(
            authority.authority().owner.sponsor_identity_id,
            Default::default(),
            grants,
        )]);
    }
    let identity = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid editing identity".into()))?;
    match user.claims.token_type {
        TokenType::Access => {}
        TokenType::Execution => {
            // Retain the active attempt and the selected credential ceiling.
            // The sponsor's wider IAM authority is not the editing source.
            let (snapshot, _) =
                crate::authz::AuthorizationService::retain_legacy_execution_snapshot_on(
                    connection, user,
                )
                .await?;
            return Ok(vec![attune_common::delegation::DelegationAuthority::new(
                snapshot.identity_id,
                snapshot.identity_attributes,
                snapshot.grants,
            )]);
        }
        _ => {
            return Err(ApiError::Forbidden(
                "Queue payload editing requires an access or execution credential".into(),
            ))
        }
    }
    Ok(vec![
        attune_common::delegation::DelegationAuthority::load_for_share(connection, identity)
            .await?,
    ])
}

async fn managed_payload_edit_fence(
    state: &AppState,
    connection: &mut PgConnection,
    queue: &WorkQueue,
    item: &WorkQueueItem,
) -> ApiResult<Option<attune_common::repositories::runtime_authority::ApprovalEffectFence>> {
    if queue.is_adhoc {
        return Ok(None);
    }
    let key = state
        .config
        .security
        .encryption_key
        .as_deref()
        .ok_or_else(|| {
            ApiError::Forbidden("Managed queue fixed-input encryption is unavailable".into())
        })?;
    let snapshot = item.executable_snapshot.clone().ok_or_else(|| {
        ApiError::Forbidden("Accepted queue item executable snapshot is unavailable".into())
    })?;
    let snapshot = serde_json::from_value(snapshot).map_err(|_| {
        ApiError::Forbidden("Accepted queue item executable snapshot is invalid".into())
    })?;
    let proof = attune_common::repositories::queue_configuration_input::QueueConfigurationInputRepository::load(
        connection, queue, item, &snapshot, key,
    ).await?;
    Ok(Some(proof.into_effect_fence()))
}

async fn enqueue_queue_item_in_transaction(
    state: &Arc<AppState>,
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    queue: &WorkQueue,
    user: &AuthenticatedUser,
    requested_by_identity: Option<i64>,
    inherited_trace_tag: Option<&str>,
    request: EnqueueWorkQueueItemRequest,
) -> ApiResult<EnqueueQueueItemResult> {
    let connection = &mut **transaction;
    attune_common::repositories::schema_type::SchemaTypeRepository::lock_selection(
        &mut *connection,
    )
    .await?;
    let payload_editors = queue_payload_editors(connection, user).await?;
    let effect_fence =
        recorded::fence(connection, user, queue, None, true, RbacAction::Create).await?;
    let current = WorkQueueRepository::find_by_id_for_share(&mut *connection, queue.id)
        .await?
        .ok_or_else(|| ApiError::NotFound("Queue is no longer installed".into()))?;
    let queue = &current;
    preflight_item(state, user, RbacAction::Create, queue).await?;
    if !queue.accepting_new_items || queue.retired_at.is_some() {
        return Err(ApiError::Conflict(
            "Queue is not accepting new items".into(),
        ));
    }
    let requested_by_execution = user.execution_id();
    let create_priority = request.priority.unwrap_or(queue.default_priority);
    let mutable_statuses = WorkQueueItemRepository::mutable_pending_statuses();
    let explicit_trace_tag = request
        .trace_tag
        .as_ref()
        .map(|value| normalize_trace_tag(value))
        .transpose()
        .map_err(|e| ApiError::BadRequest(format!("Invalid trace_tag: {e}")))?;
    let source_trace_tag =
        explicit_trace_tag.or_else(|| inherited_trace_tag.map(ToOwned::to_owned));
    let source_trace_tag = if source_trace_tag.is_none()
        && requested_by_execution.is_none()
        && user.claims.token_type == TokenType::Access
    {
        Some(
            manual_trace_tag(user.login(), Utc::now().timestamp_millis()).map_err(|e| {
                ApiError::InternalServerError(format!("Failed to build manual trace tag: {e}"))
            })?,
        )
    } else {
        source_trace_tag
    };
    let source_trace_patch = source_trace_tag.clone().map(Patch::Set);

    if let Some(item_key) = request.item_key.as_deref() {
        if queue.allow_pending_update {
            let pending = WorkQueueItemRepository::find_pending_by_item_key(
                &mut *connection,
                queue.id,
                item_key,
            )
            .await?;
            if pending.len() > 1 {
                return Err(ApiError::Conflict(format!(
                    "Queue '{}' has multiple mutable pending items for item_key '{}'",
                    queue.r#ref, item_key
                )));
            }

            if let Some(existing) = pending.into_iter().next() {
                recorded::fence(
                    connection,
                    user,
                    queue,
                    Some(existing.id),
                    true,
                    RbacAction::Update,
                )
                .await?;
                let existing = attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::authorize_queue_payload_edit(connection, existing.id, &payload_editors).await?;
                if queue.is_adhoc && recorded::active(user)? {
                    attune_common::repositories::ad_hoc_queue_admission::AdHocQueueAdmissionRepository::require_payload_binding(connection, existing.id).await?;
                }
                if existing.queue != queue.id
                    || existing.item_key.as_deref() != Some(item_key)
                    || !WorkQueueItemRepository::is_mutable_pending_status(existing.status)
                {
                    return Err(ApiError::Conflict(
                        "Pending queue item changed during input authorization".into(),
                    ));
                }
                let updated = match queue.update_strategy {
                    attune_common::models::WorkQueueUpdateStrategy::Immutable => {
                        return Err(ApiError::Conflict(format!(
                            "Pending queue item with key '{}' already exists in queue '{}'",
                            item_key, queue.r#ref
                        )));
                    }
                    attune_common::models::WorkQueueUpdateStrategy::Replace => {
                        let binding = admitted_item_schema(&existing)?;
                        let (payload, secrets) = prepare_queue_payload(state, queue, &binding, &request.payload)?;
                        let updated = WorkQueueItemRepository::update_if_statuses(
                            &mut *connection,
                            existing.id,
                            mutable_statuses,
                            UpdateWorkQueueItemInput {
                                priority: Some(create_priority),
                                payload: Some(payload),
                                metadata: Some(request.metadata.clone()),
                                trace_tag: source_trace_patch.clone(),
                                ..Default::default()
                            },
                        )
                        .await?;
                        if updated.is_some() {
                            attune_common::repositories::execution_secret_value::ExecutionSecretValueRepository::replace_entity_with_conn(
                                &mut *connection, attune_common::secret_values::ENTITY_QUEUE_ITEM_PAYLOAD, existing.id, &secrets,
                            ).await?;
                        }
                        updated
                    }
                    attune_common::models::WorkQueueUpdateStrategy::MergePatch => {
                        let binding = admitted_item_schema(&existing)?;
                        let original = restore_queue_payload(state, user, &mut *connection, queue, &existing).await?;
                        let merged_payload = merge_patch_value(original, &request.payload);
                        let (merged_payload, secrets) = prepare_queue_payload(state, queue, &binding, &merged_payload)?;
                        let merged_metadata =
                            merge_patch_value(existing.metadata, &request.metadata);
                        let updated = WorkQueueItemRepository::update_if_statuses(
                            &mut *connection,
                            existing.id,
                            mutable_statuses,
                            UpdateWorkQueueItemInput {
                                priority: request.priority,
                                payload: Some(merged_payload),
                                metadata: Some(merged_metadata),
                                trace_tag: source_trace_patch.clone(),
                                ..Default::default()
                            },
                        )
                        .await?;
                        if updated.is_some() {
                            attune_common::repositories::execution_secret_value::ExecutionSecretValueRepository::replace_entity_with_conn(
                                &mut *connection, attune_common::secret_values::ENTITY_QUEUE_ITEM_PAYLOAD, existing.id, &secrets,
                            ).await?;
                        }
                        updated
                    }
                }
                .ok_or_else(|| {
                    ApiError::Conflict(
                        "Queue item is no longer in a mutable pending state".to_string(),
                    )
                })?;

                if let Some(proof) =
                    managed_payload_edit_fence(state, connection, queue, &updated).await?
                {
                    proof.ensure_fresh_on(connection).await?;
                }
                if let Some(fence) = &effect_fence {
                    fence.ensure_fresh_on(connection).await?;
                }
                return Ok(EnqueueQueueItemResult {
                    item: updated,
                    created: false,
                });
            }
        }
    }

    let source = WorkQueueRepository::item_schema_source(&mut *connection, queue.id).await?;
    let contract = if matches!(
        source,
        attune_common::value_schema::SourceIdentity::Released { .. }
    ) {
        attune_common::repositories::schema_contract::SchemaContractRepository::materialize(
            &mut *connection,
            source,
            attune_common::value_schema::SchemaContext::FlatDocument,
            &queue.item_schema,
        )
        .await?
    } else if let Some(pack) = queue.pack {
        let pack = PackRepository::get_by_id(&mut *connection, pack).await?;
        attune_common::repositories::schema_contract::SchemaContractRepository::compile_owned_assignment(
            &mut *connection, source, attune_common::value_schema::SchemaContext::FlatDocument, &queue.item_schema, &pack,
        ).await?
    } else {
        attune_common::repositories::schema_contract::SchemaContractRepository::materialize_unowned(
            &mut *connection,
            source,
            attune_common::value_schema::SchemaContext::FlatDocument,
            &queue.item_schema,
        )
        .await?
    };
    let binding = attune_common::value_schema::ValueSchemaBinding {
        authored_schema: queue.item_schema.clone(),
        contract,
    };
    let (payload, secrets) = prepare_queue_payload(state, queue, &binding, &request.payload)?;
    let (snapshot, recorded_ad_hoc) = resolve_queue_enqueue_target(
        state,
        connection,
        user,
        queue,
        requested_by_identity,
        &payload_editors,
    )
    .await?;
    let bulk = match queue
        .config
        .pointer("/dispatch/bulk/action_ref")
        .and_then(JsonValue::as_str)
    {
        Some(reference) => {
            let action = ActionRepository::find_by_ref(&mut *connection, reference)
                .await?
                .ok_or_else(|| ApiError::Conflict("Bulk dispatch action is unavailable".into()))?;
            ensure_action_reference_allowed(
                &action,
                queue.pack_ref.as_deref(),
                "work queue",
                &queue.r#ref,
            )?;
            let bulk_queue = queue.for_bulk_dispatch(&action)?;
            let (snapshot, _) = resolve_queue_enqueue_target(
                state,
                connection,
                user,
                &bulk_queue,
                requested_by_identity,
                &payload_editors,
            )
            .await?;
            if bulk_queue.uses_api_bulk_delivery()
                && snapshot.executable.workflow_definition.is_some()
            {
                return Err(ApiError::BadRequest(
                    "API bulk delivery requires an action that can use its execution credential"
                        .into(),
                ));
            }
            if bulk_queue.uses_api_bulk_delivery()
                && !bulk_queue
                    .permission_set_refs
                    .as_ref()
                    .unwrap_or(
                        &snapshot
                            .executable
                            .action
                            .default_execution_permission_set_refs,
                    )
                    .iter()
                    .any(|reference| reference != "standard")
            {
                return Err(ApiError::BadRequest(
                    "API bulk delivery requires a queue item permission set on the execution"
                        .into(),
                ));
            }
            Some((bulk_queue, snapshot))
        }
        None => None,
    };
    if queue.is_adhoc && state.config.security.encryption_key.is_none() {
        return Err(ApiError::NotImplemented(
            "Delegated queue execution output encryption is unavailable".into(),
        ));
    }
    let readiness_missing = || {
        ApiError::NotImplemented(
            "Recorded queue sponsorship requires coordinated runtime readiness".into(),
        )
    };
    if recorded_ad_hoc {
        return Err(readiness_missing());
    }
    let managed_identity = if queue.is_adhoc {
        None
    } else {
        let identity = state
            .recorded_consumer_identity
            .as_deref()
            .ok_or_else(readiness_missing)?;
        identity
            .require_current(
                transaction,
                attune_common::execution_authority::consumer_contract::ConsumerRole::Api,
            )
            .await
            .map_err(|_| readiness_missing())?;
        Some(identity)
    };
    let connection = &mut **transaction;
    let item = WorkQueueItemRepository::create_bound_pinned(
        &mut *connection,
        CreateWorkQueueItemInput {
            queue: queue.id,
            queue_ref: queue.r#ref.clone(),
            item_key: request.item_key,
            priority: create_priority,
            status: attune_common::models::WorkQueueItemStatus::Queued,
            payload,
            metadata: request.metadata,
            trace_tag: source_trace_tag,
            enqueue_source: API_ENQUEUE_SOURCE.to_string(),
            requested_by_identity,
            requested_by_execution,
            requested_by_enforcement: None,
            leased_execution: None,
            lease_token: None,
            lease_expires_at: None,
            attempt_count: 0,
            last_error: None,
            ack_summary: None,
        },
        &snapshot,
        &binding,
    )
    .await?;
    let bulk = match bulk {
        Some((bulk_queue, bulk_snapshot)) => {
            let bulk_item = WorkQueueItemRepository::pin_bulk_executable(
                connection,
                &item,
                &bulk_snapshot,
                &bulk_queue.action_params,
                bulk_queue.uses_api_bulk_delivery(),
            )
            .await?;
            Some((bulk_queue, bulk_snapshot, bulk_item))
        }
        None => None,
    };
    if let Some(identity) = managed_identity {
        let actor = requested_by_identity
            .filter(|_| user.claims.token_type == TokenType::Access)
            .map(
                |identity_id| attune_common::runtime_authority::HumanAttribution {
                    identity_id,
                    login: user.login().to_string(),
                },
            );
        attune_common::repositories::execution_admission::ExecutionAdmissionRepository::admit_queue_item(transaction, Some(identity), queue, &item, actor.clone(), &snapshot).await?;
        if let Some((queue, snapshot, item)) = &bulk {
            attune_common::repositories::execution_admission::ExecutionAdmissionRepository::admit_queue_item(
                transaction, Some(identity), queue, item, actor, snapshot,
            ).await?;
        }
        let connection = &mut **transaction;
        if user.claims.token_type == TokenType::Access {
            attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::capture_human(connection, "queue_item", item.id, requested_by_identity.ok_or_else(|| ApiError::Unauthorized("Input requester unavailable".into()))?).await?;
        } else if let Some(parent) = requested_by_execution {
            attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::copy(connection, "execution", parent, "queue_item", item.id).await?;
        }
    } else {
        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::accept_queue_item(connection,queue,&item,&snapshot).await?;
        if let Some((queue, snapshot, item)) = &bulk {
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::accept_queue_item(
                connection, queue, item, snapshot,
            ).await?;
        }
    }
    let connection = &mut **transaction;
    attune_common::repositories::execution_secret_value::ExecutionSecretValueRepository::replace_entity_with_conn(
        &mut *connection, attune_common::secret_values::ENTITY_QUEUE_ITEM_PAYLOAD, item.id, &secrets,
    ).await?;
    if !queue.is_adhoc {
        attune_common::repositories::queue_configuration_input::QueueConfigurationInputRepository::capture(
            connection, queue, &item, &snapshot,
            state.config.security.encryption_key.as_deref().ok_or_else(|| ApiError::Forbidden("Managed queue fixed-input encryption is unavailable".into()))?,
        ).await?;
        if let Some((queue, snapshot, item)) = &bulk {
            attune_common::repositories::queue_configuration_input::QueueConfigurationInputRepository::capture(
                connection, queue, item, snapshot,
                state.config.security.encryption_key.as_deref().ok_or_else(|| ApiError::Forbidden("Managed queue fixed-input encryption is unavailable".into()))?,
            ).await?;
        }
    }
    if let Some(fence) = &effect_fence {
        fence.ensure_fresh_on(connection).await?;
    }
    if let Some(identity) = managed_identity {
        identity
            .require_current(
                transaction,
                attune_common::execution_authority::consumer_contract::ConsumerRole::Api,
            )
            .await
            .map_err(|_| readiness_missing())?;
    }
    Ok(EnqueueQueueItemResult {
        item,
        created: true,
    })
}

async fn resolve_queue_enqueue_target(
    state: &Arc<AppState>,
    connection: &mut PgConnection,
    user: &AuthenticatedUser,
    queue: &WorkQueue,
    requested_by_identity: Option<i64>,
    payload_editors: &[attune_common::delegation::DelegationAuthority],
) -> ApiResult<(attune_common::models::ExecutionExecutableSnapshot, bool)> {
    let recorded_ad_hoc = queue.is_adhoc && recorded::active(user)?;
    if recorded_ad_hoc {
        attune_common::repositories::ad_hoc_queue_admission::AdHocQueueAdmissionRepository::validate_shape(queue)?;
    }
    let snapshot = if !queue.is_adhoc {
        attune_common::repositories::execution_admission::ExecutionAdmissionRepository::resolve_current_snapshot(
            connection, queue.pack.ok_or_else(|| ApiError::Forbidden("Queue sponsor unavailable".into()))?,
            attune_common::repositories::runtime_target::RuntimeTarget::QueueAdmission(queue.id),
            &attune_common::runtime_authority::InvocationBinding::Queue { queue_ref: queue.r#ref.clone(), action_ref: queue.dispatch_action_ref.clone() },
        ).await?
    } else if let Some(action_id) = queue.dispatch_action {
        attune_common::repositories::executable_snapshot::ExecutableSnapshotRepository::resolve_for_action(
            &mut *connection,
            action_id,
        )
        .await?
    } else {
        attune_common::repositories::executable_snapshot::ExecutableSnapshotRepository::resolve_for_action_ref(
            &mut *connection,
            &queue.dispatch_action_ref,
        )
        .await?
    };
    if queue.is_adhoc && snapshot.executable.action.is_adhoc && !recorded_ad_hoc {
        // Accepting ad hoc work sponsors a target invocation. Enqueue permission
        // and permission-ref containment do not themselves grant Execute.
        let identity = requested_by_identity
            .ok_or_else(|| ApiError::Unauthorized("Item requester unavailable".into()))?;
        let action = &snapshot.executable.action;
        let mut context = AuthorizationContext::new(identity);
        context.target_id = Some(action.id);
        context.target_ref = Some(action.r#ref.clone());
        context.pack_ref = Some(action.pack_ref.clone());
        if user.claims.token_type == TokenType::Access {
            state
                .authorization_service()
                .authorize_access_fresh(
                    connection,
                    user,
                    AuthorizationCheck {
                        resource: Resource::Actions,
                        action: RbacAction::Execute,
                        context,
                    },
                )
                .await?;
        } else if payload_editors.is_empty()
            || !payload_editors.iter().all(|authority| {
                authority.allows(Resource::Actions, RbacAction::Execute, context.clone())
            })
        {
            return Err(ApiError::Forbidden(
                "Ad hoc queue target Execute denied".into(),
            ));
        }
    }
    let human_ad_hoc = queue.is_adhoc
        && !snapshot.executable.action.is_adhoc
        && user.claims.token_type == TokenType::Access;
    if queue.is_adhoc && !snapshot.executable.action.is_adhoc && !recorded_ad_hoc && !human_ad_hoc {
        return Err(ApiError::Forbidden("Published-action queue dispatch requires an access token or a recorded execution admission".into()));
    }
    let snapshot = if recorded_ad_hoc || human_ad_hoc {
        if recorded_ad_hoc {
            recorded::dispatch_target(connection, user, snapshot.executable.action.id).await?;
        } else {
            let identity = requested_by_identity
                .ok_or_else(|| ApiError::Unauthorized("Item requester unavailable".into()))?;
            let action = &snapshot.executable.action;
            let mut context = AuthorizationContext::new(identity);
            context.target_id = Some(action.id);
            context.target_ref = Some(action.r#ref.clone());
            context.pack_ref = Some(action.pack_ref.clone());
            state
                .authorization_service()
                .authorize_access_fresh(
                    connection,
                    user,
                    AuthorizationCheck {
                        resource: Resource::Actions,
                        action: RbacAction::Execute,
                        context,
                    },
                )
                .await?;
        }
        attune_common::repositories::execution_admission::ExecutionAdmissionRepository::resolve_current_snapshot(connection,
            snapshot.executable.action.pack,
            attune_common::repositories::runtime_target::RuntimeTarget::Component(attune_common::repositories::runtime_target::ComponentTarget::Action, snapshot.executable.action.id),
            &attune_common::runtime_authority::InvocationBinding::Action { action_ref: snapshot.executable.action.r#ref.clone() }).await?
    } else {
        snapshot
    };
    if human_ad_hoc {
        // Defaults belong to the admitted immutable target, which may differ
        // from the catalog/release snapshot used to identify the action above.
        let refs = queue.permission_set_refs.as_deref().unwrap_or(
            &snapshot
                .executable
                .action
                .default_execution_permission_set_refs,
        );
        attune_common::delegation::require_execution_refs_for_share(
            connection,
            requested_by_identity,
            refs,
        )
        .await?;
    }
    let current_actions =
        attune_common::repositories::action::ActionRepository::find_by_refs_for_share(
            connection,
            std::slice::from_ref(&snapshot.executable.action.r#ref),
        )
        .await?;
    if !current_actions
        .iter()
        .any(|action| action.id == snapshot.executable.action.id && action.enabled)
    {
        return Err(ApiError::Conflict(
            "Dispatch action is unavailable for new queue admission".into(),
        ));
    }
    Ok((snapshot, recorded_ad_hoc))
}

fn validate_bulk_enqueue_limit(item_count: usize, maximum: usize) -> ApiResult<()> {
    if item_count == 0 {
        return Err(ApiError::BadRequest(
            "Bulk enqueue request must contain at least one item".to_string(),
        ));
    }
    if item_count > maximum {
        return Err(ApiError::BadRequest(format!(
            "Bulk enqueue request contains {item_count} items, exceeding the configured limit of {maximum}"
        )));
    }
    Ok(())
}

async fn resolve_pack(
    state: &Arc<AppState>,
    pack_ref: Option<&str>,
) -> ApiResult<(Option<i64>, Option<String>)> {
    let Some(pack_ref) = pack_ref else {
        return Ok((None, None));
    };

    let pack = PackRepository::find_by_ref(&state.db, pack_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Pack '{}' not found", pack_ref)))?;

    Ok((Some(pack.id), Some(pack.r#ref)))
}

async fn validate_bulk_dispatch_target(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
    config: &WorkQueueConfig,
    primary: &str,
    pack: Option<&str>,
    queue: &str,
) -> ApiResult<()> {
    attune_common::queue_definition::validate_distinct_dispatch_actions(config, primary)?;
    if let Some(bulk) = config
        .dispatch
        .as_ref()
        .and_then(|dispatch| dispatch.bulk.as_ref())
    {
        let action = lock_dispatch_action(tx, None, &bulk.action_ref)
            .await?
            .ok_or_else(|| {
                ApiError::NotFound(format!("Bulk action '{}' not found", bulk.action_ref))
            })?;
        ensure_action_reference_allowed(&action, pack, "work queue", queue)?;
        if recorded::active(user)? {
            recorded::dispatch_target(tx, user, action.id).await?;
        }
    }
    Ok(())
}

async fn validate_bulk_api_permissions(
    connection: &mut PgConnection,
    queue: &WorkQueue,
) -> ApiResult<()> {
    let Some(bulk) = queue
        .config
        .pointer("/dispatch/bulk")
        .filter(|bulk| bulk.get("delivery").and_then(JsonValue::as_str) == Some("api"))
    else {
        return Ok(());
    };
    let reference = bulk
        .get("action_ref")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| ApiError::BadRequest("API bulk delivery requires a bulk action".into()))?;
    let action = ActionRepository::find_by_ref(&mut *connection, reference)
        .await?
        .ok_or_else(|| {
            ApiError::BadRequest("API bulk delivery requires an available bulk action".into())
        })?;
    if action.workflow_def.is_some() {
        return Err(ApiError::BadRequest(
            "API bulk delivery requires a process action".into(),
        ));
    }
    let refs = queue
        .permission_set_refs
        .as_deref()
        .unwrap_or(&action.default_execution_permission_set_refs);
    let mut context = queue_authorization_context(0, queue);
    context.managing_pack_id =
        IamOwnershipRepository::component_pack(&mut *connection, ComponentTarget::Queue, queue.id)
            .await?;
    let reference_visible = queue_item_reference_visible(
        queue.pack_ref.as_deref(),
        queue.reference_visibility,
        &queue.reference_allowed_pack_refs,
        std::slice::from_ref(&action.pack_ref),
    );
    let missing = missing_bulk_permissions(connection, refs, &context, reference_visible).await?;
    if !missing.is_empty() {
        return Err(ApiError::BadRequest(format!(
            "Bulk action permission sets need {} on queue '{}'",
            missing.join(" and "),
            queue.r#ref
        )));
    }
    Ok(())
}

async fn missing_bulk_permissions(
    connection: &mut PgConnection,
    refs: &[String],
    context: &AuthorizationContext,
    reference_visible: bool,
) -> ApiResult<Vec<String>> {
    let refs = attune_common::delegation::named_refs(refs)?;
    let sets = PermissionSetRepository::find_by_refs_for_share(connection, &refs).await?;
    if sets.len() != refs.len() {
        return Err(ApiError::BadRequest(
            "One or more bulk action permission sets are unavailable".into(),
        ));
    }
    let mut grants = attune_common::delegation::grants_from_sets(sets)?;
    // The eventual enqueue requester supplies identity attributes. At authoring
    // time check the target scope, leaving principal checks to runtime admission.
    for grant in &mut grants {
        if let Some(scope) = &mut grant.constraints {
            scope.attributes = None;
        }
    }
    let allows = |operation| {
        AuthorizationService::is_allowed(&grants, Resource::QueueItems, operation, context)
            && (reference_visible
                || constrained_queue_item_grant_allowed(&grants, operation, context))
    };
    Ok([
        (RbacAction::Read, "queue_items:read"),
        (RbacAction::Update, "queue_items:update"),
    ]
    .into_iter()
    .filter(|(operation, _)| !allows(*operation))
    .map(|(_, name)| name.to_owned())
    .collect())
}

#[utoipa::path(
    post,
    path = "/api/v1/queues/bulk-permissions/preview",
    tag = "queues",
    request_body = BulkPermissionPreviewRequest,
    responses((status = 200, description = "Queue permissions missing from the selected execution sets",
        body = ApiResponse<BulkPermissionPreview>)),
    security(("bearer_auth" = []))
)]
pub async fn preview_bulk_permissions(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Json(request): Json<BulkPermissionPreviewRequest>,
) -> ApiResult<Json<ApiResponse<BulkPermissionPreview>>> {
    request.validate()?;
    if user.claims.token_type != TokenType::Access {
        return Err(ApiError::Forbidden(
            "Bulk permission preview requires an access token".into(),
        ));
    }
    let (_, pack) = resolve_pack(&state, request.pack_ref.as_deref()).await?;
    let current = WorkQueueRepository::find_by_ref(&state.db, &request.queue_ref).await?;
    if let Some(queue) = &current {
        authorize_queue_update(&state, &user, queue).await?;
    } else {
        authorize_queue_create(&state, &user, &request.queue_ref, pack.as_deref()).await?;
    }
    let mut tx = state.db.begin().await?;
    SchemaTypeRepository::lock_selection(&mut tx).await?;
    let action = lock_dispatch_action(&mut tx, None, &request.action_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound("Bulk action unavailable".into()))?;
    ensure_action_reference_allowed(&action, pack.as_deref(), "work queue", &request.queue_ref)?;
    if action.workflow_def.is_some() {
        return Err(ApiError::BadRequest(
            "API bulk delivery requires a process action".into(),
        ));
    }
    let refs = request
        .permission_set_refs
        .as_deref()
        .unwrap_or(&action.default_execution_permission_set_refs);
    if !state
        .authorization_service()
        .can_delegate_permission_sets_on(&mut tx, &user, refs)
        .await?
    {
        return Err(ApiError::Forbidden(
            "Bulk action execution permission sets exceed your delegation authority".into(),
        ));
    }
    let mut context = AuthorizationContext::new(0);
    context.target_ref = Some(request.queue_ref);
    context.pack_ref = pack;
    if let Some(queue) = current {
        context.target_id = Some(queue.id);
        context.managing_pack_id =
            IamOwnershipRepository::component_pack(&mut *tx, ComponentTarget::Queue, queue.id)
                .await?;
    }
    let reference_visible = queue_item_reference_visible(
        context.pack_ref.as_deref(),
        request.reference_visibility,
        &request.reference_allowed_pack_refs,
        std::slice::from_ref(&action.pack_ref),
    );
    let missing = missing_bulk_permissions(&mut tx, refs, &context, reference_visible).await?;
    tx.commit().await?;
    Ok(Json(ApiResponse::new(BulkPermissionPreview { missing })))
}

async fn lock_dispatch_action(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    action_id: Option<i64>,
    action_ref: &str,
) -> ApiResult<Option<attune_common::models::action::Action>> {
    // A stored dispatch ID is an explicit binding. Replacing it requires
    // the caller to request a dispatch rebind and pass its authorization.
    let action = match action_id {
        Some(id) => ActionRepository::find_by_id(&mut **transaction, id).await?,
        None => ActionRepository::find_by_ref(&mut **transaction, action_ref).await?,
    };
    let Some(action) = action else {
        return Ok(None);
    };
    PackRepository::acquire_mutation_lock(transaction, &action.pack_ref).await?;
    Ok(ActionRepository::find_by_id(&mut **transaction, action.id)
        .await?
        .filter(|current| current.pack == action.pack && current.pack_ref == action.pack_ref))
}

async fn resolve_queue_dispatch_tuning(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queue: &attune_common::models::WorkQueue,
) -> Result<Option<ResolvedWorkQueueDispatchTuningResponse>, ApiError> {
    let parsed_config: WorkQueueConfig =
        serde_json::from_value(queue.config.clone()).map_err(|e| {
            ApiError::InternalServerError(format!(
                "Invalid persisted queue config for '{}': {}",
                queue.r#ref, e
            ))
        })?;

    let pack = if let Some(pack_id) = queue.pack {
        PackRepository::find_by_id(&state.db, pack_id).await?
    } else if let Some(pack_ref) = &queue.pack_ref {
        PackRepository::find_by_ref(&state.db, pack_ref).await?
    } else {
        None
    };

    let identity_id = if user.claims.token_type == TokenType::Access {
        Some(
            user.identity_id()
                .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?,
        )
    } else {
        None
    };

    let concurrency = resolve_u32_tunable_for_display(
        state,
        user,
        identity_id,
        pack.as_ref(),
        parsed_config
            .dispatch
            .as_ref()
            .and_then(|dispatch| dispatch.concurrency.as_ref()),
        1,
    )
    .await?;

    let batch_size = if queue.batch_mode == WorkQueueBatchMode::Single {
        Some(1)
    } else {
        resolve_u32_tunable_for_display(
            state,
            user,
            identity_id,
            pack.as_ref(),
            parsed_config
                .dispatch
                .as_ref()
                .and_then(|dispatch| dispatch.batch_size.as_ref()),
            1,
        )
        .await?
    };

    Ok(Some(ResolvedWorkQueueDispatchTuningResponse {
        concurrency,
        batch_size,
    }))
}

async fn resolve_u32_tunable_for_display(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    identity_id: Option<i64>,
    pack: Option<&Pack>,
    tunable: Option<&WorkQueueTunableValue>,
    default: u32,
) -> Result<Option<u32>, ApiError> {
    let Some(tunable) = tunable else {
        return Ok(Some(default));
    };

    match resolve_tunable_value_for_display(state, user, identity_id, pack, tunable).await? {
        DisplayTunableValue::Restricted => Ok(None),
        DisplayTunableValue::Resolved(value) => Ok(value
            .as_ref()
            .and_then(parse_positive_u32)
            .or_else(|| tunable.fallback.as_ref().and_then(parse_positive_u32))
            .or(Some(default))),
    }
}

enum DisplayTunableValue {
    Resolved(Option<JsonValue>),
    Restricted,
}

async fn resolve_tunable_value_for_display(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    identity_id: Option<i64>,
    pack: Option<&Pack>,
    tunable: &WorkQueueTunableValue,
) -> Result<DisplayTunableValue, ApiError> {
    use attune_common::models::WorkQueueTunableSource;

    let value = match tunable.source {
        WorkQueueTunableSource::Literal => tunable.value.clone(),
        WorkQueueTunableSource::PackConfig => pack.and_then(|pack| {
            tunable
                .path
                .as_deref()
                .and_then(|path| json_path_get(&pack.config, path).cloned())
        }),
        WorkQueueTunableSource::Keystore => {
            let Some(key_ref) = tunable.key_ref.as_deref() else {
                return Ok(DisplayTunableValue::Resolved(tunable.fallback.clone()));
            };
            let Some(key) = KeyRepository::find_by_ref(&state.db, key_ref).await? else {
                return Ok(DisplayTunableValue::Resolved(None));
            };

            let Some(value) = resolve_display_key_value(state, user, identity_id, &key).await?
            else {
                return Ok(DisplayTunableValue::Restricted);
            };

            if let Some(path) = tunable.path.as_deref() {
                json_path_get(&value, path).cloned()
            } else {
                Some(value)
            }
        }
    };

    Ok(DisplayTunableValue::Resolved(
        value.or_else(|| tunable.fallback.clone()),
    ))
}

async fn resolve_display_key_value(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    identity_id: Option<i64>,
    key: &Key,
) -> Result<Option<JsonValue>, ApiError> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return decrypt_key_for_display(state, key);
    }

    let Some(identity_id) = identity_id else {
        return Ok(None);
    };
    let authz = state.authorization_service();
    let context = key_authorization_context(identity_id, key);

    if authz
        .authorize(
            user,
            AuthorizationCheck {
                resource: Resource::Keys,
                action: RbacAction::Read,
                context: context.clone(),
            },
        )
        .await
        .is_err()
    {
        return Ok(None);
    }

    if key.encrypted
        && authz
            .authorize(
                user,
                AuthorizationCheck {
                    resource: Resource::Keys,
                    action: RbacAction::Decrypt,
                    context,
                },
            )
            .await
            .is_err()
    {
        return Ok(None);
    }

    decrypt_key_for_display(state, key)
}

fn decrypt_key_for_display(
    state: &Arc<AppState>,
    key: &Key,
) -> Result<Option<JsonValue>, ApiError> {
    if !key.encrypted {
        return Ok(Some(key.value.clone()));
    }

    let encryption_key = state
        .config
        .security
        .encryption_key
        .as_ref()
        .ok_or_else(|| {
            ApiError::InternalServerError("Encryption key not configured on server".to_string())
        })?;
    let decrypted = attune_common::crypto::keystore::decrypt_json(
        &key.value,
        encryption_key,
        key.id,
    )
    .map_err(|e| {
        ApiError::InternalServerError(format!("Failed to decrypt key '{}': {}", key.r#ref, e))
    })?;

    Ok(Some(decrypted))
}

fn parse_positive_u32(value: &JsonValue) -> Option<u32> {
    match value {
        JsonValue::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().and_then(|value| u64::try_from(value).ok()))
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0),
        JsonValue::String(value) => value.parse::<u32>().ok().filter(|value| *value > 0),
        _ => None,
    }
}

fn json_path_get<'a>(value: &'a JsonValue, path: &str) -> Option<&'a JsonValue> {
    let mut current = value;
    for segment in path.split('.').filter(|segment| !segment.is_empty()) {
        current = match current {
            JsonValue::Object(object) => object.get(segment)?,
            JsonValue::Array(array) => {
                let index = segment.parse::<usize>().ok()?;
                array.get(index)?
            }
            _ => return None,
        };
    }
    Some(current)
}

fn key_authorization_context(identity_id: i64, key: &Key) -> AuthorizationContext {
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.target_id = Some(key.id);
    ctx.target_ref = Some(key.r#ref.clone());
    ctx.owner_identity_id = key.owner_identity;
    ctx.owner_type = Some(key.owner_type);
    ctx.owner_ref = match key.owner_type {
        attune_common::models::OwnerType::Pack => key.owner_pack_ref.clone(),
        attune_common::models::OwnerType::Action => key.owner_action_ref.clone(),
        attune_common::models::OwnerType::Sensor => key.owner_sensor_ref.clone(),
        _ => key.owner.clone(),
    };
    ctx.encrypted = Some(key.encrypted);
    ctx
}

async fn authorize_queue_action(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: RbacAction,
    queue: &attune_common::models::WorkQueue,
) -> Result<(), ApiError> {
    // Recorded callers are authorized on the effect connection, not here.
    if recorded::active(user)? {
        return Ok(());
    }

    authorize_queue_context_action(
        state,
        user,
        action,
        queue_authorization_context_for_token(user, queue)?,
    )
    .await
}

/// Legacy preflight only. Every recorded route below performs its actual
/// operation proof through `recorded::fence` on the effect transaction.
async fn preflight_item(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: RbacAction,
    queue: &WorkQueue,
) -> ApiResult<()> {
    if recorded::active(user)? {
        return Ok(());
    }
    authorize_legacy_queue_item(state, user, action, queue).await
}

async fn authorize_legacy_queue_item(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: RbacAction,
    queue: &WorkQueue,
) -> ApiResult<()> {
    authorize_queue_item_action(state, user, action, queue).await?;
    ensure_queue_item_visibility(state, user, action, queue).await
}

pub(crate) async fn authorize_queue_item_action(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: RbacAction,
    queue: &attune_common::models::WorkQueue,
) -> Result<(), ApiError> {
    if recorded::active(user)? {
        return Err(ApiError::Forbidden(
            "Recorded item consumers must retain the effect transaction".into(),
        ));
    }
    let authz = state.authorization_service();
    let grants = authz.effective_grants(user).await?;
    let mut context = item_queue_authorization_context(state, user, queue).await?;
    if queue_item_operation_allowed(&grants, action, &context) {
        return Ok(());
    }

    let snapshot = authz.load_snapshot(user).await?;
    if let Some(snapshot) = &snapshot {
        context
            .identity_attributes
            .clone_from(&snapshot.identity_attributes);
        if queue_item_operation_allowed(&grants, action, &context) {
            return Ok(());
        }
    }
    authz.authorize_with_snapshot(
        user,
        snapshot.as_ref(),
        AuthorizationCheck {
            resource: Resource::QueueItems,
            action,
            context,
        },
    )
}

fn queue_item_operation_allowed(
    grants: &[Grant],
    action: RbacAction,
    context: &AuthorizationContext,
) -> bool {
    AuthorizationService::is_allowed(grants, Resource::QueueItems, action, context)
        || AuthorizationService::is_allowed(grants, Resource::Queues, action, context)
}

/// Match the item endpoint's grant and visibility checks against request-local
/// authority. A filtered trace row does not emit a denial audit event.
pub(crate) fn queue_item_readable_from_snapshot(
    queue: &WorkQueueVisibility,
    grants: &[Grant],
    snapshot: &AuthorizationSnapshot,
    caller_packs: &[String],
) -> bool {
    let mut context = AuthorizationContext::new(snapshot.identity_id);
    context
        .identity_attributes
        .clone_from(&snapshot.identity_attributes);
    context.target_id = Some(queue.id);
    context.target_ref = Some(queue.reference.clone());
    context.pack_ref = queue.pack_ref.clone();
    context.managing_pack_id = queue.managing_pack_id;
    let action = RbacAction::Read;
    let visible = queue_item_reference_visible(
        queue.pack_ref.as_deref(),
        queue.reference_visibility,
        &queue.reference_allowed_pack_refs,
        caller_packs,
    ) || constrained_queue_item_grant_allowed(grants, action, &context)
        || has_queue_management_grant(&snapshot.grants, &context);
    visible
        && (queue_item_operation_allowed(grants, action, &context)
            || AuthorizationService::is_allowed(
                &snapshot.grants,
                Resource::QueueItems,
                action,
                &context,
            ))
}

async fn filter_visible_queues_for_discovery(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queues: Vec<attune_common::models::WorkQueue>,
    referencing_pack_ref: Option<&str>,
) -> Result<Vec<attune_common::models::WorkQueue>, ApiError> {
    let mut visible = Vec::with_capacity(queues.len());
    for queue in queues {
        if queue_visible_for_discovery(state, user, &queue, referencing_pack_ref).await? {
            visible.push(queue);
        }
    }
    Ok(visible)
}

async fn queue_visible_for_discovery(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queue: &attune_common::models::WorkQueue,
    referencing_pack_ref: Option<&str>,
) -> Result<bool, ApiError> {
    if queue_reference_allowed(queue, referencing_pack_ref) {
        return Ok(true);
    }

    has_queue_management_access(state, user, queue).await
}

/// Apply reference visibility after checking authorization for the operation.
async fn queue_item_visible(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: RbacAction,
    queue: &attune_common::models::WorkQueue,
) -> Result<bool, ApiError> {
    if queue_item_reference_visible(
        queue.pack_ref.as_deref(),
        queue.reference_visibility,
        &queue.reference_allowed_pack_refs,
        &execution_caller_pack_refs(user),
    ) {
        return Ok(true);
    }
    let Some(snapshot) = state.authorization_service().load_snapshot(user).await? else {
        return Ok(false);
    };
    let mut context = item_queue_authorization_context(state, user, queue).await?;
    context.identity_attributes = snapshot.identity_attributes;
    Ok(
        constrained_queue_item_grant_allowed(&snapshot.grants, action, &context)
            || has_queue_management_grant(&snapshot.grants, &context),
    )
}

fn queue_item_reference_visible(
    owner_pack: Option<&str>,
    visibility: ActionReferenceVisibility,
    allowed_packs: &[String],
    caller_packs: &[String],
) -> bool {
    reference_allowed(owner_pack, visibility, allowed_packs, None)
        || caller_packs.iter().any(|pack_ref| {
            reference_allowed(owner_pack, visibility, allowed_packs, Some(pack_ref))
        })
}

pub(crate) async fn ensure_queue_item_visibility(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: RbacAction,
    queue: &attune_common::models::WorkQueue,
) -> Result<(), ApiError> {
    if recorded::active(user)? {
        return Err(ApiError::Forbidden(
            "Recorded item visibility requires structural target authorization".into(),
        ));
    }
    if queue_item_visible(state, user, action, queue).await? {
        return Ok(());
    }

    Err(ApiError::Forbidden(format!(
        "Queue '{}' is not visible to this caller for item operations",
        queue.r#ref
    )))
}

fn constrained_queue_item_grant_allowed(
    grants: &[Grant],
    action: RbacAction,
    ctx: &AuthorizationContext,
) -> bool {
    grants.iter().any(|grant| {
        grant.resource == Resource::QueueItems
            && grant.actions.contains(&action)
            && grant.constraints.as_ref().is_some_and(|constraints| {
                constraints.ids.is_some()
                    || constraints.refs.is_some()
                    || constraints.pack_refs.is_some()
            })
            && grant.allows(Resource::QueueItems, action, ctx)
    })
}

async fn has_queue_management_access(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queue: &attune_common::models::WorkQueue,
) -> Result<bool, ApiError> {
    let authz = state.authorization_service();
    let grants = authz.resolved_grants(user).await?;
    let ctx = item_queue_authorization_context(state, user, queue).await?;

    Ok(has_queue_management_grant(&grants, &ctx))
}

fn has_queue_management_grant(grants: &[Grant], ctx: &AuthorizationContext) -> bool {
    [RbacAction::Update, RbacAction::Delete]
        .into_iter()
        .any(|action| AuthorizationService::is_allowed(grants, Resource::Queues, action, ctx))
}

async fn authorize_queue_create(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queue_ref: &str,
    pack_ref: Option<&str>,
) -> Result<(), ApiError> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Err(ApiError::Forbidden(
            "This token type cannot create queues".into(),
        ));
    }

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.target_ref = Some(queue_ref.to_string());
    ctx.pack_ref = pack_ref.map(str::to_string);
    authorize_queue_context_action(state, user, RbacAction::Create, ctx).await
}

async fn authorize_queue_context_action(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: RbacAction,
    context: AuthorizationContext,
) -> Result<(), ApiError> {
    let authz = state.authorization_service();
    authz
        .authorize(
            user,
            AuthorizationCheck {
                resource: Resource::Queues,
                action,
                context,
            },
        )
        .await
}

async fn authorize_queue_update(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queue: &WorkQueue,
) -> ApiResult<Option<i64>> {
    let managing_pack =
        IamOwnershipRepository::component_pack(&state.db, ComponentTarget::Queue, queue.id).await?;
    if !recorded::active(user)? {
        let mut context = queue_authorization_context_for_token(user, queue)?;
        context.managing_pack_id = managing_pack;
        authorize_queue_context_action(state, user, RbacAction::Update, context).await?;
    }
    Ok(managing_pack)
}

async fn ensure_queue_update_target(
    connection: &mut PgConnection,
    queue: &WorkQueue,
    current: &WorkQueue,
    authorized_managing_pack: Option<i64>,
) -> ApiResult<()> {
    let current_managing_pack =
        IamOwnershipRepository::component_pack(connection, ComponentTarget::Queue, current.id)
            .await?;
    if current.id != queue.id
        || current.pack != queue.pack
        || current.is_adhoc != queue.is_adhoc
        || current.updated != queue.updated
        || current_managing_pack != authorized_managing_pack
    {
        return Err(ApiError::Conflict(
            "Queue changed during authorization; retry the request".into(),
        ));
    }
    Ok(())
}

async fn filter_queue_read_access(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    mut rows: Vec<attune_common::models::WorkQueue>,
) -> Result<Vec<attune_common::models::WorkQueue>, ApiError> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Ok(rows);
    }

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let snapshot = authz.load_snapshot(user).await?;
    let Some(snapshot) = snapshot else {
        return Ok(rows);
    };
    let owners =
        attune_common::repositories::iam_ownership::IamOwnershipRepository::component_packs(
            &state.db,
            attune_common::repositories::runtime_target::ComponentTarget::Queue,
            &rows.iter().map(|queue| queue.id).collect::<Vec<_>>(),
        )
        .await?;
    rows.retain(|queue| {
        let mut context = queue_authorization_context(identity_id, queue);
        context.managing_pack_id = owners.get(&queue.id).copied();
        context.identity_attributes = snapshot.identity_attributes.clone();
        AuthorizationService::is_allowed(
            &snapshot.grants,
            Resource::Queues,
            RbacAction::Read,
            &context,
        )
    });
    Ok(rows)
}

fn queue_authorization_context(
    identity_id: i64,
    queue: &attune_common::models::WorkQueue,
) -> AuthorizationContext {
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.target_id = Some(queue.id);
    ctx.target_ref = Some(queue.r#ref.clone());
    ctx.pack_ref = queue.pack_ref.clone();
    ctx
}

fn queue_authorization_context_for_token(
    user: &AuthenticatedUser,
    queue: &attune_common::models::WorkQueue,
) -> Result<AuthorizationContext, ApiError> {
    let identity_id = match user.claims.token_type {
        TokenType::Access | TokenType::Execution => user
            .identity_id()
            .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?,
        _ => 0,
    };
    Ok(queue_authorization_context(identity_id, queue))
}

async fn item_queue_authorization_context(
    state: &AppState,
    user: &AuthenticatedUser,
    queue: &WorkQueue,
) -> ApiResult<AuthorizationContext> {
    let mut context = queue_authorization_context_for_token(user, queue)?;
    // An item grant targets the actual containing queue. An assigned,
    // pack-scoped grant resolves ownership through that installed component.
    context.managing_pack_id =
        attune_common::repositories::iam_ownership::IamOwnershipRepository::component_pack(
            &state.db,
            attune_common::repositories::runtime_target::ComponentTarget::Queue,
            queue.id,
        )
        .await?;
    Ok(context)
}

pub(crate) fn execution_caller_pack_refs(user: &AuthenticatedUser) -> Vec<String> {
    if user.claims.token_type != TokenType::Execution {
        return Vec::new();
    }

    let mut refs = execution_standard_pack_refs(user);
    if let Some(action_pack_ref) = user
        .claims
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("action_ref"))
        .and_then(|value| value.as_str())
        .and_then(|action_ref| action_ref.split_once('.').map(|(pack_ref, _)| pack_ref))
    {
        refs.push(action_pack_ref.to_string());
    }
    refs.sort();
    refs.dedup();
    refs
}

async fn queue_item_response_with_execution_visibility(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    item: WorkQueueItem,
) -> ApiResult<WorkQueueItemResponse> {
    let mut rows = queue_item_responses_with_execution_visibility(state, user, vec![item]).await?;
    Ok(rows
        .pop()
        .expect("single queue item conversion must produce one response"))
}

async fn queue_item_responses_with_execution_visibility(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    items: Vec<WorkQueueItem>,
) -> ApiResult<Vec<WorkQueueItemResponse>> {
    if recorded::active(user)? {
        return Ok(items.into_iter().map(recorded::item_response).collect());
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }

    let readable_execution_ids =
        readable_linked_execution_ids_for_queue_items(state, user, &items).await?;
    let responses = items
        .into_iter()
        .map(|item| {
            let mut response = WorkQueueItemResponse::from(item);
            if let Some(execution_id) = response.requested_by_execution {
                if !readable_execution_ids.contains(&execution_id) {
                    response.requested_by_execution = None;
                }
            }
            if let Some(execution_id) = response.leased_execution {
                if !readable_execution_ids.contains(&execution_id) {
                    response.leased_execution = None;
                    response.lease_token = None;
                    response.lease_expires_at = None;
                }
            }
            response
        })
        .collect();
    Ok(responses)
}

async fn readable_linked_execution_ids_for_queue_items(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    items: &[WorkQueueItem],
) -> ApiResult<HashSet<i64>> {
    let linked_execution_ids: HashSet<i64> = items
        .iter()
        .flat_map(|item| [item.requested_by_execution, item.leased_execution])
        .flatten()
        .collect();
    if linked_execution_ids.is_empty() {
        return Ok(HashSet::new());
    }

    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Ok(linked_execution_ids);
    }

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let grants = authz.effective_grants(user).await?;
    if !grants.iter().any(|grant| {
        grant.resource == Resource::Executions && grant.actions.contains(&RbacAction::Read)
    }) {
        return Ok(HashSet::new());
    }
    if has_unconstrained_execution_read(&grants) {
        return Ok(linked_execution_ids);
    }

    let identity = IdentityRepository::find_by_id(&state.db, identity_id)
        .await?
        .ok_or_else(|| ApiError::Unauthorized("Identity not found".to_string()))?;
    let identity_attributes: HashMap<String, JsonValue> = match identity.attributes {
        JsonValue::Object(map) => map.into_iter().collect(),
        _ => HashMap::new(),
    };

    let needs_execution_ancestors = grants.iter().any(|grant| {
        grant.resource == Resource::Executions
            && grant.actions.contains(&RbacAction::Read)
            && grant
                .constraints
                .as_ref()
                .and_then(|constraints| constraints.execution_scope)
                == Some(ExecutionScopeConstraint::Descendants)
    });

    // Resolve the whole linked-execution set with two bounded, set-based
    // queries (one for the executions themselves, one for ancestor executor
    // IDs when a descendants-scoped grant is in play) instead of one round
    // trip per linked execution plus one per ancestor chain level.
    let linked_execution_id_vec: Vec<i64> = linked_execution_ids.iter().copied().collect();
    let executions = ExecutionRepository::find_by_ids(&state.db, &linked_execution_id_vec).await?;
    let mut ancestor_executor_ids_by_execution: HashMap<i64, Vec<i64>> =
        if needs_execution_ancestors {
            ExecutionRepository::ancestor_executor_ids_by_ids(&state.db, &linked_execution_id_vec)
                .await?
        } else {
            HashMap::new()
        };

    let mut readable_execution_ids = HashSet::new();
    for execution in executions {
        let execution_ancestor_identity_ids = ancestor_executor_ids_by_execution
            .remove(&execution.id)
            .unwrap_or_default();
        if execution_read_allowed_for_grants(
            &grants,
            identity_id,
            &identity_attributes,
            &execution,
            execution_ancestor_identity_ids,
        ) {
            readable_execution_ids.insert(execution.id);
        }
    }

    Ok(readable_execution_ids)
}

fn has_unconstrained_execution_read(grants: &[Grant]) -> bool {
    grants.iter().any(|grant| {
        grant.resource == Resource::Executions
            && grant.actions.contains(&RbacAction::Read)
            && grant.constraints.is_none()
    })
}

fn execution_read_allowed_for_grants(
    grants: &[Grant],
    identity_id: i64,
    identity_attributes: &HashMap<String, JsonValue>,
    execution: &attune_common::models::Execution,
    execution_ancestor_identity_ids: Vec<i64>,
) -> bool {
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.identity_attributes = identity_attributes.clone();
    ctx.target_id = Some(execution.id);
    ctx.target_ref = Some(execution.action_ref.clone());
    ctx.pack_ref = execution
        .action_ref
        .split_once('.')
        .map(|(pack_ref, _)| pack_ref.to_string());
    ctx.owner_identity_id = execution.executor;
    ctx.execution_owner_identity_id = execution.executor;
    ctx.execution_ancestor_identity_ids = execution_ancestor_identity_ids;
    AuthorizationService::is_allowed(grants, Resource::Executions, RbacAction::Read, &ctx)
}

fn requester_identity_id(user: &AuthenticatedUser) -> Result<Option<i64>, ApiError> {
    if !matches!(
        user.claims.token_type,
        TokenType::Access | TokenType::Execution
    ) {
        return Ok(None);
    }
    // Execution subjects are verified by middleware and retained again with the
    // source attempt/selection in the enqueue transaction. Keep that attribution;
    // never substitute a queue owner or an ambient service identity.
    if user.claims.token_type == TokenType::Execution
        && (user.execution_id().is_none_or(|id| id <= 0)
            || user.identity_id().map_or(true, |id| id <= 0))
    {
        return Err(ApiError::Unauthorized("Invalid execution requester".into()));
    }

    user.identity_id()
        .map(Some)
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))
}

fn selector_from_request(
    selector: &crate::dto::work_queue::WorkQueueItemJsonPathSelector,
) -> WorkQueueItemJsonPathSelector {
    WorkQueueItemJsonPathSelector {
        path: selector.path.trim().to_string(),
        vars: selector.vars.clone(),
    }
}

fn validate_selector_request(
    selector: &crate::dto::work_queue::WorkQueueItemJsonPathSelector,
) -> Result<(), ApiError> {
    if selector.path.trim().is_empty() {
        return Err(ApiError::BadRequest(
            "selector.path cannot be empty".to_string(),
        ));
    }
    if !selector.vars.is_object() {
        return Err(ApiError::BadRequest(
            "selector.vars must be a JSON object".to_string(),
        ));
    }
    Ok(())
}

fn validate_bulk_apply_request(request: &ApplyWorkQueueItemsRequest) -> Result<(), ApiError> {
    match request.operation {
        WorkQueueItemBulkOperation::Cancel => {
            if request.payload_patch.is_some() || request.priority.is_some() {
                return Err(ApiError::BadRequest(
                    "cancel operations must not include payload_patch or priority".to_string(),
                ));
            }
        }
        WorkQueueItemBulkOperation::PatchPayload => {
            let Some(patch) = &request.payload_patch else {
                return Err(ApiError::BadRequest(
                    "patch_payload operations require payload_patch".to_string(),
                ));
            };
            if !patch.is_object() {
                return Err(ApiError::BadRequest(
                    "payload_patch must be a JSON object".to_string(),
                ));
            }
            if request.priority.is_some() {
                return Err(ApiError::BadRequest(
                    "patch_payload operations must not include priority".to_string(),
                ));
            }
        }
        WorkQueueItemBulkOperation::Reprioritize => {
            if request.priority.is_none() {
                return Err(ApiError::BadRequest(
                    "reprioritize operations require priority".to_string(),
                ));
            }
            if request.payload_patch.is_some() {
                return Err(ApiError::BadRequest(
                    "reprioritize operations must not include payload_patch".to_string(),
                ));
            }
        }
    }
    Ok(())
}

async fn apply_payload_patch_to_selected_items(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queue: &attune_common::models::WorkQueue,
    selector: &WorkQueueItemJsonPathSelector,
    patch: &JsonValue,
) -> Result<u64, ApiError> {
    let mut tx = state.db.begin().await?;
    let effect_fence =
        recorded::fence(&mut tx, user, queue, None, true, RbacAction::Update).await?;
    let payload_editors = queue_payload_editors(&mut tx, user).await?;
    lock_unchanged_input_edit_queue(&mut tx, queue).await?;
    let mut selected = map_selector_result(
        WorkQueueItemRepository::list_selected_mutable(&mut *tx, queue.id, selector).await,
    )?;
    selected.sort_by_key(|item| item.id);

    let mut updates = Vec::with_capacity(selected.len());
    for item in selected {
        recorded::fence(
            &mut tx,
            user,
            queue,
            Some(item.id),
            true,
            RbacAction::Update,
        )
        .await?;
        let item = attune_common::repositories::recorded_input_authority::RecordedInputAuthorityRepository::authorize_queue_payload_edit(&mut tx, item.id, &payload_editors).await?;
        if queue.is_adhoc && recorded::active(user)? {
            attune_common::repositories::ad_hoc_queue_admission::AdHocQueueAdmissionRepository::require_payload_binding(&mut tx, item.id).await?;
        }
        if item.queue != queue.id
            || !WorkQueueItemRepository::is_mutable_pending_status(item.status)
        {
            continue;
        }
        let binding = admitted_item_schema(&item)?;
        let original = restore_queue_payload(state, user, &mut tx, queue, &item).await?;
        let merged_payload = merge_patch_value(original, patch);
        let (payload, secrets) = prepare_queue_payload(state, queue, &binding, &merged_payload)?;
        updates.push((item.id, payload, secrets));
    }

    let mut affected_count = 0_u64;
    let mut managed_fences = Vec::new();
    for (item_id, merged_payload, secrets) in updates {
        let updated = WorkQueueItemRepository::update_if_statuses(
            &mut *tx,
            item_id,
            WorkQueueItemRepository::mutable_pending_statuses(),
            UpdateWorkQueueItemInput {
                payload: Some(merged_payload),
                ..Default::default()
            },
        )
        .await?;
        if let Some(updated) = updated {
            attune_common::repositories::execution_secret_value::ExecutionSecretValueRepository::replace_entity_with_conn(
                &mut tx, attune_common::secret_values::ENTITY_QUEUE_ITEM_PAYLOAD, item_id, &secrets,
            ).await?;
            if let Some(proof) = managed_payload_edit_fence(state, &mut tx, queue, &updated).await?
            {
                managed_fences.push(proof);
            }
            affected_count += 1;
        }
    }

    if let Some(fence) = effect_fence {
        fence.ensure_fresh_on(&mut tx).await?;
    }
    for proof in managed_fences {
        proof.ensure_fresh_on(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(affected_count)
}

fn map_selector_result<T>(result: attune_common::Result<T>) -> Result<T, ApiError> {
    result.map_err(|err| match err {
        attune_common::Error::Database(sqlx::Error::Database(db_err))
            if is_jsonpath_database_error(db_err.as_ref()) =>
        {
            ApiError::BadRequest(format!(
                "Invalid SQL/JSONPath queue item selector: {}",
                db_err.message()
            ))
        }
        other => other.into(),
    })
}

fn is_jsonpath_database_error(error: &dyn sqlx::error::DatabaseError) -> bool {
    let code = error
        .code()
        .map(|code| code.to_string())
        .unwrap_or_default();
    matches!(
        code.as_str(),
        "42601" | "22023" | "2203A" | "2203B" | "2203C" | "2203D" | "2203E" | "2203F"
    ) || error.message().to_ascii_lowercase().contains("jsonpath")
        || error.message().to_ascii_lowercase().contains("json path")
}

fn emit_queue_items_bulk_audit(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    queue: &attune_common::models::WorkQueue,
    request: &ApplyWorkQueueItemsRequest,
    matched_count: u64,
    affected_count: u64,
    skipped_count: u64,
) {
    use attune_common::audit::{AuditCategory, AuditEventBuilder, AuditOutcome};

    let details =
        queue_items_bulk_audit_details(request, matched_count, affected_count, skipped_count);
    let mut builder = AuditEventBuilder::new(
        AuditCategory::Admin,
        "queue_items.bulk_operation.applied",
        AuditOutcome::Success,
    )
    .resource("work_queue")
    .resource_id(queue.id)
    .resource_ref(queue.r#ref.clone())
    .actor_login(user.login().to_string())
    .actor_token_type(format!("{:?}", user.claims.token_type).to_lowercase())
    .with_details(details);

    if let Ok(identity_id) = user.identity_id() {
        builder = builder.actor_identity(identity_id);
    }

    state.audit_emitter.emit(builder.build());
}

fn queue_items_bulk_audit_details(
    request: &ApplyWorkQueueItemsRequest,
    matched_count: u64,
    affected_count: u64,
    skipped_count: u64,
) -> JsonValue {
    let mut selector_var_keys: Vec<_> = request
        .selector
        .vars
        .as_object()
        .into_iter()
        .flat_map(|vars| vars.keys().cloned())
        .collect();
    selector_var_keys.sort();

    serde_json::json!({
        "operation": request.operation,
        "selector_path": request.selector.path,
        "selector_var_count": selector_var_keys.len(),
        "selector_var_keys": selector_var_keys,
        "matched_count": matched_count,
        "affected_count": affected_count,
        "skipped_count": skipped_count,
    })
}

fn paginate_rows<T>(rows: Vec<T>, page: u32, per_page: u32) -> Vec<T> {
    let offset = page.saturating_sub(1) as usize * per_page as usize;
    let limit = per_page as usize;

    rows.into_iter().skip(offset).take(limit).collect()
}

fn merge_patch_value(current: JsonValue, patch: &JsonValue) -> JsonValue {
    let mut merged = current;
    apply_merge_patch(&mut merged, patch);
    merged
}

fn apply_merge_patch(target: &mut JsonValue, patch: &JsonValue) {
    match patch {
        JsonValue::Object(patch_map) => {
            if !target.is_object() {
                *target = JsonValue::Object(Map::new());
            }

            let target_map = target
                .as_object_mut()
                .expect("target should be an object after initialization");
            for (key, value) in patch_map {
                if value.is_null() {
                    target_map.remove(key);
                } else {
                    apply_merge_patch(
                        target_map.entry(key.clone()).or_insert(JsonValue::Null),
                        value,
                    );
                }
            }
        }
        _ => *target = patch.clone(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        apply_merge_patch, map_queue_item_delete_error, paginate_rows,
        queue_items_bulk_audit_details, routes, validate_bulk_enqueue_limit,
    };
    use crate::dto::work_queue::{
        ApplyWorkQueueItemsRequest, WorkQueueItemBulkOperation, WorkQueueItemJsonPathSelector,
    };

    #[test]
    fn test_work_queue_routes_structure() {
        let _router = routes();
    }

    #[test]
    fn active_wait_delete_conflict_maps_to_http_conflict() {
        let error = map_queue_item_delete_error(attune_common::Error::InvalidState(
            "work queue item is targeted by an active workflow wait".to_string(),
        ));

        assert_eq!(error.status_code(), axum::http::StatusCode::CONFLICT);
    }

    #[test]
    fn test_apply_merge_patch_uses_json_merge_patch_semantics() {
        let mut value = json!({
            "nested": {"keep": true, "remove": 1},
            "replace": 1
        });

        apply_merge_patch(
            &mut value,
            &json!({
                "nested": {"remove": null, "added": "yes"},
                "replace": {"now": "object"}
            }),
        );

        assert_eq!(
            value,
            json!({
                "nested": {"keep": true, "added": "yes"},
                "replace": {"now": "object"}
            })
        );
    }

    #[test]
    fn bulk_audit_records_selector_variable_names_without_values() {
        let request = ApplyWorkQueueItemsRequest {
            selector: WorkQueueItemJsonPathSelector {
                path: "$ ? (@.tenant == $tenant && @.token == $token)".to_string(),
                vars: json!({
                    "token": "audit-secret",
                    "tenant": "customer-secret"
                }),
            },
            operation: WorkQueueItemBulkOperation::Cancel,
            payload_patch: None,
            priority: None,
            preview_limit: 10,
        };

        let details = queue_items_bulk_audit_details(&request, 3, 2, 1);

        assert_eq!(details["selector_var_count"], 2);
        assert_eq!(details["selector_var_keys"], json!(["tenant", "token"]));
        assert!(details.get("selector_vars").is_none());
        assert!(!details.to_string().contains("audit-secret"));
        assert!(!details.to_string().contains("customer-secret"));
    }

    #[test]
    fn test_paginate_rows_returns_requested_page() {
        let rows = vec![1, 2, 3, 4, 5];

        assert_eq!(paginate_rows(rows, 2, 2), vec![3, 4]);
    }

    #[test]
    fn bulk_enqueue_limit_allows_the_configured_maximum() {
        assert!(validate_bulk_enqueue_limit(0, 1_000).is_err());
        assert!(validate_bulk_enqueue_limit(1_000, 1_000).is_ok());
        assert!(validate_bulk_enqueue_limit(1_001, 1_000).is_err());
    }
}
