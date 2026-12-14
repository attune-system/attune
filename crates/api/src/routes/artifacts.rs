//! Artifact management API routes
//!
//! Provides endpoints for:
//! - CRUD operations on artifacts (metadata + data)
//! - File-backed version creation (execution writes file to shared volume)
//! - File upload (binary) and download for file-type artifacts
//! - JSON content versioning for structured artifacts
//! - Progress append for progress-type artifacts (streaming updates)
//! - Listing artifacts by execution
//! - Version history and retrieval
//! - Upsert-and-upload: create-or-reuse an artifact by ref and upload a version in one call
//! - Upsert-and-allocate: create-or-reuse an artifact by ref and allocate a file-backed version path in one call
//! - SSE streaming for file-backed artifacts (live tail while execution is running)

use axum::{
    body::{Body, Bytes},
    extract::{Multipart, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    routing::{get, post},
    Json, Router,
};
use futures::TryStreamExt;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    time::{sleep, Duration, Instant},
};
use tracing::debug;

// Documentation-only shape for the manually parsed multipart endpoint.
#[allow(dead_code)]
#[derive(utoipa::ToSchema)]
struct ArtifactVersionUploadForm {
    #[schema(format = Binary)]
    file: String,
    content_type: Option<String>,
    meta: Option<String>,
    created_by: Option<String>,
}

// Documentation-only shape for the manually parsed multipart endpoint.
#[allow(dead_code)]
#[derive(utoipa::ToSchema)]
struct ArtifactVersionByRefUploadForm {
    #[schema(format = Binary)]
    file: String,
    scope: Option<String>,
    owner: Option<String>,
    r#type: Option<String>,
    visibility: Option<String>,
    name: Option<String>,
    description: Option<String>,
    content_type: Option<String>,
    execution: Option<String>,
    retention_policy: Option<String>,
    retention_limit: Option<String>,
    created_by: Option<String>,
    meta: Option<String>,
}

use attune_common::artifact_transport::{
    reject_hard_linked_regular_file, resolve_checked_path, ArtifactFileTransport,
    ValidatedRelativePath, VolumeTransport,
};
use attune_common::audit::{event_type, AuditCategory, AuditEventBuilder, AuditOutcome};
use attune_common::models::enums::{
    ArtifactBodyState, ArtifactClassification, ArtifactType, ArtifactVisibility, LogStreamBackend,
    OwnerType, RetentionPolicyType,
};
use attune_common::repositories::{
    action::ActionRepository,
    artifact::{
        classify_artifact, default_content_type_for_artifact, is_file_backed_type,
        is_runtime_log_artifact_ref, validate_artifact_ref, ArtifactReadContext,
        ArtifactRepository, ArtifactSearchFilters, ArtifactVersionRepository, CreateArtifactInput,
        CreateArtifactVersionInput, UpdateArtifactInput,
    },
    execution::ExecutionRepository,
    identity::IdentityRepository,
    log_stream::LogStreamRepository,
    trigger::SensorRepository,
    workflow_log_outbox::WorkflowLogOutboxRepository,
    Create, Delete, FindById, FindByRef, Patch, Update,
};

use crate::{
    auth::{jwt::TokenType, middleware::AuthenticatedUser, middleware::RequireAuth},
    authz::{execution_has_standard_access, execution_standard_pack_refs, AuthorizationCheck},
    dto::{
        artifact::{
            AllocateFileVersionByRefRequest, AppendProgressRequest, ArtifactCursorPage,
            ArtifactJsonPatch, ArtifactPageParams, ArtifactQueryParams, ArtifactResponse,
            ArtifactStringPatch, ArtifactSummary, ArtifactVersionResponse, ArtifactVersionSummary,
            CreateArtifactRequest, CreateFileVersionRequest, CreateVersionJsonRequest,
            ExecutionArtifactQueryParams, SetDataRequest, UpdateArtifactRequest,
        },
        artifact_content::ArtifactContentSelector,
        ApiResponse, SuccessResponse,
    },
    http_range::{insert_range_headers, range_not_satisfiable, range_status, resolve_range},
    middleware::{ApiError, ApiResult},
    state::AppState,
};
use attune_common::rbac::{Action, AuthorizationContext, Resource};

// ============================================================================
// Artifact CRUD
// ============================================================================

struct ArtifactRetentionDefaults<'a> {
    artifact_ref: &'a str,
    scope: OwnerType,
    owner: &'a str,
    execution: Option<i64>,
    requested_policy: Option<RetentionPolicyType>,
    requested_limit: Option<i32>,
    fallback_limit: i32,
}

async fn resolve_artifact_retention(
    state: &AppState,
    user: &AuthenticatedUser,
    defaults: ArtifactRetentionDefaults<'_>,
) -> ApiResult<(RetentionPolicyType, i32)> {
    resolve_artifact_retention_on(&mut *state.db.acquire().await?, user, defaults).await
}

async fn resolve_artifact_retention_on(
    conn: &mut sqlx::PgConnection,
    user: &AuthenticatedUser,
    defaults: ArtifactRetentionDefaults<'_>,
) -> ApiResult<(RetentionPolicyType, i32)> {
    if let Some(limit) = defaults.requested_limit {
        if limit <= 0 {
            return Err(ApiError::BadRequest(
                "retention_limit must be greater than zero".to_string(),
            ));
        }
    }

    if is_runtime_log_artifact_ref(defaults.artifact_ref) {
        return Ok((
            defaults
                .requested_policy
                .unwrap_or(RetentionPolicyType::Versions),
            defaults.requested_limit.unwrap_or(defaults.fallback_limit),
        ));
    }

    let execution_id = defaults.execution.or_else(|| user.execution_id());
    let mut default_policy = None;
    let mut default_limit = None;

    if let Some(execution_id) = execution_id {
        if let Some(execution) = ExecutionRepository::find_by_id(&mut *conn, execution_id).await? {
            default_policy = execution.artifact_retention_policy;
            default_limit = execution.artifact_retention_limit;
        }
    }

    if default_policy.is_none() || default_limit.is_none() {
        match defaults.scope {
            OwnerType::Action => {
                if let Some(action) =
                    ActionRepository::find_by_ref(&mut *conn, defaults.owner).await?
                {
                    default_policy = default_policy.or(action.artifact_retention_policy);
                    default_limit = default_limit.or(action.artifact_retention_limit);
                }
            }
            OwnerType::Sensor => {
                if let Some(sensor) =
                    SensorRepository::find_by_ref(&mut *conn, defaults.owner).await?
                {
                    default_policy = default_policy.or(sensor.artifact_retention_policy);
                    default_limit = default_limit.or(sensor.artifact_retention_limit);
                }
            }
            _ => {}
        }
    }

    Ok((
        defaults
            .requested_policy
            .or(default_policy)
            .unwrap_or(RetentionPolicyType::Versions),
        defaults
            .requested_limit
            .or(default_limit)
            .unwrap_or(defaults.fallback_limit),
    ))
}

fn default_visibility_for_artifact(
    artifact_type: ArtifactType,
    classification: ArtifactClassification,
) -> ArtifactVisibility {
    if classification == ArtifactClassification::RuntimeLog {
        ArtifactVisibility::Private
    } else if artifact_type == ArtifactType::Progress {
        ArtifactVisibility::Public
    } else {
        ArtifactVisibility::Private
    }
}

fn validate_runtime_log_visibility(
    classification: ArtifactClassification,
    visibility: ArtifactVisibility,
) -> ApiResult<()> {
    if classification == ArtifactClassification::RuntimeLog
        && visibility == ArtifactVisibility::Public
    {
        return Err(ApiError::BadRequest(
            "runtime_log artifacts must remain private".to_string(),
        ));
    }
    Ok(())
}

fn validate_artifact_ref_request(artifact_ref: &str) -> ApiResult<()> {
    validate_artifact_ref(artifact_ref).map_err(|error| ApiError::BadRequest(error.to_string()))
}

/// List artifacts with pagination and optional filters
#[utoipa::path(
    get,
    path = "/api/v1/artifacts",
    tag = "artifacts",
    params(ArtifactQueryParams),
    responses(
        (status = 200, description = "Metadata-visible cursor page", body = ArtifactCursorPage<ArtifactSummary>),
        (status = 400, description = "Invalid cursor or page size"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_artifacts(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Query(query): Query<ArtifactQueryParams>,
) -> ApiResult<impl IntoResponse> {
    require_identity_artifact_credential(&user)?;
    query.validate().map_err(ApiError::BadRequest)?;
    let filters = ArtifactSearchFilters {
        scope: query.scope,
        owner: query.owner.clone(),
        r#type: query.r#type,
        visibility: query.visibility,
        classification: query.classification,
        execution: query.execution,
        name_contains: query.name.clone(),
        limit: query.per_page,
        offset: 0,
    };

    let result = crate::artifact_reads::ArtifactReads::new(&state, &user)
        .await?
        .global_summaries(&filters, query.cursor.as_deref())
        .await?;

    Ok((StatusCode::OK, Json(result)))
}

/// Get a single artifact by ID
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/{id}",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID")),
    responses(
        (status = 200, description = "Artifact details", body = inline(ApiResponse<ArtifactResponse>)),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_artifact(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if crate::recorded_consumers::is_recorded(&user)? {
        let artifact = Box::pin(crate::recorded_reads::artifact(
            &state.db,
            &user,
            id,
            None,
            state.config.security.encryption_key.as_deref(),
        ))
        .await
        .map_err(|error| {
            crate::artifact_reads::mask_detail_denial(
                error,
                format!("Artifact with ID {id} not found"),
            )
        })?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(ArtifactResponse::from(artifact))),
        ));
    }
    let header = ArtifactRepository::find_metadata_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {id} not found")))?;
    if header.classification == ArtifactClassification::RuntimeLog
        && matches!(
            user.claims.token_type,
            TokenType::Access | TokenType::Sensor
        )
    {
        authorize_runtime_log_metadata(&state, &user, &header)
            .await
            .map_err(|error| {
                crate::artifact_reads::mask_detail_denial(
                    error,
                    format!("Artifact with ID {id} not found"),
                )
            })?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(ArtifactResponse::runtime_log_header(
                header,
            ))),
        ));
    }
    let artifact = ArtifactRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    authorize_artifact_action(&state, &user, Action::Read, &artifact)
        .await
        .map_err(|error| {
            crate::artifact_reads::mask_detail_denial(
                error,
                format!("Artifact with ID {} not found", id),
            )
        })?;

    Ok((
        StatusCode::OK,
        Json(ApiResponse::new(ArtifactResponse::from(artifact))),
    ))
}

/// Get a single artifact by ref
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/ref/{ref}",
    tag = "artifacts",
    params(("ref" = String, Path, description = "Artifact reference")),
    responses(
        (status = 200, description = "Artifact details", body = inline(ApiResponse<ArtifactResponse>)),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_artifact_by_ref(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(artifact_ref): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let header = ArtifactRepository::find_metadata_by_ref(&state.db, &artifact_ref)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact '{}' not found", artifact_ref)))?;

    if crate::recorded_consumers::is_recorded(&user)? {
        let artifact = Box::pin(crate::recorded_reads::artifact(
            &state.db,
            &user,
            header.id,
            Some(&artifact_ref),
            state.config.security.encryption_key.as_deref(),
        ))
        .await
        .map_err(|error| {
            crate::artifact_reads::mask_detail_denial(
                error,
                format!("Artifact '{artifact_ref}' not found"),
            )
        })?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(ArtifactResponse::from(artifact))),
        ));
    }

    if header.classification == ArtifactClassification::RuntimeLog
        && matches!(
            user.claims.token_type,
            TokenType::Access | TokenType::Sensor
        )
    {
        authorize_runtime_log_metadata(&state, &user, &header)
            .await
            .map_err(|error| {
                crate::artifact_reads::mask_detail_denial(
                    error,
                    format!("Artifact '{artifact_ref}' not found"),
                )
            })?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(ArtifactResponse::runtime_log_header(
                header,
            ))),
        ));
    }
    let artifact = ArtifactRepository::find_by_id(&state.db, header.id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact '{artifact_ref}' not found")))?;
    authorize_artifact_action(&state, &user, Action::Read, &artifact)
        .await
        .map_err(|error| {
            crate::artifact_reads::mask_detail_denial(
                error,
                format!("Artifact '{}' not found", artifact_ref),
            )
        })?;

    Ok((
        StatusCode::OK,
        Json(ApiResponse::new(ArtifactResponse::from(artifact))),
    ))
}

