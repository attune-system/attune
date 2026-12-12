//! Internal file transfer endpoints for artifact content distribution.
//!
//! Workers publish allocated versions, and sensor and execution credentials
//! are restricted to their authorized files and log sources.
//!
//! **Path parameter**: `file_path` is the relative path within `artifacts_dir`,
//! matching what is stored in `artifact_version.file_path`.

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, head, post, put},
    Json, Router,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::AsyncReadExt;
use tracing::{debug, info, warn};

use attune_common::artifact_transport::{
    ArtifactFileTransport, DirectLogSegmentRequest, DirectUploadCompletionRequest,
    DirectUploadRequest, DirectUploadResponse, ValidatedRelativePath, VolumeTransport,
    DIRECT_UPLOAD_SETTLEMENT_EXPIRED,
};
use attune_common::blob_store::{
    body_from_bytes, body_from_file, hash_file, verify_reader, BlobBody, BlobReader,
    BlobStoreError, ByteRange, DirectUploadSpec, ObjectKey, ProviderVersion, RejectedStagedObject,
    StagedObjectVerification, StoredObject,
};
use attune_common::models::{
    artifact_upload_grant::ArtifactUploadGrant,
    enums::{ArtifactBodyState, ArtifactUploadGrantState, LogStreamBackend},
    log_stream::{LogSegment, LogStream},
};
use attune_common::observability::SharedGraphTransactionTrace;
use attune_common::repositories::artifact::ArtifactVersionRepository;
use attune_common::repositories::artifact_upload_grant::{
    ArtifactUploadGrantRepository, CreateArtifactUploadGrantInput,
};
use attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository;
use attune_common::repositories::log_stream::LogStreamRepository;
use attune_common::repositories::pack_install::PackInstallRepository;
use attune_common::repositories::sensor_schema::SensorSchemaRepository;
use attune_common::repositories::worker_delivery::DeliveryOperation;
use attune_common::repositories::{
    ExecutionRepository, FindById, FindByRef, ObjectMaintenanceRepository, PackReleaseRepository,
    SensorRepository, SensorWorkloadRepository,
};
use attune_common::sensor_file_delivery::{
    self, STAGED_RESERVATION_REMAINING_HEADER, STAGED_UPLOAD_HEADER, STAGED_UPLOAD_RECEIPT_REQUIRED,
};

use crate::{
    auth::{jwt::TokenType, middleware::AuthenticatedUser, middleware::RequireAuth},
    file_transfers::StagedVerificationError,
    http_range::{
        insert_range_headers, range_not_satisfiable, range_status, resolve_range, ResolvedRange,
    },
    routes::{
        artifacts::artifact_read_context_for_user,
        manager_pack_files::{self, PackTransferAuthorization},
    },
    state::AppState,
};

/// Documentation-only raw archive bytes. Handlers stream the body unchanged.
#[derive(utoipa::ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct PackArchiveBody(pub Vec<u8>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FileOperation {
    Read,
    Mutate,
    LogMutation,
}

const DIRECT_UPLOAD_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const DIRECT_UPLOAD_SETTLEMENT_GRACE: chrono::Duration = chrono::Duration::minutes(5);

type DirectUploadWindow = Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>;

struct SizeLimitedWriter<W> {
    inner: W,
    written: usize,
    max_bytes: usize,
}

impl<W> SizeLimitedWriter<W> {
    fn new(inner: W, max_bytes: usize) -> Self {
        Self {
            inner,
            written: 0,
            max_bytes,
        }
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: std::io::Write> std::io::Write for SizeLimitedWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        if buffer.len() > self.max_bytes.saturating_sub(self.written) {
            return Err(std::io::Error::other(
                "pack candidate archive exceeds configured size limit",
            ));
        }
        let written = self.inner.write(buffer)?;
        self.written += written;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn validate_candidate_archive_source(
    root: &std::path::Path,
    max_entries: u32,
    max_entry_bytes: u64,
    max_total_bytes: u64,
) -> std::io::Result<()> {
    let mut directories = vec![root.to_path_buf()];
    let mut entries = 0_u32;
    let mut total_bytes = 0_u64;

    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            entries = entries.saturating_add(1);
            if entries > max_entries {
                return Err(std::io::Error::other(
                    "pack candidate archive has too many entries",
                ));
            }
            if metadata.file_type().is_symlink() {
                return Err(std::io::Error::other(
                    "pack candidate archive contains a symbolic link",
                ));
            }
            if metadata.is_dir() {
                directories.push(path);
            } else if metadata.is_file() {
                if metadata.len() > max_entry_bytes {
                    return Err(std::io::Error::other(
                        "pack candidate archive entry exceeds configured size limit",
                    ));
                }
                total_bytes = total_bytes.saturating_add(metadata.len());
                if total_bytes > max_total_bytes {
                    return Err(std::io::Error::other(
                        "pack candidate archive exceeds configured extracted-size limit",
                    ));
                }
            } else {
                return Err(std::io::Error::other(
                    "pack candidate archive contains a special file",
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum FileAuthorizationScope<'a> {
    Delivery,
    ExecutionRead,
    ExecutionMutation(i64),
    SensorRead(&'a str),
}

fn file_authorization_scope(
    user: &AuthenticatedUser,
    operation: FileOperation,
) -> Result<FileAuthorizationScope<'_>, (StatusCode, String)> {
    match user.claims.token_type {
        TokenType::Worker if operation != FileOperation::Read => {
            if operation != FileOperation::LogMutation && is_workflow_log_producer(user) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Workflow producer requires a log operation".into(),
                ));
            }
            Ok(FileAuthorizationScope::Delivery)
        }
        TokenType::Worker => Err((
            StatusCode::FORBIDDEN,
            "Worker credentials do not authorize artifact reads".into(),
        )),
        TokenType::Execution if operation == FileOperation::Read => {
            Ok(FileAuthorizationScope::ExecutionRead)
        }
        TokenType::Execution => user
            .execution_id()
            .map(FileAuthorizationScope::ExecutionMutation)
            .ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    "Execution token is missing its execution scope".to_string(),
                )
            }),
        TokenType::Sensor if user.claims.sensor_pack_ref().is_ok() => user
            .claims
            .sensor_ref()
            .ok()
            .map(|sensor_ref| {
                if operation == FileOperation::Read {
                    FileAuthorizationScope::SensorRead(sensor_ref)
                } else {
                    FileAuthorizationScope::Delivery
                }
            })
            .ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    "Sensor token is missing its sensor scope".to_string(),
                )
            }),
        TokenType::Sensor => Err((
            StatusCode::FORBIDDEN,
            "Sensor token is missing its pack scope".into(),
        )),
        TokenType::Access | TokenType::Refresh => Err((
            StatusCode::FORBIDDEN,
            "Internal file transfer endpoints require execution, sensor, or worker tokens"
                .to_string(),
        )),
    }
}

fn is_workflow_log_producer(user: &AuthenticatedUser) -> bool {
    user.claims.sub == "0"
        && scoped_metadata_value(user, "worker_id", "Worker").ok() == Some("executor")
}

/// Upload or overwrite a file at the given path.
///
/// The request body is the raw file content.
/// Content-Type header is stored alongside the file if needed.
#[utoipa::path(
    put,
    path = "/api/v1/internal/files/{file_path}",
    tag = "internal",
    params(
        ("file_path" = String, Path, description = "Relative artifact file path")
    ),
    request_body(content = String, content_type = "application/octet-stream"),
    responses(
        (status = 201, description = "File uploaded"),
        (status = 202, description = "File staged and awaiting publication"),
        (status = 400, description = "Invalid file path"),
        (status = 401, description = "Unauthorized"),
        (status = 409, description = "File conflicts with its reservation or proxy settlement expired"),
        (status = 413, description = "Payload too large"),
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn upload_file(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let stage_only = headers.contains_key(STAGED_UPLOAD_HEADER);
    require_staged_delivery_mode(&user, stage_only)?;
    authorize_file_transfer(&state, &user, &file_path, FileOperation::Mutate).await?;

    let artifacts_dir = &state.config.artifacts_dir;
    let max_size = state.config.artifacts.max_upload_size;

    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");

    if let (Some(size), Some(digest)) = (
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok()),
        headers
            .get("x-attune-sha256")
            .and_then(|value| value.to_str().ok()),
    ) {
        if size > max_size {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("artifact exceeds maximum size of {max_size} bytes"),
            ));
        }
        if let Some(version) =
            ArtifactVersionRepository::find_unique_by_file_path(&state.db, &file_path)
                .await
                .map_err(map_repository_error)?
                .filter(|version| {
                    matches!(
                        version.body_state,
                        Some(ArtifactBodyState::Pending | ArtifactBodyState::Ready)
                    )
                })
        {
            use futures::StreamExt;
            let digest = decode_hex_digest(digest)?;
            let body = futures::stream::try_unfold(
                (body.into_data_stream(), 0_u64),
                move |(mut body, received)| async move {
                    match body.next().await {
                        Some(result) => {
                            let chunk = result.map_err(|error| {
                                BlobStoreError::Interrupted(format!(
                                    "artifact upload was interrupted: {error}"
                                ))
                            })?;
                            let received =
                                received.checked_add(chunk.len() as u64).ok_or_else(|| {
                                    BlobStoreError::Backend("artifact size overflow".into())
                                })?;
                            if received > size {
                                return Err(BlobStoreError::Interrupted(format!(
                                    "expected {size} bytes, received more"
                                )));
                            }
                            Ok(Some((chunk, (body, received))))
                        }
                        None if received != size => Err(BlobStoreError::Interrupted(format!(
                            "expected {size} bytes, received {received}"
                        ))),
                        None => Ok(None),
                    }
                },
            );
            publish_stream(
                &state,
                &user,
                &version,
                body.boxed(),
                size,
                digest,
                stage_only,
            )
            .await?;
            debug!(
                path = %file_path,
                size,
                content_type = %content_type,
                "File streamed into durable storage via internal endpoint"
            );
            return Ok(if stage_only {
                StatusCode::ACCEPTED
            } else {
                StatusCode::CREATED
            });
        }
    }

    if crate::recorded_consumers::is_recorded(&user).map_err(map_api_error)?
        || matches!(
            user.claims.token_type,
            TokenType::Worker | TokenType::Sensor
        )
    {
        return Err((
            StatusCode::FORBIDDEN,
            "This upload requires an allocated immutable version, size and digest".into(),
        ));
    }
    use futures::StreamExt;
    let body = body
        .into_data_stream()
        .map(|result| {
            result.map_err(|error| {
                attune_common::error::Error::Io(format!("artifact upload was interrupted: {error}"))
            })
        })
        .boxed();
    let size = VolumeTransport::new(artifacts_dir)
        .write_stream(&file_path, body, max_size)
        .await
        .map_err(|error| match error {
            attune_common::error::Error::Validation(message) => {
                (StatusCode::PAYLOAD_TOO_LARGE, message)
            }
            other => map_transport_error(other),
        })?;

    debug!(
        path = %file_path,
        size,
        content_type = %content_type,
        "File uploaded via internal endpoint"
    );

    Ok(StatusCode::CREATED)
}

/// Download file content at the given path.
#[utoipa::path(
    get,
    path = "/api/v1/internal/files/{file_path}",
    tag = "internal",
    params(
        ("file_path" = String, Path, description = "Relative artifact file path")
    ),
    responses(
        (status = 200, description = "File content", content_type = "application/octet-stream"),
        (status = 206, description = "Requested byte range", content_type = "application/octet-stream"),
        (status = 416, description = "Requested range is not satisfiable"),
        (status = 400, description = "Invalid file path"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "File access denied, including a protected Pending file without a published body proof"),
        (status = 404, description = "File not found"),
        (status = 409, description = "Ordinary file is awaiting publication"),
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn download_file(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
    request_headers: HeaderMap,
) -> Result<axum::response::Response, (StatusCode, String)> {
    if user.claims.token_type == TokenType::Worker {
        file_authorization_scope(&user, FileOperation::Read)?;
    }
    ValidatedRelativePath::new(&file_path).map_err(map_transport_error)?;

    let version = ArtifactVersionRepository::find_unique_by_file_path(&state.db, &file_path)
        .await
        .map_err(map_repository_error)?;
    match version {
        Some(version) => {
            let mask_pending_denial = |(status, message)| {
                if version.body_state == Some(ArtifactBodyState::Pending)
                    && matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND)
                {
                    (
                        StatusCode::FORBIDDEN,
                        "Version staging is not downloadable".into(),
                    )
                } else {
                    (status, message)
                }
            };
            let protected = crate::routes::artifacts::protected_file_response(
                &state,
                &user,
                &version,
                &request_headers,
            )
            .await
            .map_err(map_api_error)
            .map_err(mask_pending_denial)?;
            if let Some(response) = protected {
                return Ok(response);
            }
            authorize_file_transfer(&state, &user, &file_path, FileOperation::Read)
                .await
                .map_err(mask_pending_denial)?;
            let guarded_artifact = authorize_internal_file_read(&state, &user, &version).await?;
            if matches!(
                version.body_state,
                Some(ArtifactBodyState::Deleting | ArtifactBodyState::CleanupClaimed)
            ) {
                return Err((StatusCode::NOT_FOUND, "File not found".to_string()));
            }
            let response = if let Some(stream) =
                LogStreamRepository::find_by_artifact_version(&state.db, version.id)
                    .await
                    .map_err(map_repository_error)?
            {
                if !stream.sealed {
                    return Err((StatusCode::CONFLICT, "Log stream is not sealed".to_string()));
                }
                let size = u64::try_from(stream.total_bytes).map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Invalid log size".to_string(),
                    )
                })?;
                match resolve_range(&request_headers, size) {
                    Ok(range) => stream_download_response(
                        stream_log_stream(&state, stream.id, range.bytes)
                            .await
                            .map_err(map_log_stream_read_error)?,
                        size,
                        range,
                        &file_path,
                    )?,
                    Err(message) => range_not_satisfiable(size, message),
                }
            } else if version.body_state == Some(ArtifactBodyState::Ready) {
                let size = u64::try_from(version.size_bytes.ok_or_else(|| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Missing object size".to_string(),
                    )
                })?)
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Invalid object size".to_string(),
                    )
                })?;
                match resolve_range(&request_headers, size) {
                    Ok(range) => stream_download_response(
                        stream_object_body(&state, &version, range.bytes).await?,
                        size,
                        range,
                        &file_path,
                    )?,
                    Err(message) => range_not_satisfiable(size, message),
                }
            } else {
                if version.body_state == Some(ArtifactBodyState::Pending) {
                    if let Some(artifact) = &guarded_artifact {
                        crate::routes::artifacts::authorize_selected_artifact_version(
                            &state, &user, artifact, &version,
                        )
                        .await
                        .map_err(map_api_error)?;
                    }
                    return Err((StatusCode::CONFLICT, "Artifact file is not ready".into()));
                }
                stream_volume_download(&state.config.artifacts_dir, &file_path, &request_headers)
                    .await?
            };
            match guarded_artifact {
                Some(artifact) => crate::routes::artifacts::guard_selected_artifact_download(
                    &state, &user, &artifact, &version, response,
                )
                .await
                .map_err(map_api_error),
                None => Ok(response),
            }
        }
        None => {
            let mut conn = state.db.acquire().await.map_err(map_sqlx_error)?;
            if file_path.starts_with("files/versions/")
                || attune_common::repositories::file_origin::FileOriginRepository::guarded_path(
                    &mut conn, &file_path,
                )
                .await
                .map_err(map_transport_error)?
            {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Version staging is not downloadable".into(),
                ));
            }
            drop(conn);
            authorize_file_transfer(&state, &user, &file_path, FileOperation::Read).await?;
            return stream_volume_download(
                &state.config.artifacts_dir,
                &file_path,
                &request_headers,
            )
            .await;
        }
    }
}

async fn authorize_internal_file_read(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    version: &attune_common::models::ArtifactVersion,
) -> Result<Option<attune_common::models::Artifact>, (StatusCode, String)> {
    use attune_common::models::ArtifactClassification;
    use attune_common::repositories::artifact::ArtifactRepository;
    let artifact = ArtifactRepository::find_by_id(&state.db, version.artifact)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::FORBIDDEN, "Artifact unavailable".into()))?;
    let runtime_log = artifact.classification == ArtifactClassification::RuntimeLog
        || SensorSchemaRepository::find_log_generation(&state.db, version.id)
            .await
            .map_err(map_repository_error)?
            .is_some();
    if !runtime_log && user.claims.token_type != TokenType::Sensor {
        return Ok(None);
    }
    if runtime_log
        && version.meta.as_ref().is_some_and(|meta| {
            meta.get("log_encoding").is_some() || meta.get("encrypted_log_manifest").is_some()
        })
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Protected logs require a typed reader".into(),
        ));
    }
    crate::routes::artifacts::authorize_selected_artifact_version(state, user, &artifact, version)
        .await
        .map_err(map_api_error)?;
    Ok(Some(artifact))
}

async fn stream_volume_download(
    artifacts_dir: &str,
    file_path: &str,
    request_headers: &HeaderMap,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let transport = VolumeTransport::new(artifacts_dir);
    let size = transport
        .file_size(file_path)
        .await
        .map_err(map_transport_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "File not found".to_string()))?;
    let range = match resolve_range(request_headers, size) {
        Ok(range) => range,
        Err(message) => return Ok(range_not_satisfiable(size, message)),
    };
    let reader = transport
        .open_reader(file_path, range.start)
        .await
        .map_err(map_transport_error)?;
    use futures::{StreamExt, TryStreamExt};
    let reader = tokio_util::io::ReaderStream::with_capacity(reader.take(range.len()), 64 * 1024)
        .map_err(|error| BlobStoreError::Interrupted(error.to_string()))
        .boxed();
    let body = verify_reader(reader, range.len(), None);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        mime_from_extension(file_path).parse().unwrap(),
    );
    insert_range_headers(&mut headers, range, size);
    let status = range_status(range);
    Ok((status, headers, Body::from_stream(body)).into_response())
}

fn stream_download_response(
    reader: BlobReader,
    size: u64,
    range: ResolvedRange,
    file_path: &str,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        mime_from_extension(file_path).parse().unwrap(),
    );
    insert_range_headers(&mut headers, range, size);
    let status = range_status(range);
    Ok((status, headers, Body::from_stream(reader)).into_response())
}

async fn complete_file(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    complete_file_with_fingerprint(
        state,
        user,
        file_path,
        headers.contains_key(STAGED_UPLOAD_HEADER),
        None,
    )
    .await
}

async fn complete_staged_file(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    require_sensor_file_delivery(&user)?;
    let size = headers
        .get("x-attune-size")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "Staged file size is required".into(),
            )
        })?;
    let digest = headers
        .get("x-attune-sha256")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| decode_hex_digest_blob(value).ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "Staged file SHA-256 is required".into(),
            )
        })?;
    complete_file_with_fingerprint(state, user, file_path, true, Some((size, digest))).await
}

type FileFingerprint = (u64, [u8; 32]);

fn require_completion_fingerprint(
    expected: Option<FileFingerprint>,
    size: Option<i64>,
    digest: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    if let Some((expected_size, expected_digest)) = expected {
        if size.and_then(|size| u64::try_from(size).ok()) != Some(expected_size)
            || digest.and_then(|sha| decode_hex_digest_blob(sha).ok()) != Some(expected_digest)
        {
            return Err((
                StatusCode::CONFLICT,
                "Staged file does not match the completion receipt".into(),
            ));
        }
    }
    Ok(())
}

async fn complete_file_with_fingerprint(
    state: Arc<AppState>,
    user: AuthenticatedUser,
    file_path: String,
    staged: bool,
    expected: Option<FileFingerprint>,
) -> Result<(StatusCode, HeaderMap), (StatusCode, String)> {
    require_staged_delivery_mode(&user, staged)?;
    authorize_file_transfer(&state, &user, &file_path, FileOperation::Mutate).await?;
    let version = ArtifactVersionRepository::find_unique_by_file_path(&state.db, &file_path)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                "Artifact version not found".to_string(),
            )
        })?;

    // Shared logs are durable files, not disposable upload staging files. Their
    // only completion operation is seal; generic completion must never unlink one.
    if LogStreamRepository::find_by_artifact_version(&state.db, version.id)
        .await
        .map_err(map_repository_error)?
        .is_some()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Runtime logs require the seal operation".into(),
        ));
    }

    if version.body_state == Some(ArtifactBodyState::Pending) {
        if staged {
            let grant =
                ArtifactUploadGrantRepository::find_by_artifact_version(&state.db, version.id)
                    .await
                    .map_err(map_repository_error)?
                    .ok_or_else(|| (StatusCode::CONFLICT, STAGED_UPLOAD_RECEIPT_REQUIRED.into()))?;
            complete_artifact_upload(
                &state,
                &user,
                grant.token,
                ArtifactUploadCompletion::Staged(expected),
            )
            .await?;
        } else {
            let relative = ValidatedRelativePath::new(&file_path).map_err(map_transport_error)?;
            let staged_path = attune_common::artifact_transport::resolve_checked_path(
                std::path::Path::new(&state.config.artifacts_dir),
                &relative,
            )
            .await
            .map_err(map_transport_error)?;
            publish_file_authorized(&state, &user, &version, &staged_path).await?;
        }
    }

    let ready_pin = if staged && version.body_state == Some(ArtifactBodyState::Ready) {
        require_completion_fingerprint(expected, version.size_bytes, version.sha256.as_deref())?;
        let key = ObjectKey::new(version.object_key.as_deref().unwrap_or_default())
            .map_err(map_blob_error)?;
        let provider = version.provider_version.as_deref().ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                "Published artifact version is unavailable".into(),
            )
        })?;
        let size = version
            .size_bytes
            .and_then(|size| u64::try_from(size).ok())
            .ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "Published artifact size is unavailable".into(),
                )
            })?;
        let digest = decode_hex_digest(version.sha256.as_deref().unwrap_or_default())?;
        let expected = StoredObject {
            key,
            provider_version: ProviderVersion::from_stored(provider).map_err(map_blob_error)?,
            size,
            sha256: digest,
        };
        let proof = verify_mutable_staged_object(&state, &expected)
            .await
            .map_err(|error| map_staged_verification_error(error, false))?;
        Some((expected, proof))
    } else {
        None
    };
    let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
    let effect = authorize_version_mutation(&state, &mut tx, &user, &version).await?;
    let locked = ArtifactVersionRepository::find_by_id_for_update(&mut tx, version.id)
        .await
        .map_err(map_repository_error)?
        .filter(|locked| {
            locked.artifact == version.artifact
                && locked.execution == version.execution
                && locked.file_path == version.file_path
                && (ready_pin.is_none()
                    || (locked.object_key == version.object_key
                        && locked.provider_version == version.provider_version
                        && locked.size_bytes == version.size_bytes
                        && locked.sha256 == version.sha256))
        })
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Artifact version not found".into()))?;
    if locked.body_state != Some(ArtifactBodyState::Ready) {
        return Err((
            StatusCode::CONFLICT,
            "Artifact body is not ready".to_string(),
        ));
    }
    require_completion_fingerprint(expected, locked.size_bytes, locked.sha256.as_deref())?;
    if LogStreamRepository::find_by_artifact_version_with_conn(&mut tx, locked.id)
        .await
        .map_err(map_repository_error)?
        .is_some()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Runtime logs require the seal operation".into(),
        ));
    }
    let size = locked.size_bytes.unwrap_or(0);
    let delivery_size =
        attune_common::repositories::file_origin::FileOriginRepository::body(&mut *tx, locked.id)
            .await
            .map_err(map_transport_error)?
            .map_or(size, |body| body.plaintext_bytes);
    check_delivery_bounds(
        &mut tx,
        &user,
        locked.id,
        None,
        DeliveryOperation::Complete {
            bytes: delivery_size,
        },
    )
    .await?;
    effect
        .ensure_fresh_on(&mut tx)
        .await
        .map_err(map_api_error)?;
    if let Some((stored, _)) = &ready_pin {
        require_stored_upload_version(&state, &stored.key, stored, false).await?;
    }
    clean_completed_staging_file(&state, &file_path, locked.id).await;
    if let Some((_, proof)) = &ready_pin {
        recheck_staged_verification(proof.as_deref()).await?;
    }
    effect.commit(tx).await.map_err(map_api_error)?;
    // A successful publication and disclosure of its size have separate
    // freshness requirements, including on the first completion request.
    effect.ensure_fresh().map_err(map_api_error)?;
    let mut headers = HeaderMap::new();
    headers.insert("x-attune-size", size.to_string().parse().unwrap());
    Ok((StatusCode::OK, headers))
}

async fn clean_completed_staging_file(state: &AppState, file_path: &str, version: i64) {
    let transport = VolumeTransport::new(&state.config.artifacts_dir);
    match tokio::time::timeout(
        std::time::Duration::from_secs(1),
        transport.delete_file(file_path),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            warn!(artifact_version = version, %error, "Could not clean up API staging file");
        }
        Err(_) => warn!(artifact_version = version, "API staging cleanup timed out"),
    }
}

fn require_staged_delivery_mode(
    user: &AuthenticatedUser,
    staged: bool,
) -> Result<(), (StatusCode, String)> {
    let dedicated = sensor_file_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .is_some();
    if dedicated != staged {
        return Err((
            StatusCode::FORBIDDEN,
            "Sensor file delivery credentials require staged upload and completion".into(),
        ));
    }
    Ok(())
}

fn require_sensor_file_delivery(user: &AuthenticatedUser) -> Result<(), (StatusCode, String)> {
    sensor_file_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .map(|_| ())
        .ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                "Sensor file delivery credential required".into(),
            )
        })
}

async fn renew_staged_sensor_upload(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
) -> Result<(StatusCode, HeaderMap), (StatusCode, String)> {
    require_sensor_file_delivery(&user)?;
    authorize_file_transfer(&state, &user, &file_path, FileOperation::Mutate).await?;
    let version = ArtifactVersionRepository::find_unique_by_file_path(&state.db, &file_path)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Artifact version not found".into()))?;
    let deadline = chrono::DateTime::from_timestamp(user.claims.exp, 0).ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            "Invalid delivery credential expiry".into(),
        )
    })?;
    let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
    attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_capture(&mut tx)
        .await
        .map_err(map_transport_error)?;
    let effect = authorize_version_mutation(&state, &mut tx, &user, &version).await?;
    let locked = ArtifactVersionRepository::find_by_id_for_update(&mut tx, version.id)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Artifact version not found".into()))?;
    if !matches!(
        locked.body_state,
        Some(ArtifactBodyState::Pending | ArtifactBodyState::Ready)
    ) {
        return Err((
            StatusCode::CONFLICT,
            "Staged artifact is unavailable".into(),
        ));
    }
    let mut settlement = None;
    if locked.body_state == Some(ArtifactBodyState::Pending) {
        // A renewal can arrive while the initial PUT is still being admitted.
        if let Some(grant) =
            ArtifactUploadGrantRepository::find_by_artifact_version_for_update(&mut tx, version.id)
                .await
                .map_err(map_repository_error)?
        {
            if locked.object_key.as_deref() != Some(grant.object_key.as_str()) {
                return Err((
                    StatusCode::CONFLICT,
                    "Staged upload reservation is unavailable".into(),
                ));
            }
            let started = std::time::Instant::now();
            let (settle_until, database_now) =
                ArtifactUploadGrantRepository::extend_settlement(&mut tx, grant.id, deadline)
                    .await
                    .map_err(map_repository_error)?
                    .ok_or_else(|| {
                        (
                            StatusCode::CONFLICT,
                            attune_common::artifact_transport::PROXY_UPLOAD_SETTLEMENT_EXPIRED
                                .into(),
                        )
                    })?;
            settlement = Some((started, settle_until - database_now));
        }
    }
    effect
        .ensure_fresh_on(&mut tx)
        .await
        .map_err(map_api_error)?;
    effect.commit(tx).await.map_err(map_api_error)?;
    effect.ensure_fresh().map_err(map_api_error)?;
    let mut headers = HeaderMap::new();
    if let Some((started, lifetime)) = settlement {
        let remaining = lifetime
            .to_std()
            .unwrap_or_default()
            .saturating_sub(started.elapsed())
            .as_secs();
        headers.insert(
            STAGED_RESERVATION_REMAINING_HEADER,
            remaining.to_string().parse().expect("valid header seconds"),
        );
    }
    Ok((StatusCode::NO_CONTENT, headers))
}

async fn authorize_direct_artifact_upload(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
    Json(request): Json<DirectUploadRequest>,
) -> Result<Json<DirectUploadResponse>, (StatusCode, String)> {
    require_direct_upload_manager(&user)?;
    authorize_file_transfer(&state, &user, &file_path, FileOperation::Mutate).await?;
    if sensor_file_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .is_some()
    {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    }
    if request.size_bytes > state.config.artifacts.max_upload_size {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "artifact exceeds maximum size of {} bytes",
                state.config.artifacts.max_upload_size
            ),
        ));
    }
    if request.sha256.len() != 64
        || !request
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Artifact SHA-256 must be 64 lowercase hexadecimal characters".to_string(),
        ));
    }
    let digest = decode_hex_digest(&request.sha256)?;
    if request.content_type.trim().is_empty() || request.content_type.len() > 255 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Artifact content type must contain 1 to 255 bytes".to_string(),
        ));
    }
    request
        .content_type
        .parse::<axum::http::HeaderValue>()
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "Artifact content type is not a valid HTTP header value".to_string(),
            )
        })?;

    let version = ArtifactVersionRepository::find_unique_by_file_path(&state.db, &file_path)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                "Artifact version not found".to_string(),
            )
        })?;
    let protected = {
        let mut conn = state.db.acquire().await.map_err(map_sqlx_error)?;
        attune_common::repositories::file_origin::FileOriginRepository::find(&mut conn, version.id)
            .await
            .map_err(map_transport_error)?
            .is_some()
    };
    if protected {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    }
    if attune_common::worker_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .is_some()
    {
        let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
        let effect = authorize_version_mutation(&state, &mut tx, &user, &version).await?;
        check_delivery_bounds(
            &mut tx,
            &user,
            version.id,
            None,
            DeliveryOperation::Complete {
                bytes: i64::try_from(request.size_bytes).map_err(|_| {
                    (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Artifact size overflow".into(),
                    )
                })?,
            },
        )
        .await?;
        effect
            .ensure_fresh_on(&mut tx)
            .await
            .map_err(map_api_error)?;
        effect.commit(tx).await.map_err(map_api_error)?;
        effect.ensure_fresh().map_err(map_api_error)?;
    }
    if version.body_state == Some(ArtifactBodyState::Ready) {
        let size_bytes = u64::try_from(version.size_bytes.unwrap_or_default()).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Ready artifact has an invalid size".to_string(),
            )
        })?;
        if size_bytes != request.size_bytes
            || version.sha256.as_deref() != Some(request.sha256.as_str())
        {
            return Err((
                StatusCode::CONFLICT,
                "Ready artifact contains different bytes".to_string(),
            ));
        }
        return Ok(Json(DirectUploadResponse::AlreadyReady { size_bytes }));
    }
    if version.body_state != Some(ArtifactBodyState::Pending) {
        return Err((
            StatusCode::CONFLICT,
            "Artifact body is not pending".to_string(),
        ));
    }
    if LogStreamRepository::find_by_artifact_version(&state.db, version.id)
        .await
        .map_err(map_repository_error)?
        .is_some()
    {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    }
    let object_key = version.object_key.clone().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Pending artifact has no object key".to_string(),
        )
    })?;
    if !object_key.contains("/uploads/") {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    }

    let now = chrono::Utc::now();
    let existing = ArtifactUploadGrantRepository::find_by_artifact_version(&state.db, version.id)
        .await
        .map_err(map_repository_error)?;
    let (grant_token, expires_at, settle_until, renew_grant) = match &existing {
        Some(grant)
            if grant.state == ArtifactUploadGrantState::Issued && grant.expires_at > now =>
        {
            validate_grant_request(grant, &request)?;
            (grant.token, grant.expires_at, grant.settle_until, false)
        }
        Some(grant)
            if grant.state == ArtifactUploadGrantState::Issued && grant.settle_until > now =>
        {
            validate_grant_request(grant, &request)?;
            return Ok(Json(DirectUploadResponse::ProxyRequired));
        }
        Some(grant) if grant.state == ArtifactUploadGrantState::Completed => {
            return Err((
                StatusCode::CONFLICT,
                "Upload grant completed before the artifact became ready".to_string(),
            ));
        }
        Some(grant) => {
            if validate_grant_request(grant, &request).is_err() {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            }
            let Some((expires_at, settle_until)) = direct_upload_expiry(&user, now)? else {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            };
            (grant.token, expires_at, settle_until, true)
        }
        None => {
            let Some((expires_at, settle_until)) = direct_upload_expiry(&user, now)? else {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            };
            (uuid::Uuid::new_v4(), expires_at, settle_until, false)
        }
    };
    let expires_in = (expires_at - now).to_std().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "Artifact upload grant has expired".into(),
        )
    })?;
    let key = ObjectKey::new(&object_key).map_err(map_blob_error)?;
    let authorization = state
        .blob_store
        .authorize_direct_upload(
            &key,
            &DirectUploadSpec {
                content_length: request.size_bytes,
                sha256: digest,
                content_type: request.content_type.clone(),
                expires_in,
            },
        )
        .await
        .map_err(map_blob_error)?;
    let Some(authorization) = authorization.filter(|grant| grant.uses_https()) else {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    };

    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    let effect = authorize_version_mutation(&state, &mut transaction, &user, &version).await?;
    check_delivery_bounds(
        &mut transaction,
        &user,
        version.id,
        None,
        DeliveryOperation::Complete {
            bytes: request.size_bytes as i64,
        },
    )
    .await?;
    let locked_version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, version.id)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "Artifact version disappeared".to_string(),
                )
            })?;
    if locked_version.body_state != Some(ArtifactBodyState::Pending)
        || locked_version.object_key.as_deref() != Some(object_key.as_str())
    {
        return Err((
            StatusCode::CONFLICT,
            "Artifact body changed while issuing its upload grant".to_string(),
        ));
    }
    let locked_grant = ArtifactUploadGrantRepository::find_by_artifact_version_for_update(
        &mut transaction,
        version.id,
    )
    .await
    .map_err(map_repository_error)?;
    match locked_grant {
        Some(grant) => {
            validate_grant_request(&grant, &request)?;
            if grant.token != grant_token {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            }
            if renew_grant {
                if !ArtifactUploadGrantRepository::renew(
                    &mut transaction,
                    grant.id,
                    expires_at,
                    settle_until,
                )
                .await
                .map_err(map_repository_error)?
                {
                    return Err((
                        StatusCode::CONFLICT,
                        "Artifact upload grant could not be renewed".to_string(),
                    ));
                }
            } else if !ArtifactUploadGrantRepository::settlement_is_live(
                &mut *transaction,
                grant.id,
            )
            .await
            .map_err(map_repository_error)?
            {
                return Err((
                    StatusCode::CONFLICT,
                    "Artifact upload grant changed while being issued".to_string(),
                ));
            } else if grant.expires_at <= chrono::Utc::now() {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            }
        }
        None => {
            ObjectMaintenanceRepository::reserve_upload(&mut *transaction, &object_key, "artifact")
                .await
                .map_err(map_repository_error)?;
            ArtifactUploadGrantRepository::create(
                &mut *transaction,
                CreateArtifactUploadGrantInput {
                    token: grant_token,
                    artifact_version: version.id,
                    segment_sequence: None,
                    object_key: object_key.clone(),
                    expected_size: i64::try_from(request.size_bytes).map_err(|_| {
                        (
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "Artifact is too large".into(),
                        )
                    })?,
                    expected_sha256: request.sha256.clone(),
                    content_type: request.content_type.clone(),
                    expires_at,
                    settle_until,
                },
            )
            .await
            .map_err(map_repository_error)?;
        }
    }
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    effect.commit(transaction).await.map_err(map_api_error)?;

    // The committed grant and handoff of its signed URL are separate effects.
    effect.ensure_fresh().map_err(map_api_error)?;
    if expires_at <= chrono::Utc::now() {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    }
    Ok(Json(DirectUploadResponse::Upload {
        grant_token,
        method: "PUT".to_string(),
        url: authorization.url,
        headers: authorization.required_headers,
        expires_at,
    }))
}