/// Create a new artifact
#[utoipa::path(
    post,
    path = "/api/v1/artifacts",
    tag = "artifacts",
    request_body = CreateArtifactRequest,
    responses(
        (status = 201, description = "Artifact created", body = inline(ApiResponse<ArtifactResponse>)),
        (status = 400, description = "Validation error"),
        (status = 409, description = "Artifact with same ref already exists"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_artifact(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Json(request): Json<CreateArtifactRequest>,
) -> ApiResult<impl IntoResponse> {
    validate_artifact_ref_request(&request.r#ref)?;
    let classification = classify_artifact(&request.r#ref, request.r#type);
    if request.data.is_some()
        && is_file_backed_type(request.r#type)
        && crate::recorded_consumers::is_recorded(&user)?
    {
        return Err(ApiError::BadRequest(
            "Recorded file bodies must use the file upload endpoints, not inline artifact data"
                .into(),
        ));
    }
    let visibility = request
        .visibility
        .unwrap_or_else(|| default_visibility_for_artifact(request.r#type, classification));
    validate_runtime_log_visibility(classification, visibility)?;
    // Defaults are descriptive, not authority. Resolve them before reserving
    // the effect connection so small pools cannot deadlock on a second acquire.
    let (retention_policy, retention_limit) = resolve_artifact_retention(
        &state,
        &user,
        ArtifactRetentionDefaults {
            artifact_ref: &request.r#ref,
            scope: request.scope,
            owner: &request.owner,
            execution: None,
            requested_policy: request.retention_policy,
            requested_limit: request.retention_limit,
            fallback_limit: 5,
        },
    )
    .await?;
    let mut recorded_tx = crate::recorded_consumers::artifact_create(
        &state.db,
        &user,
        &request.r#ref,
        request.scope,
        &request.owner,
        visibility,
    )
    .await?;

    // Check for duplicate ref
    let existing = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::find_by_ref(&mut **tx, &request.r#ref).await?,
        None => ArtifactRepository::find_by_ref(&state.db, &request.r#ref).await?,
    };
    if existing.is_some() {
        return Err(ApiError::Conflict(format!(
            "Artifact with ref '{}' already exists",
            request.r#ref
        )));
    }

    if recorded_tx.is_none() {
        authorize_artifact_create(
            &state,
            &user,
            &request.r#ref,
            request.scope,
            &request.owner,
            visibility,
        )
        .await?;
    }

    let input = CreateArtifactInput {
        r#ref: request.r#ref,
        scope: request.scope,
        owner: request.owner,
        r#type: request.r#type,
        visibility,
        classification,
        retention_policy,
        retention_limit,
        name: request.name,
        description: request.description,
        content_type: request.content_type,
        data: request.data,
    };

    let artifact = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::create(&mut **tx, input).await?,
        None => ArtifactRepository::create(&state.db, input).await?,
    };
    if let Some(tx) = recorded_tx {
        tx.commit().await?;
    }

    emit_artifact_audit(
        &state,
        &user,
        event_type::artifact::CREATED,
        AuditOutcome::Success,
        &artifact,
        serde_json::json!({
            "type": artifact.r#type,
            "scope": artifact.scope,
            "owner": artifact.owner,
            "visibility": artifact.visibility,
        }),
    );

    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::with_message(
            ArtifactResponse::from(artifact),
            "Artifact created successfully",
        )),
    ))
}

/// Update an existing artifact
#[utoipa::path(
    put,
    path = "/api/v1/artifacts/{id}",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID")),
    request_body = UpdateArtifactRequest,
    responses(
        (status = 200, description = "Artifact updated", body = inline(ApiResponse<ArtifactResponse>)),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn update_artifact(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(request): Json<UpdateArtifactRequest>,
) -> ApiResult<impl IntoResponse> {
    let mut recorded_tx = if request.data.is_none() {
        crate::recorded_files::metadata_mutation(&state.db, &user, id).await?
    } else {
        crate::recorded_consumers::artifact_mutation(&state.db, &user, id, Action::Update).await?
    };
    // Verify artifact exists
    let artifact = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::find_by_id(&mut **tx, id).await?,
        None => ArtifactRepository::find_by_id(&state.db, id).await?,
    }
    .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    if let Some(tx) = recorded_tx.as_mut() {
        if request.data.is_some() && is_file_backed_type(artifact.r#type) {
            return Err(ApiError::BadRequest(
                "Recorded file bodies must use the file upload endpoints".into(),
            ));
        }
        let scope = request.scope.unwrap_or(artifact.scope);
        let owner = request.owner.as_deref().unwrap_or(&artifact.owner);
        if scope != artifact.scope || owner != artifact.owner {
            let (connection, authority) = tx.authorized_parts();
            let authority = authority
                .ok_or_else(|| ApiError::Forbidden("Recorded authority unavailable".into()))?;
            crate::recorded_consumers::authorize_artifact_owner(
                connection,
                authority,
                &artifact.r#ref,
                scope,
                owner,
                request.visibility.unwrap_or(artifact.visibility),
            )
            .await?;
        }
    } else {
        authorize_artifact_action(&state, &user, Action::Update, &artifact).await?;
    }
    if let Some(visibility) = request.visibility {
        validate_runtime_log_visibility(artifact.classification, visibility)?;
    }

    let data_changed = request.data.is_some();
    let input = UpdateArtifactInput {
        r#ref: None, // Ref is immutable after creation
        scope: request.scope,
        owner: request.owner,
        r#type: request.r#type,
        visibility: request.visibility,
        classification: None,
        retention_policy: request.retention_policy,
        retention_limit: request.retention_limit,
        name: request.name.map(|patch| match patch {
            ArtifactStringPatch::Set(value) => Patch::Set(value),
            ArtifactStringPatch::Clear => Patch::Clear,
        }),
        description: request.description.map(|patch| match patch {
            ArtifactStringPatch::Set(value) => Patch::Set(value),
            ArtifactStringPatch::Clear => Patch::Clear,
        }),
        content_type: request.content_type.map(|patch| match patch {
            ArtifactStringPatch::Set(value) => Patch::Set(value),
            ArtifactStringPatch::Clear => Patch::Clear,
        }),
        size_bytes: None, // Managed by version creation trigger
        data: request.data.map(|patch| match patch {
            ArtifactJsonPatch::Set(value) => Patch::Set(value),
            ArtifactJsonPatch::Clear => Patch::Clear,
        }),
    };

    let updated = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::update(&mut **tx, id, input).await?,
        None => ArtifactRepository::update(&state.db, id, input).await?,
    };
    if let Some(tx) = recorded_tx {
        tx.commit().await?;
    }

    emit_artifact_audit(
        &state,
        &user,
        event_type::artifact::UPDATED,
        AuditOutcome::Success,
        &updated,
        serde_json::json!({
            "type": updated.r#type,
            "scope": updated.scope,
            "owner": updated.owner,
            "visibility": updated.visibility,
            "data_changed": data_changed,
        }),
    );

    Ok((
        StatusCode::OK,
        Json(ApiResponse::with_message(
            ArtifactResponse::mutation(updated),
            "Artifact updated successfully",
        )),
    ))
}

/// Delete an artifact (cascades to all versions, including disk files)
#[utoipa::path(
    delete,
    path = "/api/v1/artifacts/{id}",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID")),
    responses(
        (status = 200, description = "Artifact deleted", body = SuccessResponse),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_artifact(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    let mut recorded_tx =
        crate::recorded_consumers::artifact_mutation(&state.db, &user, id, Action::Delete).await?;
    let mut ordinary_tx = if recorded_tx.is_none() {
        let mut tx = state.db.begin().await?;
        attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(&mut tx).await?;
        Some(tx)
    } else {
        None
    };
    let artifact = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::find_by_id(&mut **tx, id).await?,
        None => {
            ArtifactRepository::find_by_id(
                &mut **ordinary_tx.as_mut().expect("ordinary cleanup"),
                id,
            )
            .await?
        }
    }
    .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    if recorded_tx.is_none() {
        authorize_artifact_action(&state, &user, Action::Delete, &artifact).await?;
    }

    // Delete each body before cascading metadata so provider failures remain retryable.
    let file_versions = match recorded_tx.as_mut() {
        Some(tx) => {
            ArtifactVersionRepository::find_file_versions_by_artifact(&mut **tx, id).await?
        }
        None => {
            ArtifactVersionRepository::find_file_versions_by_artifact(
                &mut **ordinary_tx.as_mut().expect("ordinary cleanup"),
                id,
            )
            .await?
        }
    };
    {
        let conn = match recorded_tx.as_mut() {
            Some(tx) => &mut **tx,
            None => &mut **ordinary_tx.as_mut().expect("ordinary cleanup"),
        };
        let versions = ArtifactVersionRepository::bounded_summaries(&mut *conn, id).await?;
        if versions.len() > 256 {
            return Err(ApiError::Conflict(
                "Artifact cleanup exceeds bounded evidence closure".into(),
            ));
        }
        let ids = versions.iter().map(|v| v.id).collect::<Vec<_>>();
        let allowed=attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::request_cleanup(conn,&ids).await?;
        if allowed.len() != ids.len() {
            return Err(ApiError::Conflict(
                "Artifact versions retain external dependent files".into(),
            ));
        }
        if !attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::artifact_eligible(conn,id).await? {
            return Err(ApiError::Conflict("Artifact evidence retains external dependent files".into()));
        }
    }
    for version in &file_versions {
        delete_version_body(&state, version).await?;
    }

    let deleted = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::delete(&mut **tx, id).await?,
        None => {
            ArtifactRepository::delete(&mut **ordinary_tx.as_mut().expect("ordinary cleanup"), id)
                .await?
        }
    };
    if !deleted {
        return Err(ApiError::NotFound(format!(
            "Artifact with ID {} not found",
            id
        )));
    }
    if let Some(tx) = recorded_tx {
        tx.commit().await?;
    }
    if let Some(tx) = ordinary_tx {
        tx.commit().await?;
    }

    emit_artifact_audit(
        &state,
        &user,
        event_type::artifact::DELETED,
        AuditOutcome::Success,
        &artifact,
        serde_json::json!({
            "type": artifact.r#type,
            "scope": artifact.scope,
            "owner": artifact.owner,
            "visibility": artifact.visibility,
            "file_versions_deleted": file_versions.len(),
        }),
    );

    Ok((
        StatusCode::OK,
        Json(SuccessResponse::new("Artifact deleted successfully")),
    ))
}

// ============================================================================
// Artifacts by Execution
// ============================================================================

/// List metadata and the highest exact-execution version for each artifact.
#[utoipa::path(
    get,
    path = "/api/v1/executions/{execution_id}/artifacts",
    tag = "artifacts",
    params(("execution_id" = i64, Path, description = "Execution ID"), ExecutionArtifactQueryParams),
    responses(
        (status = 200, description = "Execution-selected metadata cursor page", body = ArtifactCursorPage<ArtifactSummary>),
        (status = 400, description = "Invalid pagination"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_artifacts_by_execution(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(execution_id): Path<i64>,
    Query(query): Query<ExecutionArtifactQueryParams>,
) -> ApiResult<impl IntoResponse> {
    require_identity_artifact_credential(&user)?;
    query.validate().map_err(ApiError::BadRequest)?;
    let filters = ArtifactSearchFilters {
        r#type: query.r#type,
        execution: Some(execution_id),
        limit: query.per_page,
        offset: 0,
        ..Default::default()
    };
    let result = crate::artifact_reads::ArtifactReads::new(&state, &user)
        .await?
        .execution_summaries(&filters, query.cursor.as_deref())
        .await?;
    Ok((StatusCode::OK, Json(result)))
}

// ============================================================================
// Progress Artifacts
// ============================================================================

/// Append an entry to a progress-type artifact's data array.
///
/// The entry is atomically appended to `artifact.data` (initialized as `[]` if null).
/// This is the primary mechanism for actions to stream progress updates.
#[utoipa::path(
    post,
    path = "/api/v1/artifacts/{id}/progress",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID (must be progress type)")),
    request_body = AppendProgressRequest,
    responses(
        (status = 200, description = "Entry appended", body = inline(ApiResponse<ArtifactResponse>)),
        (status = 400, description = "Artifact is not a progress type"),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn append_progress(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(request): Json<AppendProgressRequest>,
) -> ApiResult<impl IntoResponse> {
    let updated = if user.claims.token_type == TokenType::Sensor {
        append_sensor_progress(&state, &user, id, &request.entry).await?
    } else {
        let mut recorded_tx =
            crate::recorded_consumers::artifact_mutation(&state.db, &user, id, Action::Update)
                .await?;
        let artifact = match recorded_tx.as_mut() {
            Some(tx) => ArtifactRepository::find_by_id(&mut **tx, id).await?,
            None => ArtifactRepository::find_by_id(&state.db, id).await?,
        }
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {id} not found")))?;

        if recorded_tx.is_none() {
            authorize_artifact_action(&state, &user, Action::Update, &artifact).await?;
        }
        require_progress_artifact(&artifact)?;

        match recorded_tx {
            Some(mut tx) => {
                let updated =
                    ArtifactRepository::append_progress(&mut *tx, id, &request.entry).await?;
                tx.commit().await?;
                updated
            }
            None => ArtifactRepository::append_progress(&state.db, id, &request.entry).await?,
        }
    };

    Ok((
        StatusCode::OK,
        Json(ApiResponse::with_message(
            ArtifactResponse::mutation(updated),
            "Progress entry appended",
        )),
    ))
}

async fn append_sensor_progress(
    state: &AppState,
    user: &AuthenticatedUser,
    id: i64,
    entry: &serde_json::Value,
) -> ApiResult<attune_common::models::artifact::Artifact> {
    use attune_common::repositories::sensor_workload::SensorWorkloadRepository;

    let mut tx = state.db.begin().await?;
    let fence = retain_sensor_file_workload(&mut tx, user).await?;
    let artifact = ArtifactRepository::find_by_id_for_update(&mut tx, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {id} not found")))?;
    authorize_sensor_artifact_owner(user, artifact.scope, &artifact.owner)?;
    if artifact.classification != ArtifactClassification::General {
        return Err(ApiError::Forbidden(
            "Sensor progress updates require a general artifact".into(),
        ));
    }
    require_progress_artifact(&artifact)?;
    let updated = ArtifactRepository::append_progress(&mut *tx, id, entry).await?;
    let deadline = tokio::time::Instant::from_std(
        SensorWorkloadRepository::retained_freshness_deadline(&mut tx, fence).await?,
    );
    let expired = || {
        deadline <= tokio::time::Instant::now() || user.claims.exp <= chrono::Utc::now().timestamp()
    };
    if expired() {
        return Err(ApiError::Forbidden(
            "Sensor progress authority expired".into(),
        ));
    }
    tx.commit().await?;
    if expired() {
        return Err(ApiError::Forbidden(
            "Sensor progress authority expired after the entry was committed".into(),
        ));
    }
    Ok(updated)
}

fn require_progress_artifact(
    artifact: &attune_common::models::artifact::Artifact,
) -> ApiResult<()> {
    if artifact.r#type != ArtifactType::Progress {
        return Err(ApiError::BadRequest(format!(
            "Artifact '{}' is type {:?}, not progress. Use version endpoints for file artifacts.",
            artifact.r#ref, artifact.r#type
        )));
    }
    Ok(())
}

/// Set the full data payload on an artifact (replaces existing data).
///
/// Useful for resetting progress, updating metadata, or setting structured content.
#[utoipa::path(
    put,
    path = "/api/v1/artifacts/{id}/data",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID")),
    request_body = SetDataRequest,
    responses(
        (status = 200, description = "Data set", body = inline(ApiResponse<ArtifactResponse>)),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn set_artifact_data(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(request): Json<SetDataRequest>,
) -> ApiResult<impl IntoResponse> {
    let mut recorded_tx =
        crate::recorded_consumers::artifact_mutation(&state.db, &user, id, Action::Update).await?;
    // Verify exists
    let artifact = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::find_by_id(&mut **tx, id).await?,
        None => ArtifactRepository::find_by_id(&state.db, id).await?,
    }
    .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    if recorded_tx.is_none() {
        authorize_artifact_action(&state, &user, Action::Update, &artifact).await?;
    }

    if recorded_tx.is_some() && is_file_backed_type(artifact.r#type) {
        return Err(ApiError::BadRequest(
            "Recorded file bodies must use the file upload endpoints".into(),
        ));
    }

    let updated = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::set_data(&mut **tx, id, &request.data).await?,
        None => ArtifactRepository::set_data(&state.db, id, &request.data).await?,
    };
    if let Some(tx) = recorded_tx {
        tx.commit().await?;
    }

    Ok((
        StatusCode::OK,
        Json(ApiResponse::with_message(
            ArtifactResponse::mutation(updated),
            "Artifact data updated",
        )),
    ))
}

// ============================================================================
// Version Management
// ============================================================================

/// List a visibility-filtered page of versions without binary/JSON content.
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/{id}/versions",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID"), ArtifactPageParams),
    responses(
        (status = 200, description = "Visible version metadata cursor page", body = ArtifactCursorPage<ArtifactVersionSummary>),
        (status = 400, description = "Invalid pagination"),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn list_versions(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(query): Query<ArtifactPageParams>,
) -> ApiResult<impl IntoResponse> {
    require_identity_artifact_credential(&user)?;
    query.validate().map_err(ApiError::BadRequest)?;
    // Invalid browse state is a request error even when the target is absent;
    // reject it before database selection, just like invalid page sizes.
    if query.cursor.is_some() {
        crate::artifact_cursor::Cursor::versions(
            query.cursor.as_deref(),
            id,
            Some(state.jwt_config.secret.as_str()),
        )?;
    }
    // Verify artifact exists
    let artifact = ArtifactRepository::find_metadata_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    let versions = crate::artifact_reads::ArtifactReads::new(&state, &user)
        .await?
        .version_summaries(&artifact, query.per_page, query.cursor.as_deref())
        .await
        .map_err(|error| {
            crate::artifact_reads::mask_detail_denial(
                error,
                format!("Artifact with ID {} not found", id),
            )
        })?;
    Ok((StatusCode::OK, Json(versions)))
}

/// Get a specific version's metadata and JSON content (no binary)
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/{id}/versions/{version}",
    tag = "artifacts",
    params(
        ArtifactContentSelector,
        ("id" = i64, Path, description = "Artifact ID"),
        ("version" = i64, Path, description = "Version number"),
    ),
    responses(
        (status = 200, description = "Version details", body = inline(ApiResponse<ArtifactVersionResponse>)),
        (status = 404, description = "Artifact or version not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_version(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((id, version)): Path<(i64, i64)>,
    Query(selector): Query<ArtifactContentSelector>,
) -> ApiResult<impl IntoResponse> {
    if crate::recorded_consumers::is_recorded(&user)? {
        let (artifact, selected, _) = crate::recorded_reads::version_with_id(
            &state.db,
            &user,
            id,
            Some(version),
            selector.version_id,
            state.config.security.encryption_key.as_deref(),
        )
        .await?;
        ensure_selected_version_id(&selector, &selected)?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(ArtifactVersionResponse::projection(
                selected,
                is_file_backed_type(artifact.r#type),
            ))),
        ));
    }
    // Verify artifact exists
    let artifact = ArtifactRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    let ver = match artifact_read_context_for_user(&state, &user).await? {
        Some(read_ctx) => {
            ArtifactVersionRepository::find_readable_by_version(&state.db, id, version, &read_ctx)
                .await?
        }
        None => ArtifactVersionRepository::find_by_version(&state.db, id, version).await?,
    }
    .ok_or_else(|| {
        ApiError::NotFound(format!("Version {} not found for artifact {}", version, id))
    })?;

    ensure_selected_version_id(&selector, &ver)?;
    authorize_selected_artifact_version(&state, &user, &artifact, &ver).await?;

    Ok((
        StatusCode::OK,
        Json(ApiResponse::new(ArtifactVersionResponse::projection(
            ver,
            is_file_backed_type(artifact.r#type),
        ))),
    ))
}

/// Get the latest version's metadata and JSON content
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/{id}/versions/latest",
    tag = "artifacts",
    params(ArtifactContentSelector, ("id" = i64, Path, description = "Artifact ID")),
    responses(
        (status = 200, description = "Latest version", body = inline(ApiResponse<ArtifactVersionResponse>)),
        (status = 404, description = "Artifact not found or no versions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_latest_version(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(selector): Query<ArtifactContentSelector>,
) -> ApiResult<impl IntoResponse> {
    if crate::recorded_consumers::is_recorded(&user)? {
        let (artifact, selected, _) = crate::recorded_reads::version_with_id(
            &state.db,
            &user,
            id,
            None,
            selector.version_id,
            state.config.security.encryption_key.as_deref(),
        )
        .await?;
        ensure_selected_version_id(&selector, &selected)?;
        return Ok((
            StatusCode::OK,
            Json(ApiResponse::new(ArtifactVersionResponse::projection(
                selected,
                is_file_backed_type(artifact.r#type),
            ))),
        ));
    }
    let artifact = ArtifactRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    let ver = match artifact_read_context_for_user(&state, &user).await? {
        Some(read_ctx) => {
            ArtifactVersionRepository::find_latest_readable(&state.db, id, &read_ctx).await?
        }
        None => ArtifactVersionRepository::find_latest(&state.db, id).await?,
    }
    .ok_or_else(|| ApiError::NotFound(format!("No readable versions found for artifact {}", id)))?;

    ensure_selected_version_id(&selector, &ver)?;
    authorize_selected_artifact_version(&state, &user, &artifact, &ver).await?;

    Ok((
        StatusCode::OK,
        Json(ApiResponse::new(ArtifactVersionResponse::projection(
            ver,
            is_file_backed_type(artifact.r#type),
        ))),
    ))
}

/// Create a new version with JSON content
#[utoipa::path(
    post,
    path = "/api/v1/artifacts/{id}/versions",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID")),
    request_body = CreateVersionJsonRequest,
    responses(
        (status = 201, description = "Version created", body = inline(ApiResponse<ArtifactVersionResponse>)),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_version_json(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(request): Json<CreateVersionJsonRequest>,
) -> ApiResult<impl IntoResponse> {
    let mut recorded_tx =
        crate::recorded_consumers::artifact_mutation(&state.db, &user, id, Action::Update).await?;
    let artifact = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::find_by_id(&mut **tx, id).await?,
        None => ArtifactRepository::find_by_id(&state.db, id).await?,
    }
    .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    if recorded_tx.is_none() {
        authorize_artifact_action(&state, &user, Action::Update, &artifact).await?;
    }
    if recorded_tx.is_some() && is_file_backed_type(artifact.r#type) {
        return Err(ApiError::BadRequest(
            "Recorded file bodies must use the file upload endpoints".into(),
        ));
    }
    let execution = crate::recorded_files::execution_attribution(&user, request.execution)?;

    let input = CreateArtifactVersionInput {
        artifact: id,
        execution,
        content_type: Some(
            request
                .content_type
                .unwrap_or_else(|| "application/json".to_string()),
        ),
        content: None,
        content_json: Some(request.content),
        file_path: None,
        meta: request.meta,
        created_by: request.created_by,
    };

    let version = match recorded_tx.as_mut() {
        Some(tx) => ArtifactVersionRepository::create(&mut **tx, input).await?,
        None => ArtifactVersionRepository::create(&state.db, input).await?,
    };
    if let Some(tx) = recorded_tx {
        tx.commit().await?;
    }

    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::with_message(
            ArtifactVersionResponse::from(version),
            "Version created successfully",
        )),
    ))
}

/// Create a new file-backed version (no file content in request).
///
/// This endpoint allocates a version number and computes a `file_path` on the
/// shared artifact volume. The caller (execution process) is expected to write
/// the file content directly to `$ATTUNE_ARTIFACTS_DIR/{file_path}` after
/// receiving the response. The worker finalizes `size_bytes` after execution.
///
/// Only applicable to file-type artifacts (FileBinary, FileDatatable, FileText, Log).
/// Identity callers use the multipart upload endpoint instead.
#[utoipa::path(
    post,
    path = "/api/v1/artifacts/{id}/versions/file",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID")),
    request_body = CreateFileVersionRequest,
    responses(
        (status = 201, description = "File version allocated", body = inline(ApiResponse<ArtifactVersionResponse>)),
        (status = 400, description = "Artifact cannot use shared-file allocation"),
        (status = 404, description = "Artifact not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn create_version_file(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Json(request): Json<CreateFileVersionRequest>,
) -> ApiResult<impl IntoResponse> {
    crate::recorded_files::validate_file_descriptors(&user, &request.meta, &request.created_by)?;
    let execution = shared_file_execution(&user, request.execution)?;
    if !crate::recorded_consumers::is_recorded(&user)? {
        let artifact = ArtifactRepository::find_by_id(&state.db, id)
            .await?
            .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {id} not found")))?;
        authorize_artifact_action(&state, &user, Action::Update, &artifact).await?;
    }
    let mut tx = state.db.begin().await?;
    let source = crate::recorded_files::authorize_body_mutation(
        &mut tx,
        &user,
        id,
        state.config.security.encryption_key.as_deref(),
    )
    .await?;
    let artifact = ArtifactRepository::find_by_id(&mut *tx, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    // Validate this is a file-type artifact
    if !is_file_backed_type(artifact.r#type) {
        return Err(ApiError::BadRequest(format!(
            "Artifact '{}' is type {:?}, which does not support file-backed versions. \
             Use POST /versions for JSON or POST /versions/upload for DB-stored files.",
            artifact.r#ref, artifact.r#type,
        )));
    }

    let content_type = request
        .content_type
        .unwrap_or_else(|| default_content_type_for_artifact(artifact.r#type));
    let version = ArtifactVersionRepository::create_file_backed_with_conn(
        &mut tx,
        id,
        &artifact.r#ref,
        content_type.clone(),
        execution,
        request.meta,
        request.created_by,
    )
    .await?;
    crate::recorded_files::bind_completion(
        &mut tx,
        &user,
        version.id,
        state.config.artifacts.max_upload_size,
        Action::Update,
        source.as_ref(),
    )
    .await?;
    tx.commit().await?;
    if let Some(source) = &source {
        source.ensure_fresh()?;
    }
    let file_path = version.file_path.clone().ok_or_else(|| {
        ApiError::InternalServerError(format!(
            "Allocated file-backed version {} is missing file_path",
            version.id
        ))
    })?;

    VolumeTransport::new(&state.config.artifacts_dir)
        .ensure_parent_dirs(&file_path)
        .await
        .map_err(|error| ApiError::InternalServerError(error.to_string()))?;

    if let Some(source) = &source {
        source.ensure_fresh()?;
    }
    let response = ArtifactVersionResponse::from(version);

    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::with_message(
            response,
            "File version allocated — write content to $ATTUNE_ARTIFACTS_DIR/<file_path>",
        )),
    ))
}

/// Upload a binary file as a new version (multipart/form-data)
///
/// The file is sent as a multipart form field named `file`. Optional fields:
/// - `content_type`: MIME type override (auto-detected from filename if omitted)
/// - `meta`: JSON metadata string
/// - `created_by`: Creator identifier
#[utoipa::path(
    post,
    path = "/api/v1/artifacts/{id}/versions/upload",
    tag = "artifacts",
    params(("id" = i64, Path, description = "Artifact ID")),
    request_body(content = ArtifactVersionUploadForm, content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "File version created", body = inline(ApiResponse<ArtifactVersionResponse>)),
        (status = 400, description = "Missing file field"),
        (status = 404, description = "Artifact not found"),
        (status = 413, description = "File too large"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn upload_version(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    mut multipart: Multipart,
) -> ApiResult<impl IntoResponse> {
    if crate::recorded_consumers::is_recorded(&user)? {
        let mut tx = state.db.begin().await?;
        let source = crate::recorded_files::authorize_mutation(&mut tx, &user, id).await?;
        if let Some(source) = source {
            source.ensure_fresh_on(&mut tx).await?;
        }
        tx.commit().await?;
    }
    let artifact = ArtifactRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    if !crate::recorded_consumers::is_recorded(&user)? {
        authorize_artifact_action(&state, &user, Action::Update, &artifact).await?;
    }

    let mut file_data: Option<tempfile::NamedTempFile> = None;
    let mut content_type: Option<String> = None;
    let mut meta: Option<serde_json::Value> = None;
    let mut created_by: Option<String> = None;
    let mut file_content_type: Option<String> = None;

    // 50 MB limit
    const MAX_FILE_SIZE: usize = 50 * 1024 * 1024;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(format!("Multipart error: {}", e)))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "file" => {
                // Capture content type from the multipart field itself
                file_content_type = field.content_type().map(|s| s.to_string());

                file_data = Some(stage_multipart_file(field, MAX_FILE_SIZE).await?);
            }
            "content_type" => {
                let text = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("Failed to read field: {}", e)))?;
                if !text.is_empty() {
                    content_type = Some(text);
                }
            }
            "meta" => {
                let text = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("Failed to read field: {}", e)))?;
                if !text.is_empty() {
                    meta =
                        Some(serde_json::from_str(&text).map_err(|e| {
                            ApiError::BadRequest(format!("Invalid meta JSON: {}", e))
                        })?);
                }
            }
            "created_by" => {
                let text = field
                    .text()
                    .await
                    .map_err(|e| ApiError::BadRequest(format!("Failed to read field: {}", e)))?;
                if !text.is_empty() {
                    created_by = Some(text);
                }
            }
            _ => {
                // Skip unknown fields
            }
        }
    }

    let file_bytes = file_data.ok_or_else(|| {
        ApiError::BadRequest("Missing required 'file' field in multipart upload".to_string())
    })?;

    // Resolve content type: explicit > multipart header > fallback
    let resolved_ct = content_type
        .or(file_content_type)
        .unwrap_or_else(|| "application/octet-stream".to_string());

    crate::recorded_files::validate_file_descriptors(&user, &meta, &created_by)?;

    let mut tx = state.db.begin().await?;
    let source = crate::recorded_files::authorize_body_mutation(
        &mut tx,
        &user,
        id,
        state.config.security.encryption_key.as_deref(),
    )
    .await?;
    let pending = ArtifactVersionRepository::create_object_pending_with_conn(
        &mut tx,
        id,
        user.execution_id(),
        resolved_ct,
        meta,
        created_by,
    )
    .await?;
    crate::recorded_files::bind_completion(
        &mut tx,
        &user,
        pending.id,
        state.config.artifacts.max_upload_size,
        Action::Update,
        source.as_ref(),
    )
    .await?;
    tx.commit().await?;
    if let Some(source) = &source {
        source.ensure_fresh()?;
    }
    crate::routes::internal_files::publish_file_authorized(
        &state,
        &user,
        &pending,
        file_bytes.path(),
    )
    .await
    .map_err(|(status, message)| match status {
        StatusCode::FORBIDDEN => ApiError::Forbidden(message),
        StatusCode::UNAUTHORIZED => ApiError::Unauthorized(message),
        _ => ApiError::InternalServerError(message),
    })?;
    let version = ArtifactVersionRepository::find_by_id(&state.db, pending.id)
        .await?
        .ok_or_else(|| {
            ApiError::InternalServerError("Uploaded artifact version disappeared".to_string())
        })?;

    if let Some(source) = &source {
        source.ensure_fresh()?;
    }
    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::with_message(
            ArtifactVersionResponse::from(version),
            "File version uploaded successfully",
        )),
    ))
}