fn direct_upload_expiry(
    user: &AuthenticatedUser,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<DirectUploadWindow, (StatusCode, String)> {
    let token_expires_at =
        chrono::DateTime::from_timestamp(user.claims.exp, 0).ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                "Token expiration is invalid".into(),
            )
        })?;
    let configured_expiry = now
        + chrono::Duration::from_std(DIRECT_UPLOAD_TTL)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let expires_at = configured_expiry.min(token_expires_at);
    if expires_at <= now + chrono::Duration::seconds(5) {
        return Ok(None);
    }
    Ok(Some((
        expires_at,
        expires_at + DIRECT_UPLOAD_SETTLEMENT_GRACE,
    )))
}

fn validate_grant_request(
    grant: &ArtifactUploadGrant,
    request: &DirectUploadRequest,
) -> Result<(), (StatusCode, String)> {
    if u64::try_from(grant.expected_size).ok() != Some(request.size_bytes)
        || grant.expected_sha256 != request.sha256
        || grant.content_type != request.content_type
    {
        return Err((
            StatusCode::CONFLICT,
            "Artifact upload grant was already issued for different content".to_string(),
        ));
    }
    Ok(())
}

async fn complete_direct_artifact_upload(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(grant_token): Path<uuid::Uuid>,
    Json(request): Json<DirectUploadCompletionRequest>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    require_direct_upload_manager(&user)?;
    require_staged_delivery_mode(&user, false)?;
    complete_artifact_upload(
        &state,
        &user,
        grant_token,
        ArtifactUploadCompletion::Direct(request.provider_version.as_deref()),
    )
    .await
}

enum ArtifactUploadCompletion<'a> {
    Staged(Option<FileFingerprint>),
    Direct(Option<&'a str>),
}

async fn complete_artifact_upload(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    grant_token: uuid::Uuid,
    completion: ArtifactUploadCompletion<'_>,
) -> Result<(StatusCode, HeaderMap), (StatusCode, String)> {
    let grant = ArtifactUploadGrantRepository::find_by_token(&state.db, grant_token)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Upload grant not found".to_string()))?;
    if grant.segment_sequence.is_some() {
        return Err((
            StatusCode::NOT_FOUND,
            "Artifact upload grant not found".to_string(),
        ));
    }
    let version = ArtifactVersionRepository::find_by_id(&state.db, grant.artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                "Artifact version not found".to_string(),
            )
        })?;
    let file_path = version.file_path.as_deref().ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "Artifact version has no authorization path".to_string(),
        )
    })?;
    authorize_file_transfer(state, user, file_path, FileOperation::Mutate).await?;

    let key = ObjectKey::new(&grant.object_key).map_err(map_blob_error)?;
    let expected_digest = decode_hex_digest(&grant.expected_sha256)?;
    let expected_size = u64::try_from(grant.expected_size).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Upload grant has an invalid size".into(),
        )
    })?;
    let staged = matches!(completion, ArtifactUploadCompletion::Staged(_));
    let refresh_receipt = version.body_state == Some(ArtifactBodyState::Pending)
        && matches!(completion, ArtifactUploadCompletion::Staged(Some(_)));
    let settlement_expired = || {
        let message = if matches!(completion, ArtifactUploadCompletion::Staged(Some(_))) {
            STAGED_UPLOAD_RECEIPT_REQUIRED
        } else if staged {
            "Artifact upload grant has expired"
        } else {
            DIRECT_UPLOAD_SETTLEMENT_EXPIRED
        };
        (StatusCode::CONFLICT, message.into())
    };
    let mut staged_verification = None;
    let stored = match completion {
        ArtifactUploadCompletion::Staged(expected) => {
            let provider_version = grant
                .staged_provider_version
                .as_deref()
                .ok_or_else(|| (StatusCode::CONFLICT, STAGED_UPLOAD_RECEIPT_REQUIRED.into()))?;
            let provider_version =
                ProviderVersion::from_stored(provider_version).map_err(map_blob_error)?;
            require_completion_fingerprint(
                expected,
                Some(grant.expected_size),
                Some(&grant.expected_sha256),
            )?;
            let expected = StoredObject {
                key: key.clone(),
                provider_version,
                size: expected_size,
                sha256: expected_digest,
            };
            staged_verification = match verify_mutable_staged_object(state, &expected).await {
                Ok(proof) => proof,
                Err(StagedVerificationError::Rejected(rejected)) if refresh_receipt => {
                    retire_pending_staged_receipt(state, user, version, grant, Some(rejected))
                        .await?;
                    return Err(settlement_expired());
                }
                Err(StagedVerificationError::Storage(BlobStoreError::NotFound))
                    if refresh_receipt =>
                {
                    // The previous retirement can have deleted the exact
                    // object without acknowledging the database commit.
                    retire_pending_staged_receipt(state, user, version, grant, None).await?;
                    return Err(settlement_expired());
                }
                Err(error) => return Err(map_staged_verification_error(error, refresh_receipt)),
            };
            expected
        }
        ArtifactUploadCompletion::Direct(provider_version) => {
            let requested_version = provider_version
                .map(ProviderVersion::from_stored)
                .transpose()
                .map_err(map_blob_error)?;
            match &requested_version {
                Some(provider_version) => {
                    state.blob_store.head_version(&key, provider_version).await
                }
                None => state.blob_store.head(&key).await,
            }
            .map_err(map_blob_error)?
            .ok_or_else(|| (StatusCode::CONFLICT, "Uploaded object was not found".into()))?
        }
    };
    if !stored_object_matches(&stored, expected_size, expected_digest) {
        return Err((
            StatusCode::CONFLICT,
            "Uploaded object does not match its grant".to_string(),
        ));
    }

    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_capture(&mut transaction)
        .await
        .map_err(map_transport_error)?;
    let effect = authorize_version_mutation(state, &mut transaction, user, &version).await?;
    check_delivery_bounds(
        &mut transaction,
        user,
        version.id,
        None,
        DeliveryOperation::Complete {
            bytes: grant.expected_size,
        },
    )
    .await?;
    let locked_version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, grant.artifact_version)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "Artifact version disappeared".to_string(),
                )
            })?;
    let locked_grant =
        ArtifactUploadGrantRepository::find_by_token_for_update(&mut transaction, grant_token)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| (StatusCode::NOT_FOUND, "Upload grant not found".to_string()))?;
    if staged
        && (locked_grant.staged_provider_version.as_deref()
            != Some(stored.provider_version.as_stored())
            || locked_grant.object_key != grant.object_key
            || locked_grant.expected_size != grant.expected_size
            || locked_grant.expected_sha256 != grant.expected_sha256)
    {
        return Err((StatusCode::CONFLICT, "Verified staged body changed".into()));
    }
    if locked_grant.state == ArtifactUploadGrantState::Completed {
        if locked_grant.completed_provider_version.as_deref()
            == Some(stored.provider_version.as_stored())
        {
            if staged {
                require_stored_upload_version(state, &key, &stored, false).await?;
                recheck_staged_verification(staged_verification.as_deref()).await?;
            }
            effect
                .ensure_fresh_on(&mut transaction)
                .await
                .map_err(map_api_error)?;
            effect.commit(transaction).await.map_err(map_api_error)?;
            effect.ensure_fresh().map_err(map_api_error)?;
            let mut headers = HeaderMap::new();
            headers.insert("x-attune-size", stored.size.to_string().parse().unwrap());
            return Ok((StatusCode::OK, headers));
        }
        return Err((
            StatusCode::CONFLICT,
            "Upload grant was completed with a different object version".to_string(),
        ));
    }
    if !ArtifactUploadGrantRepository::settlement_is_live(&mut *transaction, locked_grant.id)
        .await
        .map_err(map_repository_error)?
    {
        return Err(settlement_expired());
    }
    if locked_version.body_state != Some(ArtifactBodyState::Pending)
        || locked_version.object_key.as_deref() != Some(locked_grant.object_key.as_str())
    {
        return Err((
            StatusCode::CONFLICT,
            "Artifact body changed before upload completion".to_string(),
        ));
    }
    require_stored_upload_version(state, &key, &stored, refresh_receipt).await?;
    ObjectMaintenanceRepository::record_uploaded(
        &mut *transaction,
        &locked_grant.object_key,
        stored.provider_version.as_stored(),
        stored.size as i64,
    )
    .await
    .map_err(map_repository_error)?;
    ArtifactVersionRepository::mark_body_ready_in_transaction(
        &mut transaction,
        locked_grant.artifact_version,
        stored.provider_version.as_stored(),
        stored.size as i64,
        &locked_grant.expected_sha256,
    )
    .await
    .map_err(map_repository_error)?
    .ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "Artifact body could not be marked ready".to_string(),
        )
    })?;
    if !ArtifactUploadGrantRepository::mark_completed(
        &mut transaction,
        locked_grant.id,
        stored.provider_version.as_stored(),
    )
    .await
    .map_err(map_repository_error)?
    {
        // This transaction still holds the Issued grant's lock.
        return Err(settlement_expired());
    }
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    recheck_staged_verification(staged_verification.as_deref()).await?;
    effect.commit(transaction).await.map_err(map_api_error)?;
    effect.ensure_fresh().map_err(map_api_error)?;
    let mut headers = HeaderMap::new();
    headers.insert("x-attune-size", stored.size.to_string().parse().unwrap());
    Ok((StatusCode::OK, headers))
}

async fn verify_mutable_staged_object(
    state: &AppState,
    expected: &StoredObject,
) -> Result<Option<Arc<StagedObjectVerification>>, StagedVerificationError> {
    if state.blob_store.has_immutable_versions() {
        return Ok(None);
    }
    // A mutable provider version locates the file. Only a verified digest and
    // the retained filesystem observation can confirm the bytes.
    let proof = state
        .file_transfers
        .verify_staged_object(state.blob_store.clone(), expected)
        .await?
        .ok_or(StagedVerificationError::Storage(BlobStoreError::NotFound))?;
    if let Some(rejected) = proof.reject_if_different(expected) {
        return Err(StagedVerificationError::Rejected(Box::new(rejected)));
    }
    Ok(Some(proof))
}

fn map_staged_verification_error(
    error: StagedVerificationError,
    refresh_receipt: bool,
) -> (StatusCode, String) {
    match error {
        StagedVerificationError::Storage(
            BlobStoreError::NotFound | BlobStoreError::VersionMismatch,
        ) if refresh_receipt => (StatusCode::CONFLICT, STAGED_UPLOAD_RECEIPT_REQUIRED.into()),
        StagedVerificationError::Rejected(_)
        | StagedVerificationError::Storage(
            BlobStoreError::DigestMismatch
            | BlobStoreError::NotFound
            | BlobStoreError::VersionMismatch,
        ) => (
            StatusCode::CONFLICT,
            "Verified staged object is unavailable or contains different bytes".into(),
        ),
        StagedVerificationError::Storage(error) => map_blob_error(error),
        StagedVerificationError::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Staged object verification did not finish; retry completion".into(),
        ),
    }
}

async fn retire_pending_staged_receipt(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    version: attune_common::models::ArtifactVersion,
    grant: ArtifactUploadGrant,
    rejected: Option<Box<RejectedStagedObject>>,
) -> Result<(), (StatusCode, String)> {
    let retry = || -> (StatusCode, String) {
        (
            StatusCode::CONFLICT,
            "Staged receipt changed; retry completion".into(),
        )
    };
    let provider = grant.staged_provider_version.as_deref().ok_or_else(retry)?;
    let lease = state
        .file_transfers
        .upload(None)
        .map_err(|error| (StatusCode::SERVICE_UNAVAILABLE, error))?;
    let (tx, effect) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
        FileEvidenceRetentionRepository::lock_capture(&mut tx)
            .await
            .map_err(map_transport_error)?;
        let effect = authorize_version_mutation(state, &mut tx, user, &version).await?;
        let locked = ArtifactVersionRepository::find_by_id_for_update(&mut tx, version.id)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(retry)?;
        if locked.body_state != Some(ArtifactBodyState::Pending)
            || locked.object_key.as_deref() != Some(grant.object_key.as_str())
            || locked.file_path != version.file_path
        {
            return Err(retry());
        }
        if !ArtifactUploadGrantRepository::retire_staged_receipt(&mut tx, &grant)
            .await
            .map_err(map_repository_error)?
            || !ObjectMaintenanceRepository::reset_retired_upload(
                &mut tx,
                &grant.object_key,
                provider,
            )
            .await
            .map_err(map_repository_error)?
        {
            return Err(retry());
        }
        effect
            .ensure_fresh_on(&mut tx)
            .await
            .map_err(map_api_error)?;
        Ok((tx, effect))
    })
    .await
    .map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Staged receipt retirement admission timed out".into(),
        )
    })??;

    let store = state.blob_store.clone();
    // Hold the database fences through conditional retirement and COMMIT even
    // if the HTTP request goes away. If COMMIT fails after retirement, a fresh
    // attempt observes a missing file and can finish retiring the old receipt.
    state
        .file_transfers
        .finish_publication(lease, async move {
            if let Some(rejected) = rejected {
                effect.ensure_fresh().map_err(map_api_error)?;
                let deadline = effect.sensor_deadline.ok_or_else(|| {
                    (
                        StatusCode::FORBIDDEN,
                        "Sensor workload authority is unavailable".into(),
                    )
                })?;
                let retirement = store
                    .retire_rejected_staged_object(&rejected, deadline, effect.credential_deadline)
                    .await;
                effect.ensure_fresh().map_err(map_api_error)?;
                retirement.map_err(map_blob_error)?;
            }
            effect.commit(tx).await.map_err(map_api_error)?;
            effect.ensure_fresh().map_err(map_api_error)
        })
        .await
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Staged receipt retirement failed: {error}"),
            )
        })?
}

async fn recheck_staged_verification(
    proof: Option<&StagedObjectVerification>,
) -> Result<(), (StatusCode, String)> {
    if let Some(verified) = proof {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            verified.ensure_unchanged(),
        )
        .await
        .map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "Staged publication verification timed out".into(),
            )
        })?
        .map_err(map_blob_error)?;
    }
    Ok(())
}

async fn authorize_direct_log_segment_upload(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path((artifact_version, sequence)): Path<(i64, i64)>,
    Json(request): Json<DirectLogSegmentRequest>,
) -> Result<Json<DirectUploadResponse>, (StatusCode, String)> {
    require_direct_upload_manager(&user)?;
    if sequence < 0 || request.size_bytes == 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Log segment sequence and size must be valid".to_string(),
        ));
    }
    if request.sha256.len() != 64
        || !request
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Log segment SHA-256 must be 64 lowercase hexadecimal characters".to_string(),
        ));
    }
    let digest = decode_hex_digest(&request.sha256)?;
    let version = authorize_log_version(&state, &user, artifact_version).await?;
    if version.body_state != Some(ArtifactBodyState::Pending) {
        return Err((
            StatusCode::CONFLICT,
            "Log artifact is not pending".to_string(),
        ));
    }
    let stream = LogStreamRepository::find_by_artifact_version(&state.db, artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Log stream not found".to_string()))?;
    if stream.backend != LogStreamBackend::ObjectSegments {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    }
    if request.size_bytes > u64::try_from(stream.max_unflushed_bytes).unwrap_or_default() {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "Log segment exceeds its configured flush limit".to_string(),
        ));
    }
    let size = i64::try_from(request.size_bytes).map_err(|_| {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "Log segment is too large".into(),
        )
    })?;
    let existing_segment =
        LogStreamRepository::find_segment_by_sequence(&state.db, stream.id, sequence)
            .await
            .map_err(map_repository_error)?;
    match log_segment_commit_decision(
        existing_segment
            .as_ref()
            .map(|segment| (segment.sha256.as_str(), segment.size_bytes)),
        stream.sealed,
        stream.next_sequence,
        sequence,
        &request.sha256,
        size,
    )? {
        LogSegmentCommitDecision::Retry => {
            if reserve_proxy_log_upload(
                &state,
                &user,
                &stream,
                artifact_version,
                sequence,
                size,
                &request.sha256,
                &format!("logs/{}/segments/{sequence}", stream.id),
            )
            .await?
                != LogSegmentCommitDecision::Retry
            {
                return Err((
                    StatusCode::CONFLICT,
                    "Log retry changed while validating delivery".into(),
                ));
            }
            return Ok(Json(DirectUploadResponse::AlreadyReady {
                size_bytes: request.size_bytes,
            }));
        }
        LogSegmentCommitDecision::Commit => {}
    }

    let object_key = format!("logs/{}/segments/{sequence}", stream.id);
    let now = chrono::Utc::now();
    let existing_grant =
        ArtifactUploadGrantRepository::find_log_segment(&state.db, artifact_version, sequence)
            .await
            .map_err(map_repository_error)?;
    let settling = match &existing_grant {
        Some(grant) => ArtifactUploadGrantRepository::settlement_is_live(&state.db, grant.id)
            .await
            .map_err(map_repository_error)?,
        None => false,
    };
    let (grant_token, expires_at, settle_until, renew_grant) = match &existing_grant {
        Some(grant) if settling && grant.expires_at > now => {
            validate_log_grant_request(grant, &request)?;
            (grant.token, grant.expires_at, grant.settle_until, false)
        }
        Some(grant) if settling => {
            validate_log_grant_request(grant, &request)?;
            return Ok(Json(DirectUploadResponse::ProxyRequired));
        }
        Some(grant) if grant.state == ArtifactUploadGrantState::Completed => {
            return Err((
                StatusCode::CONFLICT,
                "Log upload grant completed before its segment was recorded".to_string(),
            ));
        }
        Some(grant) => {
            if validate_log_grant_request(grant, &request).is_err() {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            }
            let Some((expires_at, settle_until)) = direct_upload_expiry(&user, now)? else {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            };
            (grant.token, expires_at, settle_until, true)
        }
        None => {
            let Some((expires_at, settle_until)) = direct_upload_expiry(&user, now)? else {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            };
            (uuid::Uuid::new_v4(), expires_at, settle_until, false)
        }
    };
    let expires_in = (expires_at - now)
        .to_std()
        .map_err(|_| (StatusCode::CONFLICT, "Log upload grant has expired".into()))?;
    let key = ObjectKey::new(&object_key).map_err(map_blob_error)?;
    let authorization = state
        .blob_store
        .authorize_direct_upload(
            &key,
            &DirectUploadSpec {
                content_length: request.size_bytes,
                sha256: digest,
                content_type: "application/octet-stream".to_string(),
                expires_in,
            },
        )
        .await
        .map_err(map_blob_error)?;
    let Some(authorization) = authorization.filter(|grant| grant.uses_https()) else {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    };

    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    let effect = authorize_bound_log_mutation(&state, &mut transaction, &user, &version).await?;
    let locked_version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, artifact_version)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| (StatusCode::CONFLICT, "Log artifact disappeared".to_string()))?;
    if locked_version.body_state != Some(ArtifactBodyState::Pending) {
        return Err((StatusCode::CONFLICT, "Log artifact is not pending".into()));
    }
    let locked_stream = LogStreamRepository::lock(&mut transaction, stream.id)
        .await
        .map_err(map_repository_error)?;
    LogStreamRepository::check_close_append(
        &mut transaction,
        locked_stream.id,
        sequence,
        size,
        &request.sha256,
        &object_key,
        None,
    )
    .await
    .map_err(map_repository_error)?;
    check_delivery_bounds(
        &mut transaction,
        &user,
        artifact_version,
        Some(stream.id),
        DeliveryOperation::Append {
            sequence,
            end: delivery_append_end(&locked_stream, sequence, size)?,
        },
    )
    .await?;
    let locked_grant = ArtifactUploadGrantRepository::find_log_segment_for_update(
        &mut transaction,
        artifact_version,
        sequence,
    )
    .await
    .map_err(map_repository_error)?;
    let locked_segment = LogStreamRepository::find_segment(&mut transaction, stream.id, sequence)
        .await
        .map_err(map_repository_error)?;
    if log_segment_commit_decision(
        locked_segment
            .as_ref()
            .map(|segment| (segment.sha256.as_str(), segment.size_bytes)),
        locked_stream.sealed,
        locked_stream.next_sequence,
        sequence,
        &request.sha256,
        size,
    )? == LogSegmentCommitDecision::Retry
    {
        effect
            .ensure_fresh_on(&mut transaction)
            .await
            .map_err(map_api_error)?;
        effect.commit(transaction).await.map_err(map_api_error)?;
        effect.ensure_fresh().map_err(map_api_error)?;
        return Ok(Json(DirectUploadResponse::AlreadyReady {
            size_bytes: request.size_bytes,
        }));
    }
    match locked_grant {
        Some(grant) => {
            validate_log_grant_request(&grant, &request)?;
            if grant.token != grant_token {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            }
            if renew_grant {
                if !ArtifactUploadGrantRepository::renew(
                    &mut transaction,
                    grant.id,
                    expires_at,
                    settle_until,
                )
                .await
                .map_err(map_repository_error)?
                {
                    return Err((StatusCode::CONFLICT, "Log upload grant changed".into()));
                }
            } else if !ArtifactUploadGrantRepository::settlement_is_live(
                &mut *transaction,
                grant.id,
            )
            .await
            .map_err(map_repository_error)?
            {
                return Err(log_settlement_expired());
            } else if grant.expires_at <= chrono::Utc::now() {
                return Ok(Json(DirectUploadResponse::ProxyRequired));
            }
        }
        None => {
            ObjectMaintenanceRepository::reserve_upload(&mut *transaction, &object_key, "log")
                .await
                .map_err(map_repository_error)?;
            ArtifactUploadGrantRepository::create(
                &mut *transaction,
                CreateArtifactUploadGrantInput {
                    token: grant_token,
                    artifact_version,
                    segment_sequence: Some(sequence),
                    object_key: object_key.clone(),
                    expected_size: size,
                    expected_sha256: request.sha256.clone(),
                    content_type: "application/octet-stream".to_string(),
                    expires_at,
                    settle_until,
                },
            )
            .await
            .map_err(map_repository_error)?;
        }
    }
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    effect.commit(transaction).await.map_err(map_api_error)?;
    effect.ensure_fresh().map_err(map_api_error)?;
    if expires_at <= chrono::Utc::now() {
        return Ok(Json(DirectUploadResponse::ProxyRequired));
    }
    Ok(Json(DirectUploadResponse::Upload {
        grant_token,
        method: "PUT".to_string(),
        url: authorization.url,
        headers: authorization.required_headers,
        expires_at,
    }))
}

fn validate_log_grant_request(
    grant: &ArtifactUploadGrant,
    request: &DirectLogSegmentRequest,
) -> Result<(), (StatusCode, String)> {
    if u64::try_from(grant.expected_size).ok() != Some(request.size_bytes)
        || grant.expected_sha256 != request.sha256
        || grant.content_type != "application/octet-stream"
    {
        return Err((
            StatusCode::CONFLICT,
            "Log upload grant was already issued for different content".to_string(),
        ));
    }
    Ok(())
}

async fn complete_direct_log_segment_upload(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(grant_token): Path<uuid::Uuid>,
    Json(request): Json<DirectUploadCompletionRequest>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    require_direct_upload_manager(&user)?;
    let grant = ArtifactUploadGrantRepository::find_by_token(&state.db, grant_token)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                "Log upload grant not found".to_string(),
            )
        })?;
    let sequence = grant.segment_sequence.ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            "Log upload grant not found".to_string(),
        )
    })?;
    let version = authorize_log_version(&state, &user, grant.artifact_version).await?;
    let stream = LogStreamRepository::find_by_artifact_version(&state.db, grant.artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Log stream not found".to_string()))?;
    let key = ObjectKey::new(&grant.object_key).map_err(map_blob_error)?;
    let requested_version = request
        .provider_version
        .as_deref()
        .map(ProviderVersion::from_stored)
        .transpose()
        .map_err(map_blob_error)?;
    let stored = match &requested_version {
        Some(provider_version) => state
            .blob_store
            .head_version(&key, provider_version)
            .await
            .map_err(map_blob_error)?,
        None => state.blob_store.head(&key).await.map_err(map_blob_error)?,
    }
    .ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "Uploaded log segment was not found".to_string(),
        )
    })?;
    let digest = decode_hex_digest(&grant.expected_sha256)?;
    if !stored_object_matches(
        &stored,
        u64::try_from(grant.expected_size).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid grant size".into(),
            )
        })?,
        digest,
    ) {
        return Err((
            StatusCode::CONFLICT,
            "Uploaded log segment does not match its grant".to_string(),
        ));
    }

    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    let effect = authorize_bound_log_mutation(&state, &mut transaction, &user, &version).await?;
    let locked_version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, grant.artifact_version)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| (StatusCode::CONFLICT, "Log artifact disappeared".to_string()))?;
    let locked_stream = LogStreamRepository::lock(&mut transaction, stream.id)
        .await
        .map_err(map_repository_error)?;
    LogStreamRepository::check_close_append(
        &mut transaction,
        locked_stream.id,
        sequence,
        grant.expected_size,
        &grant.expected_sha256,
        &grant.object_key,
        Some(stored.provider_version.as_stored()),
    )
    .await
    .map_err(map_repository_error)?;
    check_delivery_bounds(
        &mut transaction,
        &user,
        grant.artifact_version,
        Some(stream.id),
        DeliveryOperation::Append {
            sequence,
            end: delivery_append_end(&locked_stream, sequence, grant.expected_size)?,
        },
    )
    .await?;
    let locked_grant =
        ArtifactUploadGrantRepository::find_by_token_for_update(&mut transaction, grant_token)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| {
                (
                    StatusCode::NOT_FOUND,
                    "Log upload grant not found".to_string(),
                )
            })?;
    if locked_grant.state == ArtifactUploadGrantState::Completed {
        if locked_grant.completed_provider_version.as_deref()
            == Some(stored.provider_version.as_stored())
        {
            effect
                .ensure_fresh_on(&mut transaction)
                .await
                .map_err(map_api_error)?;
            effect.commit(transaction).await.map_err(map_api_error)?;
            require_fresh_log_acknowledgement(&effect)?;
            return Ok(StatusCode::OK);
        }
        return Err((
            StatusCode::CONFLICT,
            "Log upload grant was completed with a different object version".to_string(),
        ));
    }
    if locked_version.body_state != Some(ArtifactBodyState::Pending) {
        return Err((StatusCode::CONFLICT, "Log artifact is not pending".into()));
    }
    if !ArtifactUploadGrantRepository::settlement_is_live(&mut *transaction, locked_grant.id)
        .await
        .map_err(map_repository_error)?
    {
        return Err(log_settlement_expired());
    }
    let existing = LogStreamRepository::find_segment(&mut transaction, stream.id, sequence)
        .await
        .map_err(map_repository_error)?;
    let decision = log_segment_commit_decision(
        existing
            .as_ref()
            .map(|segment| (segment.sha256.as_str(), segment.size_bytes)),
        locked_stream.sealed,
        locked_stream.next_sequence,
        sequence,
        &locked_grant.expected_sha256,
        locked_grant.expected_size,
    )?;
    ObjectMaintenanceRepository::record_uploaded(
        &mut *transaction,
        &locked_grant.object_key,
        stored.provider_version.as_stored(),
        stored.size as i64,
    )
    .await
    .map_err(map_repository_error)?;
    if decision == LogSegmentCommitDecision::Commit {
        LogStreamRepository::commit_segment(
            &mut transaction,
            &locked_stream,
            sequence,
            locked_grant.expected_size,
            &locked_grant.expected_sha256,
            &locked_grant.object_key,
            stored.provider_version.as_stored(),
        )
        .await
        .map_err(map_repository_error)?;
    }
    if !ArtifactUploadGrantRepository::mark_completed(
        &mut transaction,
        locked_grant.id,
        stored.provider_version.as_stored(),
    )
    .await
    .map_err(map_repository_error)?
    {
        return Err(log_settlement_expired());
    }
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    effect.commit(transaction).await.map_err(map_api_error)?;
    require_fresh_log_acknowledgement(&effect)?;
    Ok(StatusCode::OK)
}

fn require_direct_upload_manager(user: &AuthenticatedUser) -> Result<(), (StatusCode, String)> {
    if matches!(
        user.claims.token_type,
        TokenType::Worker | TokenType::Sensor
    ) {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "Direct uploads require a worker or sensor token".to_string(),
        ))
    }
}