/// Download the binary content of a specific version.
///
/// For file-backed versions, reads from the shared artifact volume on disk.
/// For DB-stored versions, reads from the BYTEA/JSON content column.
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/{id}/versions/{version}/download",
    tag = "artifacts",
    params(
        ArtifactContentSelector,
        ("id" = i64, Path, description = "Artifact ID"),
        ("version" = i64, Path, description = "Version number"),
    ),
    responses(
        (status = 409, description = "Ordinary file is unpublished, or an authorized log is finalizing (LOG_FINALIZING) or incomplete (LOG_INCOMPLETE)", body = crate::middleware::error::ErrorResponse),
        (status = 200, description = "Binary file content", content_type = "application/octet-stream"),
        (status = 206, description = "Requested byte range", content_type = "application/octet-stream"),
        (status = 416, description = "Requested range is not satisfiable"),
        (status = 404, description = "Artifact, version, or content not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn download_version(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((id, version)): Path<(i64, i64)>,
    Query(selector): Query<ArtifactContentSelector>,
    request_headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    if crate::recorded_consumers::is_recorded(&user)? {
        return download_recorded_version(
            state,
            user,
            id,
            Some(version),
            selector,
            request_headers,
        )
        .await;
    }
    let artifact = ArtifactRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    // First try without content (cheaper query) to check for file_path
    let ver = match artifact_read_context_for_user(&state, &user).await? {
        Some(read_ctx) => {
            ArtifactVersionRepository::find_readable_by_version(&state.db, id, version, &read_ctx)
                .await?
        }
        None => ArtifactVersionRepository::find_by_version(&state.db, id, version).await?,
    }
    .ok_or_else(|| {
        ApiError::NotFound(format!("Version {} not found for artifact {}", version, id))
    })?;

    ensure_selected_version_id(&selector, &ver)?;
    let (ver, protected) =
        prepare_selected_download(&state, &user, &artifact, ver, &request_headers).await?;
    if let Some(response) = protected {
        return Ok(response);
    }
    if protected_log_marker(&ver) {
        require_published_file(&ver)?;
        return download_human_encrypted_log(state, user, artifact, ver).await;
    }
    // The plaintext/sensor path rejects encrypted markers. Dispatch those to
    // the authenticated decoder first, never to the raw storage fallback.
    authorize_sensor_log_version_content(&state, &user, &artifact, ver.id).await?;
    if let Some(response) =
        pending_sensor_log_response(&state, &artifact, &ver, &request_headers).await?
    {
        return guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await;
    }
    require_published_file(&ver)?;

    if artifact.classification != ArtifactClassification::RuntimeLog
        && user.claims.token_type != TokenType::Sensor
    {
        emit_artifact_audit(
            &state,
            &user,
            event_type::artifact::DOWNLOADED,
            AuditOutcome::Success,
            &artifact,
            serde_json::json!({
                "version": version,
                "file_backed": ver.file_path.is_some(),
                "content_type": ver.content_type.as_deref(),
                "size_bytes": ver.size_bytes,
            }),
        );
    }

    if ver.body_state == Some(ArtifactBodyState::Ready) {
        let response = serve_object_body(&state, &ver, &artifact.r#ref, &request_headers).await?;
        return guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await;
    }
    if matches!(
        ver.body_state,
        Some(ArtifactBodyState::Deleting | ArtifactBodyState::CleanupClaimed)
    ) {
        return Err(ApiError::NotFound(format!(
            "Version {} not found for artifact {}",
            version, id
        )));
    }

    // Unmigrated file-backed versions still read from disk.
    if let Some(ref file_path) = ver.file_path {
        let response = serve_file_from_disk(
            &state.config.artifacts_dir,
            file_path,
            &artifact.r#ref,
            version,
            ver.content_type.as_deref(),
            &request_headers,
        )
        .await?;
        return guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await;
    }

    // DB-stored version: need to fetch with content
    let ver = ArtifactVersionRepository::find_by_id_with_content(&state.db, ver.id)
        .await?
        .ok_or_else(|| {
            ApiError::NotFound(format!("Version {} not found for artifact {}", version, id))
        })?;

    let response = serve_db_content(&artifact.r#ref, version, &ver, &request_headers)?;
    guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await
}

/// Download the latest version's content
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/{id}/download",
    tag = "artifacts",
    params(ArtifactContentSelector, ("id" = i64, Path, description = "Artifact ID")),
    responses(
        (status = 409, description = "Ordinary file is unpublished, or an authorized log is finalizing (LOG_FINALIZING) or incomplete (LOG_INCOMPLETE)", body = crate::middleware::error::ErrorResponse),
        (status = 200, description = "Binary file content of latest version", content_type = "application/octet-stream"),
        (status = 206, description = "Requested byte range", content_type = "application/octet-stream"),
        (status = 416, description = "Requested range is not satisfiable"),
        (status = 404, description = "Artifact not found or no versions"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn download_latest(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(selector): Query<ArtifactContentSelector>,
    request_headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    if crate::recorded_consumers::is_recorded(&user)? {
        return download_recorded_version(state, user, id, None, selector, request_headers).await;
    }
    let artifact = ArtifactRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    let read_ctx = artifact_read_context_for_user(&state, &user).await?;
    // First try without content (cheaper query) to check for file_path.
    // Sensor log artifacts may exist before a stream has emitted any bytes
    // (especially stderr), so no-version logs are served as empty text instead
    // of a broken download.
    let latest = match &read_ctx {
        Some(ctx) => ArtifactVersionRepository::find_latest_readable(&state.db, id, ctx).await?,
        None => ArtifactVersionRepository::find_latest(&state.db, id).await?,
    };
    let Some(ver) = latest else {
        if selector.version_id.is_some() {
            return Err(ApiError::NotFound("Artifact version not found".into()));
        }
        // Even an empty log response requires the retained content gate.
        authorize_artifact_action(&state, &user, Action::Read, &artifact).await?;
        if read_ctx.is_some()
            && ArtifactVersionRepository::find_latest(&state.db, id)
                .await?
                .is_some()
        {
            return Err(ApiError::NotFound(format!(
                "No readable versions found for artifact {}",
                id
            )));
        }
        if sensor_log_artifact_parts(&artifact.r#ref).is_some() {
            return serve_empty_sensor_log(&artifact.r#ref, &request_headers);
        }
        return Err(ApiError::NotFound(format!(
            "No versions found for artifact {}",
            id
        )));
    };

    ensure_selected_version_id(&selector, &ver)?;
    let (ver, protected) =
        prepare_selected_download(&state, &user, &artifact, ver, &request_headers).await?;
    if let Some(response) = protected {
        return Ok(response);
    }
    let version = ver.version;
    if protected_log_marker(&ver) {
        require_published_file(&ver)?;
        return download_human_encrypted_log(state, user, artifact, ver).await;
    }
    authorize_sensor_log_version_content(&state, &user, &artifact, ver.id).await?;
    if let Some(response) =
        pending_sensor_log_response(&state, &artifact, &ver, &request_headers).await?
    {
        return guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await;
    }
    require_published_file(&ver)?;

    if artifact.classification != ArtifactClassification::RuntimeLog
        && user.claims.token_type != TokenType::Sensor
    {
        emit_artifact_audit(
            &state,
            &user,
            event_type::artifact::DOWNLOADED,
            AuditOutcome::Success,
            &artifact,
            serde_json::json!({
                "version": version,
                "file_backed": ver.file_path.is_some(),
                "content_type": ver.content_type.as_deref(),
                "size_bytes": ver.size_bytes,
            }),
        );
    }

    if ver.body_state == Some(ArtifactBodyState::Ready) {
        let response = serve_object_body(&state, &ver, &artifact.r#ref, &request_headers).await?;
        return guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await;
    }
    if matches!(
        ver.body_state,
        Some(ArtifactBodyState::Deleting | ArtifactBodyState::CleanupClaimed)
    ) {
        return Err(ApiError::NotFound(format!(
            "No versions found for artifact {}",
            id
        )));
    }

    // Unmigrated file-backed versions still read from disk.
    if let Some(ref file_path) = ver.file_path {
        if sensor_log_artifact_parts(&artifact.r#ref).is_some() {
            match serve_file_from_disk(
                &state.config.artifacts_dir,
                file_path,
                &artifact.r#ref,
                version,
                ver.content_type.as_deref(),
                &request_headers,
            )
            .await
            {
                Ok(response) => {
                    return guard_selected_artifact_download(
                        &state, &user, &artifact, &ver, response,
                    )
                    .await
                }
                Err(ApiError::NotFound(_)) => {
                    return serve_empty_sensor_log(&artifact.r#ref, &request_headers)
                }
                Err(ApiError::Forbidden(_)) => {
                    return serve_empty_sensor_log(&artifact.r#ref, &request_headers)
                }
                Err(err) => return Err(err),
            }
        }

        let response = serve_file_from_disk(
            &state.config.artifacts_dir,
            file_path,
            &artifact.r#ref,
            version,
            ver.content_type.as_deref(),
            &request_headers,
        )
        .await?;
        return guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await;
    }

    // DB-stored version: need to fetch with content
    let ver = ArtifactVersionRepository::find_by_id_with_content(&state.db, ver.id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("No versions found for artifact {}", id)))?;

    let response = serve_db_content(&artifact.r#ref, ver.version, &ver, &request_headers)?;
    guard_selected_artifact_download(&state, &user, &artifact, &ver, response).await
}

fn verified_body_sse(response: axum::response::Response) -> axum::response::Response {
    let stream = futures::stream::unfold(
        Some((
            response.into_body().into_data_stream(),
            true,
            Vec::new(),
            None::<Event>,
        )),
        |state| async move {
            let (mut body, first, mut pending, terminal) = state?;
            let next = if let Some(terminal) = terminal {
                (terminal, None)
            } else {
                let terminal = match body.try_next().await {
                    Ok(Some(bytes)) if bytes.is_empty() => {
                        return Some((
                            Ok::<_, std::convert::Infallible>(
                                Event::default().comment("authorized-wait"),
                            ),
                            Some((body, first, pending, None)),
                        ));
                    }
                    Ok(Some(bytes)) => {
                        pending.extend_from_slice(&bytes);
                        let incomplete = pending.utf8_chunks().last().map_or(0, |chunk| {
                            let invalid = chunk.invalid();
                            if std::str::from_utf8(invalid)
                                .is_err_and(|error| error.error_len().is_none())
                            {
                                invalid.len()
                            } else {
                                0
                            }
                        });
                        let mut end = pending.len() - incomplete;
                        if end == pending.len() && pending.last() == Some(&b'\r') {
                            end -= 1;
                        }
                        let event = if end == 0 {
                            Event::default().comment("authorized-wait")
                        } else {
                            Event::default()
                                .event(if first { "content" } else { "append" })
                                .data(
                                    String::from_utf8_lossy(&pending[..end]).replace("\r\n", "\n"),
                                )
                        };
                        pending.drain(..end);
                        return Some((Ok(event), Some((body, first && end == 0, pending, None))));
                    }
                    Ok(None) => Event::default().event("done").data("{}"),
                    Err(_) => {
                        return Some((
                            Ok(Event::default()
                                .event("error")
                                .data("Artifact delivery is unavailable or incomplete")),
                            None,
                        ));
                    }
                };
                if pending.is_empty() {
                    (terminal, None)
                } else {
                    (
                        Event::default()
                            .event(if first { "content" } else { "append" })
                            .data(String::from_utf8_lossy(&pending).replace("\r\n", "\n")),
                        Some((body, false, Vec::new(), Some(terminal))),
                    )
                }
            };
            Some((Ok(next.0), next.1))
        },
    );
    let mut response = Sse::new(stream).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

pub(crate) fn authorize_selected_artifact_version<'a>(
    state: &'a Arc<AppState>,
    user: &'a AuthenticatedUser,
    artifact: &'a attune_common::models::artifact::Artifact,
    selected: &'a attune_common::models::ArtifactVersion,
) -> futures::future::BoxFuture<'a, ApiResult<()>> {
    // This boundary is shared by the download handlers. Keeping its disclosure
    // branches on the heap prevents their debug poll frames from accumulating
    // on the service runtime's default worker stack.
    Box::pin(async move {
        // Only human Access reads adopt the selected-runtime-log policy. Recorded
        // credentials use their typed handlers; other legacy credentials retain
        // their existing aggregate/sensor-specific disclosure contract.
        let result = if crate::recorded_consumers::is_recorded(user)? {
            Err(ApiError::Forbidden(
                "Recorded content requires its typed reader".into(),
            ))
        } else if user.claims.token_type != TokenType::Access {
            async {
                let guard =
                    authorize_artifact_delivery_with_receipts(state, user, artifact, selected)
                        .await?;
                crate::receipt_disclosure::HumanReceiptGuard::finish_shared(guard)
                    .await?
                    .ensure_fresh()?;
                if user.claims.exp <= chrono::Utc::now().timestamp() {
                    return Err(ApiError::Unauthorized("Artifact credential expired".into()));
                }
                Ok(())
            }
            .await
        } else {
            crate::artifact_reads::ArtifactReads::authorize_selected_version(
                state, user, artifact, selected,
            )
            .await
        };
        result.map_err(|error| {
            crate::artifact_reads::mask_detail_denial(
                error,
                format!("Artifact with ID {} not found", artifact.id),
            )
        })
    })
}

/// Preserve credential dispatch through delivery, not just at initial selection.
/// Legacy execution reads keep their aggregate bound; sensor sources retain the
/// generation/delivery proof rather than borrowing human metadata visibility.
async fn authorize_artifact_delivery_with_receipts(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    artifact: &attune_common::models::Artifact,
    selected: &attune_common::models::ArtifactVersion,
) -> ApiResult<crate::receipt_disclosure::SharedHumanReceiptGuard> {
    use attune_common::repositories::sensor_schema::SensorSchemaRepository;
    let denied = || ApiError::Forbidden("Artifact delivery is unavailable".into());
    if crate::recorded_consumers::is_recorded(user)? || selected.artifact != artifact.id {
        return Err(denied());
    }
    match user.claims.token_type {
        TokenType::Access => {
            return crate::artifact_reads::ArtifactReads::authorize_selected_version_with_receipts(
                state, user, artifact, selected,
            )
            .await;
        }
        TokenType::Execution => {}
        TokenType::Sensor => {
            authorize_sensor_artifact_owner(user, artifact.scope, &artifact.owner)?
        }
        _ => return Err(denied()),
    }
    let log_generation =
        SensorSchemaRepository::find_log_generation(&state.db, selected.id).await?;
    let ordinary_sensor = log_generation.is_none() && user.claims.token_type == TokenType::Sensor;
    let guard = if let Some((binding, _)) = log_generation {
        let sensor_ref = if user.claims.token_type == TokenType::Sensor {
            user.claims.sensor_ref().map_err(|_| denied())?.to_owned()
        } else {
            SensorSchemaRepository::find_by_binding_id(&state.db, binding)
                .await?
                .ok_or_else(denied)?
                .0
                .executable
                .sensor
                .r#ref
        };
        let receipts = crate::secret_disclosure::authorize_sensor_runtime_log_with_receipts(
            state,
            user,
            selected.id,
            &sensor_ref,
        )
        .await?;
        if user.claims.token_type == TokenType::Sensor {
            receipts
        } else {
            crate::artifact_reads::ArtifactReads::authorize_detail_with_prepared_receipts(
                state, user, artifact, receipts,
            )
            .await?
        }
    } else {
        if sensor_log_artifact_parts(&artifact.r#ref).is_some()
            || (artifact.scope == OwnerType::Sensor
                && artifact.classification == ArtifactClassification::RuntimeLog)
        {
            return Err(denied());
        }
        if user.claims.token_type == TokenType::Execution {
            crate::artifact_reads::ArtifactReads::authorize_detail_with_receipts(
                state, user, artifact,
            )
            .await?
        } else {
            authorize_artifact_action(state, user, Action::Read, artifact).await?;
            crate::receipt_disclosure::HumanReceiptGuard::for_rows(state, user, &[])
                .await?
                .shared()
        }
    };
    let mut held = guard.lock().await;
    if ordinary_sensor {
        let fence = user.sensor_workload_fence().map_err(|_| denied())?;
        held.retain_sensor_workload(fence).await?;
        let parent =
            ArtifactRepository::find_metadata_by_id_for_share(held.connection(), artifact.id)
                .await?
                .ok_or_else(denied)?;
        if parent.r#ref != artifact.r#ref
            || parent.scope != artifact.scope
            || parent.owner != artifact.owner
            || parent.r#type != artifact.r#type
            || parent.classification != artifact.classification
        {
            return Err(denied());
        }
    }
    let pinned = ArtifactVersionRepository::find_pinned_for_share(held.connection(), selected.id)
        .await?
        .ok_or_else(denied)?;
    if pinned.artifact != selected.artifact
        || pinned.version != selected.version
        || pinned.execution != selected.execution
        || pinned.file_path != selected.file_path
        || pinned.object_key != selected.object_key
        || pinned.provider_version != selected.provider_version
        || (selected.body_state == Some(ArtifactBodyState::Ready)
            && (pinned.body_state != selected.body_state
                || pinned.sha256 != selected.sha256
                || pinned.size_bytes != selected.size_bytes))
    {
        return Err(denied());
    }
    held.ensure_sensor_workload_fresh()?;
    drop(held);
    Ok(guard)
}

fn ensure_selected_version_id(
    selector: &ArtifactContentSelector,
    selected: &attune_common::models::ArtifactVersion,
) -> ApiResult<()> {
    if selector
        .version_id
        .is_some_and(|expected| expected != selected.id)
    {
        return Err(ApiError::NotFound("Artifact version not found".into()));
    }
    Ok(())
}

/// A live log pins source identity, not the pending body's completion fields.
/// Refresh only this immutable ID; never reselect latest or a sibling version.
async fn authorize_artifact_stream_frame(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    opened_artifact: &attune_common::models::Artifact,
    opened: &attune_common::models::ArtifactVersion,
    stream_pin: Option<(i64, LogStreamBackend)>,
) -> ApiResult<()> {
    let denied = || ApiError::Forbidden("Artifact stream source changed".into());
    if user.claims.exp <= chrono::Utc::now().timestamp() {
        return Err(denied());
    }
    let artifact = ArtifactRepository::find_by_id(&state.db, opened_artifact.id)
        .await?
        .ok_or_else(denied)?;
    if artifact.r#ref != opened_artifact.r#ref
        || artifact.scope != opened_artifact.scope
        || artifact.owner != opened_artifact.owner
        || artifact.r#type != opened_artifact.r#type
        || artifact.classification != opened_artifact.classification
    {
        return Err(denied());
    }
    let mut seal_race = None;
    for _ in 0..2 {
        let current = ArtifactVersionRepository::find_by_id(&state.db, opened.id)
            .await?
            .ok_or_else(denied)?;
        let stream = LogStreamRepository::find_by_artifact_version(&state.db, opened.id).await?;
        if !same_live_artifact_source(opened, &current, stream_pin, stream.as_ref()) {
            return Err(denied());
        }
        if let Some(error) = seal_race.take() {
            // One pending-to-ready seal may race source preparation. Retry only
            // after that actual transition, and repeat full current authority.
            if current.body_state != Some(ArtifactBodyState::Ready) {
                return Err(error);
            }
        }
        match authorize_selected_artifact_version(state, user, &artifact, &current).await {
            Ok(()) => return Ok(()),
            Err(error @ (ApiError::Forbidden(_) | ApiError::NotFound(_)))
                if current.body_state == Some(ArtifactBodyState::Pending)
                    && stream_pin.is_some() =>
            {
                seal_race = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(seal_race.unwrap_or_else(denied))
}

fn same_live_artifact_source(
    opened: &attune_common::models::ArtifactVersion,
    current: &attune_common::models::ArtifactVersion,
    stream_pin: Option<(i64, LogStreamBackend)>,
    stream: Option<&attune_common::models::log_stream::LogStream>,
) -> bool {
    if current.id != opened.id
        || current.artifact != opened.artifact
        || current.version != opened.version
        || current.execution != opened.execution
        || current.file_path != opened.file_path
        || current.object_key != opened.object_key
        || stream.map(|stream| (stream.id, stream.backend)) != stream_pin
        || protected_log_marker(current)
    {
        return false;
    }
    match (opened.body_state, current.body_state) {
        (Some(ArtifactBodyState::Pending), Some(ArtifactBodyState::Ready)) => {
            stream.is_some_and(|stream| {
                stream.artifact_version == current.id
                    && stream.sealed
                    && stream.sealed_at.is_some()
                    && current.size_bytes == Some(stream.total_bytes)
                    && current.sha256.is_some()
            })
        }
        (Some(ArtifactBodyState::Ready), Some(ArtifactBodyState::Ready)) => {
            current.provider_version == opened.provider_version
                && current.sha256 == opened.sha256
                && current.size_bytes == opened.size_bytes
        }
        (None, None) | (Some(ArtifactBodyState::Pending), Some(ArtifactBodyState::Pending)) => {
            current.provider_version == opened.provider_version
        }
        _ => false,
    }
}

pub(crate) async fn authorize_human_live_log(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    pin: &crate::live_logs::LogPin,
    expected: Option<&attune_common::repositories::runtime_read::RuntimeReadOwner>,
) -> ApiResult<attune_common::repositories::runtime_read::RuntimeReadOwner> {
    use attune_common::repositories::{
        runtime_read::{RuntimeReadOwner, RuntimeReadRepository},
        runtime_target::{RuntimeTarget, RuntimeTargetRepository},
    };
    let denied = || ApiError::Forbidden("Human live log authority is unavailable".into());
    if user.claims.token_type != TokenType::Access
        || chrono::Utc::now().timestamp() >= user.claims.exp
    {
        return Err(denied());
    }
    let identity = user.identity_id().map_err(|_| denied())?;
    let artifact = ArtifactRepository::find_by_id(&state.db, pin.artifact)
        .await?
        .ok_or_else(denied)?;
    if artifact.classification != ArtifactClassification::RuntimeLog {
        return Err(denied());
    }
    // Prepare all receipt sources before target locks. G still evaluates its
    // current human matcher; the same source transaction pins the selected log.
    let selected = ArtifactVersionRepository::find_by_id(&state.db, pin.version)
        .await?
        .ok_or_else(denied)?;
    let receipts =
        match crate::artifact_reads::ArtifactReads::authorize_selected_version_with_receipts(
            state, user, &artifact, &selected,
        )
        .await
        {
            Ok(receipts) => receipts,
            Err(error) => {
                // Sealing a segmented log publishes its provider descriptor. If it
                // raced discovery, reauthorize the now-ready selection once. This
                // repeats all source/IAM/freshness checks; a denial is never a permit.
                if !matches!(error, ApiError::Forbidden(_))
                    || pin.backend != LogStreamBackend::ObjectSegments
                    || selected.body_state != Some(ArtifactBodyState::Pending)
                    || selected.provider_version.is_some()
                {
                    return Err(error);
                }
                let ready = ArtifactVersionRepository::find_by_id(&state.db, pin.version)
                    .await?
                    .ok_or_else(denied)?;
                if ready.body_state != Some(ArtifactBodyState::Ready)
                    || ready.artifact != selected.artifact
                    || ready.version != selected.version
                    || ready.execution != selected.execution
                    || ready.file_path != selected.file_path
                    || ready.object_key != selected.object_key
                    || ready.provider_version.is_none()
                {
                    return Err(error);
                }
                crate::artifact_reads::ArtifactReads::authorize_selected_version_with_receipts(
                    state, user, &artifact, &ready,
                )
                .await?
            }
        };
    let (owner, active) = {
        let mut held = receipts.lock().await;
        let conn = held.connection();
        let target =
            RuntimeTargetRepository::resolve(conn, RuntimeTarget::Artifact(pin.artifact), identity)
                .await?
                .ok_or_else(denied)?;
        let owner = RuntimeReadOwner::of(&target);
        if expected.is_some_and(|expected| expected != &owner) {
            return Err(denied());
        }
        RuntimeReadRepository::validate_log_target(
            conn,
            pin.artifact,
            pin.version,
            pin.execution,
            pin.stream,
        )
        .await?;
        let active = attune_common::repositories::identity::IdentityRepository::find_by_id(
            &mut *conn, identity,
        )
        .await?
        .is_some_and(|identity| !identity.frozen);
        (owner, active)
    };
    if !active || chrono::Utc::now().timestamp() >= user.claims.exp {
        return Err(denied());
    }
    let receipts = crate::receipt_disclosure::HumanReceiptGuard::finish_shared(receipts).await?;
    receipts.ensure_fresh()?;
    if chrono::Utc::now().timestamp() >= user.claims.exp {
        return Err(denied());
    }
    Ok(owner)
}

fn protected_log_marker(
    version: &attune_common::models::artifact_version::ArtifactVersion,
) -> bool {
    version.meta.as_ref().is_some_and(|meta| {
        meta.get("log_encoding").is_some() || meta.get("encrypted_log_manifest").is_some()
    })
}

fn require_published_file(
    version: &attune_common::models::artifact_version::ArtifactVersion,
) -> ApiResult<()> {
    if version.body_state == Some(ArtifactBodyState::Pending)
        && (version.file_path.is_some() || version.object_key.is_some())
    {
        return Err(ApiError::Conflict("Artifact file is not ready".into()));
    }
    Ok(())
}

/// This diagnostic is disclosed only after selected-version content authorization.
async fn require_runtime_log_ready(
    state: &Arc<AppState>,
    artifact: &attune_common::models::Artifact,
    selected: &attune_common::models::ArtifactVersion,
) -> ApiResult<()> {
    if artifact.classification != ArtifactClassification::RuntimeLog || selected.execution.is_none()
    {
        return Ok(());
    }
    match selected.body_state {
        Some(ArtifactBodyState::Ready) | None => return Ok(()),
        Some(ArtifactBodyState::Deleting | ArtifactBodyState::CleanupClaimed) => {
            return Err(ApiError::NotFound("Log is unavailable".into()))
        }
        _ => {}
    }
    let incomplete = ArtifactVersionRepository::log_finalization_incomplete(&state.db, selected.id)
        .await?
        .ok_or_else(|| ApiError::NotFound("Log is unavailable".into()))?;
    state
        .execution_log_streams
        .record_log_unavailable(incomplete);
    tracing::info!(
        artifact_version = selected.id,
        execution_id = selected.execution,
        incomplete,
        pending_age_ms = (chrono::Utc::now() - selected.created)
            .num_milliseconds()
            .max(0),
        "Runtime log delivery is unavailable"
    );
    Err(ApiError::LogUnavailable { incomplete })
}

type LogDownloadAudit = (
    Arc<AppState>,
    AuthenticatedUser,
    attune_common::models::Artifact,
    attune_common::models::ArtifactVersion,
);

/// A download audit records verified EOF, not response construction or a prefix
/// preview that the client cancelled. Guarded readers authorize their final EOF.
fn audit_log_download_eof(
    audit: LogDownloadAudit,
    response: axum::response::Response,
    live_snapshot: bool,
    audit_ranges: bool,
) -> axum::response::Response {
    use futures::TryStreamExt;
    let delivery = match response.status() {
        StatusCode::OK if live_snapshot => "live_snapshot",
        StatusCode::PARTIAL_CONTENT if live_snapshot => "live_snapshot",
        StatusCode::PARTIAL_CONTENT if audit_ranges => "verified_range",
        StatusCode::OK => "verified_eof",
        _ => return response,
    };

    let (mut parts, body) = response.into_parts();
    // HTTP/1 must poll through EOF, even for an empty body. A fixed length lets
    // Hyper stop before the reader's final authorization and this audit run.
    parts.headers.remove(header::CONTENT_LENGTH);
    let stream = futures::stream::try_unfold(
        (body.into_data_stream(), audit, 0_u64),
        move |(mut body, audit, delivered)| async move {
            match body.try_next().await? {
                Some(bytes) => {
                    let delivered = delivered.saturating_add(bytes.len() as u64);
                    Ok(Some((bytes, (body, audit, delivered))))
                }
                None => {
                    let (state, user, artifact, selected) = audit;
                    emit_artifact_audit(
                        &state,
                        &user,
                        event_type::artifact::DOWNLOADED,
                        AuditOutcome::Success,
                        &artifact,
                        serde_json::json!({
                            "version": selected.version,
                            "version_id": selected.id,
                            "delivery": delivery,
                            "bytes_delivered": delivered,
                        }),
                    );
                    Ok::<_, axum::Error>(None)
                }
            }
        },
    );
    axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

fn download_human_encrypted_log(
    state: Arc<AppState>,
    user: AuthenticatedUser,
    artifact: attune_common::models::artifact::Artifact,
    selected: attune_common::models::artifact_version::ArtifactVersion,
) -> futures::future::BoxFuture<'static, ApiResult<axum::response::Response>> {
    Box::pin(async move {
        use attune_common::repositories::{
            runtime_read::RuntimeReadOwner,
            runtime_target::{RuntimeTarget, RuntimeTargetRepository},
        };
        let denied = || ApiError::NotFound("Protected log is unavailable".into());
        if user.claims.token_type != TokenType::Access
            || artifact.classification != ArtifactClassification::RuntimeLog
        {
            return Err(denied());
        }
        let identity = user.identity_id().map_err(|_| denied())?;
        let mut tx = state.db.begin().await?;
        let target = RuntimeTargetRepository::resolve(
            &mut tx,
            RuntimeTarget::Artifact(artifact.id),
            identity,
        )
        .await?
        .ok_or_else(denied)?;
        let owner = RuntimeReadOwner::of(&target);
        tx.commit().await?;
        let audit = (
            state.clone(),
            user.clone(),
            artifact.clone(),
            selected.clone(),
        );
        let response = crate::recorded_reads::sealed_log_response(&state, &selected).await?;
        let (parts, body) = response.into_parts();
        let authorize = move || {
            let (state, user, artifact, selected, owner) = (
                state.clone(),
                user.clone(),
                artifact.clone(),
                selected.clone(),
                owner.clone(),
            );
            async move {
                let check = async {
                    if chrono::Utc::now().timestamp() >= user.claims.exp {
                        return Err(denied());
                    }
                    let active =
                        attune_common::repositories::identity::IdentityRepository::find_by_id(
                            &state.db, identity,
                        )
                        .await?
                        .is_some_and(|identity| !identity.frozen);
                    if !active {
                        return Err(denied());
                    }
                    let current = ArtifactRepository::find_by_id(&state.db, artifact.id)
                        .await?
                        .ok_or_else(denied)?;
                    if current.classification != ArtifactClassification::RuntimeLog {
                        return Err(denied());
                    }
                    let receipts =
                    crate::artifact_reads::ArtifactReads::authorize_selected_version_with_receipts(
                        &state, &user, &current, &selected,
                    )
                    .await?;
                    let mut held = receipts.lock().await;
                    let conn = held.connection();
                    let target = RuntimeTargetRepository::resolve(
                        conn,
                        RuntimeTarget::Artifact(artifact.id),
                        identity,
                    )
                    .await?
                    .ok_or_else(denied)?;
                    let pinned =
                        ArtifactVersionRepository::find_pinned_for_share(conn, selected.id)
                            .await?
                            .ok_or_else(denied)?;
                    if RuntimeReadOwner::of(&target) != owner
                        || pinned.artifact != artifact.id
                        || pinned.execution != selected.execution
                        || pinned.body_state != Some(ArtifactBodyState::Ready)
                        || pinned.sha256 != selected.sha256
                        || pinned.size_bytes != selected.size_bytes
                        || crate::recorded_reads::encrypted_manifest(&pinned)
                            != crate::recorded_reads::encrypted_manifest(&selected)
                        || !ArtifactVersionRepository::log_is_sealed(conn, selected.id).await?
                    {
                        return Err(denied());
                    }
                    let active =
                        attune_common::repositories::identity::IdentityRepository::find_by_id(
                            &mut *conn, identity,
                        )
                        .await?
                        .is_some_and(|identity| !identity.frozen);
                    if !active || chrono::Utc::now().timestamp() >= user.claims.exp {
                        return Err(denied());
                    }
                    drop(held);
                    let receipts =
                        crate::receipt_disclosure::HumanReceiptGuard::finish_shared(receipts)
                            .await?;
                    receipts.ensure_fresh()?;
                    if chrono::Utc::now().timestamp() >= user.claims.exp {
                        return Err(denied());
                    }
                    Ok::<_, ApiError>(())
                };
                check.await.map_err(|_| {
                    std::io::Error::other("Protected log authority is no longer valid")
                })
            }
        };
        // A HEAD response is authorized here even when Hyper never polls its body.
        authorize().await.map_err(|_| denied())?;
        let stream = crate::recorded_reads::guarded_chunks(body.into_data_stream(), authorize);
        Ok(audit_log_download_eof(
            audit,
            axum::response::Response::from_parts(parts, axum::body::Body::from_stream(stream)),
            false,
            false,
        ))
    })
}

fn download_recorded_version(
    state: Arc<AppState>,
    user: AuthenticatedUser,
    id: i64,
    number: Option<i64>,
    selector: ArtifactContentSelector,
    headers: HeaderMap,
) -> futures::future::BoxFuture<'static, ApiResult<axum::response::Response>> {
    Box::pin(async move {
        let (artifact, selected, captured) = crate::recorded_reads::version_with_id(
            &state.db,
            &user,
            id,
            number,
            selector.version_id,
            state.config.security.encryption_key.as_deref(),
        )
        .await?;
        ensure_selected_version_id(&selector, &selected)?;
        if let Some(response) = protected_file_response(&state, &user, &selected, &headers).await? {
            return Ok(response);
        }
        let response = if crate::recorded_reads::encrypted_manifest(&selected).is_some() {
            crate::recorded_reads::sealed_log_response(&state, &selected).await?
        } else if selected.body_state == Some(ArtifactBodyState::Ready) {
            serve_object_body(&state, &selected, &artifact.r#ref, &headers).await?
        } else {
            serve_db_content(&artifact.r#ref, selected.version, &selected, &headers)?
        };
        crate::recorded_reads::guard_download(state, user, captured, response).await
    })
}

/// Retry preparation only after the exact pending sensor stream seals.
fn prepare_selected_download<'a>(
    state: &'a Arc<AppState>,
    user: &'a AuthenticatedUser,
    artifact: &'a attune_common::models::Artifact,
    mut selected: attune_common::models::ArtifactVersion,
    headers: &'a HeaderMap,
) -> futures::future::BoxFuture<
    'a,
    ApiResult<(
        attune_common::models::ArtifactVersion,
        Option<axum::response::Response>,
    )>,
> {
    Box::pin(async move {
        let pin = if selected.body_state == Some(ArtifactBodyState::Pending)
            && selected.execution.is_none()
            && artifact.classification == ArtifactClassification::RuntimeLog
        {
            LogStreamRepository::find_by_artifact_version(&state.db, selected.id)
                .await?
                .map(|stream| (stream.id, stream.backend))
        } else {
            None
        };
        loop {
            let prepared = async {
                authorize_selected_artifact_version(state, user, artifact, &selected).await?;
                require_runtime_log_ready(state, artifact, &selected).await?;
                protected_file_response(state, user, &selected, headers).await
            }
            .await;
            let error = match prepared {
                Ok(response) => return Ok((selected, response)),
                Err(error @ (ApiError::Forbidden(_) | ApiError::NotFound(_)))
                    if pin.is_some() && selected.body_state == Some(ArtifactBodyState::Pending) =>
                {
                    error
                }
                Err(error) => return Err(error),
            };
            let Some(current) =
                ArtifactVersionRepository::find_by_id(&state.db, selected.id).await?
            else {
                return Err(error);
            };
            let stream =
                LogStreamRepository::find_by_artifact_version(&state.db, selected.id).await?;
            if current.body_state != Some(ArtifactBodyState::Ready)
                || !same_live_artifact_source(&selected, &current, pin, stream.as_ref())
            {
                return Err(error);
            }
            selected = current;
        }
    })
}

/// The only plaintext opener for origin-bound files. Raw blob readers return
/// ciphertext; every route, including internal shared-path downloads, enters here.
pub(crate) fn protected_file_response<'a>(
    state: &'a Arc<AppState>,
    user: &'a AuthenticatedUser,
    version: &'a attune_common::models::artifact_version::ArtifactVersion,
    headers: &'a HeaderMap,
) -> futures::future::BoxFuture<'a, ApiResult<Option<axum::response::Response>>> {
    Box::pin(async move {
        use attune_common::repositories::file_origin::FileOriginRepository;
        use futures::TryStreamExt;
        let source = {
            let mut conn = state.db.acquire().await?;
            FileOriginRepository::find(&mut conn, version.id).await?
        };
        let Some(source) = source else {
            // Proof deletion cascades with the version. A handler may still hold
            // an older model after blob I/O; it must not turn that into raw serving.
            let current = ArtifactVersionRepository::find_by_id(&state.db, version.id)
                .await?
                .ok_or_else(|| ApiError::Forbidden("Selected file version disappeared".into()))?;
            if current.artifact != version.artifact
                || current.execution != version.execution
                || current.body_state != version.body_state
                || current.object_key != version.object_key
                || current.provider_version != version.provider_version
                || current.sha256 != version.sha256
                || current.file_path != version.file_path
            {
                return Err(ApiError::Forbidden(
                    "Selected file storage binding changed".into(),
                ));
            }
            if let Some(path) = &version.file_path {
                let mut conn = state.db.acquire().await?;
                if FileOriginRepository::guarded_path(&mut conn, path).await? {
                    return Err(ApiError::Forbidden(
                        "Origin-bound staging has no live file proof".into(),
                    ));
                }
            }
            // Do not interpret an older admitted file without a proof as public
            // plaintext. It needs a separately admitted migration, not read fallback.
            if let Some(execution) = version.execution {
                let mut conn = state.db.acquire().await?;
                if attune_common::repositories::runtime_authority::RuntimeAuthorityRepository::execution_admission(&mut conn,execution).await?.is_some() {
                    let artifact=ArtifactRepository::find_by_id(&mut *conn,version.artifact).await?
                        .ok_or_else(||ApiError::Forbidden("File owner unavailable".into()))?;
                    if artifact.classification!=ArtifactClassification::RuntimeLog &&
                        (is_file_backed_type(artifact.r#type) || version.file_path.is_some() || version.object_key.is_some()) {
                        drop(conn);
                        if user.claims.token_type == TokenType::Access
                            && version.body_state == Some(ArtifactBodyState::Ready)
                            && version.meta.as_ref().and_then(|meta| meta.get("kind"))
                                .and_then(serde_json::Value::as_str) == Some("workflow_log")
                        {
                            return Box::pin(recorded_workflow_log_response(state, user, artifact, version, headers)).await.map(Some);
                        }
                        return Err(ApiError::Forbidden("Admitted file is missing its retained body proof".into()));
                    }
                }
            }
            return Ok(None);
        };
        if !matches!(
            version.body_state,
            Some(ArtifactBodyState::Pending | ArtifactBodyState::Ready)
        ) {
            return Err(ApiError::Forbidden("Protected file is not Ready".into()));
        }
        let recorded = crate::recorded_consumers::is_recorded(user)?;
        let (artifact, captured) = if recorded {
            let (artifact, selected, captured) = crate::recorded_reads::version_with_id(
                &state.db,
                user,
                version.artifact,
                Some(version.version),
                Some(version.id),
                state.config.security.encryption_key.as_deref(),
            )
            .await?;
            if selected.id != version.id
                || selected.sha256 != version.sha256
                || selected.provider_version != version.provider_version
            {
                return Err(ApiError::Forbidden("Selected file body changed".into()));
            }
            (artifact, Some(captured))
        } else {
            let artifact = ArtifactRepository::find_by_id(&state.db, version.artifact)
                .await?
                .ok_or_else(|| ApiError::Forbidden("File owner unavailable".into()))?;
            for action in [Action::Read, Action::Decrypt] {
                authorize_artifact_action(state, user, action, &artifact).await?;
            }
            crate::secret_disclosure::authorize_file_origin(state, user, source.origin_read)
                .await?;
            (artifact, None)
        };
        if version.body_state == Some(ArtifactBodyState::Pending) {
            return Err(ApiError::Conflict("Artifact file is not ready".into()));
        }
        let proof = FileOriginRepository::body(&state.db, version.id)
            .await?
            .ok_or_else(|| ApiError::Forbidden("File body proof unavailable".into()))?;
        if source.origin_read != proof.origin_read
            || version.size_bytes != Some(proof.ciphertext_bytes)
            || version.sha256.as_deref() != Some(proof.ciphertext_sha256.as_str())
            || proof.plaintext_bytes < 0
        {
            return Err(ApiError::Forbidden("File body binding mismatch".into()));
        }
        if proof.plaintext_bytes > source.max_plaintext_bytes {
            return Err(ApiError::Forbidden(
                "File body exceeds its captured cap".into(),
            ));
        }
        let memory = state
            .file_transfers
            .reader(proof.plaintext_bytes as u64)
            .map_err(ApiError::TooManyRequests)?;
        let mut stream = crate::routes::internal_files::stream_object_body(state, version, None)
            .await
            .map_err(|_| ApiError::Forbidden("Encrypted file body unavailable".into()))?;
        let mut ciphertext = Vec::new();
        while let Some(chunk) = stream
            .try_next()
            .await
            .map_err(|_| ApiError::Forbidden("Encrypted file body unavailable".into()))?
        {
            if (ciphertext.len() as u64)
                .checked_add(chunk.len() as u64)
                .is_none_or(|n| n > proof.ciphertext_bytes as u64)
            {
                return Err(ApiError::Forbidden(
                    "Encrypted file body exceeds its proof".into(),
                ));
            }
            ciphertext.extend_from_slice(&chunk);
        }
        let plaintext = attune_common::runtime_file_body::open(
            &ciphertext,
            &proof.manifest(),
            &proof.authenticated_manifest,
            state
                .config
                .security
                .encryption_key
                .as_deref()
                .ok_or_else(|| ApiError::Forbidden("File encryption key unavailable".into()))?,
        )
        .map_err(|_| ApiError::Forbidden("Encrypted file body authentication failed".into()))?;
        authorize_file_chunk(state, user, captured.as_ref(), version, &proof).await?;
        let response = serve_bytes(
            plaintext,
            version
                .content_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".into()),
            format!("{}_v{}", artifact.r#ref.replace('.', "_"), version.version),
            headers,
        )?;
        // A whole-file authenticated body must still yield bounded transport chunks,
        // otherwise a large Bytes frame permits only one authority check.
        let (mut parts, body) = response.into_parts();
        // Force the transport to poll verified EOF. A fixed length could complete
        // HTTP delivery on the last data frame without polling the final guard.
        parts.headers.remove(header::CONTENT_LENGTH);
        parts
            .headers
            .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
        let chunks = futures::stream::try_unfold(
            (body.into_data_stream(), None::<axum::body::Bytes>, memory),
            |(mut body, mut pending, memory)| async move {
                loop {
                    if let Some(mut bytes) = pending.take() {
                        if !bytes.is_empty() {
                            let mut length = bytes.len().min(64 * 1024);
                            // Finite text SSE converts each data frame separately.
                            // Do not introduce a split inside a valid UTF-8 scalar.
                            if let Err(error) = std::str::from_utf8(&bytes[..length]) {
                                if error.error_len().is_none() && error.valid_up_to() > 0 {
                                    length = error.valid_up_to();
                                }
                            }
                            let chunk = bytes.split_to(length);
                            return Ok::<_, std::io::Error>(Some((
                                chunk,
                                (body, Some(bytes), memory),
                            )));
                        }
                    }
                    pending = body
                        .try_next()
                        .await
                        .map_err(|_| std::io::Error::other("File delivery interrupted"))?;
                    if pending.is_none() {
                        return Ok(None);
                    }
                }
            },
        );
        let response = axum::response::Response::from_parts(parts, Body::from_stream(chunks));
        let response = {
            let (parts, body) = response.into_parts();
            let state = state.clone();
            let user = user.clone();
            let version = version.clone();
            // C owns the post-source-wait chunk AND successful EOF boundary.
            let guarded =
                crate::recorded_reads::guarded_chunks(body.into_data_stream(), move || {
                    let (state, user, version, proof, captured) = (
                        state.clone(),
                        user.clone(),
                        version.clone(),
                        proof.clone(),
                        captured.clone(),
                    );
                    async move {
                        authorize_file_chunk(&state, &user, captured.as_ref(), &version, &proof)
                            .await
                            .map_err(|_| std::io::Error::other("File source authority unavailable"))
                    }
                });
            axum::response::Response::from_parts(parts, Body::from_stream(guarded))
        };
        Ok(Some(response))
    })
}

async fn recorded_workflow_log_response(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    artifact: attune_common::models::Artifact,
    version: &attune_common::models::ArtifactVersion,
    headers: &HeaderMap,
) -> ApiResult<axum::response::Response> {
    async fn authorize(
        state: &Arc<AppState>,
        user: &AuthenticatedUser,
        artifact: &attune_common::models::Artifact,
        version: &attune_common::models::ArtifactVersion,
    ) -> ApiResult<()> {
        use attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository;

        authorize_selected_artifact_version(state, user, artifact, version).await?;
        let mut tx = state.db.begin().await?;
        FileEvidenceRetentionRepository::lock_capture(&mut tx).await?;
        let fence = Box::pin(
            WorkflowLogOutboxRepository::require_published_recorded_delivery(&mut tx, version),
        )
        .await?;
        tx.commit().await?;
        fence.ensure_fresh()?;
        if user.claims.exp <= chrono::Utc::now().timestamp() {
            return Err(ApiError::Forbidden(
                "Workflow log credential expired".into(),
            ));
        }
        Ok(())
    }

    authorize(state, user, &artifact, version).await?;
    let response = serve_object_body(state, version, &artifact.r#ref, headers).await?;
    let audit = (
        state.clone(),
        user.clone(),
        artifact.clone(),
        version.clone(),
    );
    let (mut parts, body) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    let (state, user, artifact, version) = audit.clone();
    let guarded = crate::recorded_reads::guarded_chunks(body.into_data_stream(), move || {
        let (state, user, artifact, version) = (
            state.clone(),
            user.clone(),
            artifact.clone(),
            version.clone(),
        );
        async move {
            authorize(&state, &user, &artifact, &version)
                .await
                .map_err(|_| std::io::Error::other("Workflow log disclosure authority unavailable"))
        }
    });
    Ok(audit_log_download_eof(
        audit,
        axum::response::Response::from_parts(parts, Body::from_stream(guarded)),
        false,
        false,
    ))
}

async fn authorize_file_chunk(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    captured: Option<&attune_common::secret_provenance::SecretOrigin>,
    version: &attune_common::models::ArtifactVersion,
    proof: &attune_common::repositories::file_origin::FileBody,
) -> ApiResult<()> {
    if let Some(captured) = captured {
        crate::file_origins::authorize_delivery(state, user, captured, version, proof).await?;
    } else {
        // Prepare C's exact retained source root before Ready/target locks and
        // keep that same source transaction through the final application wait.
        let receipts = crate::secret_disclosure::authorize_file_origin_with_receipts(
            state,
            user,
            proof.origin_read,
        )
        .await?;
        {
            let mut held = receipts.lock().await;
            attune_common::repositories::file_origin::FileOriginRepository::require_ready_body_on(
                held.connection(),
                version,
                proof,
            )
            .await?;
        }
        let frontier =
            crate::receipt_disclosure::HumanReceiptGuard::finish_shared(receipts).await?;
        // No application await follows these held-source/JWT deadline checks
        // before the guarded data/empty/EOF or HEAD response handoff.
        frontier.ensure_fresh()?;
    }
    if user.claims.exp <= chrono::Utc::now().timestamp() {
        return Err(ApiError::Forbidden("File credentials expired".into()));
    }
    Ok(())
}

pub(crate) fn guard_selected_artifact_download<'a>(
    state: &'a Arc<AppState>,
    user: &'a AuthenticatedUser,
    artifact: &'a attune_common::models::artifact::Artifact,
    selected: &'a attune_common::models::ArtifactVersion,
    mut response: axum::response::Response,
) -> futures::future::BoxFuture<'a, ApiResult<axum::response::Response>> {
    Box::pin(async move {
        use attune_common::repositories::sensor_schema::SensorSchemaRepository;
        let runtime_log = artifact.classification == ArtifactClassification::RuntimeLog
            || sensor_log_artifact_parts(&artifact.r#ref).is_some()
            || SensorSchemaRepository::find_log_generation(&state.db, selected.id)
                .await?
                .is_some();
        let audit_sensor = user.claims.token_type == TokenType::Sensor;
        if !runtime_log && !audit_sensor {
            if artifact.visibility == ArtifactVisibility::Private {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-store"),
                );
            }
            return Ok(response);
        }
        let audit = (
            state.clone(),
            user.clone(),
            artifact.clone(),
            selected.clone(),
        );
        let selected = selected.clone();
        let state = state.clone();
        let user = user.clone();
        let opened_artifact = artifact.clone();
        let (mut parts, body) = response.into_parts();
        let stream_pin = parts.extensions.remove::<PendingLogDownload>();
        let authorize = move || {
            let state = state.clone();
            let user = user.clone();
            let selected = selected.clone();
            let opened_artifact = opened_artifact.clone();
            async move {
                let allowed = async {
                    if user.claims.exp <= chrono::Utc::now().timestamp() {
                        return Err(ApiError::Forbidden(
                            "Artifact download credentials have expired".into(),
                        ));
                    }
                    let artifact = ArtifactRepository::find_by_id(&state.db, opened_artifact.id)
                        .await?
                        .ok_or_else(|| {
                            ApiError::Forbidden("Artifact source is unavailable".into())
                        })?;
                    if artifact.classification != opened_artifact.classification
                        || ((stream_pin.is_some() || user.claims.token_type == TokenType::Sensor)
                            && (artifact.r#ref != opened_artifact.r#ref
                                || artifact.scope != opened_artifact.scope
                                || artifact.owner != opened_artifact.owner
                                || artifact.r#type != opened_artifact.r#type))
                    {
                        return Err(ApiError::Forbidden(
                            "Artifact download source changed".into(),
                        ));
                    }
                    let receipts = if let Some(pin) = stream_pin {
                        authorize_pending_log_download(&state, &user, &artifact, &selected, pin)
                            .await?
                    } else {
                        authorize_artifact_delivery_with_receipts(
                            &state, &user, &artifact, &selected,
                        )
                        .await?
                    };
                    Ok::<_, ApiError>(receipts)
                }
                .await;
                let receipts = allowed.map_err(|_| {
                    std::io::Error::other("Artifact download authority is unavailable")
                })?;
                if user.claims.exp <= chrono::Utc::now().timestamp() {
                    return Err(std::io::Error::other(
                        "Artifact download credential expired",
                    ));
                }
                let receipts =
                    crate::receipt_disclosure::HumanReceiptGuard::finish_shared(receipts)
                        .await
                        .map_err(|_| std::io::Error::other("Artifact receipt expired"))?;
                receipts
                    .ensure_fresh()
                    .map_err(|_| std::io::Error::other("Artifact receipt expired"))?;
                if user.claims.exp <= chrono::Utc::now().timestamp() {
                    return Err(std::io::Error::other(
                        "Artifact download credential expired",
                    ));
                }
                Ok(())
            }
        };
        authorize()
            .await
            .map_err(|_| ApiError::NotFound("Artifact download authority is unavailable".into()))?;
        parts.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        if parts.status == StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(axum::response::Response::from_parts(parts, body));
        }
        let stream = crate::recorded_reads::guarded_chunks(body.into_data_stream(), authorize);
        let response = axum::response::Response::from_parts(parts, Body::from_stream(stream));
        Ok(if runtime_log || audit_sensor {
            audit_log_download_eof(audit, response, stream_pin.is_some(), audit_sensor)
        } else {
            response
        })
    })
}

/// Delete a specific version by version number (including disk file if file-backed)
#[utoipa::path(
    delete,
    path = "/api/v1/artifacts/{id}/versions/{version}",
    tag = "artifacts",
    params(
        ("id" = i64, Path, description = "Artifact ID"),
        ("version" = i64, Path, description = "Version number"),
    ),
    responses(
        (status = 200, description = "Version deleted", body = SuccessResponse),
        (status = 404, description = "Artifact or version not found"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn delete_version(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path((id, version)): Path<(i64, i64)>,
) -> ApiResult<impl IntoResponse> {
    let mut recorded_tx =
        crate::recorded_consumers::artifact_mutation(&state.db, &user, id, Action::Delete).await?;
    let mut ordinary_tx = if recorded_tx.is_none() {
        let mut tx = state.db.begin().await?;
        attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(&mut tx).await?;
        Some(tx)
    } else {
        None
    };
    // Verify artifact exists
    let artifact = match recorded_tx.as_mut() {
        Some(tx) => ArtifactRepository::find_by_id(&mut **tx, id).await?,
        None => ArtifactRepository::find_by_id(&state.db, id).await?,
    }
    .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    if recorded_tx.is_none() {
        authorize_artifact_action(&state, &user, Action::Delete, &artifact).await?;
    }

    // Find the version by artifact + version number
    let ver = match recorded_tx.as_mut() {
        Some(tx) => ArtifactVersionRepository::find_by_version(&mut **tx, id, version).await?,
        None => ArtifactVersionRepository::find_by_version(&state.db, id, version).await?,
    }
    .ok_or_else(|| {
        ApiError::NotFound(format!("Version {} not found for artifact {}", version, id))
    })?;

    {
        let conn = match recorded_tx.as_mut() {
            Some(tx) => &mut **tx,
            None => &mut **ordinary_tx.as_mut().expect("ordinary version cleanup"),
        };
        let allowed=attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::request_cleanup(conn,&[ver.id]).await?;
        if allowed != [ver.id] {
            return Err(ApiError::Conflict(
                "Version is evidence for another file".into(),
            ));
        }
    }
    delete_version_body(&state, &ver).await?;

    match recorded_tx.as_mut() {
        Some(tx) => ArtifactVersionRepository::delete(&mut **tx, ver.id).await?,
        None => {
            ArtifactVersionRepository::delete(
                &mut **ordinary_tx.as_mut().expect("ordinary version cleanup"),
                ver.id,
            )
            .await?
        }
    };
    if let Some(tx) = recorded_tx {
        tx.commit().await?;
    }
    if let Some(tx) = ordinary_tx {
        tx.commit().await?;
    }

    Ok((
        StatusCode::OK,
        Json(SuccessResponse::new("Version deleted successfully")),
    ))
}

// ============================================================================
// Upsert-and-upload by ref
// ============================================================================

/// Upload a file version to an artifact identified by ref, creating the artifact if it does not
/// already exist.
///
/// This is the recommended way for actions to produce versioned file artifacts. The caller
/// provides the artifact ref and file content in a single multipart request. The server:
///
/// 1. Looks up the artifact by `ref`.
/// 2. If not found, creates it using the metadata fields in the multipart body.
/// 3. If found, optionally updates the `execution` link to the current execution.
/// 4. Uploads the file bytes as a new version (version number is auto-assigned).
///
/// **Multipart fields:**
/// - `file` (required) — the binary file content
/// - `ref` (required for creation) — artifact reference (ignored if artifact already exists)
/// - `scope` — owner scope: `system`, `pack`, `action`, `sensor`, `rule` (default: `action`)
/// - `owner` — owner identifier (default: empty string)
/// - `type` — artifact type: `file_text`, `file_image`, etc. (default: `file_text`)
/// - `visibility` — `public` or `private` (default: type-aware server default)
/// - `name` — human-readable name
/// - `description` — optional description
/// - `content_type` — MIME type (default: auto-detected from multipart or `application/octet-stream`)
/// - `execution` — execution ID to link this artifact to (updates existing artifacts too)
/// - `retention_policy` — `versions`, `days`, `hours`, `minutes` (default: `versions`)
/// - `retention_limit` — limit value (default: `10`)
/// - `created_by` — who created this version
/// - `meta` — JSON metadata for this version
#[utoipa::path(
    post,
    path = "/api/v1/artifacts/ref/{ref}/versions/upload",
    tag = "artifacts",
    params(("ref" = String, Path, description = "Artifact reference (created if not found)")),
    request_body(content = ArtifactVersionByRefUploadForm, content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "Version created (artifact may have been created too)", body = inline(ApiResponse<ArtifactVersionResponse>)),
        (status = 400, description = "Missing file field or invalid metadata"),
        (status = 413, description = "File too large"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn upload_version_by_ref(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(artifact_ref): Path<String>,
    mut multipart: Multipart,
) -> ApiResult<impl IntoResponse> {
    validate_artifact_ref_request(&artifact_ref)?;
    require_identity_artifact_credential(&user)?;
    // 50 MB limit
    const MAX_FILE_SIZE: usize = 50 * 1024 * 1024;

    // Collect all multipart fields
    let mut file_data: Option<tempfile::NamedTempFile> = None;
    let mut file_content_type: Option<String> = None;
    let mut content_type_field: Option<String> = None;
    let mut meta: Option<serde_json::Value> = None;
    let mut created_by: Option<String> = None;

    // Artifact-creation metadata (used only when creating a new artifact)
    let mut scope: Option<String> = None;
    let mut owner: Option<String> = None;
    let mut artifact_type: Option<String> = None;
    let mut visibility: Option<String> = None;
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut execution: Option<String> = None;
    let mut retention_policy: Option<String> = None;
    let mut retention_limit: Option<String> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::BadRequest(format!("Multipart error: {}", e)))?
    {
        let field_name = field.name().unwrap_or("").to_string();
        match field_name.as_str() {
            "file" => {
                file_content_type = field.content_type().map(|s| s.to_string());
                file_data = Some(stage_multipart_file(field, MAX_FILE_SIZE).await?);
            }
            "content_type" => {
                let t = field.text().await.unwrap_or_default();
                if !t.is_empty() {
                    content_type_field = Some(t);
                }
            }
            "meta" => {
                let t = field.text().await.unwrap_or_default();
                if !t.is_empty() {
                    meta =
                        Some(serde_json::from_str(&t).map_err(|e| {
                            ApiError::BadRequest(format!("Invalid meta JSON: {}", e))
                        })?);
                }
            }
            "created_by" => {
                let t = field.text().await.unwrap_or_default();
                if !t.is_empty() {
                    created_by = Some(t);
                }
            }
            "scope" => {
                scope = Some(field.text().await.unwrap_or_default());
            }
            "owner" => {
                owner = Some(field.text().await.unwrap_or_default());
            }
            "type" => {
                artifact_type = Some(field.text().await.unwrap_or_default());
            }
            "visibility" => {
                visibility = Some(field.text().await.unwrap_or_default());
            }
            "name" => {
                name = Some(field.text().await.unwrap_or_default());
            }
            "description" => {
                description = Some(field.text().await.unwrap_or_default());
            }
            "execution" => {
                execution = Some(field.text().await.unwrap_or_default());
            }
            "retention_policy" => {
                retention_policy = Some(field.text().await.unwrap_or_default());
            }
            "retention_limit" => {
                retention_limit = Some(field.text().await.unwrap_or_default());
            }
            _ => { /* skip unknown fields */ }
        }
    }

    let file_bytes = file_data.ok_or_else(|| {
        ApiError::BadRequest("Missing required 'file' field in multipart upload".to_string())
    })?;

    // Parse execution ID
    let execution_id = crate::recorded_files::execution_attribution(
        &user,
        execution
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::parse)
            .transpose()
            .map_err(|_| ApiError::BadRequest("Invalid execution ID".into()))?,
    )?;

    if crate::recorded_consumers::is_recorded(&user)? {
        let parse_enum = |value: Option<String>| -> ApiResult<Option<serde_json::Value>> {
            Ok(value
                .filter(|s| !s.is_empty())
                .map(serde_json::Value::String))
        };
        let request: AllocateFileVersionByRefRequest = serde_json::from_value(serde_json::json!({
            "scope": parse_enum(scope)?, "owner": owner, "type": parse_enum(artifact_type)?,
            "visibility": parse_enum(visibility)?, "name": name, "description": description,
            "execution": execution_id, "retention_policy": parse_enum(retention_policy)?,
            "retention_limit": retention_limit.filter(|s| !s.is_empty()).map(|s| s.parse::<i32>()).transpose()
                .map_err(|_| ApiError::BadRequest("Invalid retention limit".into()))?,
            "content_type": content_type_field.or(file_content_type), "meta": meta, "created_by": created_by,
        })).map_err(|_| ApiError::BadRequest("Invalid artifact upload metadata".into()))?;
        let (pending, source) =
            reserve_recorded_file_by_ref(&state, &user, &artifact_ref, request, false).await?;
        crate::routes::internal_files::publish_file_authorized(
            &state,
            &user,
            &pending,
            file_bytes.path(),
        )
        .await
        .map_err(|(_, message)| ApiError::Forbidden(message))?;
        let version = ArtifactVersionRepository::find_by_id(&state.db, pending.id)
            .await?
            .ok_or_else(|| ApiError::Conflict("Uploaded artifact version disappeared".into()))?;
        source.ensure_fresh()?;
        return Ok((
            StatusCode::CREATED,
            Json(ApiResponse::with_message(
                ArtifactVersionResponse::from(version),
                "Version uploaded successfully",
            )),
        ));
    }

    // Upsert: find existing artifact or create a new one
    let artifact = match ArtifactRepository::find_by_ref(&state.db, &artifact_ref).await? {
        Some(existing) => {
            authorize_artifact_action(&state, &user, Action::Update, &existing).await?;
            existing
        }
        None => {
            // Parse artifact type
            let a_type: ArtifactType = match &artifact_type {
                Some(t) => serde_json::from_value(serde_json::Value::String(t.clone()))
                    .map_err(|_| ApiError::BadRequest(format!("Invalid artifact type: '{}'", t)))?,
                None => ArtifactType::FileText,
            };

            // Parse scope
            let a_scope: OwnerType = match &scope {
                Some(s) if !s.is_empty() => {
                    serde_json::from_value(serde_json::Value::String(s.clone()))
                        .map_err(|_| ApiError::BadRequest(format!("Invalid scope: '{}'", s)))?
                }
                _ => OwnerType::Action,
            };

            // Parse visibility with type-aware default
            let classification = classify_artifact(&artifact_ref, a_type);
            let a_visibility: ArtifactVisibility = match &visibility {
                Some(v) if !v.is_empty() => {
                    serde_json::from_value(serde_json::Value::String(v.clone()))
                        .map_err(|_| ApiError::BadRequest(format!("Invalid visibility: '{}'", v)))?
                }
                _ => default_visibility_for_artifact(a_type, classification),
            };
            validate_runtime_log_visibility(classification, a_visibility)?;

            authorize_artifact_create(
                &state,
                &user,
                &artifact_ref,
                a_scope,
                owner.as_deref().unwrap_or_default(),
                a_visibility,
            )
            .await?;

            let requested_retention_policy: Option<RetentionPolicyType> = match &retention_policy {
                Some(rp) if !rp.is_empty() => Some(
                    serde_json::from_value(serde_json::Value::String(rp.clone())).map_err(
                        |_| ApiError::BadRequest(format!("Invalid retention_policy: '{}'", rp)),
                    )?,
                ),
                _ => None,
            };
            let requested_retention_limit: Option<i32> = match &retention_limit {
                Some(rl) if !rl.is_empty() => Some(rl.parse::<i32>().map_err(|_| {
                    ApiError::BadRequest(format!("Invalid retention_limit: '{}'", rl))
                })?),
                _ => None,
            };
            let (a_retention_policy, a_retention_limit) = resolve_artifact_retention(
                &state,
                &user,
                ArtifactRetentionDefaults {
                    artifact_ref: &artifact_ref,
                    scope: a_scope,
                    owner: owner.as_deref().unwrap_or_default(),
                    execution: execution_id,
                    requested_policy: requested_retention_policy,
                    requested_limit: requested_retention_limit,
                    fallback_limit: 10,
                },
            )
            .await?;

            let create_input = CreateArtifactInput {
                r#ref: artifact_ref.clone(),
                scope: a_scope,
                owner: owner.unwrap_or_default(),
                r#type: a_type,
                visibility: a_visibility,
                classification,
                retention_policy: a_retention_policy,
                retention_limit: a_retention_limit,
                name: name.filter(|s| !s.is_empty()),
                description: description.filter(|s| !s.is_empty()),
                content_type: content_type_field
                    .clone()
                    .or_else(|| file_content_type.clone()),
                data: None,
            };

            ArtifactRepository::create(&state.db, create_input).await?
        }
    };

    // Resolve content type: explicit field > multipart header > fallback
    let resolved_ct = content_type_field
        .or(file_content_type)
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let pending = ArtifactVersionRepository::create_object_pending(
        &state.db,
        artifact.id,
        execution_id,
        resolved_ct,
        meta,
        created_by,
    )
    .await?;
    crate::routes::internal_files::publish_file_authorized(
        &state,
        &user,
        &pending,
        file_bytes.path(),
    )
    .await
    .map_err(|(_, message)| ApiError::InternalServerError(message))?;
    let version = ArtifactVersionRepository::find_by_id(&state.db, pending.id)
        .await?
        .ok_or_else(|| {
            ApiError::InternalServerError("Uploaded artifact version disappeared".to_string())
        })?;

    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::with_message(
            ArtifactVersionResponse::from(version),
            "Version uploaded successfully",
        )),
    ))
}

pub(crate) async fn stage_multipart_file(
    mut field: axum::extract::multipart::Field<'_>,
    max_size: usize,
) -> ApiResult<tempfile::NamedTempFile> {
    let staged = tempfile::NamedTempFile::new()
        .map_err(|error| ApiError::InternalServerError(error.to_string()))?;
    let mut file = tokio::fs::File::create(staged.path())
        .await
        .map_err(|error| ApiError::InternalServerError(error.to_string()))?;
    let mut size = 0_usize;
    while let Some(chunk) = field
        .chunk()
        .await
        .map_err(|error| ApiError::BadRequest(format!("Failed to read file: {error}")))?
    {
        size = size.checked_add(chunk.len()).ok_or_else(|| {
            ApiError::BadRequest(format!("File exceeds maximum size of {max_size} bytes"))
        })?;
        if size > max_size {
            return Err(ApiError::BadRequest(format!(
                "File exceeds maximum size of {max_size} bytes"
            )));
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| ApiError::InternalServerError(error.to_string()))?;
    }
    file.flush()
        .await
        .map_err(|error| ApiError::InternalServerError(error.to_string()))?;
    Ok(staged)
}

/// Upsert an artifact by ref and allocate a file-backed version in one call.
///
/// If the artifact doesn't exist, it is created using the supplied metadata.
/// If it already exists, the execution link is updated (if provided).
/// Then a new file-backed version is allocated and the `file_path` is returned.
///
/// Write the file to `$ATTUNE_ARTIFACTS_DIR/{file_path}`. For sensor files,
/// ordinary reads return 409 until the Sensor Manager publishes the file
/// during drain or recovery. In shared-volume mode, the owning sensor can
/// publish the file sooner with `POST /api/v1/internal/artifacts/complete/{file_path}`.
/// Identity callers use the multipart upload endpoint.
#[utoipa::path(
    post,
    path = "/api/v1/artifacts/ref/{ref}/versions/file",
    tag = "artifacts",
    params(
        ("ref" = String, Path, description = "Artifact reference (e.g. 'mypack.build_log')")
    ),
    request_body = AllocateFileVersionByRefRequest,
    responses(
        (status = 201, description = "File version allocated", body = inline(ApiResponse<ArtifactVersionResponse>)),
        (status = 400, description = "Artifact cannot use shared-file allocation"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn allocate_file_version_by_ref(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(artifact_ref): Path<String>,
    Json(request): Json<AllocateFileVersionByRefRequest>,
) -> ApiResult<impl IntoResponse> {
    validate_artifact_ref_request(&artifact_ref)?;
    if user.claims.token_type == TokenType::Sensor {
        let version = reserve_sensor_file_by_ref(&state, &user, &artifact_ref, request).await?;
        return Ok((
            StatusCode::CREATED,
            Json(ApiResponse::with_message(
                ArtifactVersionResponse::from(version),
                "File version allocated",
            )),
        ));
    }
    if crate::recorded_consumers::is_recorded(&user)? {
        let (version, source) =
            reserve_recorded_file_by_ref(&state, &user, &artifact_ref, request, true).await?;
        let file_path = version
            .file_path
            .as_deref()
            .ok_or_else(|| ApiError::InternalServerError("Missing file path".into()))?;
        VolumeTransport::new(&state.config.artifacts_dir)
            .ensure_parent_dirs(file_path)
            .await
            .map_err(|error| ApiError::InternalServerError(error.to_string()))?;
        source.ensure_fresh()?;
        return Ok((
            StatusCode::CREATED,
            Json(ApiResponse::with_message(
                ArtifactVersionResponse::from(version),
                "File version allocated",
            )),
        ));
    }
    let execution = shared_file_execution(&user, request.execution)?;

    // Upsert: find existing artifact or create a new one
    let artifact = match ArtifactRepository::find_by_ref(&state.db, &artifact_ref).await? {
        Some(existing) => {
            authorize_artifact_action(&state, &user, Action::Update, &existing).await?;
            existing
        }
        None => {
            // Parse artifact type (default to FileText)
            let a_type = request.r#type.unwrap_or(ArtifactType::FileText);

            // Validate it's a file-backed type
            if !is_file_backed_type(a_type) {
                return Err(ApiError::BadRequest(format!(
                    "Artifact type {:?} is not file-backed. \
                     Use POST /artifacts/ref/{{ref}}/versions/upload for DB-stored artifacts.",
                    a_type,
                )));
            }

            let a_scope = request.scope.unwrap_or(OwnerType::Action);
            let classification = classify_artifact(&artifact_ref, a_type);
            let a_visibility = request
                .visibility
                .unwrap_or_else(|| default_visibility_for_artifact(a_type, classification));
            validate_runtime_log_visibility(classification, a_visibility)?;
            let owner_ref = request.owner.as_deref().unwrap_or_default();
            let (a_retention_policy, a_retention_limit) = resolve_artifact_retention(
                &state,
                &user,
                ArtifactRetentionDefaults {
                    artifact_ref: &artifact_ref,
                    scope: a_scope,
                    owner: owner_ref,
                    execution,
                    requested_policy: request.retention_policy,
                    requested_limit: request.retention_limit,
                    fallback_limit: 10,
                },
            )
            .await?;

            authorize_artifact_create(
                &state,
                &user,
                &artifact_ref,
                a_scope,
                owner_ref,
                a_visibility,
            )
            .await?;

            let create_input = CreateArtifactInput {
                r#ref: artifact_ref.clone(),
                scope: a_scope,
                owner: request.owner.unwrap_or_default(),
                r#type: a_type,
                visibility: a_visibility,
                classification,
                retention_policy: a_retention_policy,
                retention_limit: a_retention_limit,
                name: request.name,
                description: request.description,
                content_type: request.content_type.clone(),
                data: None,
            };

            ArtifactRepository::create(&state.db, create_input).await?
        }
    };

    // Validate the existing artifact is file-backed
    if !is_file_backed_type(artifact.r#type) {
        return Err(ApiError::BadRequest(format!(
            "Artifact '{}' is type {:?}, which does not support file-backed versions.",
            artifact.r#ref, artifact.r#type,
        )));
    }

    let content_type = request
        .content_type
        .unwrap_or_else(|| default_content_type_for_artifact(artifact.r#type));

    let version = ArtifactVersionRepository::create_file_backed(
        &state.db,
        artifact.id,
        &artifact.r#ref,
        content_type.clone(),
        execution,
        request.meta,
        request.created_by,
    )
    .await?;
    let file_path = version.file_path.clone().ok_or_else(|| {
        ApiError::InternalServerError(format!(
            "Allocated file-backed version {} is missing file_path",
            version.id
        ))
    })?;

    VolumeTransport::new(&state.config.artifacts_dir)
        .ensure_parent_dirs(&file_path)
        .await
        .map_err(|error| ApiError::InternalServerError(error.to_string()))?;

    let response = ArtifactVersionResponse::from(version);

    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::with_message(
            response,
            "File version allocated — write content to $ATTUNE_ARTIFACTS_DIR/<file_path>",
        )),
    ))
}

// ============================================================================
// Helpers
// ============================================================================

fn shared_file_execution(
    user: &AuthenticatedUser,
    requested: Option<i64>,
) -> ApiResult<Option<i64>> {
    if user.claims.token_type == TokenType::Access {
        return Err(ApiError::BadRequest(
            "Identity credentials must use the multipart versions/upload endpoint".into(),
        ));
    }
    crate::recorded_files::execution_attribution(user, requested)
}

async fn reserve_sensor_file_by_ref(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    reference: &str,
    request: AllocateFileVersionByRefRequest,
) -> ApiResult<attune_common::models::ArtifactVersion> {
    use attune_common::repositories::sensor_workload::SensorWorkloadRepository;
    crate::recorded_files::execution_attribution(user, request.execution)?;
    if is_runtime_log_artifact_ref(reference) {
        return Err(ApiError::Forbidden(
            "Sensor runtime logs require dedicated delivery endpoints".into(),
        ));
    }
    let scope = request.scope.unwrap_or(OwnerType::Sensor);
    let sensor_ref = user.claims.sensor_ref().map_err(|_| {
        ApiError::Forbidden("Sensor file allocation requires a sensor credential scope".into())
    })?;
    let owner = request.owner.as_deref().unwrap_or(sensor_ref);
    let kind = request.r#type.unwrap_or(ArtifactType::FileText);
    let mut tx = state.db.begin().await?;
    let fence = retain_sensor_file_workload(&mut tx, user).await?;
    let candidate = match ArtifactRepository::find_by_ref(&mut *tx, reference).await? {
        Some(artifact) => artifact,
        None => {
            authorize_sensor_artifact_owner(user, scope, owner)?;
            if request.visibility == Some(ArtifactVisibility::Public) {
                return Err(ApiError::Forbidden(
                    "Sensor credentials can create only private file artifacts".into(),
                ));
            }
            let (retention_policy, retention_limit) = resolve_artifact_retention_on(
                &mut tx,
                user,
                ArtifactRetentionDefaults {
                    artifact_ref: reference,
                    scope,
                    owner,
                    execution: None,
                    requested_policy: request.retention_policy,
                    requested_limit: request.retention_limit,
                    fallback_limit: 10,
                },
            )
            .await?;
            ArtifactRepository::create(
                &mut *tx,
                CreateArtifactInput {
                    r#ref: reference.into(),
                    scope,
                    owner: owner.into(),
                    r#type: kind,
                    visibility: ArtifactVisibility::Private,
                    classification: ArtifactClassification::General,
                    retention_policy,
                    retention_limit,
                    name: request.name,
                    description: request.description,
                    content_type: request.content_type.clone(),
                    data: None,
                },
            )
            .await?
        }
    };
    let artifact = ArtifactRepository::find_by_id_for_update(&mut tx, candidate.id)
        .await?
        .ok_or_else(|| ApiError::NotFound("Artifact unavailable".into()))?;
    authorize_sensor_artifact_owner(user, artifact.scope, &artifact.owner)?;
    if artifact.classification == ArtifactClassification::RuntimeLog {
        return Err(ApiError::Forbidden(
            "Sensor file allocation requires a general file artifact".into(),
        ));
    }
    if !is_file_backed_type(artifact.r#type) {
        return Err(ApiError::BadRequest(
            "Artifact cannot use shared-file allocation".into(),
        ));
    }
    let content_type = request
        .content_type
        .unwrap_or_else(|| default_content_type_for_artifact(artifact.r#type));
    let version = ArtifactVersionRepository::create_file_backed_with_conn(
        &mut tx,
        artifact.id,
        &artifact.r#ref,
        content_type,
        None,
        request.meta,
        request.created_by,
    )
    .await?;
    let path = version
        .file_path
        .as_deref()
        .ok_or_else(|| ApiError::InternalServerError("Missing file path".into()))?;
    let deadline = tokio::time::Instant::from_std(
        SensorWorkloadRepository::retained_freshness_deadline(&mut tx, fence).await?,
    );
    let transport = VolumeTransport::new(&state.config.artifacts_dir);
    let setup_cutoff =
        deadline.min(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
    tokio::time::timeout_at(setup_cutoff, transport.ensure_parent_dirs(path))
        .await
        .map_err(|_| {
            ApiError::InternalServerError("Sensor staging directory setup timed out".into())
        })?
        .map_err(|error| ApiError::InternalServerError(error.to_string()))?;
    let ensure_fresh = || {
        if deadline <= tokio::time::Instant::now()
            || user.claims.exp <= chrono::Utc::now().timestamp()
        {
            return Err(ApiError::Forbidden("Sensor file authority expired".into()));
        }
        Ok(())
    };
    ensure_fresh()?;
    tx.commit().await?;
    // A commit that outlasts authority leaves a pending allocation for normal
    // retention. The response must still withhold its staging path.
    ensure_fresh()?;
    Ok(version)
}

pub(crate) async fn retain_sensor_file_workload(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
) -> ApiResult<attune_common::models::SensorWorkloadFence> {
    retain_sensor_artifact_workload(tx, user, false).await
}

pub(crate) async fn retain_sensor_log_workload(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
) -> ApiResult<attune_common::models::SensorWorkloadFence> {
    retain_sensor_artifact_workload(tx, user, true).await
}

async fn retain_sensor_artifact_workload(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
    allow_disabled: bool,
) -> ApiResult<attune_common::models::SensorWorkloadFence> {
    use attune_common::repositories::{
        schema_type::SchemaTypeRepository, sensor_admission::SensorAdmissionRepository,
        sensor_workload::SensorWorkloadRepository,
    };
    let denied = || ApiError::Forbidden("Sensor artifact source unavailable".into());
    let reference = user.claims.sensor_ref().map_err(|_| denied())?;
    let pack_ref = user.claims.sensor_pack_ref().map_err(|_| denied())?;
    let fence = user.sensor_workload_fence().map_err(|_| denied())?;
    if !allow_disabled {
        SchemaTypeRepository::lock_selection(tx).await?;
        SensorAdmissionRepository::lock_workload_checks(tx).await?;
    }
    let sensor = SensorRepository::find_by_ref(&mut **tx, reference)
        .await?
        .filter(|sensor| {
            sensor.pack_ref.as_deref() == Some(pack_ref)
                && (sensor.enabled || allow_disabled)
                && sensor.retired_at.is_none()
        })
        .ok_or_else(denied)?;
    SensorWorkloadRepository::lock_current_fence_workload(tx, sensor.id, fence)
        .await?
        .ok_or_else(denied)?;
    Ok(fence)
}

async fn reserve_recorded_file_by_ref(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    reference: &str,
    request: AllocateFileVersionByRefRequest,
    shared: bool,
) -> ApiResult<(
    attune_common::models::artifact_version::ArtifactVersion,
    crate::recorded_files::FileSourceProof,
)> {
    crate::recorded_files::validate_file_descriptors(user, &request.meta, &request.created_by)?;
    let execution = crate::recorded_files::execution_attribution(user, request.execution)?;
    // Defaults are not authority. Resolve them before reserving the effect
    // connection, rather than acquiring another pooled connection under its fence.
    let (retention_policy, retention_limit) = resolve_artifact_retention(
        state,
        user,
        ArtifactRetentionDefaults {
            artifact_ref: reference,
            scope: request.scope.unwrap_or(OwnerType::Action),
            owner: request.owner.as_deref().unwrap_or_default(),
            execution,
            requested_policy: request.retention_policy,
            requested_limit: request.retention_limit,
            fallback_limit: 10,
        },
    )
    .await?;
    let mut tx = state.db.begin().await?;
    let authority = crate::recorded_files::prepare_file_source(
        &mut tx,
        user,
        state.config.security.encryption_key.as_deref(),
    )
    .await?
    .ok_or_else(|| ApiError::Forbidden("Recorded authority required".into()))?;
    let mut publication_action = Action::Update;
    let artifact = match ArtifactRepository::find_by_ref(&mut *tx, reference).await? {
        Some(artifact) => {
            crate::recorded_files::authorize_target(
                &mut tx,
                &authority,
                artifact.id,
                Action::Update,
            )
            .await?;
            ArtifactRepository::find_by_id(&mut *tx, artifact.id)
                .await?
                .ok_or_else(|| ApiError::Forbidden("Artifact unavailable".into()))?
        }
        None => {
            publication_action = Action::Create;
            let kind = request.r#type.unwrap_or(ArtifactType::FileText);
            let scope = request.scope.unwrap_or(OwnerType::Action);
            let owner = request.owner.as_deref().unwrap_or_default();
            let classification = classify_artifact(reference, kind);
            let visibility = request
                .visibility
                .unwrap_or_else(|| default_visibility_for_artifact(kind, classification));
            validate_runtime_log_visibility(classification, visibility)?;
            crate::recorded_consumers::authorize_artifact_owner(
                &mut tx, &authority, reference, scope, owner, visibility,
            )
            .await?;
            ArtifactRepository::create(
                &mut *tx,
                CreateArtifactInput {
                    r#ref: reference.into(),
                    scope,
                    owner: owner.into(),
                    r#type: kind,
                    visibility,
                    classification,
                    retention_policy,
                    retention_limit,
                    name: request.name,
                    description: request.description,
                    content_type: request.content_type.clone(),
                    data: None,
                },
            )
            .await?
        }
    };
    if !is_file_backed_type(artifact.r#type) {
        return Err(ApiError::BadRequest("Artifact is not file-backed".into()));
    }
    let content_type = request
        .content_type
        .unwrap_or_else(|| default_content_type_for_artifact(artifact.r#type));
    let version = if shared {
        ArtifactVersionRepository::create_file_backed_with_conn(
            &mut tx,
            artifact.id,
            &artifact.r#ref,
            content_type,
            execution,
            request.meta,
            request.created_by,
        )
        .await?
    } else {
        ArtifactVersionRepository::create_object_pending_with_conn(
            &mut tx,
            artifact.id,
            execution,
            content_type,
            request.meta,
            request.created_by,
        )
        .await?
    };
    crate::recorded_files::bind_completion(
        &mut tx,
        user,
        version.id,
        state.config.artifacts.max_upload_size,
        publication_action,
        Some(&authority),
    )
    .await?;
    tx.commit().await?;
    authority.ensure_fresh()?;
    Ok((version, authority))
}

/// Derive the parent pack ref for an artifact whose scope is Pack/Action/Sensor.
///
/// - `OwnerType::Pack`: owner _is_ the pack ref.
/// - `OwnerType::Action`/`OwnerType::Sensor`: owner is `<pack_ref>.<entity_name>`,
///   so the pack is the segment before the first `.`.
/// - Any other scope (Identity, System, Rule, …) returns `None`.
fn derive_pack_ref(scope: OwnerType, owner: &str) -> Option<&str> {
    match scope {
        OwnerType::Pack => {
            if owner.is_empty() {
                None
            } else {
                Some(owner)
            }
        }
        OwnerType::Action | OwnerType::Sensor => {
            // Require `<pack>.<entity>` form: at least one dot, non-empty pack
            // segment. A dotless owner like `"action"` is malformed and must
            // not be silently treated as a pack ref.
            let mut parts = owner.splitn(2, '.');
            let pack = parts.next()?;
            parts.next()?;
            if pack.is_empty() {
                None
            } else {
                Some(pack)
            }
        }
        _ => None,
    }
}

/// True when `scope` is one for which `derive_pack_ref` is expected to yield
/// a pack — i.e., a `None` return for these scopes indicates a malformed
/// owner ref rather than a scope that simply has no pack.
fn scope_requires_pack(scope: OwnerType) -> bool {
    matches!(
        scope,
        OwnerType::Pack | OwnerType::Action | OwnerType::Sensor
    )
}

/// Read the executing action ref out of an Execution-token's metadata.
fn execution_token_action_ref(user: &AuthenticatedUser) -> Option<&str> {
    user.claims
        .metadata
        .as_ref()
        .and_then(|m| m.get("action_ref"))
        .and_then(|v| v.as_str())
}

/// Derive the pack ref from an Execution token's `action_ref` metadata.
/// Returns `None` if the token has no `action_ref`, or if the `action_ref`
/// is malformed (empty or with an empty leading segment).
fn execution_token_pack_ref(user: &AuthenticatedUser) -> Option<&str> {
    execution_token_action_ref(user)
        .and_then(|s| s.split('.').next())
        .filter(|s| !s.is_empty())
}

/// Reject Execution tokens that try to mutate an artifact owned by a different
/// pack than the executing action's own pack. Identity-scoped artifacts are
/// not subject to this guard (they fall through to the standard owner check).
fn execution_token_cross_pack_guard(
    user: &AuthenticatedUser,
    artifact: &attune_common::models::artifact::Artifact,
) -> Result<(), ApiError> {
    if user.claims.token_type != TokenType::Execution {
        return Ok(());
    }
    let artifact_pack = match derive_pack_ref(artifact.scope, &artifact.owner) {
        Some(p) => p,
        None => {
            // Pack-derivable scope (Pack/Action/Sensor) with a malformed owner
            // — refuse rather than silently bypass the cross-pack guard.
            if scope_requires_pack(artifact.scope) {
                return Err(ApiError::Forbidden(
                    "Artifact has malformed pack-scoped owner; mutation refused".to_string(),
                ));
            }
            // Identity/system-scoped artifact — no pack to compare against.
            return Ok(());
        }
    };
    let token_pack = execution_token_pack_ref(user).ok_or_else(|| {
        ApiError::Forbidden(
            "Execution token missing or malformed action_ref; cross-pack artifact mutation refused"
                .to_string(),
        )
    })?;
    if token_pack != artifact_pack
        && !(execution_has_standard_access(user)
            && execution_standard_pack_refs(user)
                .iter()
                .any(|pack_ref| pack_ref == artifact_pack))
    {
        return Err(ApiError::Forbidden(format!(
            "Execution token from pack '{}' cannot mutate artifact owned by pack '{}'",
            token_pack, artifact_pack
        )));
    }
    Ok(())
}

pub(crate) async fn artifact_read_context_for_user(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
) -> Result<Option<ArtifactReadContext>, ApiError> {
    if crate::recorded_consumers::is_recorded(user)? {
        // Recorded ownership is checked by the typed consumer, never flattened
        // into this human-IAM SQL projection.
        return Ok(None);
    }
    if user.claims.token_type == TokenType::Sensor {
        // Exact sensor selection uses its signed owner and workload fence.
        return Ok(None);
    }
    require_identity_artifact_credential(user)?;

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let identity = IdentityRepository::find_by_id(&state.db, identity_id)
        .await?
        .ok_or_else(|| ApiError::Unauthorized("Identity not found".to_string()))?;
    let identity_attributes = match identity.attributes {
        serde_json::Value::Object(map) => map.into_iter().collect(),
        _ => std::collections::HashMap::new(),
    };
    let grants = state.authorization_service().effective_grants(user).await?;

    Ok(Some(ArtifactReadContext {
        identity_id,
        identity_attributes,
        grants,
    }))
}

/// Resolve a read/write of `artifact` against the calling user.
///
/// Read access applies artifact execution-linkage rules first (for non-global
/// callers) and falls back to owner-path visibility only when no linkage
/// records exist. Non-read actions remain owner-path scoped.
///
/// Execution-token writes are additionally subject to the cross-pack guard:
/// the token's `action_ref` must live in the same pack as the artifact.
async fn authorize_artifact_action(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    action: Action,
    artifact: &attune_common::models::artifact::Artifact,
) -> Result<(), ApiError> {
    if crate::recorded_consumers::is_recorded(user)? {
        if action == Action::Read {
            return Box::pin(crate::recorded_consumers::artifact_read(
                &state.db,
                user,
                artifact.id,
            ))
            .await;
        }
        return Err(ApiError::Forbidden(
            "Recorded artifact writes require their effect transaction".into(),
        ));
    }
    if user.claims.token_type == TokenType::Sensor && action == Action::Read {
        return authorize_sensor_artifact_read(state, user, artifact.scope, &artifact.owner).await;
    }
    require_identity_artifact_credential(user)?;

    // Cross-pack write guard for execution tokens (writes only).
    if action != Action::Read {
        execution_token_cross_pack_guard(user, artifact)?;
    }

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let denied = || {
        ApiError::Forbidden(format!(
            "Insufficient permissions: artifacts:{}",
            action_name_lower(action)
        ))
    };

    if action == Action::Read {
        return Box::pin(crate::artifact_reads::ArtifactReads::authorize_detail(
            state, user, artifact,
        ))
        .await;
    }

    let ctx = artifact_authorization_context(identity_id, artifact);

    // Public artifacts: any matching `artifacts:<action>` grant suffices.
    if artifact.visibility == ArtifactVisibility::Public {
        return authz
            .authorize(
                user,
                AuthorizationCheck {
                    resource: Resource::Artifacts,
                    action,
                    context: ctx,
                },
            )
            .await;
    }

    // Private artifacts: load the caller's effective grants once and try the
    // permitted paths in order.
    let grants = authz.effective_grants(user).await?;

    // (a) A matching `artifacts:<action>` grant with an artifact target selector.
    let constrained_match = grants
        .iter()
        .any(|g| g.has_artifact_scope() && g.allows(Resource::Artifacts, action, &ctx));
    if constrained_match {
        return Ok(());
    }

    // (b) Identity-scoped private artifact: owner-only.
    if artifact.scope == OwnerType::Identity {
        if let Ok(owner_id) = artifact.owner.parse::<i64>() {
            if owner_id == identity_id {
                return Ok(());
            }
        }
        return Err(denied());
    }

    // (c) Pack/Action/Sensor-scoped: defer to parent-pack permissions. Reads
    //     require `packs:read`; writes require `packs:configure`.
    if let Some(pack_ref) = derive_pack_ref(artifact.scope, &artifact.owner) {
        let pack_action = match action {
            Action::Read => Action::Read,
            _ => Action::Configure,
        };
        let mut pack_ctx = AuthorizationContext::new(identity_id);
        pack_ctx.pack_ref = Some(pack_ref.to_string());
        pack_ctx.target_ref = Some(pack_ref.to_string());
        if grants
            .iter()
            .any(|g| g.allows(Resource::Packs, pack_action, &pack_ctx))
        {
            return Ok(());
        }
    }

    Err(denied())
}

async fn authorize_artifact_create(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    artifact_ref: &str,
    scope: OwnerType,
    owner: &str,
    visibility: ArtifactVisibility,
) -> Result<(), ApiError> {
    require_identity_artifact_credential(user)?;

    // Execution-token cross-pack guard for new artifacts. Standard access can
    // create artifacts scoped to the executing action/pack or workflow
    // action/pack; otherwise explicit permission-set grants are required and
    // still cannot cross the token's standard pack boundary.
    if user.claims.token_type == TokenType::Execution {
        if let Some(target_pack) = derive_pack_ref(scope, owner) {
            let token_pack = execution_token_pack_ref(user).ok_or_else(|| {
                ApiError::Forbidden(
                    "Execution token missing or malformed action_ref; cannot create pack-scoped artifact"
                        .to_string(),
                )
            })?;
            if token_pack != target_pack
                && !(execution_has_standard_access(user)
                    && execution_standard_pack_refs(user)
                        .iter()
                        .any(|pack_ref| pack_ref == target_pack))
            {
                return Err(ApiError::Forbidden(format!(
                    "Execution token from pack '{}' cannot create artifact owned by pack '{}'",
                    token_pack, target_pack
                )));
            }
        } else if scope_requires_pack(scope) {
            // Pack-derivable scope with malformed owner — refuse rather than
            // fall through to the standard RBAC path.
            return Err(ApiError::Forbidden(
                "Artifact owner is malformed for pack-scoped create; refused".to_string(),
            ));
        }
    }

    let identity_id = user
        .identity_id()
        .map_err(|_| ApiError::Unauthorized("Invalid user identity".to_string()))?;
    let authz = state.authorization_service();
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.target_ref = Some(artifact_ref.to_string());
    ctx.owner_type = Some(scope);
    ctx.owner_ref = Some(owner.to_string());
    ctx.visibility = Some(visibility);
    if let Some(pack_ref) = derive_pack_ref(scope, owner) {
        ctx.pack_ref = Some(pack_ref.to_string());
    }
    if scope == OwnerType::Identity {
        if let Ok(owner_id) = owner.parse::<i64>() {
            ctx.owner_identity_id = Some(owner_id);
        }
    }

    let denied = || {
        ApiError::Forbidden(format!(
            "Insufficient permissions: artifacts:create on owner '{}'",
            owner
        ))
    };

    // Public artifact creation: any matching `artifacts:create` grant suffices.
    if visibility == ArtifactVisibility::Public {
        return authz
            .authorize(
                user,
                AuthorizationCheck {
                    resource: Resource::Artifacts,
                    action: Action::Create,
                    context: ctx,
                },
            )
            .await;
    }

    // Private artifact creation: same constrained-grant rule as reads.
    let grants = authz.effective_grants(user).await?;

    let constrained_match = grants
        .iter()
        .any(|g| g.has_artifact_scope() && g.allows(Resource::Artifacts, Action::Create, &ctx));
    if constrained_match {
        return Ok(());
    }

    // Identity-scoped self-create.
    if scope == OwnerType::Identity {
        if let Ok(owner_id) = owner.parse::<i64>() {
            if owner_id == identity_id {
                return Ok(());
            }
        }
        return Err(denied());
    }

    // Pack-derived fallback: `packs:configure` on the parent pack.
    if let Some(pack_ref) = derive_pack_ref(scope, owner) {
        let mut pack_ctx = AuthorizationContext::new(identity_id);
        pack_ctx.pack_ref = Some(pack_ref.to_string());
        pack_ctx.target_ref = Some(pack_ref.to_string());
        if grants
            .iter()
            .any(|g| g.allows(Resource::Packs, Action::Configure, &pack_ctx))
        {
            return Ok(());
        }
    }

    Err(denied())
}

fn require_identity_artifact_credential(user: &AuthenticatedUser) -> ApiResult<()> {
    match user.claims.token_type {
        TokenType::Access | TokenType::Execution => Ok(()),
        _ => Err(ApiError::Forbidden(
            "This artifact operation requires an identity or execution credential".into(),
        )),
    }
}

async fn authorize_runtime_log_metadata(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    header: &attune_common::repositories::artifact::ArtifactMetadataRow,
) -> ApiResult<()> {
    if user.claims.token_type == TokenType::Sensor {
        authorize_sensor_artifact_read(state, user, header.scope, &header.owner).await
    } else {
        crate::artifact_reads::ArtifactReads::new(state, user)
            .await?
            .authorize_metadata_header(header.id, header.classification)
            .await
    }
}

async fn authorize_sensor_artifact_read(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    scope: OwnerType,
    owner: &str,
) -> ApiResult<()> {
    use attune_common::repositories::sensor_workload::SensorWorkloadRepository;
    authorize_sensor_artifact_owner(user, scope, owner)?;
    let denied = || ApiError::Forbidden("Artifact sensor workload is unavailable".into());
    let fence = user.sensor_workload_fence().map_err(|_| denied())?;
    let pack_ref = user.claims.sensor_pack_ref().map_err(|_| denied())?;
    if !SensorWorkloadRepository::is_current_fence_for_sensor_scope(
        &state.db, fence, owner, pack_ref,
    )
    .await?
    {
        return Err(denied());
    }
    authorize_sensor_artifact_owner(user, scope, owner)
}

fn authorize_sensor_artifact_owner(
    user: &AuthenticatedUser,
    scope: OwnerType,
    owner: &str,
) -> ApiResult<()> {
    if scope != OwnerType::Sensor
        || user.claims.sensor_ref().ok() != Some(owner)
        || user.claims.sensor_pack_ref().ok().is_none()
        || user.claims.exp <= chrono::Utc::now().timestamp()
    {
        return Err(ApiError::Forbidden(
            "Artifact is outside the sensor credential scope".into(),
        ));
    }
    Ok(())
}

fn artifact_authorization_context(
    identity_id: i64,
    artifact: &attune_common::models::artifact::Artifact,
) -> AuthorizationContext {
    let mut ctx = AuthorizationContext::new(identity_id);
    ctx.target_id = Some(artifact.id);
    ctx.target_ref = Some(artifact.r#ref.clone());
    ctx.owner_type = Some(artifact.scope);
    ctx.owner_ref = Some(artifact.owner.clone());
    ctx.visibility = Some(artifact.visibility);
    if let Some(pack_ref) = derive_pack_ref(artifact.scope, &artifact.owner) {
        ctx.pack_ref = Some(pack_ref.to_string());
    }
    if artifact.scope == OwnerType::Identity {
        if let Ok(owner_id) = artifact.owner.parse::<i64>() {
            ctx.owner_identity_id = Some(owner_id);
        }
    }
    ctx
}

fn action_name_lower(action: Action) -> &'static str {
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
}

pub(crate) fn sensor_log_artifact_parts(artifact_ref: &str) -> Option<(String, &'static str)> {
    let rest = artifact_ref.strip_prefix("sensor.")?;
    if let Some(sensor_ref) = rest.strip_suffix(".stdout") {
        Some((sensor_ref.to_string(), "stdout"))
    } else {
        rest.strip_suffix(".stderr")
            .map(|sensor_ref| (sensor_ref.to_string(), "stderr"))
    }
}

async fn authorize_sensor_log_version_content(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    artifact: &attune_common::models::artifact::Artifact,
    version_id: i64,
) -> ApiResult<()> {
    use attune_common::repositories::sensor_schema::SensorSchemaRepository;
    let selected = ArtifactVersionRepository::find_by_id(&state.db, version_id)
        .await?
        .ok_or_else(|| ApiError::Forbidden("Log version is unavailable".into()))?;
    if selected
        .meta
        .as_ref()
        .and_then(|meta| meta.get("log_encoding"))
        .is_some()
    {
        return Err(ApiError::Forbidden(
            "Encrypted log delivery requires a sealed frame decoder".into(),
        ));
    }
    // Mutable artifact metadata cannot erase a version's recorded source.
    if let Some((binding_id, _)) =
        SensorSchemaRepository::find_log_generation(&state.db, version_id).await?
    {
        let (binding, _) = SensorSchemaRepository::find_by_binding_id(&state.db, binding_id)
            .await?
            .ok_or_else(|| ApiError::Forbidden("Sensor log generation has expired".into()))?;
        crate::secret_disclosure::authorize_sensor_runtime_log(
            state,
            user,
            version_id,
            &binding.executable.sensor.r#ref,
        )
        .await?;
    } else if sensor_log_artifact_parts(&artifact.r#ref).is_some()
        || (artifact.scope == OwnerType::Sensor
            && artifact.classification == ArtifactClassification::RuntimeLog)
    {
        return Err(ApiError::Forbidden(
            "Sensor log disclosure requires its admitted generation".into(),
        ));
    }
    Ok(())
}

fn serve_empty_sensor_log(
    artifact_ref: &str,
    request_headers: &HeaderMap,
) -> ApiResult<axum::response::Response> {
    serve_sensor_log_bytes(artifact_ref, Vec::new(), request_headers)
}

fn serve_sensor_log_bytes(
    artifact_ref: &str,
    bytes: Vec<u8>,
    request_headers: &HeaderMap,
) -> ApiResult<axum::response::Response> {
    serve_bytes(
        bytes,
        "text/plain; charset=utf-8".to_string(),
        format!("{}.log", artifact_ref.replace('.', "_")),
        request_headers,
    )
}

/// Serve a file-backed artifact version from disk.
async fn serve_file_from_disk(
    artifacts_dir: &str,
    file_path: &str,
    artifact_ref: &str,
    version: i64,
    content_type: Option<&str>,
    request_headers: &HeaderMap,
) -> ApiResult<axum::response::Response> {
    let transport = VolumeTransport::new(artifacts_dir);
    let wait_deadline = Instant::now() + Duration::from_millis(500);

    while !transport
        .file_exists(file_path)
        .await
        .map_err(|error| ApiError::Forbidden(error.to_string()))?
    {
        if Instant::now() >= wait_deadline {
            return Err(ApiError::NotFound(format!(
                "File for version {} of artifact '{}' not found on disk (expected at '{}')",
                version, artifact_ref, file_path,
            )));
        }

        sleep(Duration::from_millis(25)).await;
    }

    let size = transport
        .file_size(file_path)
        .await
        .map_err(|error| match error {
            attune_common::error::Error::PermissionDenied(message) => ApiError::Forbidden(message),
            other => ApiError::InternalServerError(other.to_string()),
        })?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact file '{file_path}' not found")))?;
    let range = match resolve_range(request_headers, size) {
        Ok(range) => range,
        Err(message) => return Ok(range_not_satisfiable(size, message)),
    };
    let reader = transport
        .open_reader(file_path, range.start)
        .await
        .map_err(|error| match error {
            attune_common::error::Error::PermissionDenied(message) => ApiError::Forbidden(message),
            other => ApiError::InternalServerError(other.to_string()),
        })?;

    let ct = content_type
        .unwrap_or("application/octet-stream")
        .to_string();
    let filename = format!(
        "{}_v{}.{}",
        artifact_ref.replace('.', "_"),
        version,
        extension_from_content_type(&ct),
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        ct.parse()
            .map_err(|_| ApiError::InternalServerError("Invalid artifact content type".into()))?,
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{filename}\"")
            .parse()
            .unwrap(),
    );
    insert_range_headers(&mut headers, range, size);
    use futures::StreamExt;
    let reader = tokio_util::io::ReaderStream::with_capacity(reader.take(range.len()), 64 * 1024)
        .map_err(|error| attune_common::blob_store::BlobStoreError::Interrupted(error.to_string()))
        .boxed();
    let body = attune_common::blob_store::verify_reader(reader, range.len(), None);
    Ok((range_status(range), headers, Body::from_stream(body)).into_response())
}

#[derive(Clone, Copy)]
struct PendingLogDownload(i64, LogStreamBackend);

async fn authorize_pending_log_download(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    artifact: &attune_common::models::Artifact,
    selected: &attune_common::models::ArtifactVersion,
    pin: PendingLogDownload,
) -> ApiResult<crate::receipt_disclosure::SharedHumanReceiptGuard> {
    let denied = || ApiError::Forbidden("Log download source changed".into());
    let mut seal_race = None;
    for _ in 0..2 {
        let current = ArtifactVersionRepository::find_by_id(&state.db, selected.id)
            .await?
            .ok_or_else(denied)?;
        if let Some(error) = seal_race.take() {
            if current.body_state != Some(ArtifactBodyState::Ready) {
                return Err(error);
            }
        }
        match authorize_artifact_delivery_with_receipts(state, user, artifact, &current).await {
            Err(error @ (ApiError::Forbidden(_) | ApiError::NotFound(_)))
                if current.body_state == Some(ArtifactBodyState::Pending) =>
            {
                seal_race = Some(error);
            }
            Ok(receipts) => {
                let mut guard = receipts.lock().await;
                let stream = LogStreamRepository::find_by_artifact_version_with_conn(
                    guard.connection(),
                    selected.id,
                )
                .await?;
                if !same_live_artifact_source(
                    selected,
                    &current,
                    Some((pin.0, pin.1)),
                    stream.as_ref(),
                ) {
                    return Err(denied());
                }
                drop(guard);
                return Ok(receipts);
            }
            Err(error) => return Err(error),
        }
    }
    Err(seal_race.unwrap_or_else(denied))
}

/// A pending sensor log exposes its attached stream, never uncommitted
/// staging bytes. Callers have authorized the selected stream before entry.
async fn pending_sensor_log_response(
    state: &AppState,
    artifact: &attune_common::models::Artifact,
    version: &attune_common::models::ArtifactVersion,
    headers: &HeaderMap,
) -> ApiResult<Option<axum::response::Response>> {
    use crate::routes::internal_files::{
        map_log_stream_read_error, resolve_shared_file_log_snapshot, stream_log_stream,
        stream_shared_file_log,
    };
    use attune_common::{blob_store::ByteRange, models::LogStreamBackend};

    let Some(file_path) = version.file_path.as_deref() else {
        return Ok(None);
    };
    if version.body_state != Some(ArtifactBodyState::Pending)
        || artifact.classification != ArtifactClassification::RuntimeLog
        || version.execution.is_some()
    {
        return Ok(None);
    }
    let Some(stream) = LogStreamRepository::find_by_artifact_version(&state.db, version.id).await?
    else {
        return Ok(None);
    };
    let pin = PendingLogDownload(stream.id, stream.backend);
    let pin_response = |mut response: axum::response::Response| {
        response.extensions_mut().insert(pin);
        Some(response)
    };
    if stream.backend == LogStreamBackend::SharedFile && !stream.sealed {
        let response = serve_file_from_disk(
            &state.config.artifacts_dir,
            file_path,
            &artifact.r#ref,
            version.version,
            version.content_type.as_deref(),
            headers,
        )
        .await?;
        return Ok(pin_response(response));
    }
    let size = u64::try_from(stream.total_bytes)
        .map_err(|_| ApiError::InternalServerError("Invalid log size".into()))?;
    let range = match resolve_range(headers, size) {
        Ok(range) => range,
        Err(message) => return Ok(pin_response(range_not_satisfiable(size, message))),
    };
    let map_read_error = |error| {
        let (status, message) = map_log_stream_read_error(error);
        if status == StatusCode::NOT_FOUND {
            ApiError::NotFound(message)
        } else {
            ApiError::InternalServerError(message)
        }
    };
    let reader: attune_common::blob_store::BlobReader = if range.len() == 0 {
        Box::pin(futures::stream::empty())
    } else {
        let snapshot = ByteRange {
            start: range.start,
            end: range.end,
        };
        if stream.backend == LogStreamBackend::SharedFile {
            let shared = resolve_shared_file_log_snapshot(state, &stream)
                .await
                .map_err(map_read_error)?;
            stream_shared_file_log(&state.config.artifacts_dir, true, shared, Some(snapshot))
                .await
                .map_err(map_read_error)?
        } else {
            stream_log_stream(state, stream.id, Some(snapshot))
                .await
                .map_err(map_read_error)?
        }
    };
    artifact_object_response(version, &artifact.r#ref, range, size, reader).map(pin_response)
}

async fn serve_object_body(
    state: &AppState,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    artifact_ref: &str,
    request_headers: &HeaderMap,
) -> ApiResult<axum::response::Response> {
    let size = u64::try_from(version.size_bytes.ok_or_else(|| {
        ApiError::InternalServerError("Ready artifact has no recorded size".to_string())
    })?)
    .map_err(|_| {
        ApiError::InternalServerError("Ready artifact has a negative recorded size".to_string())
    })?;
    let range = match resolve_range(request_headers, size) {
        Ok(range) => range,
        Err(message) => return Ok(range_not_satisfiable(size, message)),
    };
    let reader = crate::routes::internal_files::stream_object_body(state, version, range.bytes)
        .await
        .map_err(|(status, message)| match status {
            StatusCode::NOT_FOUND => ApiError::NotFound(message),
            StatusCode::CONFLICT => ApiError::Conflict(message),
            _ => ApiError::InternalServerError(message),
        })?;
    artifact_object_response(version, artifact_ref, range, size, reader)
}

fn artifact_object_response(
    version: &attune_common::models::ArtifactVersion,
    artifact_ref: &str,
    range: crate::http_range::ResolvedRange,
    size: u64,
    reader: attune_common::blob_store::BlobReader,
) -> ApiResult<axum::response::Response> {
    let content_type = version
        .content_type
        .clone()
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let filename = format!(
        "{}_v{}.{}",
        artifact_ref.replace('.', "_"),
        version.version,
        extension_from_content_type(&content_type),
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        content_type
            .parse()
            .map_err(|_| ApiError::InternalServerError("Invalid artifact content type".into()))?,
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{filename}\"")
            .parse()
            .unwrap(),
    );
    insert_range_headers(&mut headers, range, size);
    Ok((range_status(range), headers, Body::from_stream(reader)).into_response())
}

async fn delete_version_body(
    state: &AppState,
    version: &attune_common::models::artifact_version::ArtifactVersion,
) -> ApiResult<()> {
    if version.object_key.is_some() {
        // The metadata DELETE trigger enqueues each exact provider version.
        // Provider I/O belongs to the supervisor, never this request path.
        return Ok(());
    }

    if let Some(file_path) = version.file_path.as_deref() {
        VolumeTransport::new(&state.config.artifacts_dir)
            .delete_file(file_path)
            .await
            .map_err(|error| ApiError::InternalServerError(error.to_string()))?;
    }
    Ok(())
}

/// Serve a DB-stored artifact version (BYTEA or JSON content).
fn serve_db_content(
    artifact_ref: &str,
    version: i64,
    ver: &attune_common::models::artifact_version::ArtifactVersion,
    request_headers: &HeaderMap,
) -> ApiResult<axum::response::Response> {
    // For binary content
    if let Some(ref bytes) = ver.content {
        let ct = ver
            .content_type
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string());

        let filename = format!(
            "{}_v{}.{}",
            artifact_ref.replace('.', "_"),
            version,
            extension_from_content_type(&ct),
        );

        return serve_bytes(bytes.clone(), ct, filename, request_headers);
    }

    // For JSON content, serialize and return
    if let Some(ref json) = ver.content_json {
        let bytes = serde_json::to_vec_pretty(json).map_err(|e| {
            ApiError::InternalServerError(format!("Failed to serialize JSON: {}", e))
        })?;

        let ct = ver
            .content_type
            .clone()
            .unwrap_or_else(|| "application/json".to_string());

        let filename = format!("{}_v{}.json", artifact_ref.replace('.', "_"), version);

        return serve_bytes(bytes, ct, filename, request_headers);
    }

    Err(ApiError::NotFound(format!(
        "Version {} of artifact '{}' has no downloadable content",
        version, artifact_ref,
    )))
}

fn serve_bytes(
    bytes: Vec<u8>,
    content_type: String,
    filename: String,
    request_headers: &HeaderMap,
) -> ApiResult<axum::response::Response> {
    let size = bytes.len() as u64;
    let range = match resolve_range(request_headers, size) {
        Ok(range) => range,
        Err(message) => return Ok(range_not_satisfiable(size, message)),
    };
    let body = Bytes::from(bytes).slice(range.start as usize..range.end as usize);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        content_type
            .parse()
            .map_err(|_| ApiError::InternalServerError("Invalid artifact content type".into()))?,
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{filename}\"")
            .parse()
            .map_err(|_| ApiError::InternalServerError("Invalid artifact filename".into()))?,
    );
    insert_range_headers(&mut headers, range, size);
    Ok((range_status(range), headers, Body::from(body)).into_response())
}

// ============================================================================
// SSE file streaming
// ============================================================================

/// Internal state machine for the `stream_artifact` SSE generator.
///
/// We use `futures::stream::unfold` instead of `async_stream::stream!` to avoid
/// adding an external dependency.
enum TailState {
    /// Reading immutable segments committed through the API.
    Segmented {
        state: Arc<AppState>,
        stream_id: i64,
        execution_id: Option<i64>,
        next_sequence: i64,
        idle_count: u32,
    },
    /// Waiting for the file to appear on disk.
    WaitingForFile {
        file_path: String,
        execution_id: Option<i64>,
        db: sqlx::PgPool,
        started: tokio::time::Instant,
    },
    /// File exists — send initial content.
    SendInitial {
        file_path: String,
        execution_id: Option<i64>,
        db: sqlx::PgPool,
    },
    /// Tailing the file for new bytes.
    Tailing {
        file_path: String,
        execution_id: Option<i64>,
        db: sqlx::PgPool,
        offset: u64,
        idle_count: u32,
    },
    /// Stream has ended — return `None` to close.
    Finished,
}

/// How long to wait for the file to appear on disk.
const STREAM_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// How often to poll for new bytes / file existence.
const STREAM_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// After this many consecutive empty polls we check whether the execution
/// is done and, if so, terminate the stream.
const STREAM_IDLE_CHECKS_BEFORE_DONE: u32 = 6; // 3 seconds of no new data

fn artifact_stream_error_event(
    code: &'static str,
    message: &'static str,
    retryable: bool,
) -> Event {
    let payload = serde_json::json!({
        "code": code,
        "message": message,
        "retryable": retryable,
    });
    Event::default().event("error").data(payload.to_string())
}

/// Check whether the given execution has reached a terminal status.
async fn is_execution_terminal(db: &sqlx::PgPool, execution_id: Option<i64>) -> bool {
    let Some(exec_id) = execution_id else {
        return false;
    };
    match sqlx::query_scalar::<_, String>("SELECT status::text FROM execution WHERE id = $1")
        .bind(exec_id)
        .fetch_optional(db)
        .await
    {
        Ok(Some(status)) => matches!(
            status.as_str(),
            "succeeded" | "failed" | "timeout" | "canceled" | "abandoned"
        ),
        Ok(None) => true, // execution deleted — treat as done
        Err(_) => false,  // DB error — keep tailing
    }
}

/// Do one final read from `offset` to EOF and return the new bytes (if any).
async fn final_read_bytes(
    full_path: &std::path::Path,
    offset: u64,
    sealed_bytes: Option<i64>,
) -> std::io::Result<Option<(String, u64)>> {
    let mut file = tokio::fs::File::open(full_path).await?;
    let metadata = file.metadata().await?;
    reject_hard_linked_regular_file(full_path, &metadata).map_err(std::io::Error::other)?;
    let (end, _) = tail_extent(metadata.len(), sealed_bytes)?;
    let remaining = end.checked_sub(offset).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "Artifact shrank during streaming",
        )
    })?;
    if remaining == 0 {
        return Ok(None);
    }
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let size = remaining.min(STREAM_CHUNK_BYTES as u64);
    let mut tail = vec![0; size as usize];
    file.read_exact(&mut tail).await?;
    Ok(Some((String::from_utf8_lossy(&tail).into_owned(), size)))
}

fn tail_extent(local_size: u64, sealed_bytes: Option<i64>) -> std::io::Result<(u64, bool)> {
    let Some(total) = sealed_bytes else {
        return Ok((local_size, false));
    };
    u64::try_from(total)
        .ok()
        .filter(|total| *total <= local_size)
        .map(|total| (total, true))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Shared log is shorter than its sealed byte count",
            )
        })
}

async fn shared_tail_seal(
    db: &sqlx::PgPool,
    shared_stream: Option<i64>,
) -> Result<Option<i64>, Event> {
    let Some(id) = shared_stream else {
        return Ok(None);
    };
    let stream = LogStreamRepository::find_by_id_in_pool(db, id)
        .await
        .map_err(|_| {
            artifact_stream_error_event(
                "artifact_stream_read_failed",
                "The shared log stream could not be read",
                true,
            )
        })?;
    Ok(stream.sealed.then_some(stream.total_bytes))
}

async fn tail_snapshot<E>(
    file: &tokio::fs::File,
    read_seal: impl std::future::Future<Output = Result<Option<i64>, E>>,
) -> Result<(Option<i64>, std::io::Result<std::fs::Metadata>), E> {
    // An append followed by a seal may complete during the database lookup.
    let sealed_bytes = read_seal.await?;
    Ok((sealed_bytes, file.metadata().await))
}

fn invalid_sealed_tail_extent() -> Event {
    artifact_stream_error_event(
        "artifact_stream_read_failed",
        "The shared log is shorter than its sealed byte count",
        true,
    )
}

async fn read_tail_chunk(
    file: tokio::fs::File,
    available: u64,
    sealed: bool,
) -> std::io::Result<Vec<u8>> {
    let size = available.min(STREAM_CHUNK_BYTES as u64) as usize;
    if sealed {
        let mut bytes = vec![0; size];
        file.take(size as u64).read_exact(&mut bytes).await?;
        return Ok(bytes);
    }
    let mut bytes = Vec::with_capacity(size);
    file.take(size as u64).read_to_end(&mut bytes).await?;
    Ok(bytes)
}

async fn checked_tail_path(
    artifacts_dir: &std::path::Path,
    file_path: &str,
) -> Result<std::path::PathBuf, String> {
    let relative = ValidatedRelativePath::new(file_path).map_err(|error| error.to_string())?;
    resolve_checked_path(artifacts_dir, &relative)
        .await
        .map_err(|error| error.to_string())
}

/// Stream the latest file-backed artifact version as Server-Sent Events.
///
/// The endpoint:
/// 1. Streams committed immutable log segments when the version has an
///    object-segment log stream.
/// 2. For published objects, emits a UTF-8 text preview as `content` and
///    `append` chunks, then `done` at EOF. Recorded credentials can preview
///    published files with a `text/` content type prefix or `application/json`.
///    Use the download endpoint for other recorded files or for exact bytes.
/// 3. For eligible shared files, waits for the file and tails appended bytes.
/// 4. Attached shared logs end with `done` after sealing and draining their final
///    bytes. Other shared-file tails end after several idle checks once the linked
///    execution finishes, or after an idle grace period when there is no execution.
/// 5. If the client disconnects the stream is cleaned up automatically.
///
/// **Event types** (SSE `event:` field):
/// - `content`  – initial text chunk
/// - `append`   – subsequent text chunk
/// - `waiting`  – an eligible shared file is being opened or was truncated.
///                Replace the preview buffer on the next `content` event.
/// - `done`     – no more data expected; stream will close
/// - `error`    – something went wrong; `data` contains a human-readable message
#[utoipa::path(
    get,
    path = "/api/v1/artifacts/{id}/stream",
    tag = "artifacts",
    params(
        ArtifactContentSelector,
        ("id" = i64, Path, description = "Artifact ID"),
    ),
    responses(
        (status = 200, description = "SSE stream of file content", content_type = "text/event-stream"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Artifact not found or not file-backed"),
        (status = 409, description = "Artifact file has not been published"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn stream_artifact(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(id): Path<i64>,
    Query(selector): Query<ArtifactContentSelector>,
) -> ApiResult<axum::response::Response> {
    if crate::recorded_consumers::is_recorded(&user)? {
        let candidate_id = ArtifactVersionRepository::find_selection_identity(&state.db, id, None)
            .await?
            .ok_or_else(|| ApiError::NotFound("Log version unavailable".into()))?;
        if selector
            .version_id
            .is_some_and(|expected| expected != candidate_id)
        {
            return Err(ApiError::NotFound("Artifact version not found".into()));
        }
        let candidate = ArtifactVersionRepository::find_by_id(&state.db, candidate_id)
            .await?
            .ok_or_else(|| ApiError::NotFound("Log version unavailable".into()))?;
        if candidate.artifact != id {
            return Err(ApiError::NotFound("Log version unavailable".into()));
        }
        if candidate
            .meta
            .as_ref()
            .and_then(|meta| meta.get("log_encoding"))
            .and_then(serde_json::Value::as_str)
            == Some(attune_common::runtime_read_log::ENCODING)
        {
            let pin = crate::live_logs::LogPin::select(&state, &user, candidate).await?;
            return Ok(verified_body_sse(pin.response(state, user).await?));
        }
        let (artifact, selected, captured) = crate::recorded_reads::version_with_id(
            &state.db,
            &user,
            id,
            Some(candidate.version),
            Some(candidate.id),
            state.config.security.encryption_key.as_deref(),
        )
        .await?;
        ensure_selected_version_id(&selector, &selected)?;
        if selected.body_state != Some(ArtifactBodyState::Ready)
            || !selected
                .content_type
                .as_deref()
                .is_some_and(|ct| ct.starts_with("text/") || ct == "application/json")
        {
            return Err(ApiError::Forbidden(
                "Recorded SSE requires an immutable ready text version".into(),
            ));
        }
        let response = if let Some(response) =
            protected_file_response(&state, &user, &selected, &HeaderMap::new()).await?
        {
            response
        } else if crate::recorded_reads::encrypted_manifest(&selected).is_some() {
            crate::recorded_reads::sealed_log_response(&state, &selected).await?
        } else {
            serve_object_body(&state, &selected, &artifact.r#ref, &HeaderMap::new()).await?
        };
        let response =
            crate::recorded_reads::guard_download(state, user, captured, response).await?;
        return Ok(verified_body_sse(response));
    }
    // --- resolve artifact + latest version ---------------------------------
    let artifact = ArtifactRepository::find_by_id(&state.db, id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact with ID {} not found", id)))?;

    if !is_file_backed_type(artifact.r#type) {
        return Err(ApiError::BadRequest(format!(
            "Artifact '{}' is type {:?} which is not file-backed. \
             Use the download endpoint instead.",
            artifact.r#ref, artifact.r#type,
        )));
    }

    let read_ctx = artifact_read_context_for_user(&state, &user).await?;
    let latest = match &read_ctx {
        Some(ctx) => ArtifactVersionRepository::find_latest_readable(&state.db, id, ctx).await?,
        None => ArtifactVersionRepository::find_latest(&state.db, id).await?,
    };
    let ver = match latest {
        Some(ver) => ver,
        None => {
            if read_ctx.is_some()
                && ArtifactVersionRepository::find_latest(&state.db, id)
                    .await?
                    .is_some()
            {
                return Err(ApiError::NotFound(format!(
                    "No readable versions found for artifact {}",
                    id
                )));
            }
            return Err(ApiError::NotFound(format!(
                "No versions found for artifact {}",
                id
            )));
        }
    };

    ensure_selected_version_id(&selector, &ver)?;
    // The typed live-log pin performs complete selected-version disclosure,
    // including reauthorization when sealing races pending discovery.
    if user.claims.token_type == TokenType::Access
        && ver
            .meta
            .as_ref()
            .and_then(|meta| meta.get("log_encoding"))
            .and_then(serde_json::Value::as_str)
            == Some(attune_common::runtime_read_log::ENCODING)
    {
        let pin = crate::live_logs::LogPin::select(&state, &user, ver)
            .await
            .map_err(|error| {
                crate::artifact_reads::mask_detail_denial(
                    error,
                    format!("Artifact with ID {} not found", id),
                )
            })?;
        return Ok(verified_body_sse(pin.response(state, user).await?));
    }
    authorize_selected_artifact_version(&state, &user, &artifact, &ver).await?;
    if protected_log_marker(&ver) {
        return Ok(verified_body_sse(
            download_human_encrypted_log(state, user, artifact, ver).await?,
        ));
    }
    if let Some(response) = protected_file_response(&state, &user, &ver, &HeaderMap::new()).await? {
        return Ok(verified_body_sse(response));
    }
    let artifacts_dir = std::path::PathBuf::from(&state.config.artifacts_dir);
    authorize_sensor_log_version_content(&state, &user, &artifact, ver.id).await?;
    let execution_id = ver.execution;
    let log_stream = LogStreamRepository::find_by_artifact_version(&state.db, ver.id).await?;
    if log_stream.is_none() {
        require_published_file(&ver)?;
        if ver.body_state == Some(ArtifactBodyState::Ready) {
            let response =
                serve_object_body(&state, &ver, &artifact.r#ref, &HeaderMap::new()).await?;
            let (parts, body) = response.into_parts();
            let guarded =
                crate::recorded_reads::guarded_chunks(body.into_data_stream(), move || {
                    let (state, user, artifact, ver) =
                        (state.clone(), user.clone(), artifact.clone(), ver.clone());
                    async move {
                        authorize_artifact_stream_frame(&state, &user, &artifact, &ver, None)
                            .await
                            .map_err(|_| {
                                std::io::Error::other("Artifact stream authority unavailable")
                            })
                    }
                });
            return Ok(verified_body_sse(axum::response::Response::from_parts(
                parts,
                Body::from_stream(guarded),
            )));
        }
    }
    let selected_version = ver.clone();
    let stream_pin = log_stream
        .as_ref()
        .map(|stream| (stream.id, stream.backend));
    let shared_stream = stream_pin
        .filter(|(_, backend)| *backend == LogStreamBackend::SharedFile)
        .map(|(id, _)| id);

    // --- build the SSE stream via unfold -----------------------------------
    let initial_state = match log_stream {
        Some(log_stream) if log_stream.backend == LogStreamBackend::ObjectSegments => {
            TailState::Segmented {
                state: state.clone(),
                stream_id: log_stream.id,
                execution_id,
                next_sequence: 0,
                idle_count: 0,
            }
        }
        _ => {
            let file_path = ver.file_path.ok_or_else(|| {
                ApiError::NotFound(format!(
                    "Latest version of artifact '{}' has no file_path allocated",
                    artifact.r#ref,
                ))
            })?;
            checked_tail_path(&artifacts_dir, &file_path)
                .await
                .map_err(ApiError::Forbidden)?;
            TailState::WaitingForFile {
                file_path,
                execution_id,
                db: state.db.clone(),
                started: tokio::time::Instant::now(),
            }
        }
    };

    let stream_artifacts_dir = artifacts_dir.clone();
    let stream = futures::stream::unfold(initial_state, move |state| {
        let artifacts_dir = stream_artifacts_dir.clone();
        async move {
            match state {
                TailState::Finished => None,

                TailState::Segmented {
                    state,
                    stream_id,
                    execution_id,
                    next_sequence,
                    mut idle_count,
                } => {
                    if idle_count > 0 {
                        tokio::time::sleep(STREAM_POLL_INTERVAL).await;
                    }
                    match LogStreamRepository::find_segment_by_sequence(
                        &state.db,
                        stream_id,
                        next_sequence,
                    )
                    .await
                    {
                        Ok(Some(segment)) => {
                            let reader = match super::internal_files::stream_log_segments(
                                &state,
                                vec![segment],
                                None,
                                false,
                            ) {
                                Ok(reader) => reader,
                                Err(_) => {
                                    return Some((
                                        Ok::<_, std::convert::Infallible>(
                                            artifact_stream_error_event(
                                                "artifact_stream_read_failed",
                                                "The artifact log segment could not be read",
                                                true,
                                            ),
                                        ),
                                        TailState::Finished,
                                    ));
                                }
                            };
                            let bytes = match reader
                                .try_fold(Vec::new(), |mut bytes, chunk| async move {
                                    bytes.extend_from_slice(&chunk);
                                    Ok(bytes)
                                })
                                .await
                            {
                                Ok(bytes) => bytes,
                                Err(_) => {
                                    return Some((
                                        Ok(artifact_stream_error_event(
                                            "artifact_stream_read_failed",
                                            "The artifact log segment could not be read",
                                            true,
                                        )),
                                        TailState::Finished,
                                    ));
                                }
                            };
                            let event = if next_sequence == 0 {
                                "content"
                            } else {
                                "append"
                            };
                            Some((
                                Ok(Event::default()
                                    .event(event)
                                    .data(String::from_utf8_lossy(&bytes))),
                                TailState::Segmented {
                                    state,
                                    stream_id,
                                    execution_id,
                                    next_sequence: next_sequence + 1,
                                    idle_count: 0,
                                },
                            ))
                        }
                        Ok(None) => {
                            idle_count += 1;
                            let stream =
                                LogStreamRepository::find_by_id_in_pool(&state.db, stream_id).await;
                            let done = match stream {
                                Ok(stream) => {
                                    stream.sealed
                                        || (idle_count >= STREAM_IDLE_CHECKS_BEFORE_DONE
                                            && is_execution_terminal(&state.db, execution_id).await)
                                }
                                Err(_) => false,
                            };
                            if done {
                                Some((
                                    Ok(Event::default()
                                        .event("done")
                                        .data("Execution complete - stream closed")),
                                    TailState::Finished,
                                ))
                            } else {
                                Some((
                                    Ok(Event::default().comment("no-change")),
                                    TailState::Segmented {
                                        state,
                                        stream_id,
                                        execution_id,
                                        next_sequence,
                                        idle_count,
                                    },
                                ))
                            }
                        }
                        Err(_) => Some((
                            Ok(artifact_stream_error_event(
                                "artifact_stream_read_failed",
                                "The artifact log stream could not be read",
                                true,
                            )),
                            TailState::Finished,
                        )),
                    }
                }

                // ---- Phase 1: wait for the file to appear ----
                TailState::WaitingForFile {
                    file_path,
                    execution_id,
                    db,
                    started,
                } => {
                    let full_path = match checked_tail_path(&artifacts_dir, &file_path).await {
                        Ok(path) => path,
                        Err(_) => {
                            return Some((
                                Ok(artifact_stream_error_event(
                                    "artifact_stream_invalid",
                                    "The artifact stream path is invalid",
                                    false,
                                )),
                                TailState::Finished,
                            ));
                        }
                    };
                    if full_path.exists() {
                        let next = TailState::SendInitial {
                            file_path,
                            execution_id,
                            db,
                        };
                        Some((
                            Ok(Event::default()
                                .event("waiting")
                                .data("File found — loading content")),
                            next,
                        ))
                    } else if started.elapsed() > STREAM_MAX_WAIT {
                        Some((
                            Ok(artifact_stream_error_event(
                                "artifact_stream_missing",
                                "The artifact file was not created before the wait expired",
                                false,
                            )),
                            TailState::Finished,
                        ))
                    } else {
                        tokio::time::sleep(STREAM_POLL_INTERVAL).await;
                        Some((
                            Ok(Event::default()
                                .event("waiting")
                                .data("File not yet available — waiting for worker to create it")),
                            TailState::WaitingForFile {
                                file_path,
                                execution_id,
                                db,
                                started,
                            },
                        ))
                    }
                }

                // ---- Phase 2: read and send current file content ----
                TailState::SendInitial {
                    file_path,
                    execution_id,
                    db,
                } => {
                    let full_path = match checked_tail_path(&artifacts_dir, &file_path).await {
                        Ok(path) => path,
                        Err(_) => {
                            return Some((
                                Ok(artifact_stream_error_event(
                                    "artifact_stream_invalid",
                                    "The artifact stream path is invalid",
                                    false,
                                )),
                                TailState::Finished,
                            ));
                        }
                    };
                    match tokio::fs::File::open(&full_path).await {
                        Ok(file) => {
                            let (sealed_bytes, metadata) =
                                match tail_snapshot(&file, shared_tail_seal(&db, shared_stream))
                                    .await
                                {
                                    Ok(snapshot) => snapshot,
                                    Err(event) => return Some((Ok(event), TailState::Finished)),
                                };
                            let metadata = match metadata {
                                Ok(metadata) => metadata,
                                Err(_) => {
                                    return Some((
                                        Ok(artifact_stream_error_event(
                                            "artifact_stream_read_failed",
                                            "The artifact stream could not be read",
                                            true,
                                        )),
                                        TailState::Finished,
                                    ));
                                }
                            };
                            if reject_hard_linked_regular_file(&full_path, &metadata).is_err() {
                                return Some((
                                    Ok(artifact_stream_error_event(
                                        "artifact_stream_invalid",
                                        "The artifact file is not safe to stream",
                                        false,
                                    )),
                                    TailState::Finished,
                                ));
                            }
                            let (end, sealed) = match tail_extent(metadata.len(), sealed_bytes) {
                                Ok(extent) => extent,
                                Err(_) => {
                                    return Some((
                                        Ok(invalid_sealed_tail_extent()),
                                        TailState::Finished,
                                    ))
                                }
                            };
                            match read_tail_chunk(file, end, sealed).await {
                                Ok(buf) => {
                                    let offset = buf.len() as u64;
                                    debug!(
                                        "artifact stream: sent initial {} bytes for '{}'",
                                        offset, file_path,
                                    );
                                    Some((
                                        Ok(Event::default()
                                            .event("content")
                                            .data(String::from_utf8_lossy(&buf))),
                                        TailState::Tailing {
                                            file_path,
                                            execution_id,
                                            db,
                                            offset,
                                            idle_count: 0,
                                        },
                                    ))
                                }
                                Err(_) => Some((
                                    Ok(artifact_stream_error_event(
                                        "artifact_stream_read_failed",
                                        "The artifact stream could not be read",
                                        true,
                                    )),
                                    TailState::Finished,
                                )),
                            }
                        }
                        Err(_) => Some((
                            Ok(artifact_stream_error_event(
                                "artifact_stream_read_failed",
                                "The artifact stream could not be opened",
                                true,
                            )),
                            TailState::Finished,
                        )),
                    }
                }

                // ---- Phase 3: tail the file for new bytes ----
                TailState::Tailing {
                    file_path,
                    execution_id,
                    db,
                    mut offset,
                    mut idle_count,
                } => {
                    if idle_count > 0 {
                        tokio::time::sleep(STREAM_POLL_INTERVAL).await;
                    }

                    let full_path = match checked_tail_path(&artifacts_dir, &file_path).await {
                        Ok(path) => path,
                        Err(_) => {
                            return Some((
                                Ok(artifact_stream_error_event(
                                    "artifact_stream_invalid",
                                    "The artifact stream path is invalid",
                                    false,
                                )),
                                TailState::Finished,
                            ));
                        }
                    };

                    // Re-open the file each iteration so we pick up content that
                    // was written by a different process (the worker).
                    let mut file = match tokio::fs::File::open(&full_path).await {
                        Ok(f) => f,
                        Err(_) => {
                            return Some((
                                Ok(artifact_stream_error_event(
                                    "artifact_stream_missing",
                                    "The artifact file is no longer available",
                                    true,
                                )),
                                TailState::Finished,
                            ));
                        }
                    };

                    let (sealed_bytes, meta) =
                        match tail_snapshot(&file, shared_tail_seal(&db, shared_stream)).await {
                            Ok(snapshot) => snapshot,
                            Err(event) => return Some((Ok(event), TailState::Finished)),
                        };
                    let meta = match meta {
                        Ok(m) => m,
                        Err(_) => {
                            // Transient metadata error — keep going.
                            return Some((
                                Ok(Event::default().comment("metadata-retry")),
                                TailState::Tailing {
                                    file_path,
                                    execution_id,
                                    db,
                                    offset,
                                    idle_count,
                                },
                            ));
                        }
                    };
                    if reject_hard_linked_regular_file(&full_path, &meta).is_err() {
                        return Some((
                            Ok(artifact_stream_error_event(
                                "artifact_stream_invalid",
                                "The artifact file is not safe to stream",
                                false,
                            )),
                            TailState::Finished,
                        ));
                    }

                    let (file_len, sealed) = match tail_extent(meta.len(), sealed_bytes) {
                        Ok(extent) => extent,
                        Err(_) => {
                            return Some((Ok(invalid_sealed_tail_extent()), TailState::Finished))
                        }
                    };

                    if sealed && offset >= file_len {
                        let event = if offset == file_len {
                            Event::default().event("done").data("File stream closed")
                        } else {
                            artifact_stream_error_event(
                                "artifact_stream_read_failed",
                                "The sealed log length is shorter than the streamed bytes",
                                true,
                            )
                        };
                        return Some((Ok(event), TailState::Finished));
                    }

                    if file_len > offset {
                        // New data available — seek and read.
                        if file.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
                            return Some((
                                Ok(artifact_stream_error_event(
                                    "artifact_stream_read_failed",
                                    "The artifact stream could not be read",
                                    true,
                                )),
                                TailState::Finished,
                            ));
                        }
                        match read_tail_chunk(file, file_len - offset, sealed).await {
                            Ok(new_buf) => {
                                let event = if offset == 0 { "content" } else { "append" };
                                offset += new_buf.len() as u64;
                                idle_count = 0;
                                Some((
                                    Ok(Event::default()
                                        .event(event)
                                        .data(String::from_utf8_lossy(&new_buf))),
                                    TailState::Tailing {
                                        file_path,
                                        execution_id,
                                        db,
                                        offset,
                                        idle_count,
                                    },
                                ))
                            }
                            Err(_) => Some((
                                Ok(artifact_stream_error_event(
                                    "artifact_stream_read_failed",
                                    "The artifact stream could not be read",
                                    true,
                                )),
                                TailState::Finished,
                            )),
                        }
                    } else if file_len < offset {
                        // File truncated — resend from scratch.
                        drop(file);
                        Some((
                            Ok(Event::default()
                                .event("waiting")
                                .data("File was truncated — resending content")),
                            TailState::SendInitial {
                                file_path,
                                execution_id,
                                db,
                            },
                        ))
                    } else {
                        // No change.
                        idle_count += 1;

                        if idle_count >= STREAM_IDLE_CHECKS_BEFORE_DONE {
                            let done = match (shared_stream, execution_id) {
                                (Some(_), _) => false,
                                (None, Some(_)) => is_execution_terminal(&db, execution_id).await,
                                (None, None) => idle_count >= STREAM_IDLE_CHECKS_BEFORE_DONE * 4,
                            };

                            if done {
                                // One final read to catch trailing bytes.
                                return match final_read_bytes(&full_path, offset, None).await {
                                    Ok(Some((trailing, trailing_size))) => Some((
                                        Ok(Event::default()
                                            .event(if offset == 0 { "content" } else { "append" })
                                            .data(trailing)),
                                        TailState::Tailing {
                                            file_path,
                                            execution_id,
                                            db,
                                            offset: offset + trailing_size,
                                            idle_count,
                                        },
                                    )),
                                    Ok(None) => Some((
                                        Ok(Event::default()
                                            .event("done")
                                            .data("File stream closed")),
                                        TailState::Finished,
                                    )),
                                    Err(_) => Some((
                                        Ok(artifact_stream_error_event(
                                            "artifact_stream_read_failed",
                                            "The final artifact bytes could not be read",
                                            true,
                                        )),
                                        TailState::Finished,
                                    )),
                                };
                            }

                            // Keep polling live shared streams and executions.
                            if shared_stream.is_some() || execution_id.is_some() {
                                idle_count = 0;
                            }
                        }

                        Some((
                            Ok(Event::default().comment("no-change")),
                            TailState::Tailing {
                                file_path,
                                execution_id,
                                db,
                                offset,
                                idle_count,
                            },
                        ))
                    }
                }
            }
        }
    });

    // Rule deliveries can add stricter secret origins while a log version is
    // still being appended. Recheck after reading, before exposing each frame.
    use futures::StreamExt;
    let disclosure_state = state.clone();
    let disclosure_user = user.clone();
    let opened_artifact = Arc::new(artifact);
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = ended.clone();
    let stream = stream
        .take_while(move |_| {
            futures::future::ready(!stop.load(std::sync::atomic::Ordering::Acquire))
        })
        .then(move |frame| {
            let state = disclosure_state.clone();
            let user = disclosure_user.clone();
            let ended = ended.clone();
            let selected = selected_version.clone();
            let artifact = opened_artifact.clone();
            async move {
                // Full source/IAM/JWT checks remain the final application wait
                // before exposing every frame, including waiting/done frames.
                let allowed = authorize_artifact_stream_frame(
                    &state, &user, &artifact, &selected, stream_pin,
                )
                .await;
                if allowed.is_err() {
                    ended.store(true, std::sync::atomic::Ordering::Release);
                    Ok(artifact_stream_error_event(
                        "artifact_stream_access_revoked",
                        "Log disclosure authority is unavailable",
                        false,
                    ))
                } else {
                    frame
                }
            }
        });
    Ok((
        [(header::CACHE_CONTROL, "private, no-store")],
        Sse::new(stream).keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("keepalive"),
        ),
    )
        .into_response())
}

fn extension_from_content_type(ct: &str) -> &str {
    match ct {
        "text/plain" => "txt",
        "text/html" => "html",
        "text/css" => "css",
        "text/csv" => "csv",
        "text/xml" => "xml",
        "application/json" => "json",
        "application/xml" => "xml",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" => "gz",
        "application/octet-stream" => "bin",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "image/webp" => "webp",
        _ => "bin",
    }
}

async fn retry_workflow_log_outbox(
    RequireAuth(user): RequireAuth,
    State(state): State<Arc<AppState>>,
    Path(outbox_id): Path<i64>,
) -> ApiResult<impl IntoResponse> {
    if user.claims.token_type != TokenType::Access {
        return Err(ApiError::Forbidden(
            "Workflow log recovery requires an access token".to_string(),
        ));
    }
    let artifact_id = WorkflowLogOutboxRepository::failed_artifact_id(&state.db, outbox_id)
        .await?
        .ok_or_else(|| {
            ApiError::NotFound(format!(
                "Failed workflow log outbox row {outbox_id} not found"
            ))
        })?;
    let artifact = ArtifactRepository::find_by_id(&state.db, artifact_id)
        .await?
        .ok_or_else(|| ApiError::NotFound(format!("Artifact {artifact_id} not found")))?;
    authorize_artifact_action(&state, &user, Action::Update, &artifact).await?;
    if !WorkflowLogOutboxRepository::retry_failed(&state.db, outbox_id).await? {
        return Err(ApiError::Conflict(
            "Workflow log outbox row is no longer failed".to_string(),
        ));
    }
    emit_artifact_audit(
        &state,
        &user,
        "workflow_log_outbox_retried",
        AuditOutcome::Success,
        &artifact,
        serde_json::json!({ "outbox_id": outbox_id }),
    );
    Ok((
        StatusCode::OK,
        Json(SuccessResponse::new(format!(
            "Workflow log outbox row {outbox_id} queued for reconciliation"
        ))),
    ))
}

// ============================================================================
// Router
// ============================================================================

/// Register artifact routes
pub fn routes() -> Router<Arc<AppState>> {
    use crate::auth::middleware::RecordedRuntimeConsumer;
    Router::new()
        // Artifact CRUD
        .route(
            "/artifacts",
            get(list_artifacts)
                .layer(axum::Extension(
                    RecordedRuntimeConsumer::ArtifactMetadataRead,
                ))
                .merge(
                    post(create_artifact)
                        .layer(axum::Extension(RecordedRuntimeConsumer::ArtifactCreate)),
                ),
        )
        .route(
            "/artifacts/{id}",
            get(get_artifact)
                .layer(axum::Extension(
                    RecordedRuntimeConsumer::ArtifactMetadataRead,
                ))
                .put(update_artifact)
                .delete(delete_artifact)
                .layer(axum::Extension(
                    RecordedRuntimeConsumer::ArtifactMetadataMutation,
                )),
        )
        .route(
            "/artifacts/ref/{ref}",
            get(get_artifact_by_ref).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactMetadataRead,
            )),
        )
        .route(
            "/artifacts/workflow-log-outbox/{outbox_id}/retry",
            post(retry_workflow_log_outbox),
        )
        .route(
            "/artifacts/ref/{ref}/versions/upload",
            post(upload_version_by_ref).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactDataMutation,
            )),
        )
        .route(
            "/artifacts/ref/{ref}/versions/file",
            post(allocate_file_version_by_ref).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactDataMutation,
            )),
        )
        // Progress / data
        .route(
            "/artifacts/{id}/progress",
            post(append_progress).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactDataMutation,
            )),
        )
        .route(
            "/artifacts/{id}/data",
            axum::routing::put(set_artifact_data).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactDataMutation,
            )),
        )
        // Download (latest)
        .route(
            "/artifacts/{id}/download",
            get(download_latest).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactVersionRead,
            )),
        )
        // SSE streaming for file-backed artifacts
        .route(
            "/artifacts/{id}/stream",
            get(stream_artifact).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactVersionRead,
            )),
        )
        // Version management
        .route(
            "/artifacts/{id}/versions",
            get(list_versions)
                .layer(axum::Extension(
                    RecordedRuntimeConsumer::ArtifactVersionRead,
                ))
                .merge(post(create_version_json).layer(axum::Extension(
                    RecordedRuntimeConsumer::ArtifactDataMutation,
                ))),
        )
        .route(
            "/artifacts/{id}/versions/latest",
            get(get_latest_version).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactVersionRead,
            )),
        )
        .route(
            "/artifacts/{id}/versions/upload",
            post(upload_version).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactDataMutation,
            )),
        )
        .route(
            "/artifacts/{id}/versions/file",
            post(create_version_file).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactDataMutation,
            )),
        )
        .route(
            "/artifacts/{id}/versions/{version}",
            get(get_version)
                .layer(axum::Extension(
                    RecordedRuntimeConsumer::ArtifactVersionRead,
                ))
                .merge(axum::routing::delete(delete_version).layer(axum::Extension(
                    RecordedRuntimeConsumer::ArtifactDataMutation,
                ))),
        )
        .route(
            "/artifacts/{id}/versions/{version}/download",
            get(download_version).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactVersionRead,
            )),
        )
        // By execution
        .route(
            "/executions/{execution_id}/artifacts",
            get(list_artifacts_by_execution).layer(axum::Extension(
                RecordedRuntimeConsumer::ArtifactMetadataRead,
            )),
        )
}