async fn commit_log_segment(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path((artifact_version, sequence)): Path<(i64, i64)>,
    body: Body,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let version = authorize_log_version(&state, &user, artifact_version).await?;
    let stream = LogStreamRepository::find_by_artifact_version(&state.db, artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Log stream not found".to_string()))?;
    if stream.backend != LogStreamBackend::ObjectSegments {
        return Err((
            StatusCode::CONFLICT,
            "Shared-file log streams do not accept object segments".to_string(),
        ));
    }
    let bytes = axum::body::to_bytes(body, stream.max_unflushed_bytes as usize)
        .await
        .map_err(|error| (StatusCode::PAYLOAD_TOO_LARGE, error.to_string()))?;
    if bytes.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "Log segments cannot be empty".to_string(),
        ));
    }
    let digest = Sha256::digest(&bytes);
    let digest_hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();

    if let Some(c) =
        attune_common::log_delivery::credential(&user.claims).map_err(map_transport_error)?
    {
        let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
        let fence = attune_common::repositories::log_delivery::LogDeliveryRepository::require(
            &mut tx,
            artifact_version,
            c.worker,
            c.instance,
        )
        .await
        .map_err(map_transport_error)?;
        fence
            .append(sequence, bytes.len() as i64, &digest_hex)
            .map_err(map_transport_error)?;
        tx.commit().await.map_err(map_sqlx_error)?;
    }
    let existing = LogStreamRepository::find_segment_by_sequence(&state.db, stream.id, sequence)
        .await
        .map_err(map_repository_error)?;
    log_segment_commit_decision(
        existing
            .as_ref()
            .map(|segment| (segment.sha256.as_str(), segment.size_bytes)),
        stream.sealed,
        stream.next_sequence,
        sequence,
        &digest_hex,
        bytes.len() as i64,
    )?;

    let key = ObjectKey::new(format!("logs/{}/segments/{sequence}", stream.id))
        .map_err(map_blob_error)?;
    if reserve_proxy_log_upload(
        &state,
        &user,
        &stream,
        artifact_version,
        sequence,
        bytes.len() as i64,
        &digest_hex,
        key.as_str(),
    )
    .await?
        == LogSegmentCommitDecision::Retry
    {
        return Ok(StatusCode::OK);
    }
    let digest_array: [u8; 32] = digest.into();
    // Spool delivery already owns bounded exact bytes. Use one create-only PUT
    // instead of the generic multipart staging/copy path for these segments.
    let put = if attune_common::log_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .is_some()
    {
        state
            .blob_store
            .put_file_atomic(
                &key,
                body_from_bytes(bytes.clone()),
                bytes.len() as u64,
                digest_array,
            )
            .await
    } else {
        state
            .blob_store
            .put(&key, body_from_bytes(bytes.clone()), digest_array)
            .await
    };
    let stored = match put {
        Ok(stored) => stored,
        Err(BlobStoreError::Conflict) => {
            let stored = state
                .blob_store
                .head(&key)
                .await
                .map_err(map_blob_error)?
                .ok_or_else(|| {
                    (
                        StatusCode::CONFLICT,
                        "Log segment object write conflicted".to_string(),
                    )
                })?;
            if !stored_object_matches(&stored, bytes.len() as u64, digest_array) {
                return Err((
                    StatusCode::CONFLICT,
                    "Log sequence object contains different bytes".to_string(),
                ));
            }
            stored
        }
        Err(error) => return Err(map_blob_error(error)),
    };

    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    let effect = authorize_bound_log_mutation(&state, &mut transaction, &user, &version).await?;
    effect
        .require_log_append(sequence, bytes.len() as i64, &digest_hex)
        .map_err(map_transport_error)?;
    let locked_version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, artifact_version)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| (StatusCode::CONFLICT, "Log artifact disappeared".to_string()))?;
    let locked = LogStreamRepository::lock(&mut transaction, stream.id)
        .await
        .map_err(map_repository_error)?;
    LogStreamRepository::check_close_append(
        &mut transaction,
        locked.id,
        sequence,
        bytes.len() as i64,
        &digest_hex,
        key.as_str(),
        Some(stored.provider_version.as_stored()),
    )
    .await
    .map_err(map_repository_error)?;
    check_delivery_bounds(
        &mut transaction,
        &user,
        artifact_version,
        Some(stream.id),
        DeliveryOperation::Append {
            sequence,
            end: delivery_append_end(&locked, sequence, bytes.len() as i64)?,
        },
    )
    .await?;
    let locked_grant = ArtifactUploadGrantRepository::find_log_segment_for_update(
        &mut transaction,
        artifact_version,
        sequence,
    )
    .await
    .map_err(map_repository_error)?;
    let existing = LogStreamRepository::find_segment(&mut transaction, stream.id, sequence)
        .await
        .map_err(map_repository_error)?;
    let decision = log_segment_commit_decision(
        existing
            .as_ref()
            .map(|segment| (segment.sha256.as_str(), segment.size_bytes)),
        locked.sealed,
        locked.next_sequence,
        sequence,
        &digest_hex,
        bytes.len() as i64,
    )?;
    check_log_segment_body_state(locked_version.body_state, locked.sealed, decision)?;
    match decision {
        LogSegmentCommitDecision::Retry => {
            complete_proxy_log_grant(
                &mut transaction,
                locked_grant.as_ref(),
                &digest_hex,
                bytes.len() as i64,
                key.as_str(),
                stored.provider_version.as_stored(),
            )
            .await?;
            effect
                .ensure_fresh_on(&mut transaction)
                .await
                .map_err(map_api_error)?;
            effect.commit(transaction).await.map_err(map_api_error)?;
            require_fresh_log_acknowledgement(&effect)?;
            return Ok(StatusCode::OK);
        }
        LogSegmentCommitDecision::Commit => {}
    }
    ObjectMaintenanceRepository::record_uploaded(
        &mut *transaction,
        key.as_str(),
        stored.provider_version.as_stored(),
        stored.size as i64,
    )
    .await
    .map_err(map_repository_error)?;
    LogStreamRepository::commit_segment(
        &mut transaction,
        &locked,
        sequence,
        bytes.len() as i64,
        &digest_hex,
        key.as_str(),
        stored.provider_version.as_stored(),
    )
    .await
    .map_err(map_repository_error)?;
    complete_proxy_log_grant(
        &mut transaction,
        locked_grant.as_ref(),
        &digest_hex,
        bytes.len() as i64,
        key.as_str(),
        stored.provider_version.as_stored(),
    )
    .await?;
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    effect.commit(transaction).await.map_err(map_api_error)?;
    require_fresh_log_acknowledgement(&effect)?;
    debug!(
        artifact_version = version.id,
        stream_id = stream.id,
        sequence,
        bytes = bytes.len(),
        "Committed log segment"
    );
    Ok(StatusCode::CREATED)
}

fn require_fresh_log_acknowledgement(
    effect: &crate::recorded_files::FileMutationProof,
) -> Result<(), (StatusCode, String)> {
    // The transaction has committed. If its acknowledgement missed the
    // cutoff, ask the writer to retry the same sequence with current authority.
    effect.ensure_fresh().map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Log acknowledgement requires current authority".into(),
        )
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Reserve an exact authorized version, stream, sequence, size, digest, and object key"
)]
async fn reserve_proxy_log_upload(
    state: &AppState,
    user: &AuthenticatedUser,
    stream: &LogStream,
    artifact_version: i64,
    sequence: i64,
    size: i64,
    sha256: &str,
    object_key: &str,
) -> Result<LogSegmentCommitDecision, (StatusCode, String)> {
    let now = chrono::Utc::now();
    let expires_at = now
        + chrono::Duration::from_std(DIRECT_UPLOAD_TTL)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let settle_until = expires_at + DIRECT_UPLOAD_SETTLEMENT_GRACE;
    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    let initial = ArtifactVersionRepository::find_by_id(&mut *transaction, artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::FORBIDDEN, "Artifact version unavailable".into()))?;
    let effect = authorize_bound_log_mutation(state, &mut transaction, user, &initial).await?;
    effect
        .require_log_append(sequence, size, sha256)
        .map_err(map_transport_error)?;
    let version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, artifact_version)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| (StatusCode::CONFLICT, "Log artifact disappeared".to_string()))?;
    let locked_stream = LogStreamRepository::lock(&mut transaction, stream.id)
        .await
        .map_err(map_repository_error)?;
    LogStreamRepository::check_close_append(
        &mut transaction,
        locked_stream.id,
        sequence,
        size,
        sha256,
        object_key,
        None,
    )
    .await
    .map_err(map_repository_error)?;
    check_delivery_bounds(
        &mut transaction,
        user,
        artifact_version,
        Some(stream.id),
        DeliveryOperation::Append {
            sequence,
            end: delivery_append_end(&locked_stream, sequence, size)?,
        },
    )
    .await?;
    let existing_segment = LogStreamRepository::find_segment(&mut transaction, stream.id, sequence)
        .await
        .map_err(map_repository_error)?;
    let decision = log_segment_commit_decision(
        existing_segment
            .as_ref()
            .map(|segment| (segment.sha256.as_str(), segment.size_bytes)),
        locked_stream.sealed,
        locked_stream.next_sequence,
        sequence,
        sha256,
        size,
    )?;
    check_log_segment_body_state(version.body_state, locked_stream.sealed, decision)?;
    if decision == LogSegmentCommitDecision::Retry {
        effect
            .ensure_fresh_on(&mut transaction)
            .await
            .map_err(map_api_error)?;
        effect.commit(transaction).await.map_err(map_api_error)?;
        require_fresh_log_acknowledgement(&effect)?;
        return Ok(decision);
    }
    let grant = ArtifactUploadGrantRepository::find_log_segment_for_update(
        &mut transaction,
        artifact_version,
        sequence,
    )
    .await
    .map_err(map_repository_error)?;
    match grant {
        Some(grant)
            if grant.expected_size == size
                && grant.expected_sha256 == sha256
                && grant.object_key == object_key =>
        {
            if !ArtifactUploadGrantRepository::settlement_is_live(&mut *transaction, grant.id)
                .await
                .map_err(map_repository_error)?
                && !ArtifactUploadGrantRepository::renew(
                    &mut transaction,
                    grant.id,
                    expires_at,
                    settle_until,
                )
                .await
                .map_err(map_repository_error)?
            {
                return Err((StatusCode::CONFLICT, "Log upload grant changed".into()));
            }
        }
        Some(_) => {
            return Err((
                StatusCode::CONFLICT,
                "Log sequence is reserved for different bytes".to_string(),
            ));
        }
        None => {
            ArtifactUploadGrantRepository::create(
                &mut *transaction,
                CreateArtifactUploadGrantInput {
                    token: uuid::Uuid::new_v4(),
                    artifact_version,
                    segment_sequence: Some(sequence),
                    object_key: object_key.to_string(),
                    expected_size: size,
                    expected_sha256: sha256.to_string(),
                    content_type: "application/octet-stream".to_string(),
                    expires_at,
                    settle_until,
                },
            )
            .await
            .map_err(map_repository_error)?;
        }
    }
    ObjectMaintenanceRepository::reserve_upload(&mut *transaction, object_key, "log")
        .await
        .map_err(map_repository_error)?;
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    effect.commit(transaction).await.map_err(map_api_error)?;
    require_fresh_log_acknowledgement(&effect)?;
    Ok(decision)
}

async fn complete_proxy_log_grant(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    grant: Option<&ArtifactUploadGrant>,
    sha256: &str,
    size: i64,
    object_key: &str,
    provider_version: &str,
) -> Result<(), (StatusCode, String)> {
    let Some(grant) = grant else {
        return Ok(());
    };
    if grant.state == ArtifactUploadGrantState::Completed {
        return Ok(());
    }
    if grant.expected_sha256 != sha256
        || grant.expected_size != size
        || grant.object_key != object_key
    {
        return Err((
            StatusCode::CONFLICT,
            "Log upload grant does not match the proxied segment".to_string(),
        ));
    }
    if !ArtifactUploadGrantRepository::mark_completed(transaction, grant.id, provider_version)
        .await
        .map_err(map_repository_error)?
    {
        return Err(log_settlement_expired());
    }
    Ok(())
}

fn log_settlement_expired() -> (StatusCode, String) {
    (
        StatusCode::CONFLICT,
        attune_common::artifact_transport::LOG_UPLOAD_SETTLEMENT_EXPIRED.into(),
    )
}

fn log_segment_retry_matches(
    existing_sha256: &str,
    existing_size: i64,
    retry_sha256: &str,
    retry_size: i64,
) -> bool {
    existing_sha256 == retry_sha256 && existing_size == retry_size
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum LogSegmentCommitDecision {
    Retry,
    Commit,
}

fn check_log_segment_body_state(
    state: Option<ArtifactBodyState>,
    sealed: bool,
    decision: LogSegmentCommitDecision,
) -> Result<(), (StatusCode, String)> {
    if state == Some(ArtifactBodyState::Pending)
        || (state == Some(ArtifactBodyState::Ready)
            && sealed
            && decision == LogSegmentCommitDecision::Retry)
    {
        return Ok(());
    }
    Err((StatusCode::CONFLICT, "Log artifact is not pending".into()))
}

fn log_segment_commit_decision(
    existing: Option<(&str, i64)>,
    sealed: bool,
    next_sequence: i64,
    sequence: i64,
    digest: &str,
    size: i64,
) -> Result<LogSegmentCommitDecision, (StatusCode, String)> {
    if let Some((existing_digest, existing_size)) = existing {
        if log_segment_retry_matches(existing_digest, existing_size, digest, size) {
            return Ok(LogSegmentCommitDecision::Retry);
        }
        return Err((
            StatusCode::CONFLICT,
            "Log sequence already contains different bytes".to_string(),
        ));
    }
    if sealed || sequence != next_sequence {
        return Err((
            StatusCode::CONFLICT,
            format!("Expected log sequence {next_sequence}"),
        ));
    }
    Ok(LogSegmentCommitDecision::Commit)
}

#[derive(serde::Deserialize)]
struct SealLogQuery {
    #[serde(default)]
    truncated: bool,
}

#[tracing::instrument(
    name = "log_stream_seal",
    level = "debug",
    skip_all,
    fields(artifact_version)
)]
async fn seal_log_stream(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(artifact_version): Path<i64>,
    Query(query): Query<SealLogQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    tracing::Span::current().record("artifact_version", artifact_version);
    // Discovery is read-only. Object source/target authorization belongs inside
    // its bounded phase, rather than an earlier transaction with no SQL limits.
    let version = ArtifactVersionRepository::find_by_id(&state.db, artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Artifact version not found".into()))?;
    let stream = LogStreamRepository::find_by_artifact_version(&state.db, artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Log stream not found".to_string()))?;
    if stream.backend == LogStreamBackend::ObjectSegments {
        file_authorization_scope(&user, FileOperation::LogMutation)?;
        let path = version.file_path.as_deref().ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "Log artifact version has no authorization path".into(),
            )
        })?;
        if validate_file_path_binding(&state, path)
            .await?
            .is_some_and(|bound| bound.id != version.id)
        {
            return Err((StatusCode::FORBIDDEN, "Log path binding changed".into()));
        }
        return object_close::seal(state, user, version, stream.id, headers, query.truncated).await;
    }
    if attune_common::log_delivery::workflow_credential(&user.claims)
        .map_err(map_transport_error)?
        .is_some()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Native workflow log requires object segments".into(),
        ));
    }
    let version = authorize_seal_log_version(&state, &user, artifact_version).await?;
    // Shared append uses source -> artifact advisory -> version -> stream ->
    // flock. Sealing must acquire the same locks before taking its file snapshot.
    let trace = SharedGraphTransactionTrace::new("api.log_stream_seal");
    let operation = Box::pin(async {
        let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
        trace.begun();
        trace.stage("version_authorization");
        let effect = Box::pin(authorize_bound_log_mutation(
            &state,
            &mut transaction,
            &user,
            &version,
        ))
        .await?;
        trace.stage("version_and_stream_locks");
        let version =
            ArtifactVersionRepository::find_by_id_for_update(&mut transaction, artifact_version)
                .await
                .map_err(map_repository_error)?
                .ok_or_else(|| {
                    (
                        StatusCode::FORBIDDEN,
                        "Worker log version unavailable".into(),
                    )
                })?;
        let stream = LogStreamRepository::lock(&mut transaction, stream.id)
            .await
            .map_err(map_repository_error)?;
        trace.stage("encrypted_seal_proof");
        let proof = Box::pin(encrypted_log_seal_proof(
            &mut transaction,
            &state,
            &user,
            &version,
            &stream,
            &headers,
            &effect,
        ))
        .await?;
        let mut verifier = proof.as_ref().map(|proof| {
            attune_common::runtime_log_completion::FrameVerifier::new(
                state
                    .config
                    .security
                    .encryption_key
                    .as_deref()
                    .expect("validated encryption key"),
                proof.execution,
                version.id,
                proof.plaintext_cap,
                proof.ciphertext_cap,
            )
        });
        trace.stage("shared_file_snapshot");
        let shared_snapshot = if stream.backend == LogStreamBackend::SharedFile {
            let file_path = version.file_path.as_deref().ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "Shared log has no file path".to_string(),
                )
            })?;
            let transport = VolumeTransport::new(&state.config.artifacts_dir);
            let snapshot = if attune_common::worker_delivery::credential(&user.claims)
                .map_err(map_transport_error)?
                .is_some()
            {
                let (_, permit, _) = effect.worker.as_ref().ok_or_else(|| {
                    (
                        StatusCode::FORBIDDEN,
                        "Worker delivery proof unavailable".into(),
                    )
                })?;
                transport
                    .inspect_log_file(file_path, Some(permit.max_bytes as u64))
                    .await
            } else {
                transport
                    .inspect_log_file(file_path, proof.as_ref().map(|proof| proof.ciphertext_cap))
                    .await
            };
            Some(snapshot.map_err(map_transport_error)?)
        } else {
            None
        };
        trace.stage("seal_state_validation");
        if stream.sealed && proof.is_none() {
            effect
                .ensure_fresh_on(&mut transaction)
                .await
                .map_err(map_api_error)?;
            let unchanged = shared_snapshot.as_ref().is_none_or(|(_, size, digest)| {
                version.size_bytes == i64::try_from(*size).ok()
                    && version.sha256.as_deref() == Some(hex_digest(digest).as_str())
            });
            let result = if unchanged
                && log_stream_seal_is_complete(
                    stream.truncated,
                    query.truncated,
                    version.body_state,
                ) {
                Ok(StatusCode::OK)
            } else {
                Err((
                    StatusCode::CONFLICT,
                    "Log stream was already sealed with different state".to_string(),
                ))
            };
            // Validation only. Await rollback rather than claiming that Drop
            // completed the transaction or publishing incidental authorization writes.
            trace.stage("validation_rollback");
            transaction.rollback().await.map_err(map_sqlx_error)?;
            trace.rolled_back();
            if result.is_ok() {
                effect.ensure_fresh().map_err(map_api_error)?;
            }
            return result;
        }
        if stream.backend == LogStreamBackend::ObjectSegments
            && ArtifactUploadGrantRepository::active_log_segment_exists(
                &mut *transaction,
                artifact_version,
            )
            .await
            .map_err(map_repository_error)?
        {
            return Err((
                StatusCode::CONFLICT,
                "A log segment upload is still settling".to_string(),
            ));
        }

        trace.stage("storage_verification");
        let verification_started = std::time::Instant::now();
        tracing::debug!(
            stage = "storage_verification",
            event = "started",
            "Log seal stage"
        );
        let (size, digest) = match stream.backend {
            LogStreamBackend::ObjectSegments => {
                let segments = LogStreamRepository::segments_with_conn(&mut transaction, stream.id)
                    .await
                    .map_err(map_repository_error)?;
                let verified = attune_common::object_log_verification::verify(
                    state.blob_store.as_ref(),
                    &stream,
                    &segments,
                    proof.as_ref().map(|proof| {
                        attune_common::object_log_verification::EncryptedInput {
                            key: state
                                .config
                                .security
                                .encryption_key
                                .as_deref()
                                .expect("validated encryption key"),
                            manifest: &proof.manifest,
                            plaintext_cap: proof.plaintext_cap,
                            ciphertext_cap: proof.ciphertext_cap,
                        }
                    }),
                )
                .await
                .map_err(|error| match error {
                    attune_common::object_log_verification::VerificationError::Storage(error) => {
                        map_blob_error(error)
                    }
                    attune_common::object_log_verification::VerificationError::Encrypted(error) => {
                        map_transport_error(error)
                    }
                    error @ attune_common::object_log_verification::VerificationError::Manifest => {
                        (StatusCode::FORBIDDEN, error.to_string())
                    }
                    error => (StatusCode::CONFLICT, error.to_string()),
                })?;
                // The storage-only verifier already consumed and authenticated
                // encrypted frames. Shared-file retains its existing verifier.
                verifier = None;
                (verified.size(), verified.sha256().to_owned())
            }
            LogStreamBackend::SharedFile => {
                let (_, size, digest) = shared_snapshot.as_ref().expect("shared snapshot");
                let size = i64::try_from(*size).map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Log size overflow".to_string(),
                    )
                })?;
                if let Some(verifier) = &mut verifier {
                    let path = version.file_path.as_deref().ok_or_else(|| {
                        (StatusCode::CONFLICT, "Shared log path unavailable".into())
                    })?;
                    let mut reader = VolumeTransport::new(&state.config.artifacts_dir)
                        .open_reader(path, 0)
                        .await
                        .map_err(map_transport_error)?;
                    let mut buffer = vec![0_u8; 64 * 1024];
                    loop {
                        let count = reader.read(&mut buffer).await.map_err(|_| {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "Shared log verification failed".into(),
                            )
                        })?;
                        if count == 0 {
                            break;
                        }
                        verifier
                            .update(&buffer[..count])
                            .map_err(map_transport_error)?;
                    }
                }
                (size, hex_digest(digest))
            }
        };
        tracing::debug!(
            stage = "storage_verification",
            event = "completed",
            elapsed_us = verification_started.elapsed().as_micros() as u64,
            "Log seal stage"
        );
        trace.stage("manifest_validation");
        if let Some(proof) = &proof {
            if proof.manifest.ciphertext_bytes != size as u64
                || proof.manifest.ciphertext_sha256 != digest
            {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Encrypted log final bytes do not match the authenticated manifest".into(),
                ));
            }
            if let Some(verifier) = verifier.take() {
                verifier
                    .finish(&proof.manifest)
                    .map_err(map_transport_error)?;
            }
            effect
                .ensure_fresh_on(&mut transaction)
                .await
                .map_err(map_api_error)?;
            if let Some((context, permit)) = &proof.recorded {
                attune_common::repositories::runtime_log_completion::RuntimeLogCompletionRepository::record(
                &mut transaction,context,permit,&proof.manifest,&proof.authenticated,query.truncated).await.map_err(map_transport_error)?;
            }

            ArtifactVersionRepository::set_encrypted_log_manifest(
                &mut transaction,
                version.id,
                &proof.authenticated,
            )
            .await
            .map_err(map_transport_error)?;
        }

        trace.stage("publication_revalidation");
        // These rows have remained locked since version_and_stream_locks;
        // storage verification cannot release them. Reuse that locked snapshot.
        let current_version = &version;
        let locked = &stream;
        if let Some((_, permit, _)) = &effect.worker {
            if !permit.allows(
                Some(stream.id),
                DeliveryOperation::Seal {
                    sequences: locked.next_sequence,
                    bytes: size,
                },
            ) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Worker delivery exceeds seal bounds".into(),
                ));
            }
        } else {
            check_delivery_bounds(
                &mut transaction,
                &user,
                artifact_version,
                Some(stream.id),
                DeliveryOperation::Seal {
                    sequences: locked.next_sequence,
                    bytes: size,
                },
            )
            .await?;
        }
        if locked.sealed {
            if log_stream_seal_is_complete(
                locked.truncated,
                query.truncated,
                current_version.body_state,
            ) && proof.as_ref().is_none_or(|_| {
                current_version.size_bytes == Some(size)
                    && current_version.sha256.as_deref() == Some(digest.as_str())
            }) {
                effect
                    .ensure_fresh_on(&mut transaction)
                    .await
                    .map_err(map_api_error)?;
                trace.stage("commit");
                transaction
                    .commit()
                    .await
                    .map_err(crate::middleware::ApiError::from)
                    .map_err(map_api_error)?;
                trace.committed();
                effect.ensure_fresh().map_err(map_api_error)?;
                return Ok(StatusCode::OK);
            }
            return Err((
                StatusCode::CONFLICT,
                "Log stream was concurrently sealed with different state".to_string(),
            ));
        }
        if current_version.body_state != Some(ArtifactBodyState::Pending) {
            return Err((
                StatusCode::CONFLICT,
                "Log artifact is not pending".to_string(),
            ));
        }
        trace.stage("final_freshness_and_publication");
        Box::pin(effect.ensure_fresh_on(&mut transaction))
            .await
            .map_err(map_api_error)?;
        if let Some((snapshot, _, _)) = &shared_snapshot {
            snapshot.freeze().map_err(map_transport_error)?;
        }
        match locked.backend {
            LogStreamBackend::ObjectSegments => {
                LogStreamRepository::seal(&mut transaction, stream.id, query.truncated)
                    .await
                    .map_err(map_repository_error)?;
            }
            LogStreamBackend::SharedFile => {
                LogStreamRepository::seal_shared_file(
                    &mut transaction,
                    stream.id,
                    size,
                    query.truncated,
                )
                .await
                .map_err(map_repository_error)?;
            }
        }
        let ready = if locked.backend == LogStreamBackend::ObjectSegments {
            ArtifactVersionRepository::mark_body_ready_in_transaction(
                &mut transaction,
                artifact_version,
                &format!("segments:{}", locked.next_sequence),
                size,
                &digest,
            )
            .await
        } else {
            ArtifactVersionRepository::mark_log_body_ready_in_transaction(
                &mut transaction,
                artifact_version,
                size,
                &digest,
            )
            .await
        }
        .map_err(map_repository_error)?;
        if ready.is_none() {
            return Err((
                StatusCode::CONFLICT,
                "Log artifact could not be marked ready".to_string(),
            ));
        }
        Box::pin(effect.ensure_fresh_on(&mut transaction))
            .await
            .map_err(map_api_error)?;
        trace.stage("commit");
        transaction
            .commit()
            .await
            .map_err(crate::middleware::ApiError::from)
            .map_err(map_api_error)?;
        trace.committed();
        effect.ensure_fresh().map_err(map_api_error)?;
        info!(
            artifact_version,
            stream_id = stream.id,
            backend = ?locked.backend,
            segments = locked.next_sequence,
            bytes = size,
            truncated = query.truncated,
            "Sealed runtime log stream"
        );
        Ok(StatusCode::OK)
    });
    let result = trace.observe(operation).await;
    trace.operation_result(match &result {
        Ok(_) => "success",
        Err((status, _)) if status.is_client_error() => "rejected",
        Err(_) => "error",
    });
    result
}

fn log_stream_seal_is_complete(
    sealed_truncated: bool,
    requested_truncated: bool,
    body_state: Option<ArtifactBodyState>,
) -> bool {
    sealed_truncated == requested_truncated && body_state == Some(ArtifactBodyState::Ready)
}

struct EncryptedLogSeal {
    recorded: Option<(
        attune_common::repositories::worker_delivery::DeliveryContext,
        attune_common::repositories::worker_delivery::DeliveryPermit,
    )>,
    execution: i64,
    plaintext_cap: u64,
    ciphertext_cap: u64,
    manifest: attune_common::runtime_log_completion::FinalLogManifest,
    authenticated: String,
}

#[allow(clippy::too_many_arguments)]
async fn encrypted_log_seal_proof(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    state: &AppState,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    stream: &LogStream,
    headers: &HeaderMap,
    effect: &crate::recorded_files::FileMutationProof,
) -> Result<Option<EncryptedLogSeal>, (StatusCode, String)> {
    use attune_common::repositories::worker_delivery::WorkerDeliveryRepository;
    let denied = || {
        (
            StatusCode::FORBIDDEN,
            "Authenticated encrypted log final manifest required".into(),
        )
    };
    let permit = match &effect.worker {
        Some((_, permit, _)) => Some(permit.clone()),
        None => WorkerDeliveryRepository::for_version(tx, version.id)
            .await
            .map_err(map_transport_error)?,
    };
    let encoding = version
        .meta
        .as_ref()
        .and_then(|meta| meta.get("log_encoding"))
        .and_then(|value| value.as_str());
    let encrypted = encoding.is_some()
        || permit
            .as_ref()
            .is_some_and(|permit| permit.max_plaintext_bytes.is_some());
    if !encrypted {
        if headers.contains_key("x-attune-log-final-manifest") {
            return Err(denied());
        }
        return Ok(None);
    }
    if encoding != Some(attune_common::runtime_read_log::ENCODING) {
        return Err(denied());
    }
    if permit.is_none() && user.claims.token_type == TokenType::Worker {
        let execution = version.execution.ok_or_else(denied)?;
        let worker = effect
            .log_delivery
            .as_ref()
            .map(|f| f.intent.worker)
            .map(Ok)
            .unwrap_or_else(|| pack_candidate_worker_id(user))?;
        if let Some(fence) = &effect.log_delivery {
            let supplied = headers
                .get("x-attune-log-final-manifest")
                .and_then(|v| v.to_str().ok());
            if fence.intent.execution != execution
                || supplied != fence.intent.authenticated_manifest.as_deref()
            {
                return Err(denied());
            }
        } else {
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::require_completion(tx,execution,worker).await.map_err(map_transport_error)?;
        }
        let authenticated = headers
            .get("x-attune-log-final-manifest")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(denied)?
            .to_owned();
        let key = attune_common::repositories::manager_log::ManagerLogRepository::key(
            &mut **tx,
            version.id,
            state.config.security.encryption_key.as_deref(),
        )
        .await
        .map_err(map_transport_error)?
        .ok_or_else(denied)?;
        let manifest =
            attune_common::runtime_log_completion::FinalLogManifest::open(&key, &authenticated)
                .map_err(map_transport_error)?;
        let stream_name = version
            .meta
            .as_ref()
            .and_then(|m| m.get("stream"))
            .and_then(|v| v.as_str())
            .ok_or_else(denied)?;
        let plaintext_cap = match stream_name {
            "stdout" => state
                .config
                .worker
                .as_ref()
                .map(|w| w.max_stdout_bytes)
                .unwrap_or(10 * 1024 * 1024) as u64,
            "stderr" => state
                .config
                .worker
                .as_ref()
                .map(|w| w.max_stderr_bytes)
                .unwrap_or(10 * 1024 * 1024) as u64,
            _ => return Err(denied()),
        };
        let ciphertext_cap = attune_common::runtime_read_log::maximum_encoded_bytes(plaintext_cap)
            .map_err(map_transport_error)?;
        if manifest.execution != execution
            || manifest.version != version.id
            || manifest.plaintext_bytes > plaintext_cap
            || manifest.ciphertext_bytes > ciphertext_cap
        {
            return Err(denied());
        }
        return Ok(Some(EncryptedLogSeal {
            recorded: None,
            execution,
            plaintext_cap,
            ciphertext_cap,
            manifest,
            authenticated,
        }));
    }
    let credential = attune_common::worker_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .ok_or_else(denied)?;
    let permit = permit.ok_or_else(denied)?;
    let context = effect
        .worker
        .as_ref()
        .map(|(context, _, _)| context.clone())
        .ok_or_else(denied)?;
    if version.execution != Some(context.execution) {
        return Err(denied());
    }
    if credential.permit != permit.id
        || permit.context != context.id
        || permit.log_stream != Some(stream.id)
        || permit.max_plaintext_bytes.is_none()
    {
        return Err(denied());
    }
    let authenticated = headers
        .get("x-attune-log-final-manifest")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(denied)?
        .to_owned();
    let key = attune_common::repositories::manager_log::ManagerLogRepository::key(
        &mut **tx,
        version.id,
        state.config.security.encryption_key.as_deref(),
    )
    .await
    .map_err(map_transport_error)?
    .ok_or_else(denied)?;
    let manifest =
        attune_common::runtime_log_completion::FinalLogManifest::open(&key, &authenticated)
            .map_err(map_transport_error)?;
    if manifest.execution != context.execution
        || manifest.version != version.id
        || manifest.plaintext_bytes > permit.max_plaintext_bytes.unwrap_or_default() as u64
        || manifest.ciphertext_bytes > permit.max_bytes as u64
    {
        return Err(denied());
    }
    Ok(Some(EncryptedLogSeal {
        execution: context.execution,
        plaintext_cap: permit.max_plaintext_bytes.ok_or_else(denied)? as u64,
        ciphertext_cap: permit.max_bytes as u64,
        recorded: Some((context, permit)),
        manifest,
        authenticated,
    }))
}

/// Structural path validation is not an authority grant. Purpose-specific worker
/// seals acquire their source fence once, in the actual sealing transaction,
/// before any version/file effects. Other credential types keep their preflight.
async fn authorize_seal_log_version(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    artifact_version: i64,
) -> Result<attune_common::models::artifact_version::ArtifactVersion, (StatusCode, String)> {
    let Some(credential) =
        attune_common::worker_delivery::credential(&user.claims).map_err(map_transport_error)?
    else {
        return authorize_log_version(state, user, artifact_version).await;
    };
    if credential.version != artifact_version {
        return Err((
            StatusCode::FORBIDDEN,
            "Worker delivery version mismatch".into(),
        ));
    }
    let version = ArtifactVersionRepository::find_by_id(&state.db, artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Artifact version not found".into()))?;
    let path = version.file_path.as_deref().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "Log artifact version has no authorization path".into(),
        )
    })?;
    let bound = validate_file_path_binding(state, path)
        .await?
        .ok_or_else(|| (StatusCode::FORBIDDEN, "Worker log path unavailable".into()))?;
    if bound.id != version.id {
        return Err((
            StatusCode::FORBIDDEN,
            "Worker log path binding changed".into(),
        ));
    }
    Ok(version)
}

async fn authorize_log_version(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    artifact_version: i64,
) -> Result<attune_common::models::artifact_version::ArtifactVersion, (StatusCode, String)> {
    let log_credential =
        attune_common::log_delivery::credential(&user.claims).map_err(map_transport_error)?;
    let capture_credential = attune_common::log_delivery::capture_credential(&user.claims)
        .map_err(map_transport_error)?;
    if capture_credential
        .as_ref()
        .is_some_and(|capture| capture.version != artifact_version)
    {
        return Err((StatusCode::FORBIDDEN, "Log capture version mismatch".into()));
    }
    let workflow_credential = attune_common::log_delivery::workflow_credential(&user.claims)
        .map_err(map_transport_error)?;
    if workflow_credential
        .as_ref()
        .is_some_and(|credential| credential.version != artifact_version)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Workflow log delivery version mismatch".into(),
        ));
    }
    if log_credential
        .as_ref()
        .is_some_and(|c| c.version != artifact_version)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Log delivery version mismatch".into(),
        ));
    }
    if attune_common::worker_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .is_some_and(|credential| credential.version != artifact_version)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Worker delivery version mismatch".into(),
        ));
    }
    let version = ArtifactVersionRepository::find_by_id(&state.db, artifact_version)
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                "Artifact version not found".to_string(),
            )
        })?;
    let file_path = version.file_path.as_deref().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "Log artifact version has no authorization path".to_string(),
        )
    })?;
    if log_credential.is_none() && workflow_credential.is_none() && capture_credential.is_none() {
        authorize_file_transfer(state, user, file_path, FileOperation::LogMutation).await?;
    }
    Ok(version)
}

pub(crate) async fn publish_file_authorized(
    state: &AppState,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    path: &std::path::Path,
) -> Result<(), (StatusCode, String)> {
    let mut limit = state.config.artifacts.max_upload_size;
    if crate::recorded_consumers::is_recorded(user).map_err(map_api_error)?
        || attune_common::worker_delivery::credential(&user.claims)
            .map_err(map_transport_error)?
            .is_some()
    {
        let mut connection = state.db.acquire().await.map_err(map_sqlx_error)?;
        let permit =
            attune_common::repositories::worker_delivery::WorkerDeliveryRepository::for_version(
                &mut connection,
                version.id,
            )
            .await
            .map_err(map_transport_error)?
            .ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    "File delivery cap unavailable".into(),
                )
            })?;
        limit = limit.min(permit.max_bytes as u64);
    }
    let mut reader = tokio::fs::File::open(path).await.map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "Artifact staging file unavailable".into(),
        )
    })?;
    let mut digest = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer).await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Artifact staging read failed".into(),
            )
        })?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .filter(|size| *size <= limit)
            .ok_or_else(|| {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Artifact exceeds its delivery byte cap".into(),
                )
            })?;
        digest.update(&buffer[..count]);
    }
    let digest: [u8; 32] = digest.finalize().into();
    drop(reader);
    let body = body_from_file(path).await.map_err(map_blob_error)?;
    publish_stream(state, user, version, body, size, digest, false).await
}

async fn publish_stream(
    state: &AppState,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    body: BlobBody,
    size: u64,
    digest: [u8; 32],
    stage_only: bool,
) -> Result<(), (StatusCode, String)> {
    let protected = {
        let mut conn = state.db.acquire().await.map_err(map_sqlx_error)?;
        attune_common::repositories::file_origin::FileOriginRepository::find(&mut conn, version.id)
            .await
            .map_err(map_transport_error)?
            .is_some()
    };
    if stage_only && protected {
        return Err((
            StatusCode::FORBIDDEN,
            "Origin-bound files require their authorized publication path".into(),
        ));
    }
    let lease = state
        .file_transfers
        .upload(protected.then_some(size))
        .map_err(|message| (StatusCode::TOO_MANY_REQUESTS, message))?;
    let owned = state.clone();
    let user = user.clone();
    let version = version.clone();
    state
        .file_transfers
        .spawn(lease, async move {
            publish_stream_owned(&owned, &user, &version, body, size, digest, stage_only).await
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Owned file publication failed; native settlement may remain pending".into(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "API shutdown canceled owned publication; native operation is NOT declared settled"
                    .into(),
            )
        })?
}

async fn publish_stream_owned(
    state: &AppState,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    body: BlobBody,
    size: u64,
    digest: [u8; 32],
    stage_only: bool,
) -> Result<(), (StatusCode, String)> {
    use attune_common::repositories::file_origin::FileOriginRepository;
    use attune_common::runtime_file_body;
    use futures::TryStreamExt;
    let mut preparation = state.db.begin().await.map_err(map_sqlx_error)?;
    let effect = authorize_version_mutation(state, &mut preparation, user, version).await?;
    let source = FileOriginRepository::find(&mut preparation, version.id)
        .await
        .map_err(map_transport_error)?;
    if stage_only && source.is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "Origin-bound files require their authorized publication path".into(),
        ));
    }
    let delivery_size = size;
    let (body, size, digest, file_proof) = if let Some(source) = source {
        // Encrypt one bounded byte snapshot, not a second opening of staging.
        let permit =
            attune_common::repositories::worker_delivery::WorkerDeliveryRepository::for_version(
                &mut preparation,
                version.id,
            )
            .await
            .map_err(map_transport_error)?
            .ok_or_else(|| (StatusCode::FORBIDDEN, "File byte cap unavailable".into()))?;
        let cap = state
            .config
            .artifacts
            .max_upload_size
            .min(permit.max_bytes as u64);
        if size > cap {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "File byte cap exceeded".into(),
            ));
        }
        let mut plaintext = Vec::new();
        let mut incoming = body;
        while let Some(chunk) = incoming.try_next().await.map_err(map_blob_error)? {
            if (plaintext.len() as u64)
                .checked_add(chunk.len() as u64)
                .is_none_or(|n| n > cap)
            {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "File byte cap exceeded".into(),
                ));
            }
            plaintext.extend_from_slice(&chunk);
        }
        if plaintext.len() as u64 != size
            || runtime_file_body::sha256(&plaintext) != hex_digest(&digest)
        {
            return Err((
                StatusCode::CONFLICT,
                "File staging changed during upload".into(),
            ));
        }
        let current =
            ArtifactVersionRepository::find_by_id_for_update(&mut preparation, version.id)
                .await
                .map_err(map_repository_error)?
                .ok_or_else(|| (StatusCode::FORBIDDEN, "File version unavailable".into()))?;
        if current.body_state == Some(ArtifactBodyState::Ready) {
            let proof = FileOriginRepository::body(&mut *preparation, version.id)
                .await
                .map_err(map_transport_error)?
                .ok_or_else(|| (StatusCode::FORBIDDEN, "Ready file proof unavailable".into()))?;
            if proof.plaintext_bytes != size as i64 || proof.plaintext_sha256 != hex_digest(&digest)
            {
                return Err((
                    StatusCode::CONFLICT,
                    "Ready file contains different bytes".into(),
                ));
            }
            effect
                .ensure_fresh_on(&mut preparation)
                .await
                .map_err(map_api_error)?;
            effect.commit(preparation).await.map_err(map_api_error)?;
            return effect.ensure_fresh().map_err(map_api_error);
        }
        let (ciphertext, manifest, authenticated) =
            match FileOriginRepository::pending_body(&mut preparation, version.id)
                .await
                .map_err(map_transport_error)?
            {
                Some((proof, ciphertext)) => {
                    if proof.plaintext_bytes != size as i64
                        || proof.plaintext_sha256 != hex_digest(&digest)
                    {
                        return Err((
                            StatusCode::CONFLICT,
                            "File upload is reserved for different bytes".into(),
                        ));
                    }
                    (ciphertext, proof.manifest(), proof.authenticated_manifest)
                }
                None => {
                    let sealed = runtime_file_body::seal(
                        &plaintext,
                        version.id,
                        source.origin_read,
                        state
                            .config
                            .security
                            .encryption_key
                            .as_deref()
                            .ok_or_else(|| {
                                (
                                    StatusCode::FORBIDDEN,
                                    "File encryption key unavailable".into(),
                                )
                            })?,
                    )
                    .map_err(map_transport_error)?;
                    FileOriginRepository::stage(&mut preparation, &sealed.1, &sealed.2, &sealed.0)
                        .await
                        .map_err(map_transport_error)?;
                    sealed
                }
            };
        let digest = decode_hex_digest(&manifest.ciphertext_sha256)?;
        (
            body_from_bytes(ciphertext.into()),
            manifest.ciphertext_bytes,
            digest,
            Some((manifest, authenticated)),
        )
    } else {
        (body, size, digest, None)
    };
    effect
        .ensure_fresh_on(&mut preparation)
        .await
        .map_err(map_api_error)?;
    effect.commit(preparation).await.map_err(map_api_error)?;
    effect.ensure_fresh().map_err(map_api_error)?;
    let key = ObjectKey::new(version.object_key.clone().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Pending artifact has no object key".to_string(),
        )
    })?)
    .map_err(map_blob_error)?;
    let reservation = reserve_proxy_artifact_upload(
        state,
        user,
        version,
        size,
        digest,
        key.as_str(),
        delivery_size,
    )
    .await?;
    // The outer instance tracker owns preparation, native I/O and publication.
    let blob_store = state.blob_store.clone();
    let put_pool = state.db.clone();
    let put_key = key.clone();
    let result = async {
        let result = async {
            if stage_only {
                let receipt = reservation.grant.as_ref()
                    .and_then(|grant| grant.staged_provider_version.as_deref());
                let existing = if let Some(published) = reservation.published_provider_version.as_deref() {
                    Some(lookup_receipted_object(blob_store.as_ref(), &put_key, published, size, digest)
                        .await.map_err(map_blob_error)?
                        .ok_or_else(|| (StatusCode::CONFLICT, "Published artifact version is unavailable".into()))?)
                } else {
                    lookup_staged_replay(blob_store.as_ref(), &put_key, receipt, size, digest)
                        .await.map_err(map_blob_error)?
                };
                if let Some(stored) = existing {
                    if stored_object_matches(&stored, size, digest) {
                        let verify_request = async {
                            verify_reader(body, size, Some(digest))
                                .try_for_each(|_| std::future::ready(Ok(())))
                                .await
                                .map_err(|_| (StatusCode::BAD_REQUEST, "Staged upload body failed verification".into()))
                        };
                        // Consume the retry body while hashing mutable storage
                        // so the client can keep making upload progress.
                        tokio::try_join!(
                            verify_request,
                            verify_staged_replay_object(blob_store.as_ref(), &stored),
                        )?;
                        return Ok(stored);
                    }
                    return Err((StatusCode::CONFLICT, "Staged object contains different bytes".into()));
                }
            }
            let outcome = if reservation.retention_put.is_some() {
                blob_store
                    .put_file_atomic(&put_key, body, size, digest)
                    .await
            } else {
                blob_store.put(&put_key, body, digest).await
            };
            let stored = match outcome {
                Ok(stored) => stored,
                Err(BlobStoreError::Conflict) => {
                    let stored = blob_store
                        .head(&put_key)
                        .await
                        .map_err(map_blob_error)?
                        .ok_or_else(|| {
                            (
                                StatusCode::CONFLICT,
                                "Artifact object write conflicted".to_string(),
                            )
                        })?;
                    if !stored_object_matches(&stored, size, digest) {
                        return Err((
                            StatusCode::CONFLICT,
                            "Artifact object key already contains different bytes".to_string(),
                        ));
                    }
                    stored
                }
                Err(error) => return Err(map_blob_error(error)),
            };
            if !stored_object_matches(&stored, size, digest) {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Artifact object verification failed".to_string(),
                ));
            }
            Ok::<_, (StatusCode, String)>(stored)
        }
        .await;
        attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::finish_put(&put_pool,reservation.retention_put,result.as_ref().ok()).await.map_err(map_transport_error)?;
        result
    }.await;
    let stored = result?;
    if stage_only {
        // An in-flight staged upload may outlast its first credential. The
        // active reservation can retain an exact storage observation. A
        // separate completion request must authorize publication.
        if let Some(grant) = reservation.grant {
            let recorded = ArtifactUploadGrantRepository::record_staged_version(
                &state.db,
                grant.token,
                stored.provider_version.as_stored(),
                grant.expires_at,
                grant.staged_provider_version.as_deref(),
            )
            .await
            .map_err(map_repository_error)?;
            if recorded {
                return Ok(());
            }
        }
        // There is no pending receipt to record. Acknowledge the published
        // version only after retaining fresh authority for the same bytes.
        let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
        let effect = authorize_version_mutation(state, &mut tx, user, version).await?;
        let published = ArtifactVersionRepository::find_by_id_for_update(&mut tx, version.id)
            .await
            .map_err(map_repository_error)?
            .is_some_and(|ready| {
                ready.body_state == Some(ArtifactBodyState::Ready)
                    && ready.object_key.as_deref() == Some(key.as_str())
                    && ready.provider_version.as_deref()
                        == Some(stored.provider_version.as_stored())
                    && ready.size_bytes == Some(stored.size as i64)
                    && ready.sha256.as_deref() == Some(hex_digest(&digest).as_str())
            });
        if !published {
            return Err((
                StatusCode::CONFLICT,
                "Staged artifact upload grant changed".into(),
            ));
        }
        effect.commit(tx).await.map_err(map_api_error)?;
        return effect.ensure_fresh().map_err(map_api_error);
    }

    let digest_hex = hex_digest(&digest);
    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_capture(&mut transaction)
        .await
        .map_err(map_transport_error)?;
    let effect = authorize_version_mutation(state, &mut transaction, user, version).await?;
    if LogStreamRepository::find_by_artifact_version_with_conn(&mut transaction, version.id)
        .await
        .map_err(map_repository_error)?
        .is_some()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Runtime logs require segment/seal operations".into(),
        ));
    }
    check_delivery_bounds(
        &mut transaction,
        user,
        version.id,
        None,
        DeliveryOperation::Complete {
            bytes: i64::try_from(delivery_size).map_err(|_| {
                (
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Artifact size overflow".into(),
                )
            })?,
        },
    )
    .await?;
    let locked_version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, version.id)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "Artifact version disappeared".to_string(),
                )
            })?;
    let locked_grant = ArtifactUploadGrantRepository::find_by_artifact_version_for_update(
        &mut transaction,
        version.id,
    )
    .await
    .map_err(map_repository_error)?;
    if locked_version.body_state == Some(ArtifactBodyState::Ready) {
        if locked_version.object_key.as_deref() != Some(key.as_str())
            || locked_version.provider_version.as_deref()
                != Some(stored.provider_version.as_stored())
            || locked_version.size_bytes != Some(stored.size as i64)
            || locked_version.sha256.as_deref() != Some(digest_hex.as_str())
        {
            return Err((
                StatusCode::CONFLICT,
                "Artifact body state changed during upload".to_string(),
            ));
        }
        effect
            .ensure_fresh_on(&mut transaction)
            .await
            .map_err(map_api_error)?;
        effect.commit(transaction).await.map_err(map_api_error)?;
        return effect.ensure_fresh().map_err(map_api_error);
    }
    if locked_version.body_state != Some(ArtifactBodyState::Pending)
        || locked_version.object_key.as_deref() != Some(key.as_str())
    {
        return Err((
            StatusCode::CONFLICT,
            "Artifact body state changed during upload".to_string(),
        ));
    }
    if let Some(grant) = &locked_grant {
        if grant.expected_size != stored.size as i64
            || grant.expected_sha256 != digest_hex
            || grant.object_key != key.as_str()
        {
            return Err((
                StatusCode::CONFLICT,
                "Artifact upload grant does not match the proxied body".to_string(),
            ));
        }
        if grant.state == ArtifactUploadGrantState::Expired {
            return Err((
                StatusCode::CONFLICT,
                attune_common::artifact_transport::PROXY_UPLOAD_SETTLEMENT_EXPIRED.into(),
            ));
        }
        if grant.state != ArtifactUploadGrantState::Issued {
            return Err((StatusCode::CONFLICT, "Artifact upload grant changed".into()));
        }
        if !ArtifactUploadGrantRepository::settlement_is_live(&mut *transaction, grant.id)
            .await
            .map_err(map_repository_error)?
        {
            return Err((
                StatusCode::CONFLICT,
                attune_common::artifact_transport::PROXY_UPLOAD_SETTLEMENT_EXPIRED.into(),
            ));
        }
    }
    require_stored_upload_version(state, &key, &stored, false).await?;
    ObjectMaintenanceRepository::record_uploaded(
        &mut *transaction,
        key.as_str(),
        stored.provider_version.as_stored(),
        stored.size as i64,
    )
    .await
    .map_err(map_repository_error)?;
    if let Some((manifest, authenticated)) = &file_proof {
        FileOriginRepository::complete(&mut transaction, manifest, authenticated)
            .await
            .map_err(map_transport_error)?;
    }
    ArtifactVersionRepository::mark_body_ready_in_transaction(
        &mut transaction,
        version.id,
        stored.provider_version.as_stored(),
        stored.size as i64,
        &digest_hex,
    )
    .await
    .map_err(map_repository_error)?
    .ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "Artifact body could not be marked ready".to_string(),
        )
    })?;
    if let Some(grant) = &locked_grant {
        if !ArtifactUploadGrantRepository::mark_completed(
            &mut transaction,
            grant.id,
            stored.provider_version.as_stored(),
        )
        .await
        .map_err(map_repository_error)?
        {
            return Err((
                StatusCode::CONFLICT,
                attune_common::artifact_transport::PROXY_UPLOAD_SETTLEMENT_EXPIRED.into(),
            ));
        }
    }
    if file_proof.is_some() {
        FileOriginRepository::finish(&mut transaction, version.id)
            .await
            .map_err(map_transport_error)?;
    }
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    effect.commit(transaction).await.map_err(map_api_error)?;
    effect.ensure_fresh().map_err(map_api_error)
}

#[derive(Debug)]
struct ProxyArtifactReservation {
    grant: Option<attune_common::models::artifact_upload_grant::ArtifactUploadGrant>,
    published_provider_version: Option<String>,
    retention_put: Option<uuid::Uuid>,
}

async fn check_proxy_reservation_handoff(
    state: &AppState,
    effect: &crate::recorded_files::FileMutationProof,
    reservation: ProxyArtifactReservation,
) -> Result<ProxyArtifactReservation, (StatusCode, String)> {
    if let Err(error) = effect.ensure_fresh() {
        if let Some(attempt) = reservation.retention_put {
            if let Err(cleanup) =
                FileEvidenceRetentionRepository::cancel_unsubmitted_put(&state.db, attempt).await
            {
                warn!(%cleanup, "Could not retire an unused file upload reservation");
            }
        }
        return Err(map_api_error(error));
    }
    Ok(reservation)
}

async fn reserve_proxy_artifact_upload(
    state: &AppState,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    size: u64,
    digest: [u8; 32],
    object_key: &str,
    delivery_size: u64,
) -> Result<ProxyArtifactReservation, (StatusCode, String)> {
    let size = i64::try_from(size).map_err(|_| {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            "Artifact is too large".into(),
        )
    })?;
    let sha256 = hex_digest(&digest);
    let content_type = version
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    let now = chrono::Utc::now();
    let expires_at = now
        + chrono::Duration::from_std(DIRECT_UPLOAD_TTL)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    // Retain an in-flight sensor recovery past the direct upload window.
    // The exact version, current lease, and credential are checked again
    // before publication. The signed URL expiry remains unchanged.
    let recovery_deadline = chrono::DateTime::from_timestamp(user.claims.exp, 0).filter(|_| {
        user.claims.scope.as_deref() == Some(attune_common::sensor_file_delivery::SCOPE)
    });
    let settle_until =
        (expires_at + DIRECT_UPLOAD_SETTLEMENT_GRACE).max(recovery_deadline.unwrap_or(expires_at));
    let mut transaction = state.db.begin().await.map_err(map_sqlx_error)?;
    // PUT admission must enter the graph before authority, artifact/version or
    // grant locks, not acquire the gate late inside begin_put after targets.
    attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_capture(
        &mut transaction,
    )
    .await
    .map_err(map_transport_error)?;
    let effect = authorize_version_mutation(state, &mut transaction, user, version).await?;
    if LogStreamRepository::find_by_artifact_version_with_conn(&mut transaction, version.id)
        .await
        .map_err(map_repository_error)?
        .is_some()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Runtime logs require segment/seal operations".into(),
        ));
    }
    check_delivery_bounds(
        &mut transaction,
        user,
        version.id,
        None,
        DeliveryOperation::Complete {
            bytes: i64::try_from(delivery_size)
                .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "File size overflow".into()))?,
        },
    )
    .await?;
    let locked_version =
        ArtifactVersionRepository::find_by_id_for_update(&mut transaction, version.id)
            .await
            .map_err(map_repository_error)?
            .ok_or_else(|| {
                (
                    StatusCode::CONFLICT,
                    "Artifact version disappeared".to_string(),
                )
            })?;
    if locked_version.body_state == Some(ArtifactBodyState::Ready)
        && locked_version.object_key.as_deref() == Some(object_key)
        && locked_version.size_bytes == Some(size)
        && locked_version.sha256.as_deref() == Some(sha256.as_str())
    {
        effect
            .ensure_fresh_on(&mut transaction)
            .await
            .map_err(map_api_error)?;
        let retention_put=attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::begin_put(&mut transaction,version.id).await.map_err(map_transport_error)?;
        let published_provider_version = locked_version.provider_version.ok_or_else(|| {
            (
                StatusCode::CONFLICT,
                "Published artifact version is unavailable".into(),
            )
        })?;
        effect.commit(transaction).await.map_err(map_api_error)?;
        return check_proxy_reservation_handoff(
            state,
            &effect,
            ProxyArtifactReservation {
                grant: None,
                published_provider_version: Some(published_provider_version),
                retention_put,
            },
        )
        .await;
    }
    if locked_version.body_state != Some(ArtifactBodyState::Pending)
        || locked_version.object_key.as_deref() != Some(object_key)
    {
        return Err((
            StatusCode::CONFLICT,
            "Artifact body changed before proxy upload".to_string(),
        ));
    }
    let grant = ArtifactUploadGrantRepository::find_by_artifact_version_for_update(
        &mut transaction,
        version.id,
    )
    .await
    .map_err(map_repository_error)?;
    let grant = match grant {
        Some(mut grant)
            if grant.expected_size == size
                && grant.expected_sha256 == sha256
                && grant.content_type == content_type
                && grant.object_key == object_key =>
        {
            let reservation_active = match recovery_deadline {
                Some(deadline) => ArtifactUploadGrantRepository::extend_settlement(
                    &mut transaction,
                    grant.id,
                    deadline,
                )
                .await
                .map_err(map_repository_error)?
                .is_some(),
                None => {
                    ArtifactUploadGrantRepository::settlement_is_live(&mut *transaction, grant.id)
                        .await
                        .map_err(map_repository_error)?
                }
            };
            // A new PUT can explicitly restart a settled reservation for the
            // same bytes. The in-flight renewal endpoint can only extend it.
            if !reservation_active {
                if !ArtifactUploadGrantRepository::renew(
                    &mut transaction,
                    grant.id,
                    expires_at,
                    settle_until,
                )
                .await
                .map_err(map_repository_error)?
                {
                    return Err((StatusCode::CONFLICT, "Artifact upload grant changed".into()));
                }
                grant.expires_at = expires_at;
                grant.staged_provider_version = None;
            }
            grant
        }
        Some(_) => {
            return Err((
                StatusCode::CONFLICT,
                "Artifact body is reserved for different bytes".to_string(),
            ));
        }
        None => ArtifactUploadGrantRepository::create(
            &mut *transaction,
            CreateArtifactUploadGrantInput {
                token: uuid::Uuid::new_v4(),
                artifact_version: version.id,
                segment_sequence: None,
                object_key: object_key.to_string(),
                expected_size: size,
                expected_sha256: sha256,
                content_type: content_type.to_string(),
                expires_at,
                settle_until,
            },
        )
        .await
        .map_err(map_repository_error)?,
    };
    ObjectMaintenanceRepository::reserve_upload(&mut *transaction, object_key, "artifact")
        .await
        .map_err(map_repository_error)?;
    let retention_put=attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::begin_put(&mut transaction,version.id).await.map_err(map_transport_error)?;
    effect
        .ensure_fresh_on(&mut transaction)
        .await
        .map_err(map_api_error)?;
    effect.commit(transaction).await.map_err(map_api_error)?;
    check_proxy_reservation_handoff(
        state,
        &effect,
        ProxyArtifactReservation {
            grant: Some(grant),
            published_provider_version: None,
            retention_put,
        },
    )
    .await
}

pub(crate) async fn stream_object_body(
    state: &AppState,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    range: Option<ByteRange>,
) -> Result<BlobReader, (StatusCode, String)> {
    if let Some(stream) = LogStreamRepository::find_by_artifact_version(&state.db, version.id)
        .await
        .map_err(map_repository_error)?
    {
        if !stream.sealed {
            return Err((StatusCode::CONFLICT, "Log stream is not sealed".to_string()));
        }
        return stream_log_stream(state, stream.id, range)
            .await
            .map_err(map_log_stream_read_error);
    }
    let key = ObjectKey::new(version.object_key.clone().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Ready artifact has no object key".to_string(),
        )
    })?)
    .map_err(map_blob_error)?;
    let provider_version =
        ProviderVersion::from_stored(version.provider_version.clone().ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Ready artifact has no provider version".to_string(),
            )
        })?)
        .map_err(map_blob_error)?;
    let size = u64::try_from(version.size_bytes.ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Ready artifact has no recorded size".to_string(),
        )
    })?)
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Ready artifact has a negative recorded size".to_string(),
        )
    })?;
    let digest = decode_hex_digest(version.sha256.as_deref().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Ready artifact has no recorded SHA-256".to_string(),
        )
    })?)?;
    state
        .blob_store
        .get_pinned(&key, &provider_version, size, digest, range)
        .await
        .map_err(map_blob_error)
}

pub(crate) async fn stream_log_stream(
    state: &AppState,
    stream_id: i64,
    range: Option<ByteRange>,
) -> Result<BlobReader, LogStreamReadError> {
    let stream = LogStreamRepository::find_by_id_in_pool(&state.db, stream_id).await?;
    if stream.backend == LogStreamBackend::SharedFile {
        let snapshot = resolve_shared_file_log_snapshot(state, &stream).await?;
        return stream_shared_file_log(&state.config.artifacts_dir, stream.sealed, snapshot, range)
            .await;
    }

    let segments = match range {
        Some(range) => {
            let start = i64::try_from(range.start).map_err(|_| LogStreamReadError::SizeOverflow)?;
            let end = i64::try_from(range.end).map_err(|_| LogStreamReadError::SizeOverflow)?;
            LogStreamRepository::segments_in_byte_range(&state.db, stream_id, start, end).await?
        }
        None => LogStreamRepository::segments(&state.db, stream_id).await?,
    };
    stream_log_segments(state, segments, range, false)
}

pub(crate) struct SharedFileLogSnapshot {
    file_path: String,
    pub(crate) size: u64,
    sha256: Option<String>,
}

pub(crate) async fn resolve_shared_file_log_snapshot(
    state: &AppState,
    stream: &LogStream,
) -> Result<SharedFileLogSnapshot, LogStreamReadError> {
    let version = ArtifactVersionRepository::find_by_id(&state.db, stream.artifact_version)
        .await?
        .ok_or(LogStreamReadError::MissingArtifact)?;
    let file_path = version
        .file_path
        .ok_or(LogStreamReadError::MissingSharedFilePath)?;
    let size = if stream.sealed {
        u64::try_from(stream.total_bytes).map_err(|_| LogStreamReadError::NegativeStreamSize)?
    } else {
        VolumeTransport::new(&state.config.artifacts_dir)
            .file_size(&file_path)
            .await
            .map_err(LogStreamReadError::Repository)?
            .ok_or(LogStreamReadError::MissingSharedFile)?
    };
    Ok(SharedFileLogSnapshot {
        file_path,
        size,
        sha256: version.sha256,
    })
}

pub(crate) async fn stream_shared_file_log(
    artifacts_dir: &str,
    sealed: bool,
    snapshot: SharedFileLogSnapshot,
    range: Option<ByteRange>,
) -> Result<BlobReader, LogStreamReadError> {
    use futures::{StreamExt, TryStreamExt};

    let selected = range.unwrap_or(ByteRange {
        start: 0,
        end: snapshot.size,
    });
    let end = selected.end.min(snapshot.size);
    if selected.start >= end {
        return Ok(futures::stream::empty().boxed());
    }
    let reader = VolumeTransport::new(artifacts_dir)
        .open_reader(&snapshot.file_path, selected.start)
        .await?;
    let reader =
        tokio_util::io::ReaderStream::with_capacity(reader.take(end - selected.start), 64 * 1024)
            .map_err(|error| BlobStoreError::Interrupted(error.to_string()))
            .boxed();
    let whole_stream = selected.start == 0 && end == snapshot.size;
    let digest = if sealed && whole_stream {
        Some(decode_hex_digest_blob(
            snapshot
                .sha256
                .as_deref()
                .ok_or(BlobStoreError::DigestMismatch)?,
        )?)
    } else {
        None
    };
    Ok(verify_reader(reader, end - selected.start, digest))
}