fn emit_artifact_audit(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    event_type: &'static str,
    outcome: AuditOutcome,
    artifact: &attune_common::models::artifact::Artifact,
    details: serde_json::Value,
) {
    let mut builder = AuditEventBuilder::new(AuditCategory::Secret, event_type, outcome)
        .resource("artifact")
        .resource_id(artifact.id)
        .resource_ref(artifact.r#ref.clone())
        .with_details(user.with_recorded_audit_context(details));

    if let Ok(identity_id) = user.identity_id() {
        builder = builder.actor_identity(identity_id);
    }
    builder = builder
        .actor_login(user.login().to_string())
        .actor_token_type(format!("{:?}", user.claims.token_type).to_lowercase());

    state.audit_emitter.emit(builder.build());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shared_tail_measures_the_file_after_the_seal_lookup() {
        use tokio::io::AsyncWriteExt;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sensor.log");
        tokio::fs::write(&path, b"first ").await.unwrap();
        let file = tokio::fs::File::open(&path).await.unwrap();
        let (sealed, metadata) = tail_snapshot(&file, async {
            let mut producer = tokio::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .await?;
            producer.write_all(b"last").await?;
            producer.flush().await?;
            Ok::<_, std::io::Error>(Some(10))
        })
        .await
        .unwrap();
        let (end, sealed) = tail_extent(metadata.unwrap().len(), sealed).unwrap();
        assert_eq!(
            read_tail_chunk(file, end, sealed).await.unwrap(),
            b"first last"
        );
    }

    #[tokio::test]
    async fn final_shared_log_read_distinguishes_eof_from_read_failure() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sensor.log");
        tokio::fs::write(&path, b"last bytes").await.unwrap();
        assert_eq!(
            final_read_bytes(&path, 5, None).await.unwrap(),
            Some(("bytes".into(), 5))
        );
        assert!(final_read_bytes(&path, 10, None).await.unwrap().is_none());
        assert!(final_read_bytes(&path, 11, None).await.is_err());
        assert!(final_read_bytes(&path, 10, Some(11)).await.is_err());
        assert_eq!(
            final_read_bytes(&path, 5, Some(8)).await.unwrap(),
            Some(("byt".into(), 3))
        );
        assert!(final_read_bytes(&path, 10, Some(10))
            .await
            .unwrap()
            .is_none());
        tokio::fs::remove_file(&path).await.unwrap();
        assert!(final_read_bytes(&path, 5, None).await.is_err());
    }

    #[tokio::test]
    async fn shared_file_download_rejects_a_short_body() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sensor.log");
        for (requested_range, expected_status, expected) in [
            (None, StatusCode::OK, b"abcdef".as_slice()),
            (
                Some("bytes=1-4"),
                StatusCode::PARTIAL_CONTENT,
                b"bcde".as_slice(),
            ),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(range) = requested_range {
                headers.insert(header::RANGE, axum::http::HeaderValue::from_static(range));
            }
            tokio::fs::write(&path, b"abcdef").await.unwrap();
            let download = || {
                serve_file_from_disk(
                    root.path().to_str().unwrap(),
                    "sensor.log",
                    "fixture.sensor",
                    1,
                    Some("text/plain"),
                    &headers,
                )
            };
            let complete = download().await.unwrap();
            assert_eq!(complete.status(), expected_status);
            assert_eq!(
                axum::body::to_bytes(complete.into_body(), 32)
                    .await
                    .unwrap()
                    .as_ref(),
                expected
            );

            let truncated = download().await.unwrap();
            assert_eq!(truncated.status(), expected_status);
            tokio::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .await
                .unwrap()
                .set_len(3)
                .await
                .unwrap();
            assert!(axum::body::to_bytes(truncated.into_body(), 32)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn verified_stream_normalizes_crlf_even_when_split_between_frames() {
        use axum::body::{to_bytes, Bytes};

        for chunks in [
            vec![b"first\r\nsecond".as_slice()],
            vec![b"first\r", b"\nsecond"],
        ] {
            let body = Body::from_stream(futures::stream::iter(
                chunks
                    .into_iter()
                    .map(|bytes| Ok::<_, std::io::Error>(Bytes::from_static(bytes))),
            ));
            let response = verified_body_sse(axum::response::Response::new(body));
            let frames = to_bytes(response.into_body(), 1024).await.unwrap();
            let frames = std::str::from_utf8(&frames).unwrap();
            let text: String = frames
                .split("\n\n")
                .filter(|frame| {
                    frame.starts_with("event: content\n") || frame.starts_with("event: append\n")
                })
                .map(|frame| {
                    frame
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect();
            assert_eq!(text, "first\nsecond");
        }
    }

    #[test]
    fn pending_object_body_requires_publication() {
        let version = serde_json::from_value(serde_json::json!({
            "id": 1,
            "artifact": 1,
            "version": 1,
            "object_key": "fixture-object",
            "body_state": "pending",
            "created": "2026-01-01T00:00:00Z",
        }))
        .unwrap();
        assert!(matches!(
            require_published_file(&version),
            Err(ApiError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn verified_stream_keeps_split_utf8_and_flushes_before_its_terminal_event() {
        use axum::body::{to_bytes, Bytes};
        for failed in [false, true] {
            let mut chunks = vec![
                Ok(Bytes::from_static(b"prefix \xe2")),
                Ok(Bytes::new()),
                Ok(Bytes::from_static(b"\x82\xac tail \xc3")),
            ];
            if failed {
                chunks.push(Err(std::io::Error::other("fixture stream interrupted")));
            }
            let response = verified_body_sse(axum::response::Response::new(Body::from_stream(
                futures::stream::iter(chunks),
            )));
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "private, no-store"
            );
            let frames = to_bytes(response.into_body(), 1024).await.unwrap();
            let frames = std::str::from_utf8(&frames).unwrap();
            assert!(frames.contains("data: prefix "));
            assert!(frames.contains(": authorized-wait"));
            assert!(frames.contains("data: € tail "));
            if failed {
                assert!(frames.contains("data: € tail \n\nevent: error"));
                assert!(!frames.contains('�'));
            } else {
                assert!(frames.contains("data: �\n\nevent: done\ndata: {}\n\n"));
                assert_eq!(frames.matches('�').count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn verified_stream_drops_deferred_line_break_on_body_error() {
        let body = Body::from_stream(futures::stream::iter([
            Ok(axum::body::Bytes::from_static(b"prefix\r")),
            Err(std::io::Error::other("fixture stream interrupted")),
        ]));
        let response = verified_body_sse(axum::response::Response::new(body));
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let frames = std::str::from_utf8(&bytes).unwrap();
        assert!(frames.contains("data: prefix\n\nevent: error"));
        assert!(!frames.contains("event: append"));
    }

    #[test]
    fn test_artifact_routes_structure() {
        let _router = routes();
    }

    #[test]
    fn test_extension_from_content_type() {
        assert_eq!(extension_from_content_type("text/plain"), "txt");
        assert_eq!(extension_from_content_type("application/json"), "json");
        assert_eq!(extension_from_content_type("image/png"), "png");
        assert_eq!(extension_from_content_type("unknown/type"), "bin");
    }

    #[test]
    fn test_default_visibility_for_runtime_logs_is_private() {
        assert_eq!(
            default_visibility_for_artifact(
                ArtifactType::FileText,
                ArtifactClassification::RuntimeLog,
            ),
            ArtifactVisibility::Private
        );
        assert_eq!(
            default_visibility_for_artifact(
                ArtifactType::Progress,
                ArtifactClassification::General
            ),
            ArtifactVisibility::Public
        );
    }

    #[test]
    fn test_runtime_log_public_visibility_is_rejected() {
        let err = validate_runtime_log_visibility(
            ArtifactClassification::RuntimeLog,
            ArtifactVisibility::Public,
        )
        .expect_err("runtime log visibility should be rejected");
        assert!(matches!(err, ApiError::BadRequest(_)));

        validate_runtime_log_visibility(
            ArtifactClassification::RuntimeLog,
            ArtifactVisibility::Private,
        )
        .expect("private runtime log visibility should be accepted");
    }
}