pub(crate) fn stream_log_segments(
    state: &AppState,
    segments: Vec<LogSegment>,
    range: Option<ByteRange>,
    record_execution_metrics: bool,
) -> Result<BlobReader, LogStreamReadError> {
    use futures::{StreamExt, TryStreamExt};
    let mut selected = Vec::new();
    for segment in segments {
        let size = u64::try_from(segment.size_bytes)
            .map_err(|_| LogStreamReadError::NegativeSegmentSize)?;
        let segment_start = u64::try_from(segment.byte_start)
            .map_err(|_| LogStreamReadError::NegativeSegmentOffset)?;
        let segment_end = u64::try_from(segment.byte_end)
            .map_err(|_| LogStreamReadError::NegativeSegmentOffset)?;
        if segment_end.checked_sub(segment_start) != Some(size) {
            return Err(LogStreamReadError::InconsistentSegmentRange);
        }
        let requested = range.unwrap_or(ByteRange {
            start: 0,
            end: u64::MAX,
        });
        let start = requested.start.max(segment_start);
        let end = requested.end.min(segment_end);
        if start < end {
            selected.push((
                segment,
                ByteRange::new(start - segment_start, end - segment_start)?,
                size,
            ));
        }
    }
    let blob_store = state.blob_store.clone();
    let execution_log_streams = state.execution_log_streams.clone();
    Ok(futures::stream::iter(selected)
        .then(move |(segment, selected_range, size)| {
            let blob_store = blob_store.clone();
            let execution_log_streams = execution_log_streams.clone();
            async move {
                let key = ObjectKey::new(segment.object_key)?;
                let version = ProviderVersion::from_stored(segment.provider_version)?;
                let digest = decode_hex_digest_blob(&segment.sha256)?;
                let whole_segment = selected_range.start == 0 && selected_range.end == size;
                let provider_range = (!whole_segment).then_some(selected_range);
                if record_execution_metrics {
                    execution_log_streams.record_object_store_read();
                }
                blob_store
                    .get_pinned(&key, &version, size, digest, provider_range)
                    .await
            }
        })
        .try_flatten()
        .boxed())
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LogStreamReadError {
    #[error(transparent)]
    Repository(#[from] attune_common::error::Error),
    #[error(transparent)]
    Blob(#[from] BlobStoreError),
    #[error("log artifact not found")]
    MissingArtifact,
    #[error("shared log has no file path")]
    MissingSharedFilePath,
    #[error("shared log file not found")]
    MissingSharedFile,
    #[error("log segment has a negative recorded size")]
    NegativeSegmentSize,
    #[error("log segment has a negative recorded byte offset")]
    NegativeSegmentOffset,
    #[error("log segment byte range does not match its recorded size")]
    InconsistentSegmentRange,
    #[error("log stream has a negative recorded size")]
    NegativeStreamSize,
    #[error("log stream size overflow")]
    SizeOverflow,
}

pub(crate) fn map_log_stream_read_error(error: LogStreamReadError) -> (StatusCode, String) {
    match error {
        LogStreamReadError::Repository(error) => map_repository_error(error),
        LogStreamReadError::Blob(error) => map_blob_error(error),
        error @ (LogStreamReadError::MissingArtifact | LogStreamReadError::MissingSharedFile) => {
            (StatusCode::NOT_FOUND, error.to_string())
        }
        error @ (LogStreamReadError::MissingSharedFilePath
        | LogStreamReadError::NegativeSegmentSize
        | LogStreamReadError::NegativeSegmentOffset
        | LogStreamReadError::InconsistentSegmentRange
        | LogStreamReadError::NegativeStreamSize
        | LogStreamReadError::SizeOverflow) => {
            (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
        }
    }
}

fn decode_hex_digest(value: &str) -> Result<[u8; 32], (StatusCode, String)> {
    decode_hex_digest_blob(value).map_err(map_blob_error)
}

fn decode_hex_digest_blob(value: &str) -> Result<[u8; 32], BlobStoreError> {
    let decoded = hex::decode(value).map_err(|_| BlobStoreError::DigestMismatch)?;
    decoded
        .try_into()
        .map_err(|_| BlobStoreError::DigestMismatch)
}

fn hex_digest(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn lookup_staged_replay(
    store: &dyn attune_common::blob_store::BlobStore,
    key: &ObjectKey,
    receipt: Option<&str>,
    size: u64,
    digest: [u8; 32],
) -> Result<Option<attune_common::blob_store::StoredObject>, BlobStoreError> {
    match receipt {
        Some(receipt) => lookup_receipted_object(store, key, receipt, size, digest).await,
        // Let the create-only PUT consume the body first. If an earlier PUT
        // already stored the key, the conflict path verifies it after EOF.
        None => Ok(None),
    }
}

async fn lookup_receipted_object(
    store: &dyn attune_common::blob_store::BlobStore,
    key: &ObjectKey,
    receipt: &str,
    size: u64,
    digest: [u8; 32],
) -> Result<Option<attune_common::blob_store::StoredObject>, BlobStoreError> {
    let provider_version = ProviderVersion::from_stored(receipt)?;
    // Check metadata while the client is still streaming its retry body.
    match store.head_version_size(key, &provider_version).await {
        Ok(Some(current_size)) if current_size == size => {
            Ok(Some(attune_common::blob_store::StoredObject {
                key: key.clone(),
                provider_version,
                size,
                sha256: digest,
            }))
        }
        Ok(_) | Err(BlobStoreError::NotFound | BlobStoreError::VersionMismatch) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn verify_staged_replay_object(
    store: &dyn attune_common::blob_store::BlobStore,
    expected: &attune_common::blob_store::StoredObject,
) -> Result<(), (StatusCode, String)> {
    if store.has_immutable_versions() {
        return Ok(());
    }
    match store
        .head_version(&expected.key, &expected.provider_version)
        .await
    {
        Ok(Some(actual)) if stored_object_matches(&actual, expected.size, expected.sha256) => {
            Ok(())
        }
        Ok(_) | Err(BlobStoreError::NotFound | BlobStoreError::VersionMismatch) => Err((
            StatusCode::CONFLICT,
            "Staged object is unavailable or contains different bytes".into(),
        )),
        Err(error) => Err(map_blob_error(error)),
    }
}

// Run this check while holding the reclamation, artifact, version and grant
// fences. A completed PUT can lose its native pin before metadata publication.
async fn require_stored_upload_version(
    state: &AppState,
    key: &ObjectKey,
    stored: &attune_common::blob_store::StoredObject,
    refresh_receipt: bool,
) -> Result<(), (StatusCode, String)> {
    let current_size = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state
            .blob_store
            .head_version_size(key, &stored.provider_version),
    )
    .await
    .map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Upload confirmation timed out".into(),
        )
    })?;
    let current_size = match current_size {
        Err(BlobStoreError::NotFound | BlobStoreError::VersionMismatch) if refresh_receipt => None,
        result => result.map_err(map_blob_error)?,
    };
    if current_size != Some(stored.size) {
        let message = if refresh_receipt && current_size.is_none() {
            STAGED_UPLOAD_RECEIPT_REQUIRED
        } else {
            "Uploaded object version is unavailable"
        };
        return Err((StatusCode::CONFLICT, message.into()));
    }
    Ok(())
}

fn stored_object_matches(
    stored: &attune_common::blob_store::StoredObject,
    expected_size: u64,
    expected_sha256: [u8; 32],
) -> bool {
    stored.size == expected_size && stored.sha256 == expected_sha256
}

fn map_blob_error(error: BlobStoreError) -> (StatusCode, String) {
    match error {
        BlobStoreError::NotFound => (
            StatusCode::NOT_FOUND,
            "Artifact object not found".to_string(),
        ),
        BlobStoreError::Conflict | BlobStoreError::VersionMismatch => {
            (StatusCode::CONFLICT, error.to_string())
        }
        _ => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

/// Check file existence and return size via HEAD request.
#[utoipa::path(
    head,
    path = "/api/v1/internal/files/{file_path}",
    tag = "internal",
    params(
        ("file_path" = String, Path, description = "Relative artifact file path")
    ),
    responses(
        (status = 200, description = "File exists; size is returned in Content-Length"),
        (status = 400, description = "Invalid file path"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "File access denied, including a protected Pending file without a published body proof"),
        (status = 404, description = "File not found"),
        (status = 409, description = "Ordinary file is awaiting publication"),
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn check_file(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
) -> Result<axum::response::Response, StatusCode> {
    if user.claims.token_type == TokenType::Worker {
        file_authorization_scope(&user, FileOperation::Read).map_err(|(status, _)| status)?;
    }
    ValidatedRelativePath::new(&file_path).map_err(|error| map_transport_error(error).0)?;
    if let Some(version) =
        ArtifactVersionRepository::find_unique_by_file_path(&state.db, &file_path)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        if let Some(response) = crate::routes::artifacts::protected_file_response(
            &state,
            &user,
            &version,
            &HeaderMap::new(),
        )
        .await
        .map_err(|error| match error {
            crate::middleware::ApiError::Conflict(_)
                if version.body_state == Some(ArtifactBodyState::Pending) =>
            {
                StatusCode::CONFLICT
            }
            _ => StatusCode::FORBIDDEN,
        })? {
            use futures::TryStreamExt;
            let (mut parts, body) = response.into_parts();
            let proof = attune_common::repositories::file_origin::FileOriginRepository::body(
                &state.db, version.id,
            )
            .await
            .map_err(|_| StatusCode::FORBIDDEN)?
            .ok_or(StatusCode::FORBIDDEN)?;
            parts.headers.insert(
                header::CONTENT_LENGTH,
                proof
                    .plaintext_bytes
                    .to_string()
                    .parse()
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
            );
            // HEAD must run the post-blob authority check even though Hyper
            // will never poll a response body. Never report ciphertext length.
            let mut body = body.into_data_stream();
            let _ = body.try_next().await.map_err(|_| StatusCode::FORBIDDEN)?;
            return Ok(axum::response::Response::from_parts(parts, Body::empty()));
        }
    }
    authorize_file_transfer(&state, &user, &file_path, FileOperation::Read)
        .await
        .map_err(|(status, _)| status)?;

    let version = ArtifactVersionRepository::find_unique_by_file_path(&state.db, &file_path)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut selected_file = None;
    let mut metadata = None;
    if let Some(version) = version {
        let guarded_artifact = authorize_internal_file_read(&state, &user, &version)
            .await
            .map_err(|(status, _)| status)?;
        if matches!(
            version.body_state,
            Some(ArtifactBodyState::Deleting | ArtifactBodyState::CleanupClaimed)
        ) {
            return Err(StatusCode::NOT_FOUND);
        }
        let stream = LogStreamRepository::find_by_artifact_version(&state.db, version.id)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if let Some(artifact) = &guarded_artifact {
            // HEAD never polls a guarded response body.
            crate::routes::artifacts::authorize_selected_artifact_version(
                &state, &user, artifact, &version,
            )
            .await
            .map_err(|error| error.status_code())?;
        }
        if let Some(stream) = stream {
            if guarded_artifact.is_some() && !stream.sealed {
                return Err(StatusCode::CONFLICT);
            }
            metadata = Some((stream.total_bytes, "text/plain"));
        } else if version.body_state == Some(ArtifactBodyState::Ready) {
            metadata = Some((
                version.size_bytes.unwrap_or(0),
                mime_from_extension(&file_path),
            ));
        } else if version.body_state == Some(ArtifactBodyState::Pending) {
            return Err(StatusCode::CONFLICT);
        }
        if metadata.is_none() {
            // The shared file still needs a stat below. Recheck after that I/O.
            selected_file = guarded_artifact.map(|artifact| (artifact, version));
        }
    }

    let (size, content_type) = match metadata {
        Some((size, content_type)) => (size.to_string(), content_type),
        None => {
            let size = VolumeTransport::new(&state.config.artifacts_dir)
                .file_size(&file_path)
                .await
                .map_err(|error| map_transport_error(error).0)?
                .ok_or(StatusCode::NOT_FOUND)?;
            (size.to_string(), mime_from_extension(&file_path))
        }
    };
    if let Some((artifact, version)) = selected_file {
        crate::routes::artifacts::authorize_selected_artifact_version(
            &state, &user, &artifact, &version,
        )
        .await
        .map_err(|error| map_api_error(error).0)?;
    }
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_LENGTH, size.parse().unwrap());
    headers.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    Ok((StatusCode::OK, headers).into_response())
}

/// Delete a file. Returns 204 on success, 404 if not found.
async fn delete_file(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(file_path): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    if matches!(
        user.claims.token_type,
        TokenType::Worker | TokenType::Sensor
    ) {
        return Err((
            StatusCode::FORBIDDEN,
            "Service credentials cannot delete artifact files".into(),
        ));
    }
    authorize_file_transfer(&state, &user, &file_path, FileOperation::Mutate).await?;

    let artifacts_dir = &state.config.artifacts_dir;

    let transport = VolumeTransport::new(artifacts_dir);
    let existed = transport
        .file_exists(&file_path)
        .await
        .map_err(map_transport_error)?;
    if !existed {
        return Err((StatusCode::NOT_FOUND, "File not found".to_string()));
    }
    match transport.delete_file(&file_path).await {
        Ok(()) => {
            debug!(path = %file_path, "File deleted via internal endpoint");
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) => {
            warn!("Failed to delete file {file_path}: {e}");
            Err(map_transport_error(e))
        }
    }
}

/// Guess MIME type from file extension.
fn mime_from_extension(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("txt" | "log") => "text/plain",
        Some("json") => "application/json",
        Some("yaml" | "yml") => "text/yaml",
        Some("html" | "htm") => "text/html",
        Some("csv") => "text/csv",
        Some("xml") => "application/xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("tar") => "application/x-tar",
        Some("gz") => "application/gzip",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

/// Create internal file transfer routes.
///
/// These are mounted under `/api/v1/internal/files/` in the main router.
pub fn routes() -> Router<Arc<AppState>> {
    let delivery = axum::Extension(crate::recorded_files::WorkerDeliveryConsumer);
    let sensor_delivery = axum::Extension(crate::recorded_files::SensorFileDeliveryConsumer);
    let log_delivery = axum::Extension(crate::recorded_files::LogDeliveryConsumer);
    let bound_sensor_log = axum::Extension(crate::recorded_files::SensorBoundLogMutation);
    let recorded =
        axum::Extension(crate::auth::middleware::RecordedRuntimeConsumer::ArtifactDataMutation);
    let recorded_read =
        axum::Extension(crate::auth::middleware::RecordedRuntimeConsumer::ArtifactVersionRead);
    Router::new()
        .route(
            "/internal/files/{*file_path}",
            get(download_file).layer(recorded_read),
        )
        .route(
            "/internal/files/{*file_path}",
            put(upload_file)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer::<_, std::convert::Infallible>(sensor_delivery)
                .layer(recorded),
        )
        .route(
            "/internal/files/{*file_path}",
            head(check_file).layer(recorded_read),
        )
        .route("/internal/files/{*file_path}", delete(delete_file_handler))
        .route(
            "/internal/artifacts/complete/{*file_path}",
            post(complete_file)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer::<_, std::convert::Infallible>(sensor_delivery)
                .layer(recorded),
        )
        .route(
            "/internal/artifacts/complete-staged/{*file_path}",
            post(complete_staged_file).layer(sensor_delivery),
        )
        .route(
            "/internal/artifacts/renew-staged/{*file_path}",
            post(renew_staged_sensor_upload).layer(sensor_delivery),
        )
        .route(
            "/internal/artifacts/direct-upload/{*file_path}",
            post(authorize_direct_artifact_upload)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer(sensor_delivery),
        )
        .route(
            "/internal/artifact-upload-grants/{grant_token}/complete",
            post(complete_direct_artifact_upload)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer(sensor_delivery),
        )
        .route(
            "/internal/logs/{artifact_version}/segments/{sequence}",
            put(commit_log_segment)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer::<_, std::convert::Infallible>(log_delivery)
                .layer(bound_sensor_log),
        )
        .route(
            "/internal/logs/{artifact_version}/segments/{sequence}/direct-upload",
            post(authorize_direct_log_segment_upload)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer(bound_sensor_log),
        )
        .route(
            "/internal/log-upload-grants/{grant_token}/complete",
            post(complete_direct_log_segment_upload)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer(bound_sensor_log),
        )
        .route(
            "/internal/logs/{artifact_version}/seal",
            post(seal_log_stream)
                .layer::<_, std::convert::Infallible>(delivery)
                .layer::<_, std::convert::Infallible>(log_delivery)
                .layer(bound_sensor_log),
        )
        .route(
            "/internal/packs/{pack_ref}/archive",
            get(download_pack_archive),
        )
        .route(
            "/internal/pack-releases/{release_id}/archive",
            get(download_pack_release_archive),
        )
        .route(
            "/internal/pack-installs/{pack_install_id}/archive",
            get(download_pack_install_candidate_archive),
        )
        .route(
            "/internal/pack-installs/{pack_install_id}/prepared-runtime",
            post(upload_prepared_runtime),
        )
        .route(
            "/internal/pack-releases/{release_id}/prepared-runtimes/{directory}",
            get(download_prepared_runtime),
        )
}

/// Wrapper to avoid conflict with the `delete` import from axum::routing
#[utoipa::path(
    delete,
    path = "/api/v1/internal/files/{file_path}",
    tag = "internal",
    params(
        ("file_path" = String, Path, description = "Relative artifact file path")
    ),
    responses(
        (status = 204, description = "File deleted"),
        (status = 400, description = "Invalid file path"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "File not found"),
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn delete_file_handler(
    state: State<Arc<AppState>>,
    user: RequireAuth,
    path: Path<String>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    delete_file(state, user, path).await
}

/// Return the deterministic archive for a pack's active release.
///
/// Used by remote workers/sensors to download pack contents when they
/// don't share a mounted volume with the API.
#[utoipa::path(
    get,
    path = "/api/v1/internal/packs/{pack_ref}/archive",
    tag = "internal",
    params(
        ("pack_ref" = String, Path, description = "Pack reference identifier")
    ),
    responses(
        (status = 200, description = "Pack archive", body = inline(PackArchiveBody), content_type = "application/gzip"),
        (status = 206, description = "Requested pack archive byte range", body = inline(PackArchiveBody), content_type = "application/gzip"),
        (status = 416, description = "Requested range is not satisfiable"),
        (status = 400, description = "Invalid pack reference"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Pack not found"),
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn download_pack_archive(
    State(state): State<Arc<AppState>>,
    RequireAuth(user): RequireAuth,
    Path(pack_ref): Path<String>,
    request_headers: HeaderMap,
) -> Result<axum::response::Response, (StatusCode, String)> {
    validate_pack_archive_ref(&pack_ref)?;
    authorize_pack_archive(&state, &user, &pack_ref).await?;

    let release = PackReleaseRepository::find_active_by_pack_ref(&state.db, &pack_ref)
        .await
        .map_err(|error| {
            warn!(%error, %pack_ref, "Failed to resolve active pack release");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve active pack release".to_string(),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                format!("Pack '{}' has no active release", pack_ref),
            )
        })?;
    let size = pack_release_size(&release)?;
    let range = match resolve_range(&request_headers, size) {
        Ok(range) => range,
        Err(message) => return Ok(range_not_satisfiable(size, message)),
    };
    let tarball = read_pack_release_archive(&state, &release, range.bytes).await?;
    debug!(%pack_ref, release_id = release.id, digest = %release.digest, "Streaming active pack release archive");

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/gzip".parse().unwrap());
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"{pack_ref}.tar.gz\"")
            .parse()
            .unwrap(),
    );
    headers.insert(
        header::HeaderName::from_static("x-attune-pack-release-id"),
        release.id.to_string().parse().unwrap(),
    );
    headers.insert(
        header::HeaderName::from_static("x-attune-pack-release-sha256"),
        release.digest.parse().unwrap(),
    );
    insert_range_headers(&mut headers, range, size);
    Ok((range_status(range), headers, Body::from_stream(tarball)).into_response())
}

pub(crate) async fn download_pack_release_archive(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth<PackTransferAuthorization>,
    Path(release_id): Path<i64>,
    request_headers: HeaderMap,
) -> Result<axum::response::Response, (StatusCode, String)> {
    if release_id <= 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid pack release ID".to_string(),
        ));
    }
    let manager_digest = if let PackTransferAuthorization::Manager(manager) = &auth {
        Some(
            manager_pack_files::release(&state, manager, &request_headers, release_id, None)
                .await
                .map_err(map_api_error)?
                .0,
        )
    } else {
        None
    };
    let release = PackReleaseRepository::find_by_id(&state.db, release_id)
        .await
        .map_err(map_pack_archive_repository_error)?
        .ok_or_else(|| (StatusCode::NOT_FOUND, "Pack release not found".to_string()))?;
    if let PackTransferAuthorization::Existing(user) = &auth {
        authorize_pack_release_archive(&state, user, release.id).await?;
    }
    if manager_digest
        .as_deref()
        .is_some_and(|digest| digest != release.digest)
    {
        return Err(pack_archive_scope_forbidden());
    }
    let size = pack_release_size(&release)?;
    let range = match resolve_range(&request_headers, size) {
        Ok(range) => range,
        Err(message) => return Ok(range_not_satisfiable(size, message)),
    };
    let tarball = read_pack_release_archive(&state, &release, range.bytes).await?;
    if let PackTransferAuthorization::Manager(manager) = &auth {
        manager_pack_files::release(&state, manager, &request_headers, release_id, None)
            .await
            .map_err(map_api_error)?;
    }
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "application/gzip".parse().unwrap());
    headers.insert(
        header::HeaderName::from_static("x-attune-pack-release-id"),
        release.id.to_string().parse().unwrap(),
    );
    headers.insert(
        header::HeaderName::from_static("x-attune-pack-release-sha256"),
        release.digest.parse().unwrap(),
    );
    insert_range_headers(&mut headers, range, size);
    Ok((range_status(range), headers, Body::from_stream(tarball)).into_response())
}

async fn read_pack_release_archive(
    state: &AppState,
    release: &attune_common::models::PackRelease,
    range: Option<ByteRange>,
) -> Result<BlobReader, (StatusCode, String)> {
    let key = ObjectKey::new(release.object_key.clone().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Pack release has no object key".to_string(),
        )
    })?)
    .map_err(map_pack_blob_error)?;
    let provider_version =
        ProviderVersion::from_stored(release.provider_version.clone().ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Pack release has no provider version".to_string(),
            )
        })?)
        .map_err(map_pack_blob_error)?;
    let reader = state
        .blob_store
        .get(&key, &provider_version, range)
        .await
        .map_err(map_pack_blob_error)?;
    let size = pack_release_size(release)?;
    let digest = decode_hex_digest(&release.digest)?;
    Ok(verify_reader(
        reader,
        range.map(|range| range.end - range.start).unwrap_or(size),
        range.is_none().then_some(digest),
    ))
}

fn pack_release_size(
    release: &attune_common::models::PackRelease,
) -> Result<u64, (StatusCode, String)> {
    u64::try_from(release.archive_size).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Pack release has a negative archive size".to_string(),
        )
    })
}

fn map_pack_blob_error(error: BlobStoreError) -> (StatusCode, String) {
    let status = match error {
        BlobStoreError::NotFound => StatusCode::NOT_FOUND,
        BlobStoreError::VersionMismatch => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (
        status,
        format!("Failed to read pack release object: {error}"),
    )
}

/// Stream the version-pinned candidate object for an assigned pack-install test.
#[utoipa::path(
    get,
    path = "/api/v1/internal/pack-installs/{pack_install_id}/archive",
    tag = "internal",
    params(
        ("pack_install_id" = i64, Path, description = "Pack install tracking ID"),
        ("x-attune-pack-candidate-token" = String, Header, description = "Attempt-scoped candidate access token")
    ),
    responses(
        (status = 200, description = "Candidate pack archive", body = inline(PackArchiveBody), content_type = "application/gzip"),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Candidate not found")
    ),
    security(("bearer_auth" = []))
)]
pub(crate) async fn download_pack_install_candidate_archive(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth<PackTransferAuthorization>,
    Path(pack_install_id): Path<i64>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    if pack_install_id <= 0 {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid pack install ID".to_string(),
        ));
    }
    let install = match &auth {
        PackTransferAuthorization::Manager(manager) => {
            manager_pack_files::candidate(&state, manager, &headers, pack_install_id)
                .await
                .map_err(map_api_error)?
        }
        PackTransferAuthorization::Existing(user) => {
            let worker_id = pack_candidate_worker_id(user)?;
            let install = PackInstallRepository::new(state.db.clone())
                .find_by_id(pack_install_id)
                .await
                .map_err(|error| {
                    warn!(%error, pack_install_id, "Failed to load pack install candidate");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to load pack install candidate".to_string(),
                    )
                })?
                .ok_or_else(|| {
                    (
                        StatusCode::NOT_FOUND,
                        "Pack install candidate not found".to_string(),
                    )
                })?;
            if !matches!(install.status.as_str(), "pending" | "running") {
                return Err((
                    StatusCode::NOT_FOUND,
                    "Pack install candidate not found".to_string(),
                ));
            }
            if install.started_at
                + chrono::Duration::seconds(
                    attune_common::repositories::pack_install::PACK_INSTALL_ACTIVE_TTL_SECS,
                )
                < chrono::Utc::now()
            {
                return Err((
                    StatusCode::NOT_FOUND,
                    "Pack install candidate not found".to_string(),
                ));
            }
            if install.assigned_worker_id != Some(worker_id) {
                return Err((
                    StatusCode::NOT_FOUND,
                    "Pack install candidate not found".to_string(),
                ));
            }
            let expected_hash =
                install
                    .candidate_access_token_hash
                    .as_deref()
                    .ok_or_else(|| {
                        (
                            StatusCode::NOT_FOUND,
                            "Pack install candidate not found".to_string(),
                        )
                    })?;
            authorize_pack_candidate_token(&headers, expected_hash)?;
            install
        }
    };
    validate_pack_archive_ref(&install.pack_ref).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Pack install candidate has an invalid pack reference".to_string(),
        )
    })?;
    let missing_object = || {
        (
            StatusCode::NOT_FOUND,
            "Pack install candidate not found".to_string(),
        )
    };
    let key = ObjectKey::new(install.candidate_object_key.ok_or_else(missing_object)?)
        .map_err(map_pack_blob_error)?;
    let version = ProviderVersion::from_stored(
        install
            .candidate_provider_version
            .ok_or_else(missing_object)?,
    )
    .map_err(map_pack_blob_error)?;
    let size = u64::try_from(install.candidate_archive_size.ok_or_else(missing_object)?).map_err(
        |_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Invalid candidate size".into(),
            )
        },
    )?;
    let digest_hex = install.candidate_digest.ok_or_else(missing_object)?;
    let digest = decode_hex_digest(&digest_hex)?;
    let reader = state
        .blob_store
        .get_pinned(&key, &version, size, digest, None)
        .await
        .map_err(map_pack_blob_error)?;
    if let PackTransferAuthorization::Manager(manager) = &auth {
        manager_pack_files::candidate(&state, manager, &headers, pack_install_id)
            .await
            .map_err(map_api_error)?;
    }
    let headers = [
        (
            axum::http::header::CONTENT_TYPE,
            "application/gzip".to_string(),
        ),
        (
            axum::http::header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}.tar.gz\"", install.pack_ref),
        ),
        (header::CONTENT_LENGTH, size.to_string()),
        (
            axum::http::HeaderName::from_static("x-attune-pack-candidate-sha256"),
            digest_hex,
        ),
    ];
    Ok((StatusCode::OK, headers, Body::from_stream(reader)))
}

async fn upload_prepared_runtime(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth<PackTransferAuthorization>,
    Path(install_id): Path<i64>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, (StatusCode, String)> {
    use attune_common::repositories::runtime_preparation::RuntimePreparationRepository;
    use attune_common::runtime_lifecycle::{
        InstalledPreparation, MAX_PREPARATION_ARCHIVE_BYTES, MAX_PREPARATION_RECEIPT_BYTES,
    };
    use futures::TryStreamExt;
    use tokio_util::io::{ReaderStream, StreamReader};

    let missing = || {
        (
            StatusCode::NOT_FOUND,
            "Runtime preparation attempt not found".into(),
        )
    };
    if matches!(
        state.config.storage,
        attune_common::config::BlobStorageConfig::Filesystem { .. }
    ) {
        return Err(missing());
    }
    let (legacy, manager_upload, prior) = match &auth {
        PackTransferAuthorization::Manager(manager) => {
            let (upload, prior) =
                manager_pack_files::prepared_upload(&state, manager, &headers, install_id)
                    .await
                    .map_err(map_api_error)?;
            (None, Some(upload), prior)
        }
        PackTransferAuthorization::Existing(user) => {
            let worker = pack_candidate_worker_id(user)?;
            let instance = scoped_metadata_value(user, "worker_instance", "Worker")?
                .parse()
                .map_err(|_| {
                    (
                        StatusCode::FORBIDDEN,
                        "Worker token has an invalid instance scope".into(),
                    )
                })?;
            let incarnation = RuntimePreparationRepository::builder_for_upload(
                &state.db, install_id, worker, instance,
            )
            .await
            .map_err(map_pack_archive_repository_error)?
            .ok_or_else(missing)?;
            let install = PackInstallRepository::new(state.db.clone())
                .find_by_id(install_id)
                .await
                .map_err(map_pack_archive_repository_error)?
                .ok_or_else(missing)?;
            authorize_pack_candidate_token(
                &headers,
                install
                    .candidate_access_token_hash
                    .as_deref()
                    .ok_or_else(missing)?,
            )?;
            (Some((worker, incarnation)), None, None)
        }
    };
    let invalid = || {
        (
            StatusCode::BAD_REQUEST,
            "Invalid runtime preparation upload".into(),
        )
    };
    let size = headers
        .get("x-attune-runtime-archive-size")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|size| *size > 0 && *size <= MAX_PREPARATION_ARCHIVE_BYTES)
        .ok_or_else(invalid)?;
    let digest = decode_hex_digest(
        headers
            .get("x-attune-sha256")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(invalid)?,
    )?;
    let mut reader = StreamReader::new(body.into_data_stream().map_err(std::io::Error::other));
    let length = reader.read_u32().await.map_err(|_| invalid())? as usize;
    if length == 0 || length > MAX_PREPARATION_RECEIPT_BYTES {
        return Err(invalid());
    }
    let mut receipt = vec![0; length];
    reader
        .read_exact(&mut receipt)
        .await
        .map_err(|_| invalid())?;
    let mut prepared: InstalledPreparation =
        serde_json::from_slice(&receipt).map_err(|_| invalid())?;
    if !prepared.scope.is_object_backed() || prepared.archive().is_some() {
        return Err(invalid());
    }
    let finish_digest = format!(
        "archive:{}:{size}:{}",
        hex_digest(&Sha256::digest(&receipt).into()),
        hex_digest(&digest)
    );
    if let Some(prior) = prior {
        if prior != finish_digest {
            return Err(pack_archive_scope_forbidden());
        }
        use tokio::io::AsyncReadExt;
        let mut hasher = Sha256::new();
        let mut limited = reader.take(size + 1);
        let mut total = 0;
        let mut chunk = [0; 16 * 1024];
        loop {
            let len = limited.read(&mut chunk).await.map_err(|_| invalid())?;
            if len == 0 {
                break;
            }
            hasher.update(&chunk[..len]);
            total += len as u64;
        }
        if total != size || <[u8; 32]>::from(hasher.finalize()) != digest {
            return Err(invalid());
        }
        if let Some(upload) = &manager_upload {
            upload
                .finish(&state, &prepared, &finish_digest)
                .await
                .map_err(map_api_error)?;
        }
        return Ok(StatusCode::NO_CONTENT);
    }
    let key = ObjectKey::new(format!(
        "packs/prepared/{install_id}/{}.tar",
        uuid::Uuid::new_v4()
    ))
    .map_err(map_pack_blob_error)?;
    ObjectMaintenanceRepository::reserve_upload(&state.db, key.as_str(), "pack")
        .await
        .map_err(map_pack_archive_repository_error)?;
    let stream = ReaderStream::new(reader.take(size + 1)).map_err(|_| {
        BlobStoreError::Interrupted("Runtime preparation upload was interrupted".into())
    });
    let stored = state
        .blob_store
        .put(&key, Box::pin(stream), digest)
        .await
        .map_err(map_pack_blob_error)?;
    if stored.size != size {
        return Err(invalid());
    }
    prepared.set_archive(stored.into()).map_err(|_| invalid())?;
    match manager_upload {
        Some(upload) => upload
            .finish(&state, &prepared, &finish_digest)
            .await
            .map_err(map_api_error)?,
        None => {
            let (worker, incarnation) = legacy.expect("existing preparation scope");
            if !RuntimePreparationRepository::finish(
                &state.db,
                install_id,
                worker,
                incarnation,
                &prepared,
            )
            .await
            .map_err(map_pack_archive_repository_error)?
            {
                return Err((
                    StatusCode::CONFLICT,
                    "Runtime preparation attempt expired or was cancelled".into(),
                ));
            }
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn download_prepared_runtime(
    State(state): State<Arc<AppState>>,
    RequireAuth(auth): RequireAuth<PackTransferAuthorization>,
    Path((release, directory)): Path<(i64, uuid::Uuid)>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    use attune_common::repositories::runtime_preparation::RuntimePreparationRepository;

    let prepared = match &auth {
        PackTransferAuthorization::Manager(manager) => {
            manager_pack_files::release(&state, manager, &headers, release, Some(directory))
                .await
                .map_err(map_api_error)?
                .1
                .expect("prepared runtime authority includes a receipt")
        }
        PackTransferAuthorization::Existing(user) => {
            let worker = pack_candidate_worker_id(user)?;

            RuntimePreparationRepository::find_download(&state.db, worker, release, directory)
                .await
                .map_err(map_pack_archive_repository_error)?
                .ok_or((
                    StatusCode::NOT_FOUND,
                    "Prepared runtime archive not found".into(),
                ))?
        }
    };
    let archive = prepared
        .archive()
        .expect("download receipts carry an archive");
    let key = ObjectKey::new(&archive.key).map_err(map_pack_blob_error)?;
    let version = ProviderVersion::from_stored(&archive.version).map_err(map_pack_blob_error)?;
    let digest = decode_hex_digest(&archive.sha256)?;
    let body = state
        .blob_store
        .get_pinned(&key, &version, archive.size, digest, None)
        .await
        .map_err(map_pack_blob_error)?;
    if let PackTransferAuthorization::Manager(manager) = &auth {
        manager_pack_files::release(&state, manager, &headers, release, Some(directory))
            .await
            .map_err(map_api_error)?;
    }
    Ok((
        StatusCode::OK,
        [(header::CONTENT_LENGTH, archive.size.to_string())],
        Body::from_stream(body),
    ))
}

/// Persist the complete candidate in configured blob storage before MQ dispatch.
/// API replicas only need the database pointer and backend access to serve it.
pub(crate) async fn publish_pack_install_candidate(
    state: &AppState,
    install_id: i64,
    pack_ref: &str,
    candidate_dir: &std::path::Path,
) -> attune_common::Result<()> {
    let max_total_bytes = state
        .config
        .pack_upload
        .max_extracted_size_bytes()
        .min(attune_common::config::PackUploadConfig::DEFAULT_MAX_EXTRACTED_SIZE_BYTES);
    let max_entries = state
        .config
        .pack_upload
        .max_file_count()
        .min(attune_common::config::PackUploadConfig::DEFAULT_MAX_FILE_COUNT);
    let max_entry_bytes = state
        .config
        .pack_upload
        .max_per_entry_size_bytes()
        .min(attune_common::config::PackUploadConfig::DEFAULT_MAX_PER_ENTRY_SIZE_BYTES);
    let max_archive_bytes = max_total_bytes
        .saturating_add(u64::from(max_entries).saturating_mul(1024))
        .saturating_add(1024 * 1024)
        .min(usize::MAX as u64) as usize;
    let candidate_dir = candidate_dir.to_path_buf();
    let archive_pack_ref = pack_ref.to_string();
    let archive =
        tokio::task::spawn_blocking(move || -> std::io::Result<tempfile::NamedTempFile> {
            validate_candidate_archive_source(
                &candidate_dir,
                max_entries,
                max_entry_bytes,
                max_total_bytes,
            )?;
            let archive = tempfile::NamedTempFile::new()?;
            let encoder = flate2::write::GzEncoder::new(
                SizeLimitedWriter::new(archive, max_archive_bytes),
                flate2::Compression::fast(),
            );
            let mut builder = tar::Builder::new(encoder);
            builder.follow_symlinks(false);
            builder.append_dir_all(&archive_pack_ref, &candidate_dir)?;
            builder.finish()?;
            Ok(builder.into_inner()?.finish()?.into_inner())
        })
        .await
        .map_err(|error| {
            attune_common::Error::Internal(format!("Candidate archive task failed: {error}"))
        })?
        .map_err(|error| {
            attune_common::Error::io(format!("Failed to build candidate archive: {error}"))
        })?;
    let (size, digest) = hash_file(archive.path()).await.map_err(|error| {
        attune_common::Error::Internal(format!("Failed to hash candidate archive: {error}"))
    })?;
    let key = ObjectKey::new(format!(
        "packs/candidates/{install_id}/{}.tar.gz",
        uuid::Uuid::new_v4()
    ))
    .map_err(|error| attune_common::Error::Internal(error.to_string()))?;
    ObjectMaintenanceRepository::reserve_upload(&state.db, key.as_str(), "pack").await?;
    let body = body_from_file(archive.path()).await.map_err(|error| {
        attune_common::Error::Internal(format!("Failed to read candidate archive: {error}"))
    })?;
    let stored = state
        .blob_store
        .put(&key, body, digest)
        .await
        .map_err(|error| {
            attune_common::Error::Internal(format!("Failed to store candidate archive: {error}"))
        })?;
    let mut tx = state.db.begin().await?;
    ObjectMaintenanceRepository::record_uploaded(
        &mut *tx,
        key.as_str(),
        stored.provider_version.as_stored(),
        i64::try_from(size)
            .map_err(|_| attune_common::Error::validation("Candidate archive is too large"))?,
    )
    .await?;
    if !PackInstallRepository::attach_candidate_object(&mut tx, install_id, &stored).await? {
        return Err(attune_common::Error::validation(
            "Pack install candidate is no longer pending",
        ));
    }
    tx.commit().await?;
    Ok(())
}

fn authorize_pack_candidate_token(
    headers: &HeaderMap,
    expected_hash: &str,
) -> Result<(), (StatusCode, String)> {
    let candidate_access_token = headers
        .get("x-attune-pack-candidate-token")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                "Pack install candidate token is required".to_string(),
            )
        })?;
    if attune_common::auth::hash_integration_token(candidate_access_token) != expected_hash {
        return Err((
            StatusCode::NOT_FOUND,
            "Pack install candidate not found".to_string(),
        ));
    }
    Ok(())
}

fn validate_pack_archive_ref(pack_ref: &str) -> Result<(), (StatusCode, String)> {
    use std::path::Component;

    let mut components = std::path::Path::new(pack_ref).components();
    if !matches!(components.next(), Some(Component::Normal(component)) if component == pack_ref)
        || components.next().is_some()
        || pack_ref.starts_with('.')
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid pack_ref: expected one non-hidden path component".to_string(),
        ));
    }
    attune_common::schema::RefValidator::validate_pack_ref(pack_ref).map_err(|error| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid pack_ref: {error}"),
        )
    })
}

fn scoped_metadata_value<'a>(
    user: &'a AuthenticatedUser,
    key: &str,
    token_name: &str,
) -> Result<&'a str, (StatusCode, String)> {
    user.claims
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get(key))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                format!("{token_name} token is missing its {key} scope"),
            )
        })
}

fn pack_candidate_worker_id(user: &AuthenticatedUser) -> Result<i64, (StatusCode, String)> {
    if user.claims.token_type != TokenType::Worker {
        return Err((
            StatusCode::FORBIDDEN,
            "Pack install candidate archives require a worker token".to_string(),
        ));
    }
    scoped_metadata_value(user, "worker_id", "Worker")?
        .parse::<i64>()
        .ok()
        .filter(|worker_id| *worker_id > 0)
        .ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                "Worker token has an invalid worker_id scope".to_string(),
            )
        })
}

async fn authorize_pack_archive(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    pack_ref: &str,
) -> Result<(), (StatusCode, String)> {
    let allowed = match user.claims.token_type {
        TokenType::Worker => {
            scoped_metadata_value(user, "worker_id", "Worker")?;
            true
        }
        TokenType::Execution => {
            let execution_id = user.execution_id().ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    "Execution token is missing its execution scope".to_string(),
                )
            })?;
            let execution = ExecutionRepository::find_by_id(&state.db, execution_id)
                .await
                .map_err(map_pack_archive_repository_error)?
                .ok_or_else(pack_archive_scope_forbidden)?;
            pack_ref_from_component_ref(&execution.action_ref) == Some(pack_ref)
        }
        TokenType::Sensor => {
            let sensor_ref = scoped_metadata_value(user, "sensor_ref", "Sensor")?;
            let sensor = SensorRepository::find_by_ref(&state.db, sensor_ref)
                .await
                .map_err(map_pack_archive_repository_error)?
                .ok_or_else(pack_archive_scope_forbidden)?;
            sensor.pack_ref.as_deref() == Some(pack_ref)
        }
        TokenType::Access | TokenType::Refresh => false,
    };

    if allowed {
        Ok(())
    } else {
        Err(pack_archive_scope_forbidden())
    }
}

async fn authorize_pack_release_archive(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    release_id: i64,
) -> Result<(), (StatusCode, String)> {
    let pinned_release = match user.claims.token_type {
        TokenType::Worker => {
            scoped_metadata_value(user, "worker_id", "Worker")?;
            return Ok(());
        }
        TokenType::Execution => {
            let execution_id = user.execution_id().ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    "Execution token is missing its execution scope".to_string(),
                )
            })?;
            ExecutionRepository::find_by_id(&state.db, execution_id)
                .await
                .map_err(map_pack_archive_repository_error)?
                .and_then(|execution| execution.pack_release)
        }
        TokenType::Sensor => {
            let fence = user.sensor_workload_fence().map_err(|_| {
                (
                    StatusCode::FORBIDDEN,
                    "Sensor token is missing its workload scope".to_string(),
                )
            })?;
            SensorWorkloadRepository::pack_release_for_current_fence(&state.db, fence)
                .await
                .map_err(map_pack_archive_repository_error)?
        }
        TokenType::Access | TokenType::Refresh => None,
    };

    if pinned_pack_release_matches(pinned_release, release_id) {
        Ok(())
    } else {
        Err(pack_archive_scope_forbidden())
    }
}

fn pinned_pack_release_matches(pinned_release: Option<i64>, requested_release: i64) -> bool {
    pinned_release == Some(requested_release)
}

fn pack_ref_from_component_ref(component_ref: &str) -> Option<&str> {
    attune_common::schema::RefValidator::validate_component_ref(component_ref)
        .ok()
        .and_then(|()| component_ref.split_once('.').map(|(pack_ref, _)| pack_ref))
}

fn pack_archive_scope_forbidden() -> (StatusCode, String) {
    (
        StatusCode::FORBIDDEN,
        "Token is not authorized for this pack archive".to_string(),
    )
}

fn map_pack_archive_repository_error(error: attune_common::error::Error) -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Failed to authorize pack archive: {error}"),
    )
}

async fn validate_file_path_binding(
    state: &Arc<AppState>,
    file_path: &str,
) -> Result<Option<attune_common::models::artifact_version::ArtifactVersion>, (StatusCode, String)>
{
    ValidatedRelativePath::new(file_path).map_err(map_transport_error)?;
    let mut conn = state.db.acquire().await.map_err(map_sqlx_error)?;
    let version = ArtifactVersionRepository::find_unique_by_file_path(&mut *conn, file_path)
        .await
        .map_err(map_repository_error)?;
    let guarded = attune_common::repositories::file_origin::FileOriginRepository::guarded_path(
        &mut conn, file_path,
    )
    .await
    .map_err(map_transport_error)?;
    if (file_path.starts_with("files/versions/") && version.is_none())
        || (guarded
            && match version.as_ref() {
                Some(version) => {
                    attune_common::repositories::file_origin::FileOriginRepository::find(
                        &mut conn, version.id,
                    )
                    .await
                    .map_err(map_transport_error)?
                    .is_none()
                }
                None => true,
            })
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Version staging has no live source binding".into(),
        ));
    }
    Ok(version)
}

async fn authorize_file_transfer(
    state: &Arc<AppState>,
    user: &AuthenticatedUser,
    file_path: &str,
    operation: FileOperation,
) -> Result<(), (StatusCode, String)> {
    let version = validate_file_path_binding(state, file_path).await?;
    let recorded = crate::recorded_consumers::is_recorded(user).map_err(map_api_error)?;
    let worker_delivery =
        attune_common::worker_delivery::credential(&user.claims).map_err(map_transport_error)?;
    if operation == FileOperation::Mutate {
        if let Some(version) = &version {
            if LogStreamRepository::find_by_artifact_version(&state.db, version.id)
                .await
                .map_err(map_repository_error)?
                .is_some()
                || SensorSchemaRepository::find_log_generation(&state.db, version.id)
                    .await
                    .map_err(map_repository_error)?
                    .is_some()
            {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Runtime logs require their dedicated delivery endpoints".into(),
                ));
            }
        }
    }

    if operation != FileOperation::Read && !recorded && worker_delivery.is_none() {
        if let Some(version) = &version {
            let mut conn = state.db.acquire().await.map_err(map_sqlx_error)?;
            if attune_common::repositories::file_origin::FileOriginRepository::find(
                &mut conn, version.id,
            )
            .await
            .map_err(map_transport_error)?
            .is_some()
            {
                return Err((StatusCode::FORBIDDEN,"Origin-bound staging requires its admitted process or exact worker delivery permit".into()));
            }
        }
    }

    if recorded {
        if operation == FileOperation::Read {
            return Err((
                StatusCode::FORBIDDEN,
                "Recorded file reads require retained read provenance".into(),
            ));
        }
        let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
        let version = version
            .ok_or_else(|| (StatusCode::FORBIDDEN, "Artifact version unavailable".into()))?;
        if version.execution != user.execution_id() {
            return Err((
                StatusCode::FORBIDDEN,
                "File version belongs to another execution".into(),
            ));
        }
        let effect = authorize_version_mutation(state, &mut tx, user, &version).await?;
        effect
            .ensure_fresh_on(&mut tx)
            .await
            .map_err(map_api_error)?;
        return Ok(());
    }

    let allowed = match file_authorization_scope(user, operation)? {
        FileAuthorizationScope::Delivery => {
            let version = version.ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    "Artifact delivery version unavailable".into(),
                )
            })?;
            let mut tx = state.db.begin().await.map_err(map_sqlx_error)?;
            let effect = if operation == FileOperation::LogMutation {
                authorize_bound_log_mutation(state, &mut tx, user, &version).await?
            } else {
                authorize_version_mutation(state, &mut tx, user, &version).await?
            };
            effect
                .ensure_fresh_on(&mut tx)
                .await
                .map_err(map_api_error)?;
            true
        }
        FileAuthorizationScope::ExecutionMutation(execution_id) => {
            ArtifactVersionRepository::file_path_owned_by_execution(
                &state.db,
                file_path,
                execution_id,
            )
            .await
            .map_err(map_repository_error)?
        }
        FileAuthorizationScope::ExecutionRead => {
            let read_ctx = artifact_read_context_for_user(state, user)
                .await
                .map_err(|error| (StatusCode::FORBIDDEN, error.to_string()))?
                .ok_or_else(|| {
                    (
                        StatusCode::FORBIDDEN,
                        "Execution token has no artifact read context".to_string(),
                    )
                })?;
            ArtifactVersionRepository::file_path_is_readable(&state.db, file_path, &read_ctx)
                .await
                .map_err(map_repository_error)?
        }
        FileAuthorizationScope::SensorRead(sensor_ref) => {
            ArtifactVersionRepository::file_path_owned_by_sensor(&state.db, file_path, sensor_ref)
                .await
                .map_err(map_repository_error)?
        }
    };

    if allowed {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "Token is not authorized for this artifact file path".to_string(),
        ))
    }
}

fn map_transport_error(error: attune_common::error::Error) -> (StatusCode, String) {
    use attune_common::error::Error;
    match error {
        Error::Database(error) => map_sqlx_error(error),
        Error::Validation(message) => (StatusCode::BAD_REQUEST, message),
        Error::PermissionDenied(message) => (StatusCode::FORBIDDEN, message),
        Error::Io(message) if message.contains("No such file or directory") => {
            (StatusCode::NOT_FOUND, "File not found".to_string())
        }
        other => (StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
    }
}

fn map_api_error(error: crate::middleware::ApiError) -> (StatusCode, String) {
    (error.status_code(), error.to_string())
}

#[doc(hidden)]
pub mod log_source;
mod object_close;

async fn authorize_version_mutation(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
) -> Result<crate::recorded_files::FileMutationProof, (StatusCode, String)> {
    let proof = authorize_version_mutation_source(state, tx, user, version, false).await?;
    authorize_version_mutation_target(tx, user, version, &proof).await?;
    Ok(proof)
}

async fn authorize_bound_log_mutation(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
) -> Result<crate::recorded_files::FileMutationProof, (StatusCode, String)> {
    let proof = authorize_version_mutation_source(state, tx, user, version, true).await?;
    authorize_version_mutation_target(tx, user, version, &proof).await?;
    Ok(proof)
}

async fn authorize_version_mutation_source(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    bound_log_operation: bool,
) -> Result<crate::recorded_files::FileMutationProof, (StatusCode, String)> {
    if let Some(delivery) = attune_common::sensor_file_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
    {
        if delivery.version != version.id || version.execution.is_some() {
            return Err((
                StatusCode::FORBIDDEN,
                "Sensor file delivery version mismatch".into(),
            ));
        }
        SensorWorkloadRepository::lock_local_file_delivery(tx, &delivery)
            .await
            .map_err(map_transport_error)?;
        let deadline = SensorWorkloadRepository::retained_freshness_deadline(tx, delivery.fence)
            .await
            .map_err(map_transport_error)?;
        return Ok(crate::recorded_files::FileMutationProof {
            log_delivery: None,
            workflow_log: None,
            credential_deadline: user.claims.exp,
            sensor_deadline: Some(deadline),
            process: None,
            process_delivery: None,
            worker: None,
            file_origin_budget: None,
        });
    }
    if let Some(credential) = attune_common::log_delivery::capture_credential(&user.claims)
        .map_err(map_transport_error)?
    {
        let deadline =
            attune_common::repositories::manager_log::ManagerLogRepository::require_capture(
                tx,
                version.id,
                &credential,
            )
            .await
            .map_err(map_transport_error)?;
        return Ok(crate::recorded_files::FileMutationProof {
            log_delivery: None,
            workflow_log: None,
            credential_deadline: user.claims.exp.min(deadline.timestamp()),
            sensor_deadline: None,
            process: None,
            process_delivery: None,
            worker: None,
            file_origin_budget: None,
        });
    }
    if let Some(credential) = attune_common::log_delivery::workflow_credential(&user.claims)
        .map_err(map_transport_error)?
    {
        if credential.version != version.id {
            return Err((
                StatusCode::FORBIDDEN,
                "Workflow log delivery version mismatch".into(),
            ));
        }
        let execution = version.execution.ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                "Workflow log execution unavailable".into(),
            )
        })?;
        attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_capture(tx)
            .await.map_err(map_transport_error)?;
        let workflow_log = Box::pin(attune_common::repositories::workflow_log_outbox::WorkflowLogOutboxRepository::require_recorded_delivery(
            tx, &credential, execution,
        )).await.map_err(map_transport_error)?;
        return Ok(crate::recorded_files::FileMutationProof {
            log_delivery: None,
            workflow_log: Some(workflow_log),
            credential_deadline: user.claims.exp,
            sensor_deadline: None,
            process: None,
            process_delivery: None,
            worker: None,
            file_origin_budget: None,
        });
    }
    if crate::recorded_consumers::is_recorded(user).map_err(map_api_error)?
        && version.execution != user.execution_id()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Recorded file version execution mismatch".into(),
        ));
    }
    let process = Box::pin(user.validate_recorded_runtime_authority(tx))
        .await
        .map_err(map_transport_error)?;
    let process_delivery = if let Some(authority) = &process {
        let context =
            attune_common::repositories::worker_delivery::WorkerDeliveryRepository::for_execution(
                tx,
                authority.credential_binding().execution_id,
            )
            .await
            .map_err(map_transport_error)?
            .ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    "File delivery context unavailable".into(),
                )
            })?;
        Some(
            attune_common::repositories::worker_delivery::WorkerDeliveryRepository::process_effect(
                authority, &context,
            )
            .map_err(map_transport_error)?,
        )
    } else {
        None
    };
    let mut worker = None;
    if let Some(credential) =
        attune_common::worker_delivery::credential(&user.claims).map_err(map_transport_error)?
    {
        if credential.version != version.id {
            return Err((
                StatusCode::FORBIDDEN,
                "Worker delivery version mismatch".into(),
            ));
        }
        worker = Some(
            attune_common::repositories::worker_delivery::WorkerDeliveryRepository::require(
                tx,
                credential.permit,
                credential.worker,
                credential.instance,
                version.id,
            )
            .await
            .map_err(map_transport_error)?,
        );
    } else if attune_common::log_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
        .is_none()
        && user.claims.token_type == TokenType::Worker
    {
        let execution = version.execution.ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                "Worker artifact delivery requires an execution binding".into(),
            )
        })?;
        let native = is_workflow_log_producer(user)
            && version
                .meta
                .as_ref()
                .and_then(|m| m.get("kind"))
                .and_then(|v| v.as_str())
                == Some("workflow_log");
        if native {
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::require_native_log(tx,execution).await.map_err(map_transport_error)?;
        } else {
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::require_completion(tx,execution,pack_candidate_worker_id(user)?).await.map_err(map_transport_error)?;
        }
    }
    let file_origin_budget = if process.is_some() || worker.is_some() {
        Box::pin(crate::file_origins::prepare_existing(
            tx,
            process.as_ref(),
            version.id,
            state.config.security.encryption_key.as_deref(),
        ))
        .await
        .map_err(map_api_error)?
    } else {
        None
    };
    let log_delivery = if let Some(c) =
        attune_common::log_delivery::credential(&user.claims).map_err(map_transport_error)?
    {
        if c.version != version.id {
            return Err((
                StatusCode::FORBIDDEN,
                "Log delivery version mismatch".into(),
            ));
        }
        let fence = attune_common::repositories::log_delivery::LogDeliveryRepository::require(
            tx, version.id, c.worker, c.instance,
        )
        .await
        .map_err(map_transport_error)?;
        if fence.intent.id != c.intent {
            return Err((StatusCode::FORBIDDEN, "Log delivery intent mismatch".into()));
        }
        Some(fence)
    } else {
        None
    };
    let mut credential_deadline = user.claims.exp;
    let mut sensor_deadline = None;
    if let Some((execution, attempt)) = attune_common::repositories::delegated_execution::DelegatedExecutionRepository::validate_claims(
        tx, &user.claims,
    ).await.map_err(map_transport_error)? {
        if let Some(end) = attune_common::repositories::manager_assignment::ManagerAssignmentRepository::retain_child_attempt(
            tx, execution, attempt,
        ).await.map_err(map_transport_error)? {
            credential_deadline = credential_deadline.min(end.timestamp());
        }
    }
    if user.claims.token_type == TokenType::Sensor {
        let deny = || {
            (
                StatusCode::FORBIDDEN,
                "Sensor artifact source unavailable".into(),
            )
        };
        if version.execution.is_some() {
            return Err(deny());
        }
        let log_generation = SensorSchemaRepository::find_log_generation(&mut **tx, version.id)
            .await
            .map_err(map_transport_error)?;
        let fence = if bound_log_operation && log_generation.is_some() {
            crate::routes::artifacts::retain_sensor_log_workload(tx, user).await
        } else {
            crate::routes::artifacts::retain_sensor_file_workload(tx, user).await
        }
        .map_err(map_api_error)?;
        if let Some((binding_id, _)) = log_generation {
            let (current_id, _, _) =
                SensorSchemaRepository::find(&mut **tx, fence.workload_id, fence.generation)
                    .await
                    .map_err(map_transport_error)?
                    .ok_or_else(deny)?;
            if binding_id != current_id {
                return Err(deny());
            }
            SensorSchemaRepository::attach_current_log_deliveries(tx, version.id, binding_id)
                .await
                .map_err(map_transport_error)?;
        }
        let end = SensorWorkloadRepository::retained_freshness_deadline(tx, fence)
            .await
            .map_err(map_transport_error)?;
        sensor_deadline = Some(end);
    }
    let proof = crate::recorded_files::FileMutationProof {
        log_delivery,
        workflow_log: None,
        credential_deadline,
        sensor_deadline,
        process,
        process_delivery,
        worker,
        file_origin_budget,
    };
    Ok(proof)
}

async fn authorize_version_mutation_target(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
    version: &attune_common::models::artifact_version::ArtifactVersion,
    proof: &crate::recorded_files::FileMutationProof,
) -> Result<(), (StatusCode, String)> {
    Box::pin(crate::recorded_files::authorize_publication(
        tx,
        proof.process.as_ref(),
        version.id,
        version.artifact,
    ))
    .await
    .map_err(map_api_error)?;
    // Even legacy writers acquire the advisory lock before version/stream rows.
    let artifact =
        attune_common::repositories::artifact::ArtifactRepository::find_by_id_for_update(
            tx,
            version.artifact,
        )
        .await
        .map_err(map_repository_error)?
        .ok_or_else(|| (StatusCode::FORBIDDEN, "Artifact unavailable".into()))?;
    if user.claims.token_type == TokenType::Sensor
        && (artifact.scope != attune_common::models::OwnerType::Sensor
            || user.claims.sensor_ref().ok() != Some(artifact.owner.as_str()))
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Artifact is outside the sensor credential scope".into(),
        ));
    }
    if let Some(delivery) = attune_common::sensor_file_delivery::credential(&user.claims)
        .map_err(map_transport_error)?
    {
        if artifact.scope != attune_common::models::OwnerType::Sensor
            || artifact.owner != delivery.sensor_ref
            || artifact.classification != attune_common::models::ArtifactClassification::General
            || attune_common::repositories::sensor_schema::SensorSchemaRepository::find_log_generation(
                &mut **tx, version.id,
            )
            .await
            .map_err(map_transport_error)?
            .is_some()
        {
            return Err((
                StatusCode::FORBIDDEN,
                "Artifact is outside the sensor file delivery scope".into(),
            ));
        }
    }
    if let Some(credential) =
        attune_common::worker_delivery::credential(&user.claims).map_err(map_transport_error)?
    {
        attune_common::repositories::worker_delivery::WorkerDeliveryRepository::require_owner_binding(
            tx, credential.permit, version.id).await.map_err(map_transport_error)?;
    }
    Box::pin(crate::file_origins::require(tx, proof, version.id))
        .await
        .map_err(map_api_error)?;
    Box::pin(proof.ensure_fresh_on(tx))
        .await
        .map_err(map_api_error)?;
    Ok(())
}

async fn check_delivery_bounds(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &AuthenticatedUser,
    version: i64,
    stream: Option<i64>,
    operation: attune_common::repositories::worker_delivery::DeliveryOperation,
) -> Result<(), (StatusCode, String)> {
    if attune_common::log_delivery::capture_credential(&user.claims)
        .map_err(map_transport_error)?
        .is_some()
    {
        // Keep live capture within the same bounded custody envelope.
        let size = attune_common::runtime_read_log::maximum_encoded_bytes(
            attune_common::manager_control::MAX_MANAGER_LOG_PLAINTEXT as u64,
        )
        .map_err(map_transport_error)?;
        return match operation {
            DeliveryOperation::Append { sequence, end }
                if (0..16_384).contains(&sequence)
                    && u64::try_from(end).is_ok_and(|end| end <= size) =>
            {
                Ok(())
            }
            _ => Err((
                StatusCode::FORBIDDEN,
                "Log capture exceeds its bounds".into(),
            )),
        };
    }
    let Some(credential) =
        attune_common::worker_delivery::credential(&user.claims).map_err(map_transport_error)?
    else {
        return Ok(());
    };
    let permit =
        attune_common::repositories::worker_delivery::WorkerDeliveryRepository::for_version(
            tx, version,
        )
        .await
        .map_err(map_transport_error)?
        .ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                "Worker delivery permit unavailable".into(),
            )
        })?;
    if credential.permit != permit.id || !permit.allows(stream, operation) {
        return Err((
            StatusCode::FORBIDDEN,
            "Worker delivery exceeds operation or byte/sequence bounds".into(),
        ));
    }
    Ok(())
}

fn delivery_append_end(
    stream: &LogStream,
    sequence: i64,
    bytes: i64,
) -> Result<i64, (StatusCode, String)> {
    // Duplicate sequence admission still checks the digest/size at commit. A
    // retry consumes no additional budget, including a retry at the byte cap.
    if sequence < stream.next_sequence {
        return Ok(stream.total_bytes);
    }
    stream
        .total_bytes
        .checked_add(bytes)
        .ok_or_else(|| (StatusCode::FORBIDDEN, "Log size overflow".into()))
}

fn map_repository_error(error: attune_common::error::Error) -> (StatusCode, String) {
    if let attune_common::error::Error::Database(error) = error {
        return map_sqlx_error(error);
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Failed to authorize artifact path: {error}"),
    )
}

fn map_sqlx_error(error: sqlx::Error) -> (StatusCode, String) {
    map_api_error(crate::middleware::ApiError::from(error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use attune_common::auth::jwt::Claims;
    use attune_common::blob_store::{
        body_from_bytes, sha256, BlobStore, DirectUploadAuthorization, FilesystemBlobStore,
        StoredObject,
    };
    use attune_common::config::{BlobStorageConfig, Config};
    use attune_common::models::enums::{
        ArtifactClassification, ArtifactType, ArtifactVisibility, LogStreamBackend, OwnerType,
        RetentionPolicyType,
    };
    use attune_common::repositories::artifact::{ArtifactRepository, CreateArtifactInput};
    use attune_common::repositories::storage_maintenance::StorageMaintenanceRepository;
    use attune_common::repositories::Create;
    use attune_common::test_database::TestDatabase;
    use chrono::{Duration, Utc};
    use std::io::Write;

    #[tokio::test]
    async fn internal_volume_download_rejects_a_short_read() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("selected.txt");
        tokio::fs::write(&file, b"six123").await.unwrap();
        let root = directory.path().to_str().unwrap();
        let response = stream_volume_download(root, "selected.txt", &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 6).await.unwrap(),
            &b"six123"[..]
        );

        let response = stream_volume_download(root, "selected.txt", &HeaderMap::new())
            .await
            .unwrap();
        tokio::fs::write(&file, b"six").await.unwrap();
        assert!(axum::body::to_bytes(response.into_body(), 6).await.is_err());
    }

    struct DirectUploadTestStore {
        inner: FilesystemBlobStore,
        pause: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
        https: std::sync::atomic::AtomicBool,
        missing_pinned_version: std::sync::atomic::AtomicBool,
        reject_full_head: bool,
        immutable_versions: bool,
    }

    impl std::fmt::Debug for DirectUploadTestStore {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.debug_struct("DirectUploadTestStore").finish()
        }
    }

    #[async_trait::async_trait]
    impl BlobStore for DirectUploadTestStore {
        fn has_immutable_versions(&self) -> bool {
            self.immutable_versions
        }

        async fn preflight(&self) -> Result<(), BlobStoreError> {
            self.inner.preflight().await
        }

        async fn put(
            &self,
            key: &ObjectKey,
            body: BlobBody,
            expected_sha256: [u8; 32],
        ) -> Result<StoredObject, BlobStoreError> {
            self.inner.put(key, body, expected_sha256).await
        }

        async fn put_file_atomic(
            &self,
            key: &ObjectKey,
            body: BlobBody,
            size: u64,
            digest: [u8; 32],
        ) -> Result<StoredObject, BlobStoreError> {
            self.inner.put_file_atomic(key, body, size, digest).await
        }

        async fn authorize_direct_upload(
            &self,
            _key: &ObjectKey,
            _spec: &DirectUploadSpec,
        ) -> Result<Option<DirectUploadAuthorization>, BlobStoreError> {
            Ok(Some(DirectUploadAuthorization {
                url: if self.https.load(std::sync::atomic::Ordering::Relaxed) {
                    "https://storage.test/upload"
                } else {
                    "http://127.0.0.1/upload"
                }
                .to_string(),
                required_headers: std::collections::BTreeMap::from([(
                    "if-none-match".to_string(),
                    "*".to_string(),
                )]),
            }))
        }

        async fn get(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
            range: Option<ByteRange>,
        ) -> Result<BlobReader, BlobStoreError> {
            self.inner.get(key, version, range).await
        }

        async fn get_pinned(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
            object_size: u64,
            object_sha256: [u8; 32],
            range: Option<ByteRange>,
        ) -> Result<BlobReader, BlobStoreError> {
            if let Some((entered, release)) = &self.pause {
                entered.notify_one();
                release.notified().await;
            }
            self.inner
                .get_pinned(key, version, object_size, object_sha256, range)
                .await
        }

        async fn head(&self, key: &ObjectKey) -> Result<Option<StoredObject>, BlobStoreError> {
            assert!(
                !self.reject_full_head,
                "A staged receipt should not rehash the object"
            );
            self.inner.head(key).await
        }

        async fn head_version(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
        ) -> Result<Option<StoredObject>, BlobStoreError> {
            assert!(
                !self.reject_full_head,
                "A staged receipt should not rehash the object"
            );
            self.inner.head_version(key, version).await
        }

        async fn head_version_size(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
        ) -> Result<Option<u64>, BlobStoreError> {
            if self
                .missing_pinned_version
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                return Ok(None);
            }
            self.inner.head_version_size(key, version).await
        }

        async fn delete(
            &self,
            key: &ObjectKey,
            version: &ProviderVersion,
        ) -> Result<(), BlobStoreError> {
            self.inner.delete(key, version).await
        }
    }

    fn user(token_type: TokenType, metadata: Option<serde_json::Value>) -> AuthenticatedUser {
        AuthenticatedUser {
            claims: Claims {
                sub: "1".to_string(),
                login: "test".to_string(),
                iat: 0,
                exp: i64::MAX,
                token_type,
                scope: None,
                metadata,
            },
        }
    }

    #[tokio::test]
    async fn staged_replay_checks_only_metadata_for_a_verified_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = DirectUploadTestStore {
            inner: FilesystemBlobStore::new(directory.path()).unwrap(),
            pause: None,
            https: false.into(),
            missing_pinned_version: false.into(),
            reject_full_head: true,
            immutable_versions: true,
        };
        let key = ObjectKey::new("artifacts/staged-replay").unwrap();
        let bytes = b"staged bytes";
        let digest = sha256(bytes);
        let stored = store
            .put(
                &key,
                body_from_bytes(axum::body::Bytes::from_static(bytes)),
                digest,
            )
            .await
            .unwrap();
        let replay = lookup_staged_replay(
            &store,
            &key,
            Some(stored.provider_version.as_stored()),
            bytes.len() as u64,
            digest,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(replay.provider_version, stored.provider_version);
        assert!(stored_object_matches(&replay, stored.size, digest));
        verify_staged_replay_object(&store, &replay).await.unwrap();

        store.reject_full_head = false;
        store.delete(&key, &stored.provider_version).await.unwrap();
        let replacement_bytes = b"changed bytes";
        let replacement_digest = sha256(replacement_bytes);
        store
            .put(
                &key,
                body_from_bytes(axum::body::Bytes::from_static(replacement_bytes)),
                replacement_digest,
            )
            .await
            .unwrap();
        assert!(lookup_receipted_object(
            &store,
            &key,
            stored.provider_version.as_stored(),
            bytes.len() as u64,
            digest,
        )
        .await
        .unwrap()
        .is_none());
        store.reject_full_head = true;
        let replay = lookup_staged_replay(
            &store,
            &key,
            Some(stored.provider_version.as_stored()),
            bytes.len() as u64,
            digest,
        )
        .await
        .unwrap();
        assert!(replay.is_none());
        assert!(
            lookup_staged_replay(&store, &key, None, bytes.len() as u64, digest)
                .await
                .unwrap()
                .is_none()
        );
    }

    fn assert_status_error<T>(result: Result<T, (StatusCode, String)>, expected: StatusCode) {
        match result {
            Ok(_) => panic!("expected {expected} error"),
            Err((status, _)) => assert_eq!(status, expected),
        }
    }

    #[test]
    fn identical_log_segment_retries_match() {
        let digest = "a".repeat(64);
        assert!(log_segment_retry_matches(&digest, 12, &digest, 12));
    }

    #[test]
    fn conflicting_log_segment_retries_do_not_match() {
        let digest = "a".repeat(64);
        assert!(!log_segment_retry_matches(&digest, 12, &"b".repeat(64), 12));
        assert!(!log_segment_retry_matches(&digest, 12, &digest, 13));
    }

    #[test]
    fn log_segments_commit_only_at_the_next_sequence() {
        assert_eq!(
            log_segment_commit_decision(None, false, 2, 2, "digest", 4).unwrap(),
            LogSegmentCommitDecision::Commit
        );
        assert_eq!(
            log_segment_commit_decision(None, false, 2, 3, "digest", 4)
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            log_segment_commit_decision(None, true, 2, 2, "digest", 4)
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn log_segment_retries_are_idempotent_but_conflicts_are_rejected() {
        assert_eq!(
            log_segment_commit_decision(Some(("digest", 4)), false, 3, 2, "digest", 4,).unwrap(),
            LogSegmentCommitDecision::Retry
        );
        assert_eq!(
            log_segment_commit_decision(Some(("digest", 4)), false, 3, 2, "different", 4,)
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
    }

    #[test]
    fn ready_log_bodies_allow_only_identical_retries_on_sealed_streams() {
        assert!(check_log_segment_body_state(
            Some(ArtifactBodyState::Ready),
            true,
            LogSegmentCommitDecision::Retry
        )
        .is_ok());
        for (state, sealed, decision) in [
            (
                Some(ArtifactBodyState::Ready),
                false,
                LogSegmentCommitDecision::Retry,
            ),
            (
                Some(ArtifactBodyState::Ready),
                true,
                LogSegmentCommitDecision::Commit,
            ),
            (None, true, LogSegmentCommitDecision::Retry),
        ] {
            assert_eq!(
                check_log_segment_body_state(state, sealed, decision)
                    .unwrap_err()
                    .0,
                StatusCode::CONFLICT
            );
        }
    }

    #[tokio::test]
    async fn resolved_shared_file_snapshot_drives_range_read_without_another_lookup() {
        let directory = tempfile::tempdir().unwrap();
        let file_path = "logs/stdout.log";
        std::fs::create_dir(directory.path().join("logs")).unwrap();
        std::fs::write(directory.path().join(file_path), b"abcdef").unwrap();
        let snapshot = SharedFileLogSnapshot {
            file_path: file_path.to_string(),
            size: 6,
            sha256: None,
        };

        let mut reader = stream_shared_file_log(
            directory.path().to_str().unwrap(),
            false,
            snapshot,
            Some(ByteRange::new(1, 4).unwrap()),
        )
        .await
        .unwrap();
        let mut bytes = Vec::new();
        while let Some(chunk) = futures::StreamExt::next(&mut reader).await {
            bytes.extend_from_slice(&chunk.unwrap());
        }

        assert_eq!(bytes, b"bcd");
    }

    #[test]
    fn sealing_is_idempotent_only_for_identical_ready_state() {
        assert!(log_stream_seal_is_complete(
            true,
            true,
            Some(ArtifactBodyState::Ready)
        ));
        assert!(!log_stream_seal_is_complete(
            false,
            true,
            Some(ArtifactBodyState::Ready)
        ));
        assert!(!log_stream_seal_is_complete(
            true,
            true,
            Some(ArtifactBodyState::Pending)
        ));
    }

    #[tokio::test]
    async fn concurrent_log_commit_and_seal_work_with_one_database_connection() {
        let config_path = format!("{}/../../config.test.yaml", env!("CARGO_MANIFEST_DIR"));
        let mut config = Config::load_from_file(&config_path).expect("test config");
        config.database.max_connections = 1;
        config.database.min_connections = 0;
        let database = TestDatabase::create(&config.database)
            .await
            .expect("test database")
            .with_cleanup_on_drop();
        config.database.url = database.database_url().to_string();
        config.database.schema = Some(database.schema().to_string());
        let directory = tempfile::tempdir().expect("temporary storage");
        config.artifacts_dir = directory
            .path()
            .join("staging")
            .to_string_lossy()
            .into_owned();
        config.storage = BlobStorageConfig::Filesystem {
            root: directory.path().join("objects"),
        };
        let state = Arc::new(AppState::new(database.pool().clone(), config));

        let (identity, execution, worker_id, _, action) =
            delegated_log_owner(&state.db).await.unwrap();
        let artifact = ArtifactRepository::create(
            &state.db,
            CreateArtifactInput {
                r#ref: format!("{action}.stdout.log"),
                scope: OwnerType::Action,
                owner: action,
                r#type: ArtifactType::FileText,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::RuntimeLog,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 1,
                name: None,
                description: None,
                content_type: Some("text/plain".to_string()),
                data: None,
            },
        )
        .await
        .expect("artifact");
        let version = ArtifactVersionRepository::create_log_pending(
            &state.db,
            artifact.id,
            &artifact.r#ref,
            LogStreamBackend::ObjectSegments,
            "text/plain".to_string(),
            Some(execution),
            None,
            Some("test".to_string()),
        )
        .await
        .expect("pending version");
        let stream = LogStreamRepository::create(&state.db, version.id, 1024, 500)
            .await
            .expect("log stream");
        let worker = AuthenticatedUser {
            claims: Claims {
                sub: identity.to_string(),
                login: "worker".into(),
                iat: 0,
                exp: i64::MAX,
                token_type: TokenType::Worker,
                scope: None,
                metadata: Some(serde_json::json!({"worker_id":worker_id.to_string()})),
            },
        };

        let out_of_order = commit_log_segment(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path((version.id, 1)),
            Body::from("wrong order"),
        )
        .await;
        assert_status_error(out_of_order, StatusCode::CONFLICT);

        let commits = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                commit_log_segment(
                    State(state.clone()),
                    RequireAuth(worker.clone()),
                    Path((version.id, 0)),
                    Body::from("same bytes"),
                ),
                commit_log_segment(
                    State(state.clone()),
                    RequireAuth(worker.clone()),
                    Path((version.id, 0)),
                    Body::from("same bytes"),
                )
            )
        })
        .await
        .expect("commits must not exhaust the pool");
        let first = commits.0.expect("first commit").into_response().status();
        let second = commits.1.expect("second commit").into_response().status();
        assert!(matches!(
            (first, second),
            (StatusCode::CREATED, StatusCode::OK) | (StatusCode::OK, StatusCode::CREATED)
        ));

        let conflicting_bytes = commit_log_segment(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path((version.id, 0)),
            Body::from("other bytes"),
        )
        .await;
        assert_status_error(conflicting_bytes, StatusCode::CONFLICT);

        let seals = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                seal_log_stream(
                    State(state.clone()),
                    RequireAuth(worker.clone()),
                    Path(version.id),
                    Query(SealLogQuery { truncated: false }),
                    HeaderMap::new(),
                ),
                seal_log_stream(
                    State(state.clone()),
                    RequireAuth(worker.clone()),
                    Path(version.id),
                    Query(SealLogQuery { truncated: false }),
                    HeaderMap::new(),
                )
            )
        })
        .await
        .expect("seals must not exhaust the pool");
        assert_eq!(
            seals.0.expect("first seal").into_response().status(),
            StatusCode::OK
        );
        assert_eq!(
            seals.1.expect("second seal").into_response().status(),
            StatusCode::OK
        );

        let retry = commit_log_segment(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path((version.id, 0)),
            Body::from("same bytes"),
        )
        .await
        .expect("identical retry after seal")
        .into_response();
        assert_eq!(retry.status(), StatusCode::OK);

        let conflicting_retry = commit_log_segment(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path((version.id, 0)),
            Body::from("other bytes"),
        )
        .await;
        assert_status_error(conflicting_retry, StatusCode::CONFLICT);

        let after_seal = commit_log_segment(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path((version.id, 1)),
            Body::from("too late"),
        )
        .await;
        assert_status_error(after_seal, StatusCode::CONFLICT);

        let conflicting_seal = seal_log_stream(
            State(state.clone()),
            RequireAuth(worker),
            Path(version.id),
            Query(SealLogQuery { truncated: true }),
            HeaderMap::new(),
        )
        .await;
        assert_status_error(conflicting_seal, StatusCode::CONFLICT);

        let stored = LogStreamRepository::find_by_artifact_version(&state.db, version.id)
            .await
            .expect("stream lookup")
            .expect("stored stream");
        let segments = LogStreamRepository::segments(&state.db, stream.id)
            .await
            .expect("segments");
        let ready = ArtifactVersionRepository::find_by_id(&state.db, version.id)
            .await
            .expect("version lookup")
            .expect("stored version");
        assert!(stored.sealed);
        assert!(!stored.truncated);
        assert_eq!(stored.next_sequence, 1);
        assert_eq!(segments.len(), 1);
        assert_eq!(ready.body_state, Some(ArtifactBodyState::Ready));
        assert_eq!(ready.size_bytes, Some(10));
    }

    #[test]
    fn pack_archive_refs_are_single_visible_components() {
        for pack_ref in ["core", "my_pack", "my-pack-2"] {
            assert!(validate_pack_archive_ref(pack_ref).is_ok(), "{pack_ref}");
        }
        for pack_ref in [
            "",
            ".pack-test-1",
            "..",
            "../core",
            "core/other",
            "core\\other",
        ] {
            assert!(validate_pack_archive_ref(pack_ref).is_err(), "{pack_ref}");
        }
    }

    #[test]
    fn candidate_archive_writer_enforces_its_compressed_size_limit() {
        let mut writer = SizeLimitedWriter::new(Vec::new(), 4);
        assert_eq!(writer.write(b"abc").unwrap(), 3);
        assert!(writer.write(b"de").is_err());
        assert_eq!(writer.into_inner(), b"abc");
    }

    #[test]
    fn candidate_archive_source_enforces_uncompressed_limits() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("small"), b"1234").unwrap();
        assert!(validate_candidate_archive_source(root.path(), 1, 4, 4).is_ok());
        assert!(validate_candidate_archive_source(root.path(), 1, 3, 4).is_err());
        assert!(validate_candidate_archive_source(root.path(), 0, 4, 4).is_err());
        assert!(validate_candidate_archive_source(root.path(), 1, 4, 3).is_err());
    }

    #[test]
    fn candidate_archives_require_scoped_worker_tokens() {
        assert_eq!(
            pack_candidate_worker_id(&user(
                TokenType::Worker,
                Some(serde_json::json!({"worker_id": "42"})),
            ))
            .unwrap(),
            42
        );

        for candidate in [
            user(TokenType::Worker, None),
            user(
                TokenType::Execution,
                Some(serde_json::json!({"execution_id": 42})),
            ),
            user(
                TokenType::Sensor,
                Some(serde_json::json!({"sensor_ref": "core.timer"})),
            ),
            user(TokenType::Access, None),
        ] {
            assert_eq!(
                pack_candidate_worker_id(&candidate).unwrap_err().0,
                StatusCode::FORBIDDEN
            );
        }
    }

    #[test]
    fn candidate_archives_require_the_attempt_secret() {
        let secret = "attempt-secret";
        let expected_hash = attune_common::auth::hash_integration_token(secret);
        let mut headers = HeaderMap::new();

        assert_eq!(
            authorize_pack_candidate_token(&headers, &expected_hash)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );

        headers.insert(
            "x-attune-pack-candidate-token",
            "wrong-secret".parse().unwrap(),
        );
        assert_eq!(
            authorize_pack_candidate_token(&headers, &expected_hash)
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND
        );

        headers.insert("x-attune-pack-candidate-token", secret.parse().unwrap());
        assert!(authorize_pack_candidate_token(&headers, &expected_hash).is_ok());
    }

    #[test]
    fn execution_archive_scope_uses_a_valid_component_pack_ref() {
        assert_eq!(pack_ref_from_component_ref("core.echo"), Some("core"));
        assert_eq!(pack_ref_from_component_ref("other.echo"), Some("other"));
        assert_eq!(pack_ref_from_component_ref("core.echo.extra"), None);
        assert_eq!(pack_ref_from_component_ref(".hidden"), None);
    }

    #[test]
    fn release_archive_scope_requires_the_exact_pinned_release() {
        assert!(pinned_pack_release_matches(Some(42), 42));
        assert!(!pinned_pack_release_matches(Some(42), 41));
        assert!(!pinned_pack_release_matches(None, 42));
    }

    #[test]
    fn operation_classes_follow_http_capabilities() {
        assert_eq!(
            file_authorization_scope(&user(TokenType::Worker, None), FileOperation::Mutate)
                .unwrap(),
            FileAuthorizationScope::Delivery
        );
        assert_eq!(
            file_authorization_scope(
                &user(
                    TokenType::Execution,
                    Some(serde_json::json!({"execution_id": 42})),
                ),
                FileOperation::Read,
            )
            .unwrap(),
            FileAuthorizationScope::ExecutionRead
        );
        assert_eq!(
            file_authorization_scope(
                &user(
                    TokenType::Execution,
                    Some(serde_json::json!({"execution_id": 42})),
                ),
                FileOperation::Mutate,
            )
            .unwrap(),
            FileAuthorizationScope::ExecutionMutation(42)
        );
        assert_eq!(
            file_authorization_scope(
                &user(
                    TokenType::Sensor,
                    Some(serde_json::json!({"sensor_ref": "core.timer", "pack_ref": "core"})),
                ),
                FileOperation::Read,
            )
            .unwrap(),
            FileAuthorizationScope::SensorRead("core.timer")
        );
        assert_eq!(
            file_authorization_scope(&user(TokenType::Execution, None), FileOperation::Mutate)
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            file_authorization_scope(
                &user(
                    TokenType::Execution,
                    Some(serde_json::json!({"execution_id": 43})),
                ),
                FileOperation::Mutate,
            )
            .unwrap(),
            FileAuthorizationScope::ExecutionMutation(43)
        );
    }

    #[test]
    fn completion_accepts_only_the_reserved_body_bytes() {
        let key = ObjectKey::new("artifacts/12/v3").unwrap();
        let digest = sha256(b"completed body");
        let stored = StoredObject {
            key,
            provider_version: ProviderVersion::from_stored("e:version-1").unwrap(),
            size: 14,
            sha256: digest,
        };

        assert!(stored_object_matches(&stored, 14, digest));
        assert!(!stored_object_matches(&stored, 13, digest));
        assert!(!stored_object_matches(&stored, 14, sha256(b"other body")));
    }

    #[tokio::test]
    async fn direct_upload_grant_and_completion_publish_exact_object_version() {
        let config_path = format!("{}/../../config.test.yaml", env!("CARGO_MANIFEST_DIR"));
        let mut config = Config::load_from_file(&config_path).expect("test config");
        let database = TestDatabase::create(&config.database)
            .await
            .expect("test database")
            .with_cleanup_on_drop();
        config.database.url = database.database_url().to_string();
        config.database.schema = Some(database.schema().to_string());
        let directory = tempfile::tempdir().expect("temporary storage");
        config.artifacts_dir = directory
            .path()
            .join("staging")
            .to_string_lossy()
            .into_owned();
        config.storage = BlobStorageConfig::Filesystem {
            root: directory.path().join("objects"),
        };
        let store = Arc::new(DirectUploadTestStore {
            pause: None,
            reject_full_head: false,
            immutable_versions: false,
            missing_pinned_version: std::sync::atomic::AtomicBool::new(false),
            https: std::sync::atomic::AtomicBool::new(false),
            inner: FilesystemBlobStore::new(directory.path().join("objects")).unwrap(),
        });
        let state = Arc::new(AppState::new_with_audit_and_blob_store(
            database.pool().clone(),
            config,
            attune_common::audit::AuditEmitter::noop(),
            store.clone(),
        ));
        let (_, execution_id, worker_id, _, _) = delegated_log_owner(&state.db)
            .await
            .expect("delegated file owner");
        let artifact = ArtifactRepository::create(
            &state.db,
            CreateArtifactInput {
                r#ref: "test.direct_upload".to_string(),
                scope: OwnerType::System,
                owner: "test".to_string(),
                r#type: ArtifactType::FileBinary,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::General,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 1,
                name: None,
                description: None,
                content_type: Some("application/octet-stream".to_string()),
                data: None,
            },
        )
        .await
        .expect("artifact");
        let version = ArtifactVersionRepository::create_file_backed(
            &state.db,
            artifact.id,
            &artifact.r#ref,
            "application/octet-stream".to_string(),
            Some(execution_id),
            None,
            Some("test".to_string()),
        )
        .await
        .expect("pending version");
        let file_path = version.file_path.clone().unwrap();
        let content = b"direct artifact body".to_vec();
        let digest = sha256(&content);
        let digest_hex = hex_digest(&digest);
        let mut worker = user(
            TokenType::Worker,
            Some(serde_json::json!({"worker_id": worker_id.to_string()})),
        );
        worker.claims.exp = (Utc::now() + Duration::hours(1)).timestamp();

        let mut execution = user(
            TokenType::Execution,
            Some(serde_json::json!({"execution_id": 42})),
        );
        execution.claims.exp = worker.claims.exp;
        let denied = authorize_direct_artifact_upload(
            State(state.clone()),
            RequireAuth(execution),
            Path(file_path.clone()),
            Json(DirectUploadRequest {
                size_bytes: content.len() as u64,
                sha256: digest_hex.clone(),
                content_type: "application/octet-stream".to_string(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(denied.0, StatusCode::FORBIDDEN);

        let Json(proxy) = authorize_direct_artifact_upload(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path(file_path.clone()),
            Json(DirectUploadRequest {
                size_bytes: content.len() as u64,
                sha256: digest_hex.clone(),
                content_type: "application/octet-stream".to_string(),
            }),
        )
        .await
        .expect("proxy response for HTTP provider");
        assert!(matches!(proxy, DirectUploadResponse::ProxyRequired));
        assert!(
            ArtifactUploadGrantRepository::find_by_artifact_version(&state.db, version.id)
                .await
                .unwrap()
                .is_none()
        );
        store
            .https
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let Json(grant_response) = authorize_direct_artifact_upload(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path(file_path.clone()),
            Json(DirectUploadRequest {
                size_bytes: content.len() as u64,
                sha256: digest_hex.clone(),
                content_type: "application/octet-stream".to_string(),
            }),
        )
        .await
        .expect("grant");
        let grant_token = match grant_response {
            DirectUploadResponse::Upload {
                grant_token,
                method,
                headers,
                ..
            } => {
                assert_eq!(method, "PUT");
                assert_eq!(headers.get("if-none-match").map(String::as_str), Some("*"));
                grant_token
            }
            response => panic!("unexpected grant response: {response:?}"),
        };
        let key = ObjectKey::new(version.object_key.clone().unwrap()).unwrap();
        let conflicting_proxy = reserve_proxy_artifact_upload(
            &state,
            &worker,
            &version,
            content.len() as u64,
            sha256(b"different artifact body"),
            key.as_str(),
            content.len() as u64,
        )
        .await
        .unwrap_err();
        assert_eq!(conflicting_proxy.0, StatusCode::CONFLICT);
        assert!(store.head(&key).await.unwrap().is_none());
        let stored = store
            .put(&key, body_from_bytes(content.clone().into()), digest)
            .await
            .expect("provider upload");
        store
            .missing_pinned_version
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let original = ArtifactUploadGrantRepository::find_by_token(&state.db, grant_token)
            .await
            .unwrap()
            .unwrap();
        for expired in [true, false] {
            sqlx::query(
                "UPDATE artifact_upload_grant
                 SET expires_at = CASE WHEN $2 THEN clock_timestamp() - INTERVAL '2 seconds' ELSE $3 END,
                     settle_until = CASE WHEN $2 THEN clock_timestamp() - INTERVAL '1 second' ELSE $4 END
                 WHERE token = $1",
            )
            .bind(grant_token)
            .bind(expired)
            .bind(original.expires_at)
            .bind(original.settle_until)
            .execute(&state.db)
            .await
            .unwrap();
            let error = complete_artifact_upload(
                &state,
                &worker,
                grant_token,
                ArtifactUploadCompletion::Direct(None),
            )
            .await
            .unwrap_err();
            assert_eq!(error.0, StatusCode::CONFLICT);
            assert_eq!(
                error.1,
                if expired {
                    DIRECT_UPLOAD_SETTLEMENT_EXPIRED
                } else {
                    "Uploaded object version is unavailable"
                }
            );
        }
        let proxy_error = publish_stream(
            &state,
            &worker,
            &version,
            body_from_bytes(content.clone().into()),
            content.len() as u64,
            digest,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            proxy_error,
            (
                StatusCode::CONFLICT,
                "Uploaded object version is unavailable".into()
            ),
        );
        let reused = ArtifactUploadGrantRepository::find_by_token(&state.db, grant_token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reused.settle_until, original.settle_until);
        assert_eq!(
            ArtifactVersionRepository::find_by_id(&state.db, version.id)
                .await
                .unwrap()
                .unwrap()
                .body_state,
            Some(ArtifactBodyState::Pending),
        );
        // Expire the grant only once the proxied body starts streaming.
        // The mock lookup still reports a missing provider version.
        let expired_body = Box::pin(futures::stream::once({
            let pool = state.db.clone();
            let content = content.clone();
            async move {
                sqlx::query(
                    "UPDATE artifact_upload_grant
                     SET expires_at = clock_timestamp() - INTERVAL '2 seconds',
                         settle_until = clock_timestamp() - INTERVAL '1 second'
                     WHERE token = $1",
                )
                .bind(grant_token)
                .execute(&pool)
                .await
                .unwrap();
                Ok(content.into())
            }
        }));
        let expired = publish_stream(
            &state,
            &worker,
            &version,
            expired_body,
            content.len() as u64,
            digest,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            expired,
            (
                StatusCode::CONFLICT,
                attune_common::artifact_transport::PROXY_UPLOAD_SETTLEMENT_EXPIRED.into(),
            ),
        );
        let Json(renewed) = authorize_direct_artifact_upload(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path(file_path.clone()),
            Json(DirectUploadRequest {
                size_bytes: content.len() as u64,
                sha256: digest_hex.clone(),
                content_type: "application/octet-stream".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            renewed,
            DirectUploadResponse::Upload { grant_token: renewed, .. } if renewed == grant_token
        ));
        store
            .missing_pinned_version
            .store(false, std::sync::atomic::Ordering::Relaxed);

        let response = complete_direct_artifact_upload(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path(grant_token),
            Json(DirectUploadCompletionRequest {
                provider_version: Some(stored.provider_version.as_stored().to_string()),
            }),
        )
        .await
        .expect("completion")
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-attune-size"].to_str().unwrap(),
            content.len().to_string()
        );

        let ready = ArtifactVersionRepository::find_by_id(&state.db, version.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.body_state, Some(ArtifactBodyState::Ready));
        assert_eq!(
            ready.provider_version,
            Some(stored.provider_version.as_stored().to_string())
        );
        assert_eq!(ready.sha256.as_deref(), Some(digest_hex.as_str()));
        let updated_artifact = ArtifactRepository::find_by_id(&state.db, artifact.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated_artifact.size_bytes, Some(content.len() as i64));
        let completed = ArtifactUploadGrantRepository::find_by_token(&state.db, grant_token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.state, ArtifactUploadGrantState::Completed);

        let mismatched_retry = authorize_direct_artifact_upload(
            State(state.clone()),
            RequireAuth(worker.clone()),
            Path(file_path),
            Json(DirectUploadRequest {
                size_bytes: content.len() as u64,
                sha256: hex_digest(&sha256(b"different artifact body")),
                content_type: "application/octet-stream".to_string(),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(mismatched_retry.0, StatusCode::CONFLICT);

        let retry = complete_direct_artifact_upload(
            State(state),
            RequireAuth(worker),
            Path(grant_token),
            Json(DirectUploadCompletionRequest {
                provider_version: Some(stored.provider_version.as_stored().to_string()),
            }),
        )
        .await
        .expect("idempotent completion")
        .into_response();
        assert_eq!(retry.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn empty_staged_file_completes_downloads_and_is_not_abandoned() {
        let config_path = format!("{}/../../config.test.yaml", env!("CARGO_MANIFEST_DIR"));
        let mut config = Config::load_from_file(&config_path).expect("test config");
        let database = TestDatabase::create(&config.database)
            .await
            .expect("test database")
            .with_cleanup_on_drop();
        config.database.url = database.database_url().to_string();
        config.database.schema = Some(database.schema().to_string());
        let directory = tempfile::tempdir().expect("temporary storage");
        config.artifacts_dir = directory
            .path()
            .join("staging")
            .to_string_lossy()
            .into_owned();
        config.storage = BlobStorageConfig::Filesystem {
            root: directory.path().join("objects"),
        };
        let state = Arc::new(AppState::new(database.pool().clone(), config));
        let (identity, execution_id, worker_id, _, _) = delegated_log_owner(&state.db)
            .await
            .expect("delegated file owner");

        let artifact = ArtifactRepository::create(
            &state.db,
            CreateArtifactInput {
                r#ref: "test.empty_file".to_string(),
                scope: OwnerType::System,
                owner: "test".to_string(),
                r#type: ArtifactType::FileBinary,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::General,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 1,
                name: None,
                description: None,
                content_type: Some("application/octet-stream".to_string()),
                data: None,
            },
        )
        .await
        .expect("artifact");
        let version = ArtifactVersionRepository::create_file_backed(
            &state.db,
            artifact.id,
            &artifact.r#ref,
            "application/octet-stream".to_string(),
            Some(execution_id),
            None,
            Some("test".to_string()),
        )
        .await
        .expect("pending version");
        let file_path = version.file_path.expect("staging path");
        VolumeTransport::new(&state.config.artifacts_dir)
            .write_file(&file_path, b"", Some("application/octet-stream"))
            .await
            .expect("empty staging file");
        let worker = user(
            TokenType::Worker,
            Some(serde_json::json!({"worker_id": worker_id.to_string()})),
        );

        let mut remote_replica = (*state).clone();
        Arc::make_mut(&mut remote_replica.config).artifacts_dir = directory
            .path()
            .join("unmounted")
            .to_string_lossy()
            .into_owned();
        for replica in [state.clone(), Arc::new(remote_replica)] {
            let response = complete_file(
                State(replica),
                RequireAuth(worker.clone()),
                Path(file_path.clone()),
                HeaderMap::new(),
            )
            .await
            .expect("completion")
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-attune-size"], "0");
        }

        let ready = ArtifactVersionRepository::find_by_id(&state.db, version.id)
            .await
            .expect("ready lookup")
            .expect("ready version");
        assert_eq!(ready.body_state, Some(ArtifactBodyState::Ready));
        assert_eq!(ready.size_bytes, Some(0));
        assert_eq!(
            ready.sha256.as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert!(ready.object_key.is_some());
        assert!(ready.provider_version.is_some());

        use attune_common::repositories::identity::{
            CreatePermissionAssignmentInput, CreatePermissionSetInput,
            PermissionAssignmentRepository, PermissionSetRepository,
        };
        let permission_set = PermissionSetRepository::create(
            &state.db,
            CreatePermissionSetInput {
                r#ref: "test.empty_file_reader".into(),
                pack: None,
                pack_ref: None,
                label: None,
                description: None,
                grants: serde_json::json!([{
                    "resource": "artifacts",
                    "actions": ["read"],
                    "constraints": {"refs": [artifact.r#ref]},
                }]),
            },
        )
        .await
        .expect("scoped artifact read grant");
        PermissionAssignmentRepository::create(
            &state.db,
            CreatePermissionAssignmentInput {
                identity,
                permset: permission_set.id,
            },
        )
        .await
        .expect("assign artifact read grant");
        let mut reader = user(TokenType::Access, None);
        reader.claims.sub = identity.to_string();
        let response = crate::routes::artifacts::download_version(
            RequireAuth(reader),
            State(state.clone()),
            Path((artifact.id, version.version)),
            Query(crate::dto::artifact_content::ArtifactContentSelector {
                version_id: Some(version.id),
            }),
            HeaderMap::new(),
        )
        .await
        .expect("download")
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("download body")
            .is_empty());

        let abandoned = StorageMaintenanceRepository::abandoned_pending(
            &state.db,
            Utc::now() + Duration::hours(1),
            10,
        )
        .await
        .expect("abandoned lookup");
        assert!(!abandoned.iter().any(|candidate| candidate.id == version.id));
    }

    // A real managed executable with explicit tokenless delegated authority.
    // Transport tests may not substitute a dangling execution ID for ownership.
    async fn delegated_log_owner(
        pool: &sqlx::PgPool,
    ) -> attune_common::Result<(i64, i64, i64, i64, String)> {
        delegated_log_owner_with_permissions(pool, None, false).await
    }

    async fn delegated_log_owner_with_permissions(
        pool: &sqlx::PgPool,
        covering_role: Option<bool>,
        standard_access: bool,
    ) -> attune_common::Result<(i64, i64, i64, i64, String)> {
        use attune_common::{
            models::{ExecutionStatus, WorkerStatus, WorkerType},
            repositories::{
                action::{ActionRepository, CreateActionInput},
                component_lifecycle::PackProjectionIds,
                delegated_execution::DelegatedExecutionRepository as Delegated,
                executable_snapshot::ExecutableSnapshotRepository,
                execution::{CreateExecutionInput, ExecutionRepository, UpdateExecutionInput},
                identity::{CreateIdentityInput, IdentityRepository},
                pack::{CreatePackInput, PackRepository},
                pack_release::{CreatePackReleaseInput, PackReleaseRepository},
                runtime::{CreateWorkerInput, WorkerRepository},
                schema_contract::{BindingOwner, SchemaContractRepository},
                Update,
            },
        };
        let mut tx = pool.begin().await?;
        let owner = IdentityRepository::create(
            &mut *tx,
            CreateIdentityInput {
                login: "shared-log-owner".into(),
                display_name: None,
                attributes: serde_json::json!({}),
                password_hash: None,
            },
        )
        .await?;
        let mut selected_refs = if let Some(via_role) = covering_role {
            use attune_common::repositories::identity::{
                CreateIdentityRoleAssignmentInput, CreatePermissionAssignmentInput,
                CreatePermissionSetInput, CreatePermissionSetRoleAssignmentInput,
                IdentityRoleAssignmentRepository, PermissionAssignmentRepository,
                PermissionSetRepository, PermissionSetRoleAssignmentRepository,
            };
            let mut selected_refs = Vec::new();
            for (name, grants) in [
                (
                    "selected",
                    serde_json::json!([{"resource":"keys","actions":["read"],"constraints":{"refs":["log_binding.token"]}}]),
                ),
                (
                    "covering",
                    serde_json::json!([{"resource":"keys","actions":["read","decrypt"]}]),
                ),
            ] {
                let set = PermissionSetRepository::create(
                    &mut *tx,
                    CreatePermissionSetInput {
                        r#ref: format!("log_binding.{name}"),
                        pack: None,
                        pack_ref: None,
                        label: None,
                        description: None,
                        grants,
                    },
                )
                .await?;
                if name == "selected" {
                    selected_refs.push(set.r#ref);
                } else if via_role {
                    IdentityRoleAssignmentRepository::create(
                        &mut *tx,
                        CreateIdentityRoleAssignmentInput {
                            identity: owner.id,
                            role: "log-owners".into(),
                            source: "manual".into(),
                            managed: false,
                        },
                    )
                    .await?;
                    PermissionSetRoleAssignmentRepository::create(
                        &mut *tx,
                        CreatePermissionSetRoleAssignmentInput {
                            permset: set.id,
                            role: "log-owners".into(),
                        },
                    )
                    .await?;
                } else {
                    PermissionAssignmentRepository::create(
                        &mut *tx,
                        CreatePermissionAssignmentInput {
                            identity: owner.id,
                            permset: set.id,
                        },
                    )
                    .await?;
                }
            }
            selected_refs
        } else {
            Vec::new()
        };
        if standard_access {
            selected_refs.push("standard".into());
        }
        let pack = PackRepository::create(
            &mut *tx,
            CreatePackInput {
                r#ref: "log_binding".into(),
                label: "Log binding".into(),
                description: None,
                version: "1.0.0".into(),
                conf_schema: serde_json::json!({}),
                config: serde_json::json!({}),
                meta: serde_json::json!({}),
                tags: vec![],
                runtime_deps: vec![],
                dependencies: vec![],
                is_standard: false,
                installers: serde_json::json!({}),
            },
        )
        .await?;
        let action = ActionRepository::create(
            &mut *tx,
            CreateActionInput {
                launch: None,
                parameter_delivery: None,
                parameter_format: None,
                output_policy: Default::default(),
                output_format: Default::default(),
                r#ref: "log_binding.echo".into(),
                pack: pack.id,
                pack_ref: pack.r#ref.clone(),
                label: "Echo".into(),
                description: None,
                entrypoint: Some("echo".into()),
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
                default_execution_permission_set_refs: vec![],
                reference_visibility: Default::default(),
                reference_allowed_pack_refs: vec![],
                log_retention_policy: None,
                log_retention_limit: None,
                stdout_log_inline_max_bytes: None,
                artifact_retention_policy: None,
                artifact_retention_limit: None,
                timeout_seconds: None,
            },
        )
        .await?;
        let release = PackReleaseRepository::create_or_get(
            &mut tx,
            CreatePackReleaseInput {
                pack: pack.id,
                pack_ref: pack.r#ref.clone(),
                version: pack.version.clone(),
                digest: "1".repeat(64),
                object_key: "packs/blobs/log-binding.tar.gz".into(),
                provider_version: "e:fixture".into(),
                content_path: "/packs/.releases/log_binding".into(),
                archive_size: 1,
                manifest: serde_json::json!({}),
            },
        )
        .await?;
        PackReleaseRepository::activate_projected(
            &mut tx,
            pack.id,
            release.id,
            &PackProjectionIds {
                actions: vec![action.id],
                ..Default::default()
            },
        )
        .await?;
        let snapshot =
            ExecutableSnapshotRepository::resolve_for_action(&mut *tx, action.id).await?;
        let binding = SchemaContractRepository::materialize_action(&mut tx, &snapshot).await?;
        let execution = ExecutionRepository::create_pinned(
            &mut *tx,
            CreateExecutionInput {
                action: Some(action.id),
                action_ref: action.r#ref.clone(),
                executor: Some(owner.id),
                permission_set_refs: selected_refs,
                status: ExecutionStatus::Requested,
                ..Default::default()
            },
            &snapshot,
        )
        .await?;
        SchemaContractRepository::attach(&mut tx, BindingOwner::Execution, execution.id, &binding)
            .await?;
        Delegated::select(&mut tx, execution.id, None).await?;
        ExecutionRepository::initialize_config_with_conn(
            &mut tx,
            execution.id,
            None,
            &snapshot,
            Some(serde_json::json!({})),
            &[],
        )
        .await?;
        let mut workers = Vec::new();
        for name in ["log-assigned", "log-foreign"] {
            workers.push(
                WorkerRepository::create(
                    &mut *tx,
                    CreateWorkerInput {
                        name: name.into(),
                        worker_type: WorkerType::Local,
                        runtime: None,
                        host: None,
                        port: None,
                        status: Some(WorkerStatus::Active),
                        capabilities: None,
                        meta: None,
                    },
                )
                .await?
                .id,
            );
        }
        ExecutionRepository::update(
            &mut *tx,
            execution.id,
            UpdateExecutionInput {
                worker: Some(workers[0]),
                status: Some(ExecutionStatus::Scheduled),
                ..Default::default()
            },
        )
        .await?;
        Delegated::start(&mut tx, execution.id, workers[0]).await?;
        ExecutionRepository::update(
            &mut *tx,
            execution.id,
            UpdateExecutionInput {
                status: Some(ExecutionStatus::Running),
                ..Default::default()
            },
        )
        .await?;
        tx.commit().await?;
        Ok((owner.id, execution.id, workers[0], workers[1], action.r#ref))
    }

    #[tokio::test]
    async fn split_route_releases_database_during_get_and_rechecks_authority() {
        split_route_case(false, 0).await;
    }

    #[tokio::test]
    async fn split_route_revoked_source_during_get_cannot_publish() {
        split_route_case(true, 0).await;
    }

    #[tokio::test]
    async fn split_route_encrypted_success() {
        split_route_case(false, 1).await;
    }

    #[tokio::test]
    async fn split_route_authenticated_incomplete_manifest_cannot_publish() {
        split_route_case(false, 2).await;
    }

    #[tokio::test]
    async fn split_route_spooled_delivery_survives_terminal_and_closes_general_authority() {
        split_route_case(false, 3).await;
    }
    #[tokio::test]
    async fn split_route_spooled_delivery_revoked_during_get_cannot_publish() {
        split_route_case(true, 3).await;
    }
    #[tokio::test]
    async fn split_route_spooled_deadline_during_get_cannot_publish() {
        split_route_case(false, 4).await;
    }
    #[tokio::test]
    async fn split_route_spooled_aggregate_digest_mismatch_cannot_publish() {
        split_route_case(false, 5).await;
    }
    #[tokio::test]
    async fn split_route_spooled_covering_direct_grant_revocation_is_sticky() {
        split_route_case(true, 6).await;
    }
    #[tokio::test]
    async fn split_route_spooled_covering_role_grant_revocation_is_sticky() {
        split_route_case(true, 7).await;
    }
    async fn split_route_case(revoke_during_get: bool, mode: u8) {
        let encrypted = mode > 0;
        use attune_common::repositories::delegated_execution::DelegatedExecutionRepository as Delegated;
        let mut config = Config::load_from_file(&format!(
            "{}/../../config.test.yaml",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        config.security.encryption_key = Some("0123456789abcdef0123456789abcdef".into());
        config.database.max_connections = 1;
        config.database.min_connections = 0;
        let database = TestDatabase::create(&config.database)
            .await
            .unwrap()
            .with_cleanup_on_drop();
        let directory = tempfile::tempdir().unwrap();
        config.artifacts_dir = directory
            .path()
            .join("staging")
            .to_string_lossy()
            .into_owned();
        config.storage = BlobStorageConfig::Filesystem {
            root: directory.path().join("objects"),
        };
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let store = Arc::new(DirectUploadTestStore {
            missing_pinned_version: std::sync::atomic::AtomicBool::new(false),
            reject_full_head: false,
            immutable_versions: false,
            inner: FilesystemBlobStore::new(directory.path().join("objects")).unwrap(),
            pause: Some((entered.clone(), release.clone())),
            https: std::sync::atomic::AtomicBool::new(true),
        });
        let mut state = AppState::new(database.pool().clone(), config);
        state.blob_store = store;
        let state = Arc::new(state);
        let (identity, execution, worker, _, action) = delegated_log_owner_with_permissions(
            &state.db,
            (mode >= 6).then_some(mode == 7),
            false,
        )
        .await
        .unwrap();
        let artifact = ArtifactRepository::create(
            &state.db,
            CreateArtifactInput {
                r#ref: format!("{action}.stdout.log"),
                scope: OwnerType::Action,
                owner: action,
                r#type: ArtifactType::FileText,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::RuntimeLog,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 1,
                name: None,
                description: None,
                content_type: None,
                data: None,
            },
        )
        .await
        .unwrap();
        let version = ArtifactVersionRepository::create_log_pending(
            &state.db,
            artifact.id,
            &artifact.r#ref,
            LogStreamBackend::ObjectSegments,
            "text/plain".into(),
            Some(execution),
            encrypted.then(||serde_json::json!({"log_encoding":attune_common::runtime_read_log::ENCODING,"stream":"stdout"})),
            Some("worker".into()),
        )
        .await
        .unwrap();
        let _stream = LogStreamRepository::create_with_backend(
            &state.db,
            version.id,
            LogStreamBackend::ObjectSegments,
            1024,
            500,
        )
        .await
        .unwrap();
        attune_common::auth::install_crypto_provider();
        let jwt = attune_common::auth::jwt::JwtConfig {
            secret: state.config.security.jwt_secret.clone().unwrap(),
            access_token_expiration: 3600,
            refresh_token_expiration: 86400,
        };
        let credential = |ttl| {
            let token = attune_common::auth::jwt::generate_worker_token(
                identity,
                &worker.to_string(),
                &jwt,
                Some(ttl),
            )
            .unwrap();
            AuthenticatedUser {
                claims: attune_common::auth::jwt::validate_token(&token, &jwt).unwrap(),
            }
        };
        let mut user = credential(60);

        let mut headers = HeaderMap::new();
        let body = if encrypted {
            let key = state.config.security.encryption_key.as_deref().unwrap();
            let frame = attune_common::runtime_read_log::encode(
                key,
                execution,
                version.id,
                0,
                b"accepted bytes",
            )
            .unwrap();
            let mut totals = attune_common::runtime_log_completion::FrameTotals::default();
            totals.record(&frame, 14).unwrap();
            let mut manifest = totals.manifest(execution, version.id).unwrap();
            if mode == 2 {
                manifest.frame_count += 1;
            }
            headers.insert(
                "x-attune-log-final-manifest",
                manifest.authenticate(key).unwrap().parse().unwrap(),
            );
            frame
        } else {
            b"accepted bytes".to_vec()
        };
        if mode >= 3 {
            use attune_common::repositories::log_delivery::{
                DeliverySegment, LogDeliveryRepository as Delivery, PrepareLogDelivery,
            };
            let instance = uuid::Uuid::new_v4();
            let mut tx = state.db.begin().await.unwrap();
            sqlx::query("UPDATE worker SET capabilities=jsonb_build_object('log_delivery_instance',$2::text) WHERE id=$1").bind(worker).bind(instance.to_string()).execute(&mut *tx).await.unwrap();
            let stream =
                LogStreamRepository::find_by_artifact_version_with_conn(&mut tx, version.id)
                    .await
                    .unwrap()
                    .unwrap();
            let digest = hex_digest(&Sha256::digest(&body).into());
            let intent = Delivery::prepare(
                &mut tx,
                PrepareLogDelivery {
                    execution,
                    version: version.id,
                    stream: stream.id,
                    worker,
                    instance,
                    custody: uuid::Uuid::new_v4(),
                    segments: vec![DeliverySegment {
                        sequence: 0,
                        size_bytes: body.len() as i64,
                        sha256: digest.clone(),
                    }],
                    total_bytes: body.len() as i64,
                    sha256: if mode == 5 { "0".repeat(64) } else { digest },
                    truncated: false,
                    authenticated_manifest: headers
                        .get("x-attune-log-final-manifest")
                        .map(|h| h.to_str().unwrap().to_owned()),
                    finalize_by: Utc::now() + Duration::seconds(if mode == 4 { 15 } else { 60 }),
                },
            )
            .await
            .unwrap();
            assert!(
                Delivery::require(&mut tx, version.id, worker, instance)
                    .await
                    .is_err(),
                "prepared custody must not acquire post-completion delivery authority"
            );
            Delegated::close(&mut tx, execution).await.unwrap();
            use attune_common::repositories::Update;
            ExecutionRepository::update(
                &mut *tx,
                execution,
                attune_common::repositories::execution::UpdateExecutionInput {
                    status: Some(attune_common::models::ExecutionStatus::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            assert!(
                !ArtifactVersionRepository::log_finalization_incomplete(&state.db, version.id)
                    .await
                    .unwrap()
                    .unwrap()
            );
            let mut tx = state.db.begin().await.unwrap();
            assert!(
                Delegated::require_completion(&mut tx, execution, worker)
                    .await
                    .is_err(),
                "completion must close general worker/action authority"
            );
            tx.rollback().await.unwrap();
            if mode == 3 && !revoke_during_get {
                // Delivery may span remote I/O. Its incarnation fence must allow
                // heartbeat writes while still excluding instance replacement.
                let search_path: String = sqlx::query_scalar("SHOW search_path")
                    .fetch_one(&state.db)
                    .await
                    .unwrap();
                let mut heartbeat =
                    <sqlx::PgConnection as sqlx::Connection>::connect(database.database_url())
                        .await
                        .unwrap();
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(&search_path)
                    .execute(&mut heartbeat)
                    .await
                    .unwrap();
                let mut held = state.db.begin().await.unwrap();
                Delivery::require(&mut held, version.id, worker, instance)
                    .await
                    .unwrap();
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    sqlx::query("UPDATE worker SET last_heartbeat=clock_timestamp() WHERE id=$1")
                        .bind(worker)
                        .execute(&mut heartbeat),
                )
                .await
                .expect("delivery must not block heartbeats")
                .unwrap();
                let rotating_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut heartbeat)
                    .await
                    .unwrap();
                let rotation = tokio::spawn(async move {
                    sqlx::query("UPDATE worker SET capabilities=jsonb_set(capabilities,'{log_delivery_instance}',to_jsonb($2::text)) WHERE id=$1")
                        .bind(worker).bind(uuid::Uuid::new_v4().to_string())
                        .execute(&mut heartbeat).await.unwrap();
                    sqlx::Connection::close(heartbeat).await.unwrap();
                });
                let mut monitor =
                    <sqlx::PgConnection as sqlx::Connection>::connect(database.database_url())
                        .await
                        .unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    loop {
                        let blocked: bool =
                            sqlx::query_scalar("SELECT cardinality(pg_blocking_pids($1))>0")
                                .bind(rotating_pid)
                                .fetch_one(&mut monitor)
                                .await
                                .unwrap();
                        if blocked {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("instance replacement must wait for in-flight delivery");
                held.commit().await.unwrap();
                rotation.await.unwrap();
                sqlx::Connection::close(monitor).await.unwrap();
                let mut tx = state.db.begin().await.unwrap();
                assert!(
                    Delivery::require(&mut tx, version.id, worker, instance)
                        .await
                        .is_err(),
                    "replaced instance must lose delivery authority"
                );
                tx.rollback().await.unwrap();
                // Restore this test fixture's incarnation for the route checks.
                sqlx::query("UPDATE worker SET capabilities=jsonb_set(capabilities,'{log_delivery_instance}',to_jsonb($2::text)) WHERE id=$1")
                    .bind(worker).bind(instance.to_string()).execute(&state.db).await.unwrap();
            }
            let token = attune_common::log_delivery::mint(&intent, &jwt).unwrap();
            user = AuthenticatedUser {
                claims: attune_common::auth::jwt::validate_token(&token, &jwt).unwrap(),
            };
            use tower::ServiceExt;
            let denied_generic = routes()
                .with_state(state.clone())
                .oneshot(
                    axum::http::Request::builder()
                        .method("PUT")
                        .uri("/internal/files/scope-probe")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                denied_generic.status(),
                StatusCode::FORBIDDEN,
                "custody must not authorize generic file mutation"
            );
            let mut altered = body.clone();
            altered[0] ^= 1;
            assert_status_error(
                commit_log_segment(
                    State(state.clone()),
                    RequireAuth(user.clone()),
                    Path((version.id, 0)),
                    Body::from(altered),
                )
                .await,
                StatusCode::FORBIDDEN,
            );
        }
        commit_log_segment(
            State(state.clone()),
            RequireAuth(user.clone()),
            Path((version.id, 0)),
            Body::from(body.clone()),
        )
        .await
        .unwrap();
        let before_prepare: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&state.db)
            .await
            .unwrap();
        let task = tokio::spawn({
            let state = state.clone();
            let user = user.clone();
            let headers = headers.clone();
            async move {
                seal_log_stream(
                    State(state),
                    RequireAuth(user),
                    Path(version.id),
                    Query(SealLogQuery { truncated: false }),
                    headers.clone(),
                )
                .await
                .map(|r| r.into_response().status())
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("actual route must enter GET");
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let _:i64=sqlx::query_scalar("SELECT 1::bigint").fetch_one(&state.db).await.unwrap();
            let mut tx=state.db.begin().await.unwrap();
            attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_capture(&mut tx).await.unwrap();
            tx.rollback().await.unwrap();
            let mut tx=state.db.begin().await.unwrap();
            attune_common::repositories::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(&mut tx).await.unwrap();
            tx.rollback().await.unwrap();
        }).await.expect("size-one pool query and both graph modes must finish while GET is paused");
        let after_prepare: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(
            before_prepare, after_prepare,
            "prepare must return its clean session"
        );
        assert_status_error(
            seal_log_stream(
                State(state.clone()),
                RequireAuth(user.clone()),
                Path(version.id),
                Query(SealLogQuery { truncated: true }),
                headers.clone(),
            )
            .await,
            if mode >= 3 {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::CONFLICT
            },
        );
        if revoke_during_get {
            let mut tx = state.db.begin().await.unwrap();
            if mode >= 6 {
                let grants: serde_json::Value = sqlx::query_scalar(
                    "SELECT grants FROM permission_set WHERE ref='log_binding.covering'",
                )
                .fetch_one(&mut *tx)
                .await
                .unwrap();
                sqlx::query(
                    "UPDATE permission_set SET grants='[]'::jsonb WHERE ref='log_binding.covering'",
                )
                .execute(&mut *tx)
                .await
                .unwrap();
                sqlx::query("UPDATE permission_set SET grants=$1 WHERE ref='log_binding.covering'")
                    .bind(grants)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                // Current covering authority is valid again, but a previous
                // revocation must permanently cancel this exact handoff.
                Delegated::validate(&mut tx, execution).await.unwrap();
            } else if mode >= 3 {
                sqlx::query("UPDATE identity SET frozen=TRUE WHERE id=$1")
                    .bind(identity)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::query("UPDATE identity SET frozen=FALSE WHERE id=$1")
                    .bind(identity)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            } else {
                Delegated::close(&mut tx, execution).await.unwrap();
            }
            tx.commit().await.unwrap();
            if mode >= 6 {
                use attune_common::repositories::log_delivery::LogDeliveryRepository as Delivery;
                let mut tx = state.db.begin().await.unwrap();
                let intent = Delivery::find(&mut *tx, version.id).await.unwrap().unwrap();
                assert_eq!(intent.state, "revoked");
                assert!(
                    Delivery::claim(
                        &mut tx,
                        version.id,
                        worker,
                        intent.delivery_instance,
                        intent.custody
                    )
                    .await
                    .is_err(),
                    "restored grants must not revive restart custody"
                );
                tx.rollback().await.unwrap();
                assert_status_error(
                    commit_log_segment(
                        State(state.clone()),
                        RequireAuth(user.clone()),
                        Path((version.id, 0)),
                        Body::from(body.clone()),
                    )
                    .await,
                    StatusCode::FORBIDDEN,
                );
            }
        }
        if mode == 4 {
            tokio::time::timeout(std::time::Duration::from_secs(20),async{
                loop {
                    let expired:bool=sqlx::query_scalar("SELECT finalize_by<=clock_timestamp() FROM log_delivery_intent WHERE artifact_version=$1").bind(version.id).fetch_one(&state.db).await.unwrap();
                    if expired{break;}tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }).await.expect("real delivery deadline must expire while verifier is paused");
            assert!(
                ArtifactVersionRepository::log_finalization_incomplete(&state.db, version.id)
                    .await
                    .unwrap()
                    .unwrap()
            );
        }
        let before_finish: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(
            after_prepare, before_finish,
            "acknowledged conflict rollback must preserve reuse"
        );
        release.notify_one();
        let result = task.await.unwrap();
        if revoke_during_get || mode == 2 || mode == 4 || mode == 5 {
            assert!(result.is_err());
            let current = ArtifactVersionRepository::find_by_id(&state.db, version.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.body_state, Some(ArtifactBodyState::Pending));
            drop(state);
            database.cleanup().await.unwrap();
            return;
        }
        assert_eq!(result.unwrap(), StatusCode::OK);
        let after_finish: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(
            before_finish, after_finish,
            "finish must return its clean session"
        );
        release.notify_one();
        let mut refreshed = user.clone();
        refreshed.claims.exp += 60;
        assert_eq!(
            seal_log_stream(
                State(state.clone()),
                RequireAuth(refreshed),
                Path(version.id),
                Query(SealLogQuery { truncated: false }),
                headers.clone()
            )
            .await
            .unwrap()
            .into_response()
            .status(),
            StatusCode::OK
        );
        assert!(
            futures::FutureExt::now_or_never(entered.notified()).is_none(),
            "published retry must not GET"
        );
        let after_retry: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(
            after_finish, after_retry,
            "published retry must reuse its session"
        );
        // A published retry must authenticate current authority, not historical JSON.
        let mut tx = state.db.begin().await.unwrap();
        if mode >= 3 {
            sqlx::query("UPDATE identity SET frozen=TRUE WHERE id=$1")
                .bind(identity)
                .execute(&mut *tx)
                .await
                .unwrap();
        } else {
            Delegated::close(&mut tx, execution).await.unwrap();
        }
        tx.commit().await.unwrap();
        assert!(seal_log_stream(
            State(state.clone()),
            RequireAuth(user),
            Path(version.id),
            Query(SealLogQuery { truncated: false }),
            headers.clone()
        )
        .await
        .is_err());
        drop(state);
        database.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn staged_log_source_fresh_transactions_and_revocation() {
        use attune_common::repositories::delegated_execution::DelegatedExecutionRepository as Delegated;
        let mut config = Config::load_from_file(&format!(
            "{}/../../config.test.yaml",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let database = TestDatabase::create(&config.database)
            .await
            .unwrap()
            .with_cleanup_on_drop();
        let directory = tempfile::tempdir().unwrap();
        config.artifacts_dir = directory
            .path()
            .join("staging")
            .to_string_lossy()
            .into_owned();
        config.storage = BlobStorageConfig::Filesystem {
            root: directory.path().join("objects"),
        };
        let state = AppState::new(database.pool().clone(), config);
        let (identity, execution, worker, _, action) =
            delegated_log_owner(&state.db).await.unwrap();
        let artifact = ArtifactRepository::create(
            &state.db,
            CreateArtifactInput {
                r#ref: format!("{action}.stdout.log"),
                scope: OwnerType::Action,
                owner: action,
                r#type: ArtifactType::FileText,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::RuntimeLog,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 1,
                name: None,
                description: None,
                content_type: None,
                data: None,
            },
        )
        .await
        .unwrap();
        let version = ArtifactVersionRepository::create_log_pending(
            &state.db,
            artifact.id,
            &artifact.r#ref,
            LogStreamBackend::ObjectSegments,
            "text/plain".into(),
            Some(execution),
            None,
            Some("worker".into()),
        )
        .await
        .unwrap();
        let stream = LogStreamRepository::create_with_backend(
            &state.db,
            version.id,
            LogStreamBackend::ObjectSegments,
            1024,
            500,
        )
        .await
        .unwrap();
        attune_common::auth::install_crypto_provider();
        let jwt = attune_common::auth::jwt::JwtConfig {
            secret: state.config.security.jwt_secret.clone().unwrap(),
            access_token_expiration: 3600,
            refresh_token_expiration: 86400,
        };
        let credential = |ttl| {
            let token = attune_common::auth::jwt::generate_worker_token(
                identity,
                &worker.to_string(),
                &jwt,
                Some(ttl),
            )
            .unwrap();
            AuthenticatedUser {
                claims: attune_common::auth::jwt::validate_token(&token, &jwt).unwrap(),
            }
        };
        let user = credential(60);
        let tx = state.db.begin().await.unwrap();
        let mut source = log_source::acquire(&state, tx, &user, &version)
            .await
            .unwrap();
        source.authorize_target(&user, &version).await.unwrap();
        let historical = source
            .bind(&state, &user, &version, &stream, &HeaderMap::new(), None)
            .await
            .unwrap();
        source.commit().await.unwrap();
        let encoded = serde_json::to_value(&historical).unwrap();
        assert!(!encoded.to_string().contains("credential_deadline"));
        let historical = serde_json::from_value(encoded).unwrap();
        // A fresh credential for the same producer preserves the historical identity.
        let renewed = credential(120);
        assert!(renewed.claims.exp > user.claims.exp);
        let tx = state.db.begin().await.unwrap();
        let mut source = log_source::acquire(&state, tx, &renewed, &version)
            .await
            .unwrap();
        source.authorize_target(&renewed, &version).await.unwrap();
        assert_eq!(
            source
                .bind(
                    &state,
                    &renewed,
                    &version,
                    &stream,
                    &HeaderMap::new(),
                    Some(&historical)
                )
                .await
                .unwrap(),
            historical
        );
        let mut changed = serde_json::to_value(&historical).unwrap();
        changed["producer"]["binding"]["attempt"] = serde_json::json!(uuid::Uuid::new_v4());
        let changed = serde_json::from_value(changed).unwrap();
        assert_eq!(
            source
                .bind(
                    &state,
                    &renewed,
                    &version,
                    &stream,
                    &HeaderMap::new(),
                    Some(&changed)
                )
                .await
                .unwrap_err()
                .0,
            StatusCode::CONFLICT
        );
        source.commit().await.unwrap();
        let mut expired = credential(60);
        expired.claims.exp = 0;
        let tx = state.db.begin().await.unwrap();
        assert!(log_source::acquire(&state, tx, &expired, &version)
            .await
            .is_err());
        sqlx::query("UPDATE identity SET frozen=TRUE WHERE id=$1")
            .bind(identity)
            .execute(&state.db)
            .await
            .unwrap();
        let tx = state.db.begin().await.unwrap();
        assert!(log_source::acquire(&state, tx, &renewed, &version)
            .await
            .is_err());
        sqlx::query("UPDATE identity SET frozen=FALSE WHERE id=$1")
            .bind(identity)
            .execute(&state.db)
            .await
            .unwrap();
        // No source locks survive commit: an independent writer locks the attempt now.
        let mut writer = state.db.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout='1s'")
            .execute(&mut *writer)
            .await
            .unwrap();
        sqlx::query("SELECT execution FROM delegated_execution_attempt WHERE execution=$1 FOR UPDATE NOWAIT").bind(execution).execute(&mut *writer).await.unwrap();
        Delegated::close(&mut writer, execution).await.unwrap();
        writer.commit().await.unwrap();
        let tx = state.db.begin().await.unwrap();
        assert!(log_source::acquire(&state, tx, &renewed, &version)
            .await
            .is_err());
        // Closed authority is never resurrected by the historical binding.
        database.cleanup().await.unwrap();
    }

    #[tokio::test]
    async fn shared_log_seal_stats_hashes_and_reads_the_authoritative_file() {
        let config_path = format!("{}/../../config.test.yaml", env!("CARGO_MANIFEST_DIR"));
        let mut config = Config::load_from_file(&config_path).expect("test config");
        let database = TestDatabase::create(&config.database)
            .await
            .expect("test database")
            .with_cleanup_on_drop();
        config.database.url = database.database_url().to_string();
        config.database.schema = Some(database.schema().to_string());
        let directory = tempfile::tempdir().expect("temporary storage");
        config.artifacts_dir = directory
            .path()
            .join("artifacts")
            .to_string_lossy()
            .into_owned();
        config.storage = BlobStorageConfig::Filesystem {
            root: directory.path().join("objects"),
        };
        let state = Arc::new(AppState::new(database.pool().clone(), config));
        let (worker_identity, execution, assigned_worker, foreign_worker, action_ref) =
            delegated_log_owner_with_permissions(&state.db, None, true)
                .await
                .expect("delegated log owner");
        attune_common::auth::install_crypto_provider();
        let scoped_worker = |worker: i64| {
            use attune_common::auth::jwt::{generate_worker_token, validate_token, JwtConfig};
            let config = JwtConfig {
                secret: state.config.security.jwt_secret.clone().unwrap(),
                access_token_expiration: 3600,
                refresh_token_expiration: 86400,
            };
            let token =
                generate_worker_token(worker_identity, &worker.to_string(), &config, Some(60))
                    .expect("worker credential");
            AuthenticatedUser {
                claims: validate_token(&token, &config).expect("validated worker credential"),
            }
        };
        let artifact = ArtifactRepository::create(
            &state.db,
            CreateArtifactInput {
                r#ref: format!("{action_ref}.stdout.log"),
                scope: OwnerType::Action,
                owner: action_ref.clone(),
                r#type: ArtifactType::FileText,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::RuntimeLog,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 1,
                name: None,
                description: None,
                content_type: Some("text/plain".to_string()),
                data: None,
            },
        )
        .await
        .expect("artifact");
        let version = ArtifactVersionRepository::create_log_pending(
            &state.db,
            artifact.id,
            &artifact.r#ref,
            LogStreamBackend::SharedFile,
            "text/plain".to_string(),
            Some(execution),
            None,
            Some("worker".to_string()),
        )
        .await
        .expect("pending log");
        let stream = LogStreamRepository::create_with_backend(
            &state.db,
            version.id,
            LogStreamBackend::SharedFile,
            1024,
            500,
        )
        .await
        .expect("stream");
        let file_path = version.file_path.as_deref().expect("file path");
        VolumeTransport::new(&state.config.artifacts_dir)
            .write_file(file_path, b"0123456789", Some("text/plain"))
            .await
            .expect("shared log file");
        assert_eq!(
            resolve_shared_file_log_snapshot(&state, &stream)
                .await
                .unwrap()
                .size,
            10
        );
        assert!(!stream.sealed);

        for denied in [user(TokenType::Worker, None), scoped_worker(foreign_worker)] {
            assert_status_error(
                seal_log_stream(
                    State(state.clone()),
                    RequireAuth(denied),
                    Path(version.id),
                    Query(SealLogQuery { truncated: true }),
                    HeaderMap::new(),
                )
                .await,
                StatusCode::FORBIDDEN,
            );
        }
        assert!(
            !LogStreamRepository::find_by_artifact_version(&state.db, version.id)
                .await
                .unwrap()
                .unwrap()
                .sealed
        );

        let response = seal_log_stream(
            State(state.clone()),
            RequireAuth(scoped_worker(assigned_worker)),
            Path(version.id),
            Query(SealLogQuery { truncated: true }),
            HeaderMap::new(),
        )
        .await
        .expect("seal")
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let sealed = LogStreamRepository::find_by_artifact_version(&state.db, version.id)
            .await
            .unwrap()
            .unwrap();
        let ready = ArtifactVersionRepository::find_by_id(&state.db, version.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sealed.total_bytes, 10);
        assert!(sealed.truncated);
        assert_eq!(ready.size_bytes, Some(10));
        assert_eq!(
            ready.sha256.as_deref(),
            Some(hex_digest(&sha256(b"0123456789")).as_str())
        );
        assert!(ready.object_key.is_none());
        assert!(LogStreamRepository::segments(&state.db, stream.id)
            .await
            .unwrap()
            .is_empty());

        let mut reader = stream_log_stream(&state, stream.id, Some(ByteRange::new(3, 7).unwrap()))
            .await
            .expect("range reader");
        let mut bytes = Vec::new();
        while let Some(chunk) = futures::StreamExt::next(&mut reader).await {
            bytes.extend_from_slice(&chunk.expect("chunk"));
        }
        assert_eq!(bytes, b"3456");
        let bytes = b"0123456789";
        let digest = sha256(bytes);
        let object = ArtifactVersionRepository::create_file_backed(
            &state.db,
            artifact.id,
            &artifact.r#ref,
            "text/plain".to_string(),
            Some(execution),
            None,
            Some("worker".to_string()),
        )
        .await
        .expect("object version");
        let key = ObjectKey::new(object.object_key.as_deref().unwrap()).unwrap();
        let stored = state
            .blob_store
            .put(
                &key,
                body_from_bytes(axum::body::Bytes::from_static(bytes)),
                digest,
            )
            .await
            .expect("write object output");
        let mut tx = state.db.begin().await.unwrap();
        assert!(ArtifactVersionRepository::mark_body_ready_in_transaction(
            &mut tx,
            object.id,
            stored.provider_version.as_stored(),
            bytes.len() as i64,
            &hex_digest(&digest),
        )
        .await
        .unwrap()
        .is_some());
        assert!(
            ArtifactVersionRepository::mark_log_ready(&mut *tx, object.id)
                .await
                .unwrap()
                .is_some()
        );
        tx.commit().await.unwrap();

        use attune_common::auth::jwt::{generate_delegated_execution_token, validate_token};
        let attempt =
            attune_common::repositories::delegated_execution::DelegatedExecutionRepository::current_attempt(
                &mut state.db.acquire().await.unwrap(),
                execution,
            )
            .await
            .unwrap();
        let token = generate_delegated_execution_token(
            worker_identity,
            execution,
            &action_ref,
            &state.jwt_config,
            120,
            &["standard".into()],
            std::slice::from_ref(&action_ref),
            attempt,
        )
        .unwrap();
        let reader = AuthenticatedUser {
            claims: validate_token(&token, &state.jwt_config).unwrap(),
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=10-".parse().unwrap());
        for path in [file_path, object.file_path.as_deref().unwrap()] {
            let response = Box::pin(download_file(
                State(state.clone()),
                RequireAuth(reader.clone()),
                Path(path.to_owned()),
                headers.clone(),
            ))
            .await
            .expect("read log with current authority");
            assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
            assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes */10");

            let mut expired = reader.clone();
            expired.claims.exp = Utc::now().timestamp() - 1;
            let response = Box::pin(download_file(
                State(state.clone()),
                RequireAuth(expired),
                Path(path.to_owned()),
                headers.clone(),
            ))
            .await
            .expect_err("expired authority must not disclose range size")
            .into_response();
            assert!(!response.headers().contains_key(header::CONTENT_RANGE));
        }

        let unsatisfiable = || range_not_satisfiable(10, "Range starts after EOF");
        let allowed = crate::routes::artifacts::guard_selected_artifact_download(
            &state,
            &reader,
            &artifact,
            &ready,
            unsatisfiable(),
        )
        .await
        .unwrap();
        assert_eq!(allowed.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(allowed.headers()[header::CONTENT_RANGE], "bytes */10");
        let mut expired = reader.clone();
        expired.claims.exp = Utc::now().timestamp() - 1;
        let denied = crate::routes::artifacts::guard_selected_artifact_download(
            &state,
            &expired,
            &artifact,
            &ready,
            unsatisfiable(),
        )
        .await
        .unwrap_err();
        assert_eq!(denied.status_code(), StatusCode::NOT_FOUND);
        let mut tx = state.db.begin().await.unwrap();
        attune_common::repositories::delegated_execution::DelegatedExecutionRepository::close(
            &mut tx, execution,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_status_error(
            seal_log_stream(
                State(state.clone()),
                RequireAuth(scoped_worker(assigned_worker)),
                Path(version.id),
                Query(SealLogQuery { truncated: true }),
                HeaderMap::new(),
            )
            .await,
            StatusCode::FORBIDDEN,
        );
        drop(reader);
        drop(state);
        database.cleanup().await.expect("owned database cleanup");
    }
}
