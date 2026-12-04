//! API-based artifact file transport.
//!
//! Transfers file content over HTTP to/from the API service's internal
//! file endpoints. Used by remote workers and sensors that do not share
//! a mounted volume with the API.

use async_trait::async_trait;
use futures::{StreamExt, TryStreamExt};
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio_util::io::{ReaderStream, StreamReader};
use tokio_util::sync::CancellationToken;

use super::{
    ArtifactFileTransport, BoxAsyncReader, DirectLogSegmentRequest, DirectUploadCompletionRequest,
    DirectUploadRequest, DirectUploadResponse, ValidatedRelativePath,
    DIRECT_UPLOAD_SETTLEMENT_EXPIRED, PROXY_UPLOAD_SETTLEMENT_EXPIRED,
};
use crate::auth::WorkerTokenProvider;
use crate::blob_store::{encode_digest, hash_body, hash_file, BlobStoreError};
use crate::error::{Error, Result};
use crate::sensor_file_delivery::{
    SensorFileDelivery, STAGED_RESERVATION_REMAINING_HEADER, STAGED_UPLOAD_HEADER,
    STAGED_UPLOAD_RECEIPT_REQUIRED, STAGED_UPLOAD_RENEW_INTERVAL, TOKEN_TTL,
};

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const STAGED_UPLOAD_RENEW_RETRY: Duration = Duration::from_secs(5);

fn retry_proxy_settlement(status: reqwest::StatusCode, body: Option<&str>) -> bool {
    status == reqwest::StatusCode::CONFLICT
        && body.is_none_or(|body| body == PROXY_UPLOAD_SETTLEMENT_EXPIRED)
}

#[derive(Debug, Clone)]
enum AuthTokenSource {
    Static(String),
    WorkerProvider(Arc<WorkerTokenProvider>),
    SensorFileDelivery(Arc<WorkerTokenProvider>, SensorFileDelivery),
}

impl AuthTokenSource {
    fn token(&self) -> Result<String> {
        match self {
            Self::Static(token) => Ok(token.clone()),
            Self::WorkerProvider(provider) => provider
                .token()
                .map_err(|e| Error::Internal(format!("Failed to get worker auth token: {e}"))),
            Self::SensorFileDelivery(provider, delivery) => provider.sensor_file_delivery(delivery),
        }
    }

    fn can_force_refresh(&self) -> bool {
        matches!(self, Self::WorkerProvider(_))
    }

    fn force_refresh(&self) -> Result<String> {
        match self {
            Self::WorkerProvider(provider) => provider
                .force_refresh()
                .map_err(|e| Error::Internal(format!("Failed to refresh worker auth token: {e}"))),
            _ => self.token(),
        }
    }
}

/// HTTP-based transport that calls internal file endpoints on the API.
#[derive(Debug, Clone)]
pub struct ApiTransport {
    base_url: String,
    auth_token_source: AuthTokenSource,
    artifacts_dir: String,
    client: Client,
    direct_client: Arc<OnceLock<std::result::Result<Client, String>>>,
    proxy_only_logs: bool,
    file_recovery: Option<(Client, Duration)>,
}

impl ApiTransport {
    /// Stage a local file for publication, including a bounded source lookup.
    pub async fn stage_local_file(
        &self,
        file_path: &str,
        content_type: Option<&str>,
    ) -> Result<Option<u64>> {
        let Some(source) = self.staged_local_source(file_path).await? else {
            return Ok(None);
        };
        self.send_open_staged_file(file_path, source, content_type)
            .await
            .map(Some)
    }

    /// Resume a staged delivery with this local file's exact fingerprint.
    /// Only a missing or expired receipt requires another PUT.
    pub async fn recover_staged_file(
        &self,
        file_path: &str,
        content_type: Option<&str>,
    ) -> Result<bool> {
        let Some(mut source) = self.staged_local_source(file_path).await? else {
            return Ok(false);
        };
        let (size, digest) = self.fingerprint_staged_file(&mut source).await?;
        let url = self.file_route_url("internal/artifacts/complete-staged", file_path)?;
        let digest_hex = encode_digest(&digest);
        let complete = || async {
            let response = send_file_completion(
                &self.client,
                &self.auth_token_source,
                |client, token| {
                    client
                        .post(&url)
                        .bearer_auth(token)
                        .header(STAGED_UPLOAD_HEADER, "1")
                        .header("x-attune-size", size)
                        .header("x-attune-sha256", &digest_hex)
                },
                "API staged completion request failed",
            )
            .await?;
            if response.status() == reqwest::StatusCode::CONFLICT {
                let body = response
                    .text()
                    .await
                    .map_err(|error| Error::Io(error.to_string()))?;
                if body == STAGED_UPLOAD_RECEIPT_REQUIRED {
                    return Ok(false);
                }
                return Err(Error::Io(format!("API staged completion conflict: {body}")));
            }
            if file_completion_size(response, file_path).await? != size {
                return Err(Error::Io("Completed staged artifact size changed".into()));
            }
            Ok(true)
        };
        if complete().await? {
            return Ok(true);
        }
        self.send_verified_staged_file(file_path, source, content_type, size, digest)
            .await?;
        if !complete().await? {
            return Err(Error::Io(
                "API did not acknowledge the staged upload receipt".into(),
            ));
        }
        Ok(true)
    }

    async fn staged_local_source(&self, file_path: &str) -> Result<Option<tokio::fs::File>> {
        let (_, idle_timeout) = self
            .file_recovery
            .as_ref()
            .ok_or_else(|| Error::Configuration("Staged transport is required".into()))?;
        tokio::time::timeout(
            *idle_timeout,
            super::path::open_staged_file(
                self.artifacts_dir.clone().into(),
                ValidatedRelativePath::new(file_path)?,
            ),
        )
        .await
        .map_err(|_| Error::Io("Staged file lookup exceeded its idle timeout".into()))?
    }

    /// Confirm a published staged file without resending its body. The manager
    /// may remove its local copy only after both byte checks succeed.
    pub async fn complete_ready_staged_file(
        &self,
        file_path: &str,
        size: u64,
        sha256: &str,
    ) -> Result<bool> {
        let Some(mut source) = self.staged_local_source(file_path).await? else {
            return Ok(false);
        };
        let (local_size, local_digest) = self.fingerprint_staged_file(&mut source).await?;
        if local_size != size || encode_digest(&local_digest) != sha256 {
            return Err(Error::Io(
                "Local staging does not match the published artifact".into(),
            ));
        }
        if self.complete_file(file_path).await? != Some(size) {
            return Err(Error::Io("Published artifact size changed".into()));
        }
        Ok(true)
    }

    async fn fingerprint_staged_file(
        &self,
        source: &mut tokio::fs::File,
    ) -> Result<(u64, [u8; 32])> {
        let (_, idle_timeout) = self.file_recovery.as_ref().expect("staged transport");
        let progress = tokio::sync::Notify::new();
        let hash = async {
            let body = ReaderStream::with_capacity(source, 64 * 1024)
                .map(|chunk| chunk.map_err(|error| BlobStoreError::Interrupted(error.to_string())));
            hash_body(body, || progress.notify_one())
                .await
                .map_err(|error| Error::Io(error.to_string()))
        };
        with_io_idle_timeout(hash, &progress, *idle_timeout).await
    }

    async fn send_open_staged_file(
        &self,
        file_path: &str,
        mut source: tokio::fs::File,
        content_type: Option<&str>,
    ) -> Result<u64> {
        let (size, digest) = self.fingerprint_staged_file(&mut source).await?;
        self.send_verified_staged_file(file_path, source, content_type, size, digest)
            .await?;
        Ok(size)
    }

    async fn send_verified_staged_file(
        &self,
        file_path: &str,
        mut source: tokio::fs::File,
        content_type: Option<&str>,
        size: u64,
        digest: [u8; 32],
    ) -> Result<()> {
        use tokio::io::AsyncSeekExt;

        let (_, idle_timeout) = self.file_recovery.as_ref().expect("staged transport");
        tokio::time::timeout(*idle_timeout, source.rewind())
            .await
            .map_err(|_| Error::io("Staged file rewind exceeded its idle timeout"))?
            .map_err(|error| Error::io(error.to_string()))?;
        let digest = &encode_digest(&digest);
        let url = &self.file_url(file_path)?;
        let content_type = content_type.unwrap_or("application/octet-stream");
        // A staged credential cannot refresh or replay a PUT in this call.
        // A later recovery attempt opens and verifies its own descriptor.
        let mut source = Some(source);
        self.send_proxy_upload(file_path, |token| {
            let file = source.take();
            async move {
                let file =
                    file.ok_or_else(|| Error::invalid_state("Staged file upload already started"))?;
                self.send_file(url, &token, file, size, digest, content_type)
                    .await
            }
        })
        .await
    }

    async fn seal_with_manifest(
        &self,
        artifact_version: i64,
        truncated: bool,
        manifest: Option<&str>,
    ) -> Result<()> {
        let url = self.log_seal_url(artifact_version, truncated);
        let response = send_with_auth_retry(
            &self.client,
            &self.auth_token_source,
            |client, token| {
                let request = client.post(&url).bearer_auth(token);
                if let Some(manifest) = manifest {
                    request.header("x-attune-log-final-manifest", manifest)
                } else {
                    request
                }
            },
            "API log seal request failed",
        )
        .await
        .map_err(|error| match error {
            Error::Io(message) => Error::retryable_transport(message),
            error => error,
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let message = format!(
                "API log seal failed for version {artifact_version}: HTTP {status} - {body}"
            );
            if is_transient_http_status(status) {
                return Err(Error::retryable_transport(message));
            }
            return Err(Error::Io(message));
        }
        Ok(())
    }
    pub fn new(api_url: &str, auth_token: &str, artifacts_dir: &str) -> Result<Self> {
        Self::new_static(
            api_url,
            AuthTokenSource::Static(auth_token.to_owned()),
            artifacts_dir,
            false,
        )
    }

    pub fn new_for_sensor(
        api_url: &str,
        auth_token: &str,
        artifacts_dir: &str,
        insecure_http_origin: Option<&str>,
    ) -> Result<Self> {
        crate::http_client::validate_sensor_api_url(api_url, insecure_http_origin)?;
        Self::new_static(
            api_url,
            AuthTokenSource::Static(auth_token.to_owned()),
            artifacts_dir,
            true,
        )
    }

    pub fn validate_staged_recovery_endpoint(
        api_url: &str,
        insecure_http_origin: Option<&str>,
    ) -> Result<()> {
        let url = crate::http_client::validate_sensor_api_url(api_url, insecure_http_origin)?;
        if url.scheme() != "https" && !crate::http_client::api_url_is_loopback(&url) {
            return Err(Error::configuration(
                "Staged sensor delivery requires HTTPS or a loopback API address",
            ));
        }
        Ok(())
    }

    /// Recovery streams through the API so it can continue past the direct
    /// upload grant's settlement window. Only the file PUT can outlive the
    /// usual HTTP deadline, and it must keep making progress.
    pub fn new_staged_recovery(
        api_url: &str,
        provider: Arc<WorkerTokenProvider>,
        delivery: SensorFileDelivery,
        artifacts_dir: &str,
        upload_idle_timeout: Duration,
        insecure_http_origin: Option<&str>,
    ) -> Result<Self> {
        Self::validate_staged_recovery_endpoint(api_url, insecure_http_origin)?;
        let mut transport = Self::new_static(
            api_url,
            AuthTokenSource::SensorFileDelivery(provider, delivery),
            artifacts_dir,
            true,
        )?;
        let upload_client = crate::http_client::build_sensor_api_http_client(api_url, || {
            Client::builder()
                .connect_timeout(DEFAULT_REQUEST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
        })
        .map_err(|error| {
            Error::configuration(format!("Failed to build recovery HTTP client: {error}"))
        })?;
        transport.file_recovery = Some((upload_client, upload_idle_timeout));
        Ok(transport)
    }

    fn new_static(
        api_url: &str,
        auth_token_source: AuthTokenSource,
        artifacts_dir: &str,
        sensor: bool,
    ) -> Result<Self> {
        let redirect = if sensor {
            reqwest::redirect::Policy::none
        } else {
            reqwest::redirect::Policy::default
        };
        let builder = || {
            Client::builder()
                .timeout(DEFAULT_REQUEST_TIMEOUT)
                .redirect(redirect())
        };
        let build_error =
            |error| Error::configuration(format!("Failed to build artifact HTTP client: {error}"));
        let client = if sensor {
            crate::http_client::build_sensor_api_http_client(api_url, builder)
        } else {
            crate::http_client::build_api_http_client(api_url, builder)
        }
        .map_err(build_error)?;
        Ok(Self {
            base_url: api_url.trim_end_matches('/').to_string(),
            auth_token_source,
            artifacts_dir: artifacts_dir.to_string(),
            client,
            direct_client: Arc::default(),
            proxy_only_logs: false,
            file_recovery: None,
        })
    }

    pub(crate) fn scoped(api_url: &str, client: Client, token: &str, local_dir: &str) -> Self {
        Self {
            base_url: api_url.to_owned(),
            auth_token_source: AuthTokenSource::Static(token.to_owned()),
            artifacts_dir: local_dir.to_owned(),
            client,
            direct_client: Arc::default(),
            proxy_only_logs: true,
            file_recovery: None,
        }
    }

    pub fn new_with_worker_token_provider(
        api_url: &str,
        token_provider: Arc<WorkerTokenProvider>,
        artifacts_dir: &str,
    ) -> Result<Self> {
        Self::new_static(
            api_url,
            AuthTokenSource::WorkerProvider(token_provider),
            artifacts_dir,
            false,
        )
    }

    fn direct_upload_request(
        &self,
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
    ) -> Result<reqwest::RequestBuilder> {
        let url = reqwest::Url::parse(url)
            .map_err(|_| Error::configuration("Invalid direct upload URL"))?;
        if url.scheme() != "https" {
            return Err(Error::configuration("Direct uploads require HTTPS"));
        }
        let client = self
            .direct_client
            .get_or_init(|| {
                crate::http_client::build_http_client(|| {
                    Client::builder()
                        .timeout(DEFAULT_REQUEST_TIMEOUT)
                        .https_only(true)
                        .redirect(reqwest::redirect::Policy::none())
                })
                .map_err(|error| format!("Failed to build direct upload client: {error}"))
            })
            .as_ref()
            .map_err(|error| Error::configuration(error.clone()))?;
        let mut request = client.put(url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        Ok(request)
    }

    /// Update the auth token (e.g., after token refresh).
    pub fn set_auth_token(&mut self, token: &str) {
        self.auth_token_source = AuthTokenSource::Static(token.to_string());
    }

    fn file_url(&self, file_path: &str) -> Result<String> {
        self.file_route_url("internal/files", file_path)
    }

    fn file_route_url(&self, route: &str, file_path: &str) -> Result<String> {
        let file_path = ValidatedRelativePath::new(file_path)?;
        let invalid_url = || Error::Validation("Invalid artifact API base URL".into());
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|_| invalid_url())?;
        url.path_segments_mut()
            .map_err(|_| invalid_url())?
            .pop_if_empty()
            .extend(["api", "v1"])
            .extend(route.split('/'));
        // The URL parser strips ASCII tabs and line breaks before encoding.
        // Escape those bytes and literal percent signs before setting the path.
        let file_path = file_path
            .as_str()
            .replace('%', "%25")
            .replace('\t', "%09")
            .replace('\n', "%0A")
            .replace('\r', "%0D");
        url.set_path(&format!("{}/{}", url.path(), file_path));
        Ok(url.into())
    }

    fn completion_url(&self, file_path: &str) -> Result<String> {
        self.file_route_url("internal/artifacts/complete", file_path)
    }

    fn direct_upload_url(&self, file_path: &str) -> Result<String> {
        self.file_route_url("internal/artifacts/direct-upload", file_path)
    }

    fn direct_upload_completion_url(&self, grant_token: uuid::Uuid) -> String {
        format!(
            "{}/api/v1/internal/artifact-upload-grants/{grant_token}/complete",
            self.base_url
        )
    }

    fn log_segment_url(&self, artifact_version: i64, sequence: i64) -> String {
        format!(
            "{}/api/v1/internal/logs/{artifact_version}/segments/{sequence}",
            self.base_url
        )
    }

    fn direct_log_segment_url(&self, artifact_version: i64, sequence: i64) -> String {
        format!(
            "{}/api/v1/internal/logs/{artifact_version}/segments/{sequence}/direct-upload",
            self.base_url
        )
    }

    fn direct_log_completion_url(&self, grant_token: uuid::Uuid) -> String {
        format!(
            "{}/api/v1/internal/log-upload-grants/{grant_token}/complete",
            self.base_url
        )
    }

    fn log_seal_url(&self, artifact_version: i64, truncated: bool) -> String {
        format!(
            "{}/api/v1/internal/logs/{artifact_version}/seal?truncated={truncated}",
            self.base_url
        )
    }

    async fn send_file(
        &self,
        url: &str,
        token: &str,
        file: tokio::fs::File,
        size: u64,
        sha256: &str,
        content_type: &str,
    ) -> Result<reqwest::Response> {
        let (client, idle_timeout) = self
            .file_recovery
            .as_ref()
            .map_or((&self.client, None), |(client, idle)| (client, Some(*idle)));
        let progress = idle_timeout.map(|idle| {
            (
                Arc::new(tokio::sync::Notify::new()),
                CancellationToken::new(),
                idle,
            )
        });
        let stream_progress = progress.clone();
        let request = async {
            let mut remaining = size;
            if let Some((progress, body_sent, _)) = &stream_progress {
                progress.notify_one();
                if size == 0 {
                    body_sent.cancel();
                }
            }
            let reader = ReaderStream::with_capacity(file, 64 * 1024).inspect(move |chunk| {
                if let (Some((progress, body_sent, _)), Ok(bytes)) = (&stream_progress, chunk) {
                    if !bytes.is_empty() {
                        progress.notify_one();
                        // HTTP can stop polling the stream at Content-Length
                        // without asking for an explicit EOF.
                        remaining = remaining.saturating_sub(bytes.len() as u64);
                        if remaining == 0 {
                            body_sent.cancel();
                        }
                    }
                }
            });
            let mut request = client
                .put(url)
                .bearer_auth(token)
                .header("Content-Type", content_type)
                .header(reqwest::header::CONTENT_LENGTH, size)
                .header("x-attune-sha256", sha256)
                .body(reqwest::Body::wrap_stream(reader));
            if self.file_recovery.is_some() {
                request = request.header(STAGED_UPLOAD_HEADER, "1");
            }
            request
                .send()
                .await
                .map_err(|error| Error::Io(format!("API streamed upload failed: {error}")))
        };
        match progress {
            Some((progress, body_sent, idle_timeout)) => {
                wait_for_staged_upload(request, &progress, &body_sent, idle_timeout).await
            }
            None => request.await,
        }
    }

    async fn send_direct_file(
        &self,
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        source_path: &Path,
    ) -> Result<reqwest::Response> {
        let file = tokio::fs::File::open(source_path).await.map_err(|error| {
            Error::Io(format!(
                "Failed to open local artifact '{}': {error}",
                source_path.display()
            ))
        })?;
        self.direct_upload_request(url, headers)?
            .body(reqwest::Body::wrap_stream(ReaderStream::with_capacity(
                file,
                64 * 1024,
            )))
            .send()
            .await
            .map_err(|_| Error::Io("Direct artifact upload request failed".to_string()))
    }

    async fn send_file_through_api(
        &self,
        file_path: &str,
        source_path: &Path,
        size: u64,
        digest: &str,
        content_type: &str,
    ) -> Result<()> {
        let url = self.file_url(file_path)?;
        let url = &url;
        self.send_proxy_upload(file_path, |token| async move {
            let file = tokio::fs::File::open(source_path).await.map_err(|error| {
                Error::Io(format!(
                    "Failed to open local artifact '{}': {error}",
                    source_path.display()
                ))
            })?;
            self.send_file(url, &token, file, size, digest, content_type)
                .await
        })
        .await
    }

    async fn send_proxy_upload<F>(
        &self,
        file_path: &str,
        mut send: impl FnMut(String) -> F + Send,
    ) -> Result<()>
    where
        F: std::future::Future<Output = Result<reqwest::Response>> + Send,
    {
        let mut retry_available = self.file_recovery.is_none();
        loop {
            // Minting rounds down to whole seconds. Until the API confirms its
            // reservation, use a conservative bound from the initial credential.
            let earliest_expiry = tokio::time::Instant::now() + TOKEN_TTL - Duration::from_secs(1);
            let token = self.auth_token_source.token()?;
            let upload = send(token);
            let mut response = if self.file_recovery.is_some() {
                tokio::select! {
                    biased;
                    response = upload => response?,
                    renewal = self.renew_staged_upload(file_path, earliest_expiry) => return renewal,
                }
            } else {
                upload.await?
            };
            if response.status() == reqwest::StatusCode::UNAUTHORIZED
                && self.auth_token_source.can_force_refresh()
            {
                let token = self.auth_token_source.force_refresh()?;
                response = send(token).await?;
            }
            let status = response.status();
            if status.is_success()
                && (self.file_recovery.is_none() || status == reqwest::StatusCode::ACCEPTED)
            {
                return Ok(());
            }
            let body = tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, response.text())
                .await
                .ok()
                .and_then(std::result::Result::ok);
            if retry_available
                && (status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                    || retry_proxy_settlement(status, body.as_deref()))
            {
                retry_available = false;
                continue;
            }
            let body = body.unwrap_or_default();
            return Err(Error::Io(format!(
                "API streamed upload failed for {file_path}: HTTP {status} - {body}"
            )));
        }
    }

    async fn renew_staged_upload(
        &self,
        file_path: &str,
        mut deadline: tokio::time::Instant,
    ) -> Result<()> {
        let url = self.file_route_url("internal/artifacts/renew-staged", file_path)?;
        let mut delay = STAGED_UPLOAD_RENEW_INTERVAL;
        loop {
            tokio::time::timeout_at(deadline, tokio::time::sleep(delay))
                .await
                .map_err(|_| Error::Io("Staged upload reservation expired".into()))?;
            let started = tokio::time::Instant::now();
            if started >= deadline {
                return Err(Error::Io("Staged upload reservation expired".into()));
            }
            let request = self
                .client
                .post(&url)
                .bearer_auth(self.auth_token_source.token()?)
                .send();
            let response = tokio::time::timeout_at(deadline, request)
                .await
                .map_err(|_| Error::Io("Staged upload reservation expired".into()))?;
            match response {
                Ok(response) if response.status() == reqwest::StatusCode::NO_CONTENT => {
                    if let Some(seconds) =
                        response.headers().get(STAGED_RESERVATION_REMAINING_HEADER)
                    {
                        let seconds = seconds
                            .to_str()
                            .ok()
                            .and_then(|value| value.parse::<u64>().ok())
                            .ok_or_else(|| {
                                Error::Io("Invalid staged upload reservation lifetime".into())
                            })?;
                        let renewed = started
                            .checked_add(Duration::from_secs(seconds))
                            .ok_or_else(|| {
                                Error::Io("Invalid staged upload reservation lifetime".into())
                            })?;
                        deadline = deadline.max(renewed);
                    }
                    delay = STAGED_UPLOAD_RENEW_INTERVAL;
                }
                Ok(response) if !is_transient_http_status(response.status()) => {
                    let status = response.status();
                    // The replacement PUT may still be buffered upstream.
                    // Keep its watchdog and deadline while the old grant settles.
                    if status == reqwest::StatusCode::CONFLICT {
                        let body = tokio::time::timeout_at(deadline, response.text())
                            .await
                            .map_err(|_| Error::Io("Staged upload reservation expired".into()))?;
                        if retry_proxy_settlement(status, body.as_deref().ok()) {
                            delay = STAGED_UPLOAD_RENEW_RETRY;
                            continue;
                        }
                    }
                    return Err(Error::Io(format!(
                        "Staged upload renewal failed with HTTP {status}"
                    )));
                }
                _ => delay = STAGED_UPLOAD_RENEW_RETRY,
            }
        }
    }

    /// Exact scoped log custody uses the proxy endpoint and its source fence.
    /// It never reserves a general direct artifact-upload credential.
    pub async fn send_log_segment_through_api(
        &self,
        artifact_version: i64,
        sequence: i64,
        content: &[u8],
    ) -> Result<()> {
        let url = self.log_segment_url(artifact_version, sequence);
        let request_error = format!(
            "API log segment request failed for version {artifact_version} sequence {sequence}"
        );
        let response = send_with_auth_retry(
            &self.client,
            &self.auth_token_source,
            |client, token| {
                client
                    .put(&url)
                    .bearer_auth(token)
                    .header("Content-Type", "application/octet-stream")
                    .body(content.to_vec())
            },
            &request_error,
        )
        .await
        .map_err(retryable_log_transport_error)?;
        check_log_segment_response(response, artifact_version, sequence).await
    }
}

async fn send_with_auth_retry<F>(
    client: &Client,
    auth_token_source: &AuthTokenSource,
    build_request: F,
    request_error_context: &str,
) -> Result<reqwest::Response>
where
    F: Fn(&Client, &str) -> reqwest::RequestBuilder,
{
    let token = auth_token_source.token()?;
    let mut response = build_request(client, &token)
        .send()
        .await
        .map_err(|e| Error::Io(format!("{request_error_context}: {e}")))?;

    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        && auth_token_source.can_force_refresh()
    {
        let refreshed_token = auth_token_source.force_refresh()?;
        response = build_request(client, &refreshed_token)
            .send()
            .await
            .map_err(|e| Error::Io(format!("{request_error_context}: {e}")))?;
    }

    Ok(response)
}

async fn send_file_completion<F>(
    client: &Client,
    auth: &AuthTokenSource,
    build_request: F,
    error_context: &str,
) -> Result<reqwest::Response>
where
    F: Fn(&Client, &str) -> reqwest::RequestBuilder,
{
    let staged = matches!(auth, AuthTokenSource::SensorFileDelivery(..));
    match send_with_auth_retry(client, auth, &build_request, error_context).await {
        Ok(response) if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE => {}
        Ok(response)
            if staged
                && matches!(
                    response.status(),
                    reqwest::StatusCode::INTERNAL_SERVER_ERROR
                        | reqwest::StatusCode::BAD_GATEWAY
                        | reqwest::StatusCode::GATEWAY_TIMEOUT
                ) => {}
        Err(Error::Io(_)) if staged => {}
        result => return result,
    }
    // Staged completion is idempotent even if the first attempt committed or
    // its storage check failed. Retry once without sending the file body again.
    send_with_auth_retry(client, auth, build_request, error_context).await
}

async fn file_completion_size(response: reqwest::Response, file_path: &str) -> Result<u64> {
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(Error::Io(format!(
            "API complete_file failed for {file_path}: HTTP {status} - {body}"
        )));
    }
    response
        .headers()
        .get("x-attune-size")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| {
            Error::Io(format!(
                "API complete_file returned no size for {file_path}"
            ))
        })
}

fn is_transient_http_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn retryable_log_transport_error(error: Error) -> Error {
    match error {
        Error::Io(message) => Error::retryable_transport(message),
        error => error,
    }
}

async fn check_log_segment_response(
    response: reqwest::Response,
    artifact_version: i64,
    sequence: i64,
) -> Result<()> {
    if response.status().is_success() {
        return Ok(());
    }
    let status = response.status();
    let body = response.text().await;
    let message = format!(
        "Log segment failed for version {artifact_version} sequence {sequence}: HTTP {status} - {}",
        body.as_deref().unwrap_or("response body unavailable")
    );
    if is_transient_http_status(status)
        || (status == reqwest::StatusCode::CONFLICT
            && body
                .as_deref()
                .map_or(true, |body| body == super::LOG_UPLOAD_SETTLEMENT_EXPIRED))
    {
        return Err(Error::retryable_transport(message));
    }
    if status == reqwest::StatusCode::CONFLICT {
        return Err(Error::LogSegmentConflict);
    }
    Err(Error::Io(message))
}

#[async_trait]
impl ArtifactFileTransport for ApiTransport {
    async fn write_file(
        &self,
        file_path: &str,
        content: &[u8],
        content_type: Option<&str>,
    ) -> Result<()> {
        let url = self.file_url(file_path)?;
        let ct = content_type.unwrap_or("application/octet-stream");
        let digest = crate::runtime_cache::sha256_bytes(content);
        if let Some((client, idle_timeout)) = &self.file_recovery {
            let content = bytes::Bytes::copy_from_slice(content);
            let (content, url, digest) = (&content, &url, &digest);
            return self
                .send_proxy_upload(file_path, |token| async move {
                    let progress = Arc::new(tokio::sync::Notify::new());
                    let body_sent = CancellationToken::new();
                    if content.is_empty() {
                        body_sent.cancel();
                    }
                    let body = futures::stream::unfold(content.clone(), {
                        let progress = progress.clone();
                        let body_sent = body_sent.clone();
                        move |mut remaining: bytes::Bytes| {
                            let progress = progress.clone();
                            let body_sent = body_sent.clone();
                            async move {
                                if remaining.is_empty() {
                                    return None;
                                }
                                let chunk = remaining.split_to(remaining.len().min(64 * 1024));
                                progress.notify_one();
                                if remaining.is_empty() {
                                    body_sent.cancel();
                                }
                                Some((Ok::<_, std::io::Error>(chunk), remaining))
                            }
                        }
                    });
                    let send = async {
                        client
                            .put(url)
                            .bearer_auth(token)
                            .header("Content-Type", ct)
                            .header("Content-Length", content.len())
                            .header("x-attune-sha256", digest)
                            .header(STAGED_UPLOAD_HEADER, "1")
                            .body(reqwest::Body::wrap_stream(body))
                            .send()
                            .await
                            .map_err(|error| {
                                Error::Io(format!("API staged upload failed: {error}"))
                            })
                    };
                    wait_for_staged_upload(send, &progress, &body_sent, *idle_timeout).await
                })
                .await;
        }
        let request_error = format!("API write_file request failed for {file_path}");
        let mut retry_available = true;
        loop {
            let response = send_with_auth_retry(
                &self.client,
                &self.auth_token_source,
                |client, token| {
                    client
                        .put(&url)
                        .bearer_auth(token)
                        .header("Content-Type", ct)
                        .header("Content-Length", content.len())
                        .header("x-attune-sha256", &digest)
                        .body(content.to_vec())
                },
                &request_error,
            )
            .await?;
            let status = response.status();
            if status.is_success() {
                return Ok(());
            }
            let body = response.text().await.ok();
            if retry_available
                && (status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                    || retry_proxy_settlement(status, body.as_deref()))
            {
                retry_available = false;
                continue;
            }
            let body = body.unwrap_or_default();
            return Err(Error::Io(format!(
                "API write_file failed for {file_path}: HTTP {status} - {body}"
            )));
        }
    }

    async fn write_file_from_path(
        &self,
        file_path: &str,
        source_path: &Path,
        content_type: Option<&str>,
    ) -> Result<u64> {
        if let Some((_, idle_timeout)) = &self.file_recovery {
            let file = tokio::time::timeout(*idle_timeout, tokio::fs::File::open(source_path))
                .await
                .map_err(|_| Error::io("Staged file open exceeded its idle timeout"))?
                .map_err(|error| {
                    Error::Io(format!(
                        "Failed to open local artifact '{}': {error}",
                        source_path.display()
                    ))
                })?;
            return self
                .send_open_staged_file(file_path, file, content_type)
                .await;
        }
        let (size, digest) = hash_file(source_path)
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        let digest = encode_digest(&digest);
        let content_type = content_type.unwrap_or("application/octet-stream");
        let grant_url = self.direct_upload_url(file_path)?;
        let request = DirectUploadRequest {
            size_bytes: size,
            sha256: digest.clone(),
            content_type: content_type.to_string(),
        };
        let mut retry_available = true;
        loop {
            let grant_response = send_with_auth_retry(
                &self.client,
                &self.auth_token_source,
                |client, token| client.post(&grant_url).bearer_auth(token).json(&request),
                "Direct artifact upload grant request failed",
            )
            .await?;
            if grant_response.status() == reqwest::StatusCode::NOT_FOUND {
                self.send_file_through_api(file_path, source_path, size, &digest, content_type)
                    .await?;
                return Ok(size);
            }
            if !grant_response.status().is_success() {
                let status = grant_response.status();
                let body = grant_response.text().await.unwrap_or_default();
                return Err(Error::Io(format!(
                    "Direct artifact upload grant failed for {file_path}: HTTP {status} - {body}"
                )));
            }
            match grant_response
                .json::<DirectUploadResponse>()
                .await
                .map_err(|error| {
                    Error::Io(format!("Invalid direct upload grant response: {error}"))
                })? {
                DirectUploadResponse::AlreadyReady { size_bytes } => return Ok(size_bytes),
                DirectUploadResponse::ProxyRequired => {
                    self.send_file_through_api(file_path, source_path, size, &digest, content_type)
                        .await?;
                }
                DirectUploadResponse::Upload {
                    grant_token,
                    method,
                    url,
                    headers,
                    ..
                } => {
                    if method != "PUT" {
                        return Err(Error::Io(format!(
                            "Unsupported direct artifact upload method: {method}"
                        )));
                    }
                    let response = self.send_direct_file(&url, &headers, source_path).await?;
                    let provider_version = if response.status().is_success() {
                        response
                            .headers()
                            .get("x-amz-version-id")
                            .and_then(|value| value.to_str().ok())
                            .filter(|value| !value.is_empty() && *value != "null")
                            .map(|value| format!("v:{value}"))
                    } else if response.status() == reqwest::StatusCode::PRECONDITION_FAILED {
                        None
                    } else {
                        let status = response.status();
                        let body = response.text().await.unwrap_or_default();
                        return Err(Error::Io(format!(
                            "Direct artifact upload failed for {file_path}: HTTP {status} - {body}"
                        )));
                    };
                    let completion_url = self.direct_upload_completion_url(grant_token);
                    let completion = DirectUploadCompletionRequest { provider_version };
                    let response = send_file_completion(
                        &self.client,
                        &self.auth_token_source,
                        |client, token| {
                            client
                                .post(&completion_url)
                                .bearer_auth(token)
                                .json(&completion)
                        },
                        "Direct artifact upload completion request failed",
                    )
                    .await?;
                    if !response.status().is_success() {
                        let status = response.status();
                        let body = response.text().await.ok();
                        if retry_available
                            && status == reqwest::StatusCode::CONFLICT
                            && body
                                .as_deref()
                                .is_none_or(|body| body == DIRECT_UPLOAD_SETTLEMENT_EXPIRED)
                        {
                            retry_available = false;
                            continue;
                        }
                        let body = body.unwrap_or_default();
                        return Err(Error::Io(format!(
                            "Direct artifact upload completion failed for {file_path}: HTTP {status} - {body}"
                        )));
                    }
                }
            }
            return Ok(size);
        }
    }

    async fn commit_log_segment(
        &self,
        artifact_version: i64,
        sequence: i64,
        content: &[u8],
    ) -> Result<()> {
        if self.proxy_only_logs {
            return self
                .send_log_segment_through_api(artifact_version, sequence, content)
                .await;
        }
        let digest = Sha256::digest(content)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let grant_url = self.direct_log_segment_url(artifact_version, sequence);
        let grant_request = DirectLogSegmentRequest {
            size_bytes: content.len() as u64,
            sha256: digest,
        };
        let grant_response = send_with_auth_retry(
            &self.client,
            &self.auth_token_source,
            |client, token| {
                client
                    .post(&grant_url)
                    .bearer_auth(token)
                    .json(&grant_request)
            },
            "Direct log segment grant request failed",
        )
        .await
        .map_err(retryable_log_transport_error)?;
        if grant_response.status() == reqwest::StatusCode::NOT_FOUND {
            return self
                .send_log_segment_through_api(artifact_version, sequence, content)
                .await;
        }
        if !grant_response.status().is_success() {
            return check_log_segment_response(grant_response, artifact_version, sequence).await;
        }
        match grant_response
            .json::<DirectUploadResponse>()
            .await
            .map_err(|error| {
                Error::retryable_transport(format!(
                    "Invalid direct log segment grant response: {error}"
                ))
            })? {
            DirectUploadResponse::AlreadyReady { .. } => Ok(()),
            DirectUploadResponse::ProxyRequired => {
                self.send_log_segment_through_api(artifact_version, sequence, content)
                    .await
            }
            DirectUploadResponse::Upload {
                grant_token,
                method,
                url,
                headers,
                ..
            } => {
                if method != "PUT" {
                    return Err(Error::Io(format!(
                        "Unsupported direct log upload method: {method}"
                    )));
                }
                let upload = self.direct_upload_request(&url, &headers)?;
                let response = upload.body(content.to_vec()).send().await.map_err(|_| {
                    Error::retryable_transport(
                        "Direct log segment upload request failed".to_string(),
                    )
                })?;
                let provider_version = if response.status().is_success() {
                    response
                        .headers()
                        .get("x-amz-version-id")
                        .and_then(|value| value.to_str().ok())
                        .filter(|value| !value.is_empty() && *value != "null")
                        .map(|value| format!("v:{value}"))
                } else if response.status() == reqwest::StatusCode::PRECONDITION_FAILED {
                    None
                } else {
                    return check_log_segment_response(response, artifact_version, sequence).await;
                };
                let completion_url = self.direct_log_completion_url(grant_token);
                let completion = DirectUploadCompletionRequest { provider_version };
                let response = send_with_auth_retry(
                    &self.client,
                    &self.auth_token_source,
                    |client, token| {
                        client
                            .post(&completion_url)
                            .bearer_auth(token)
                            .json(&completion)
                    },
                    "Direct log segment completion request failed",
                )
                .await
                .map_err(retryable_log_transport_error)?;
                check_log_segment_response(response, artifact_version, sequence).await
            }
        }
    }

    async fn seal_log_stream(&self, artifact_version: i64, truncated: bool) -> Result<()> {
        self.seal_with_manifest(artifact_version, truncated, None)
            .await
    }

    async fn seal_log_stream_with_manifest(
        &self,
        artifact_version: i64,
        truncated: bool,
        manifest: &str,
    ) -> Result<()> {
        self.seal_with_manifest(artifact_version, truncated, Some(manifest))
            .await
    }

    async fn file_exists(&self, file_path: &str) -> Result<bool> {
        let url = self.file_url(file_path)?;
        let request_error = format!("API file_exists request failed for {file_path}");
        let resp = send_with_auth_retry(
            &self.client,
            &self.auth_token_source,
            |client, token| client.head(&url).bearer_auth(token),
            &request_error,
        )
        .await?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Io(format!(
                "API file_exists failed for {file_path}: HTTP {status} - {body}"
            )));
        }

        Ok(true)
    }

    async fn file_size(&self, file_path: &str) -> Result<Option<u64>> {
        let url = self.file_url(file_path)?;
        let request_error = format!("API file_size request failed for {file_path}");
        let resp = send_with_auth_retry(
            &self.client,
            &self.auth_token_source,
            |client, token| client.head(&url).bearer_auth(token),
            &request_error,
        )
        .await?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Io(format!(
                "API file_size failed for {file_path}: HTTP {status} - {body}"
            )));
        }

        let size = resp
            .headers()
            .get("Content-Length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        Ok(size)
    }

    async fn complete_file(&self, file_path: &str) -> Result<Option<u64>> {
        let url = self.completion_url(file_path)?;
        let request_error = format!("API complete_file request failed for {file_path}");
        let resp = send_file_completion(
            &self.client,
            &self.auth_token_source,
            |client, token| {
                let request = client.post(&url).bearer_auth(token);
                if self.file_recovery.is_some() {
                    request.header(STAGED_UPLOAD_HEADER, "1")
                } else {
                    request
                }
            },
            &request_error,
        )
        .await?;
        file_completion_size(resp, file_path).await.map(Some)
    }

    async fn delete_file(&self, file_path: &str) -> Result<()> {
        let url = self.file_url(file_path)?;
        let request_error = format!("API delete_file request failed for {file_path}");
        let resp = send_with_auth_retry(
            &self.client,
            &self.auth_token_source,
            |client, token| client.delete(&url).bearer_auth(token),
            &request_error,
        )
        .await?;

        // 404 is OK; the file is already gone.
        if resp.status() == reqwest::StatusCode::NOT_FOUND || resp.status().is_success() {
            return Ok(());
        }

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(Error::Io(format!(
            "API delete_file failed for {file_path}: HTTP {status} - {body}"
        )))
    }

    async fn open_reader(&self, file_path: &str, offset: u64) -> Result<BoxAsyncReader> {
        let url = self.file_url(file_path)?;
        let request_error = format!("API open_reader request failed for {file_path}");
        let resp = send_with_auth_retry(
            &self.client,
            &self.auth_token_source,
            |client, token| {
                let req = client.get(&url).bearer_auth(token);
                if offset > 0 {
                    req.header("Range", format!("bytes={offset}-"))
                } else {
                    req
                }
            },
            &request_error,
        )
        .await?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(Error::NotFound {
                entity: "file".to_string(),
                field: "path".to_string(),
                value: file_path.to_string(),
            });
        }
        if offset > 0 && resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(Box::pin(std::io::Cursor::new(Vec::new())));
        }
        if offset > 0 && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Io(format!(
                "API open_reader ignored byte offset {offset} for {file_path}: HTTP {status} - {body}"
            )));
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Io(format!(
                "API open_reader failed for {file_path}: HTTP {status} - {body}"
            )));
        }

        let stream = resp.bytes_stream().map_err(std::io::Error::other);
        Ok(Box::pin(StreamReader::new(stream)))
    }

    fn transport_mode(&self) -> &'static str {
        "api"
    }

    fn base_dir(&self) -> &str {
        &self.artifacts_dir
    }

    async fn ensure_parent_dirs(&self, file_path: &str) -> Result<()> {
        ValidatedRelativePath::new(file_path).map(|_| ())
    }
}

async fn with_io_idle_timeout<T>(
    request: impl std::future::Future<Output = Result<T>>,
    progress: &tokio::sync::Notify,
    idle_timeout: Duration,
) -> Result<T> {
    tokio::pin!(request);
    loop {
        tokio::select! {
            biased;
            result = &mut request => return result,
            _ = progress.notified() => {},
            _ = tokio::time::sleep(idle_timeout) => {
                return Err(Error::Io("Staged file I/O stalled".into()));
            }
        }
    }
}

async fn wait_for_staged_upload<T>(
    request: impl std::future::Future<Output = Result<T>>,
    progress: &tokio::sync::Notify,
    body_sent: &CancellationToken,
    idle_timeout: Duration,
) -> Result<T> {
    tokio::pin!(request);
    tokio::select! {
        biased;
        _ = body_sent.cancelled() => {},
        result = with_io_idle_timeout(&mut request, progress, idle_timeout) => return result,
    }
    // The outer renewal loop still enforces the live reservation. Cap the
    // post-body wait as well, even if renewal can keep extending the lease.
    tokio::time::timeout(TOKEN_TTL, request)
        .await
        .map_err(|_| Error::Io("Staged upload confirmation timed out".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{crypto_provider, JwtConfig};
    use std::collections::VecDeque;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Mutex;
    use tokio::time::{sleep, timeout, Duration};

    #[test]
    fn segment_retry_statuses_exclude_conflict_auth_and_validation() {
        assert!(is_transient_http_status(
            reqwest::StatusCode::REQUEST_TIMEOUT
        ));
        assert!(is_transient_http_status(
            reqwest::StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(is_transient_http_status(
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        ));
        assert!(!is_transient_http_status(reqwest::StatusCode::CONFLICT));
        assert!(!is_transient_http_status(reqwest::StatusCode::UNAUTHORIZED));
        assert!(!is_transient_http_status(
            reqwest::StatusCode::UNPROCESSABLE_ENTITY
        ));
    }

    #[tokio::test]
    async fn expired_log_settlement_is_retryable_but_other_conflicts_are_not() {
        let (base, _, server) = spawn_mock_server(vec![
            MockResponse::new(409, super::super::LOG_UPLOAD_SETTLEMENT_EXPIRED),
            MockResponse::new(409, super::super::LOG_UPLOAD_SETTLEMENT_EXPIRED).truncated(),
            MockResponse::new(409, "Log sequence is reserved for different bytes"),
        ])
        .await;
        let client = Client::builder().no_proxy().build().unwrap();
        for _ in 0..2 {
            let retry = client.get(&base).send().await.unwrap();
            assert!(matches!(
                check_log_segment_response(retry, 1, 0).await,
                Err(Error::RetryableTransport(_))
            ));
        }
        let conflict = client.get(&base).send().await.unwrap();
        assert!(matches!(
            check_log_segment_response(conflict, 1, 0).await,
            Err(Error::LogSegmentConflict)
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ordinary_proxy_upload_retries_a_settlement_conflict_once() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let bytes = b"fixture body";
        let digest = crate::runtime_cache::sha256_bytes(bytes);
        tokio::fs::write(&source, bytes).await.unwrap();
        for streamed in [false, true] {
            for (responses, expected_ok, attempts) in [
                (
                    vec![
                        MockResponse::new(409, PROXY_UPLOAD_SETTLEMENT_EXPIRED),
                        MockResponse::new(201, ""),
                    ],
                    true,
                    2,
                ),
                (
                    vec![
                        MockResponse::new(409, "").truncated(),
                        MockResponse::new(201, ""),
                    ],
                    true,
                    2,
                ),
                (vec![MockResponse::new(409, "")], false, 1),
                (
                    vec![
                        MockResponse::new(409, "").truncated(),
                        MockResponse::new(409, "").truncated(),
                    ],
                    false,
                    2,
                ),
            ] {
                let (base, requests, server) = spawn_mock_server(responses).await;
                let transport =
                    ApiTransport::new(&base, "fixture", directory.path().to_str().unwrap())
                        .unwrap();
                let result = if streamed {
                    transport
                        .send_file_through_api(
                            "file.txt",
                            &source,
                            bytes.len() as u64,
                            &digest,
                            "text/plain",
                        )
                        .await
                } else {
                    transport
                        .write_file("file.txt", bytes, Some("text/plain"))
                        .await
                };
                assert_eq!(result.is_ok(), expected_ok, "{result:?}");
                server.await.unwrap();
                assert_eq!(requests.lock().await.len(), attempts);
            }
        }
    }

    struct MockResponse {
        status: u16,
        body: &'static str,
        extra_headers: &'static str,
        delay: Duration,
        disconnect: bool,
        missing_bytes: usize,
        expect_staged_upload: bool,
    }

    impl MockResponse {
        fn new(status: u16, body: &'static str) -> Self {
            Self {
                status,
                body,
                extra_headers: "",
                delay: Duration::from_millis(0),
                disconnect: false,
                missing_bytes: 0,
                expect_staged_upload: false,
            }
        }

        fn with_delay(status: u16, body: &'static str, delay: Duration) -> Self {
            Self {
                delay,
                ..Self::new(status, body)
            }
        }

        fn truncated(mut self) -> Self {
            self.missing_bytes = 1;
            self
        }

        fn with_headers(mut self, headers: &'static str) -> Self {
            self.extra_headers = headers;
            self
        }

        fn for_staged_upload(mut self) -> Self {
            self.expect_staged_upload = true;
            self
        }

        fn disconnect_before_response(mut self) -> Self {
            self.disconnect = true;
            self
        }
    }

    fn status_text(status: u16) -> &'static str {
        match status {
            200 => "OK",
            202 => "Accepted",
            401 => "Unauthorized",
            500 => "Internal Server Error",
            _ => "Unknown",
        }
    }

    async fn spawn_mock_server(
        responses: Vec<MockResponse>,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        spawn_mock_server_with_accept_deadline(responses, Duration::from_millis(500)).await
    }

    async fn spawn_mock_server_with_accept_deadline(
        responses: Vec<MockResponse>,
        accept_deadline: Duration,
    ) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("mock server addr");
        let auth_headers = Arc::new(Mutex::new(Vec::new()));
        let captured_headers = auth_headers.clone();

        let handle = tokio::spawn(async move {
            let mut planned = VecDeque::from(responses);
            loop {
                if planned.is_empty() {
                    break;
                }

                let accept_result = timeout(accept_deadline, listener.accept()).await;
                let Ok(Ok((mut stream, _))) = accept_result else {
                    break;
                };

                let mut request = Vec::new();
                let mut buffer = vec![0_u8; 8192];
                loop {
                    match stream.read(&mut buffer).await {
                        Ok(0) => break,
                        Ok(read) => {
                            request.extend_from_slice(&buffer[..read]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }

                let request_text = String::from_utf8_lossy(&request);
                if let Some(auth_line) = request_text.lines().find(|line| {
                    line.get(..14)
                        .map(|prefix| prefix.eq_ignore_ascii_case("authorization:"))
                        .unwrap_or(false)
                }) {
                    if let Some((_, value)) = auth_line.split_once(':') {
                        captured_headers.lock().await.push(value.trim().to_string());
                    }
                }

                let response = planned.pop_front().expect("planned response");
                if response.expect_staged_upload {
                    assert!(request_text.lines().any(|line| {
                        line.split_once(':').is_some_and(|(name, value)| {
                            name.eq_ignore_ascii_case(STAGED_UPLOAD_HEADER) && value.trim() == "1"
                        })
                    }));
                }
                if !response.delay.is_zero() {
                    sleep(response.delay).await;
                }
                if response.disconnect {
                    continue;
                }

                let body = response.body.as_bytes();
                let header = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
                    response.status,
                    status_text(response.status),
                    body.len() + response.missing_bytes,
                    response.extra_headers,
                );
                if stream.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                if !body.is_empty() && stream.write_all(body).await.is_err() {
                    return;
                }
                let _ = stream.shutdown().await;
            }
        });

        (format!("http://{}", addr), auth_headers, handle)
    }

    fn test_worker_provider() -> Arc<WorkerTokenProvider> {
        crypto_provider::install();
        Arc::new(WorkerTokenProvider::new_with_options(
            1,
            "artifact-transport-test",
            JwtConfig {
                secret: "artifact-transport-test-secret".to_string(),
                access_token_expiration: 3600,
                refresh_token_expiration: 604_800,
            },
            3600,
            0,
        ))
    }

    #[tokio::test]
    async fn write_file_retries_once_on_401_with_worker_token_provider() {
        let (base_url, auth_headers, server_task) = spawn_mock_server(vec![
            MockResponse::with_delay(401, "unauthorized", Duration::from_millis(1200)),
            MockResponse::new(200, "ok"),
        ])
        .await;

        let transport = ApiTransport::new_with_worker_token_provider(
            &base_url,
            test_worker_provider(),
            "/opt/attune/artifacts",
        )
        .unwrap();

        transport
            .write_file("logs/test.log", b"hello", Some("text/plain"))
            .await
            .expect("write_file should retry and succeed");

        let headers = auth_headers.lock().await.clone();
        assert_eq!(headers.len(), 2, "expected initial request and one retry");
        assert_ne!(
            headers[0], headers[1],
            "retry should use a force-refreshed worker token"
        );

        server_task.await.expect("mock server task");
    }

    #[tokio::test]
    async fn write_file_does_not_retry_on_401_with_static_token() {
        let (base_url, auth_headers, server_task) = spawn_mock_server(vec![
            MockResponse::new(401, "unauthorized"),
            MockResponse::new(200, "ok"),
        ])
        .await;

        let transport =
            ApiTransport::new(&base_url, "static-token", "/opt/attune/artifacts").unwrap();
        let result = transport
            .write_file("logs/test.log", b"hello", Some("text/plain"))
            .await;

        assert!(result.is_err(), "static token transport should fail on 401");
        let headers = auth_headers.lock().await.clone();
        assert_eq!(headers.len(), 1, "static token mode should not retry");

        server_task.await.expect("mock server task");
    }

    #[tokio::test]
    async fn write_file_does_not_retry_non_auth_failures() {
        let (base_url, auth_headers, server_task) = spawn_mock_server(vec![
            MockResponse::new(500, "boom"),
            MockResponse::new(200, "ok"),
        ])
        .await;

        let transport = ApiTransport::new_with_worker_token_provider(
            &base_url,
            test_worker_provider(),
            "/opt/attune/artifacts",
        )
        .unwrap();
        let result = transport
            .write_file("logs/test.log", b"hello", Some("text/plain"))
            .await;

        assert!(
            result.is_err(),
            "500 responses should still fail immediately"
        );
        let headers = auth_headers.lock().await.clone();
        assert_eq!(
            headers.len(),
            1,
            "non-auth failures must preserve no-retry behavior"
        );

        server_task.await.expect("mock server task");
    }

    #[tokio::test]
    async fn streamed_file_upload_sends_size_digest_and_body() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind server");
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut grant_stream, _) = listener.accept().await.unwrap();
            let mut grant_request = Vec::new();
            let mut grant_buffer = [0_u8; 1024];
            loop {
                let read = grant_stream.read(&mut grant_buffer).await.unwrap();
                assert!(read > 0);
                grant_request.extend_from_slice(&grant_buffer[..read]);
                if grant_request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            grant_stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();

            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            let header_end = loop {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
                if let Some(position) = request.windows(4).position(|value| value == b"\r\n\r\n") {
                    break position + 4;
                }
            };
            let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse::<usize>()
                .unwrap();
            while request.len() - header_end < content_length {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            (
                headers,
                request[header_end..header_end + content_length].to_vec(),
            )
        });

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("artifact.bin");
        tokio::fs::write(&path, b"streamed artifact").await.unwrap();
        let transport = ApiTransport::new(
            &format!("http://{address}"),
            "token",
            "/opt/attune/artifacts",
        )
        .unwrap();
        let size = transport
            .write_file_from_path("artifacts/1/v1", &path, None)
            .await
            .unwrap();
        let (headers, body) = server.await.unwrap();

        assert_eq!(size, body.len() as u64);
        assert_eq!(body, b"streamed artifact");
        assert!(headers.contains(
            "x-attune-sha256: f969919c655bc131af68e786fe54b20de79e12c4194284684af0e9e3de0bd394"
        ));
    }

    #[test]
    fn sensor_artifact_transport_requires_tls_or_the_approved_http_origin() {
        let make = |url, origin| ApiTransport::new_for_sensor(url, "fixture", "/tmp", origin);
        let approved = Some("http://localhost:8181");
        assert!(make("http://localhost:8181", None).is_err());
        assert!(make("http://localhost:8181/api", approved).is_ok());
        assert!(make("http://localhost:8182", approved).is_err());
        assert!(make("http://api.example:8181", approved).is_err());
        assert!(make("http://localhost:8181", Some("http://localhost:8181/api")).is_err());
        assert!(make("https://api.example", approved).is_ok());
        assert!(make("file:///tmp/fixture", approved).is_err());
    }

    #[test]
    fn presigned_uploads_use_https_even_when_the_sensor_api_allows_http() {
        let strict =
            ApiTransport::new_for_sensor("https://api.example", "fixture", "/tmp", None).unwrap();
        let allow_http = ApiTransport::new_for_sensor(
            "http://localhost:8181",
            "fixture",
            "/tmp",
            Some("http://localhost:8181"),
        )
        .unwrap();
        let headers = std::collections::BTreeMap::from([("x-test-grant".into(), "bound".into())]);
        assert!(strict
            .direct_upload_request("http://127.0.0.1/object", &headers)
            .is_err());
        assert!(allow_http
            .direct_upload_request("file:///tmp/object", &headers)
            .is_err());
        let request = strict
            .direct_upload_request("https://blob.example/object", &headers)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.headers()["x-test-grant"], "bound");
        assert!(!request.headers().contains_key("authorization"));
        assert!(allow_http
            .direct_upload_request("http://127.0.0.1/object", &headers)
            .is_err());
    }

    #[tokio::test]
    async fn artifact_and_log_upload_reject_non_https_grants_from_the_api() {
        let grant = r#"{"status":"upload","grant_token":"00000000-0000-0000-0000-000000000000","method":"PUT","url":"http://127.0.0.1:1/provider/object","headers":{"x-test-grant":"fixture"},"expires_at":"2035-01-01T00:00:00Z"}"#;
        let (base_url, headers, server) = spawn_mock_server(vec![
            MockResponse::new(200, grant),
            MockResponse::new(200, grant),
        ])
        .await;
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("artifact.bin");
        tokio::fs::write(&source, b"fixture artifact")
            .await
            .unwrap();
        let transport = ApiTransport::new_for_sensor(
            &base_url,
            "fixture-token",
            directory.path().to_str().unwrap(),
            Some(&base_url),
        )
        .unwrap();

        let artifact = transport
            .write_file_from_path("pack/output/v1.bin", &source, None)
            .await
            .unwrap_err();
        let log = transport
            .commit_log_segment(1, 0, b"fixture log")
            .await
            .unwrap_err();
        for error in [artifact, log] {
            assert!(
                matches!(error, Error::Configuration(message) if message == "Direct uploads require HTTPS")
            );
        }
        server.await.unwrap();
        assert_eq!(headers.lock().await.len(), 2);
    }

    #[tokio::test]
    async fn loopback_api_uses_configured_proxy_for_https_provider() {
        const API_URL: &str = "ATTUNE_ARTIFACT_PROXY_TEST_API";
        if let Ok(api_url) = std::env::var(API_URL) {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("artifact.bin");
            tokio::fs::write(&path, b"direct artifact").await.unwrap();
            let transport = ApiTransport::new(&api_url, "worker-token", "/tmp").unwrap();
            let error = transport
                .write_file_from_path("pack/output/v1.bin", &path, None)
                .await
                .unwrap_err();
            assert!(
                matches!(error, Error::Io(message) if message == "Direct artifact upload request failed")
            );
            return;
        }

        let response = r#"{"status":"upload","grant_token":"00000000-0000-0000-0000-000000000000","method":"PUT","url":"https://storage.fixture.invalid/object","headers":{},"expires_at":"2035-01-01T00:00:00Z"}"#;
        let deadline = Duration::from_secs(10);
        let (api_url, api_headers, api) = spawn_mock_server_with_accept_deadline(
            vec![MockResponse::new(200, response)],
            deadline,
        )
        .await;
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let proxy_request = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let (socket, _) = proxy.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            let mut headers = String::new();
            loop {
                assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
                if headers.ends_with("\r\n\r\n") {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            headers
        });

        // Reqwest reads proxy configuration from the environment. Isolate it
        // in a child test process to avoid changing it for the rest of the suite.
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "artifact_transport::api::tests::loopback_api_uses_configured_proxy_for_https_provider",
                "--nocapture",
            ])
            .env(API_URL, api_url)
            .env("HTTPS_PROXY", proxy_url)
            .env_remove("https_proxy")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .kill_on_drop(true);
        let output = tokio::time::timeout(deadline, child.output())
            .await
            .expect("proxy fixture timed out")
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        api.await.unwrap();
        assert_eq!(api_headers.lock().await.len(), 1);
        let headers = tokio::time::timeout(Duration::from_secs(2), proxy_request)
            .await
            .expect("HTTPS upload did not reach the proxy")
            .unwrap();
        assert!(headers.starts_with("CONNECT storage.fixture.invalid:443 "));
        assert!(!headers.to_ascii_lowercase().contains("authorization:"));
    }

    #[tokio::test]
    async fn metadata_requests_only_map_404_to_missing() {
        let (base_url, _, server_task) = spawn_mock_server(vec![
            MockResponse::new(404, "missing"),
            MockResponse::new(404, "missing"),
            MockResponse::new(500, "head failed"),
            MockResponse::new(403, "forbidden"),
        ])
        .await;
        let transport = ApiTransport::new(&base_url, "token", "/artifacts").unwrap();

        assert!(!transport.file_exists("logs/missing.log").await.unwrap());
        assert_eq!(transport.file_size("logs/missing.log").await.unwrap(), None);
        assert!(transport.file_exists("logs/test.log").await.is_err());
        assert!(transport.file_size("logs/test.log").await.is_err());
        server_task.await.expect("mock server task");
    }

    #[tokio::test]
    async fn staged_upload_and_completion_use_exact_delivery_credentials() {
        crypto_provider::install();
        let jwt = JwtConfig::default();
        let provider = Arc::new(WorkerTokenProvider::new(1, "20", jwt.clone()));
        let fence = crate::models::SensorWorkloadFence {
            workload_id: 1,
            worker_id: 20,
            worker_instance: provider.instance_id(),
            generation: 2,
        };
        let (base_url, headers, server) = spawn_mock_server_with_accept_deadline(
            vec![
                MockResponse::new(202, "").for_staged_upload(),
                MockResponse::new(202, "").for_staged_upload(),
                MockResponse::new(503, "Upload confirmation timed out").for_staged_upload(),
                MockResponse::new(200, "")
                    .with_headers("x-attune-size: 4\r\n")
                    .for_staged_upload(),
                MockResponse::new(200, "")
                    .for_staged_upload()
                    .disconnect_before_response(),
                MockResponse::new(200, "")
                    .with_headers("x-attune-size: 4\r\n")
                    .for_staged_upload(),
                MockResponse::new(504, "gateway timeout").for_staged_upload(),
                MockResponse::new(200, "")
                    .with_headers("x-attune-size: 4\r\n")
                    .for_staged_upload(),
                MockResponse::new(502, "bad gateway").for_staged_upload(),
                MockResponse::new(200, "")
                    .with_headers("x-attune-size: 4\r\n")
                    .for_staged_upload(),
                MockResponse::new(500, "storage check failed").for_staged_upload(),
                MockResponse::new(200, "")
                    .with_headers("x-attune-size: 4\r\n")
                    .for_staged_upload(),
            ],
            Duration::from_secs(2),
        )
        .await;
        let base_url = base_url.replacen("127.0.0.1", "localhost", 1);
        let staging = tempfile::tempdir().unwrap();
        let source = staging.path().join("staged.txt");
        tokio::fs::write(&source, b"file").await.unwrap();
        let network_origin = "http://sensor-api.fixture.invalid";
        assert!(matches!(
            ApiTransport::new_staged_recovery(
                network_origin,
                provider.clone(),
                SensorFileDelivery {
                    sensor_id: 1,
                    sensor_ref: "test.sensor".into(),
                    fence,
                    version: 42,
                },
                staging.path().to_str().unwrap(),
                Duration::from_secs(60),
                Some(network_origin),
            ),
            Err(Error::Configuration(_))
        ));
        let transport = ApiTransport::new_staged_recovery(
            &base_url,
            provider,
            SensorFileDelivery {
                sensor_id: 1,
                sensor_ref: "test.sensor".into(),
                fence,
                version: 42,
            },
            staging.path().to_str().unwrap(),
            Duration::from_secs(20 * 60),
            Some(&base_url),
        )
        .unwrap();
        assert_eq!(
            transport
                .stage_local_file("staged.txt", None)
                .await
                .unwrap(),
            Some(4)
        );
        transport
            .write_file("staged.txt", b"file", None)
            .await
            .unwrap();
        assert_eq!(
            transport.complete_file("staged.txt").await.unwrap(),
            Some(4)
        );
        assert_eq!(
            transport.complete_file("staged.txt").await.unwrap(),
            Some(4)
        );
        assert_eq!(
            transport.complete_file("staged.txt").await.unwrap(),
            Some(4)
        );
        assert_eq!(
            transport.complete_file("staged.txt").await.unwrap(),
            Some(4)
        );
        let digest = encode_digest(&crate::blob_store::sha256(b"file"));
        assert!(transport
            .complete_ready_staged_file("staged.txt", 4, &"0".repeat(64))
            .await
            .is_err());
        assert!(transport
            .complete_ready_staged_file("staged.txt", 4, &digest)
            .await
            .unwrap());
        server.await.unwrap();
        let headers = headers.lock().await;
        assert_eq!(headers.len(), 12);
        for header in headers.iter() {
            let claims = crate::sensor_file_delivery::validate_token(
                header.strip_prefix("Bearer ").unwrap(),
                &jwt,
            )
            .unwrap();
            let delivery = crate::sensor_file_delivery::credential(&claims)
                .unwrap()
                .unwrap();
            assert_eq!(delivery.fence, fence);
            assert_eq!(delivery.version, 42);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn upload_progress_restarts_the_idle_deadline() {
        let idle = Duration::from_secs(5 * 60);
        let progress = Arc::new(tokio::sync::Notify::new());
        let observer = progress.clone();
        let upload = tokio::spawn(async move {
            with_io_idle_timeout(std::future::pending::<Result<()>>(), &observer, idle).await
        });
        tokio::task::yield_now().await;
        for _ in 0..16 {
            tokio::time::advance(Duration::from_secs(4 * 60)).await;
            assert!(!upload.is_finished());
            progress.notify_one();
            tokio::task::yield_now().await;
        }
        tokio::time::advance(idle + Duration::from_secs(1)).await;
        assert!(matches!(
            timeout(Duration::from_secs(5), upload)
                .await.expect("independent idle watchdog test deadline").unwrap(),
            Err(Error::Io(message)) if message == "Staged file I/O stalled"
        ));
    }

    #[tokio::test]
    async fn staged_put_survives_slow_confirmation_after_the_body_is_sent() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        crypto_provider::install();
        let provider = Arc::new(WorkerTokenProvider::new(1, "20", JwtConfig::default()));
        let fence = crate::models::SensorWorkloadFence {
            workload_id: 1,
            worker_id: 20,
            worker_instance: provider.instance_id(),
            generation: 2,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("staged.txt");
        tokio::fs::write(&source, b"file").await.unwrap();
        let idle = Duration::from_secs(2);
        let transport = ApiTransport::new_staged_recovery(
            &base_url,
            provider,
            SensorFileDelivery {
                sensor_id: 1,
                sensor_ref: "test.sensor".into(),
                fence,
                version: 42,
            },
            directory.path().to_str().unwrap(),
            idle,
            Some(&base_url),
        )
        .unwrap();
        let mut upload = tokio::spawn(async move {
            transport
                .write_file_from_path("staged.txt", &source, None)
                .await
        });
        let (connection, _) = timeout(idle, listener.accept()).await.unwrap().unwrap();
        let mut connection = BufReader::new(connection);
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                timeout(idle, connection.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap()
                    > 0
            );
            if line == "\r\n" {
                break;
            }
        }
        let mut bytes = [0; 4];
        timeout(idle, connection.read_exact(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&bytes, b"file");
        tokio::time::pause();
        tokio::time::advance(idle * 2).await;
        // Keep the peer response gated until the runtime can drive expired
        // timers. A biased upload select cannot prefer a ready response here.
        tokio::select! {
            biased;
            result = &mut upload => panic!("upload ended before confirmation: {result:?}"),
            _ = sleep(Duration::from_millis(1)) => {}
        }
        tokio::time::resume();
        connection
            .get_mut()
            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(timeout(idle, upload).await.unwrap().unwrap().unwrap(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_staged_upload_confirmation_is_bounded() {
        let body_sent = CancellationToken::new();
        body_sent.cancel();
        let progress = tokio::sync::Notify::new();
        assert!(matches!(
            timeout(
                TOKEN_TTL + Duration::from_secs(5),
                wait_for_staged_upload(std::future::pending::<Result<()>>(), &progress, &body_sent, Duration::from_secs(1)),
            ).await.expect("independent confirmation watchdog test deadline"),
            Err(Error::Io(message)) if message == "Staged upload confirmation timed out"
        ));
    }

    #[tokio::test]
    async fn complete_file_retries_unavailable_confirmation_and_requires_verified_size() {
        let (base_url, _, server_task) = spawn_mock_server(vec![
            MockResponse::new(503, "Upload confirmation timed out"),
            MockResponse::new(200, "").with_headers("x-attune-size: 0\r\n"),
        ])
        .await;
        let transport = ApiTransport::new(&base_url, "token", "/artifacts").unwrap();

        assert_eq!(
            transport.complete_file("logs/final.log").await.unwrap(),
            Some(0)
        );
        server_task.await.expect("mock server task");

        assert_eq!(
            transport.completion_url("logs/final.log").unwrap(),
            format!("{base_url}/api/v1/internal/artifacts/complete/logs/final.log")
        );
    }

    #[test]
    fn file_routes_preserve_the_entire_api_base_path() {
        for base in [
            "https://api.example",
            "https://api.example/internal/files/gateway",
        ] {
            let transport = ApiTransport::new(base, "fixture", "/artifacts").unwrap();
            let file = "daily report/fixture+1#%.txt";
            for (route, url) in [
                ("internal/files", transport.file_url(file)),
                (
                    "internal/artifacts/complete",
                    transport.completion_url(file),
                ),
                (
                    "internal/artifacts/direct-upload",
                    transport.direct_upload_url(file),
                ),
                (
                    "internal/artifacts/renew-staged",
                    transport.file_route_url("internal/artifacts/renew-staged", file),
                ),
            ] {
                assert_eq!(
                    url.unwrap(),
                    format!("{base}/api/v1/{route}/daily%20report/fixture+1%23%25.txt")
                );
            }
        }
    }

    #[test]
    fn file_url_preserves_tabs_and_line_breaks() {
        let base = "https://api.example/gateway%20prefix";
        let transport = ApiTransport::new(base, "fixture", "/artifacts").unwrap();
        for (path, encoded) in [
            ("pack/daily\tlog/v1.txt", "pack/daily%09log/v1.txt"),
            ("pack/dailylog/v1.txt", "pack/dailylog/v1.txt"),
            ("pack/daily\r\nlog/v1.txt", "pack/daily%0D%0Alog/v1.txt"),
            ("pack/daily%09 log/v1.txt", "pack/daily%2509%20log/v1.txt"),
        ] {
            assert_eq!(
                transport.file_url(path).unwrap(),
                format!("{base}/api/v1/internal/files/{encoded}")
            );
        }
    }

    #[test]
    fn file_url_rejects_ambiguous_or_escaping_paths() {
        let transport = ApiTransport::new("http://localhost", "token", "/artifacts").unwrap();
        assert!(transport.file_url("safe/path.txt").is_ok());
        for path in ["../escape", "/absolute", "a\\b", "a//b", "C:/escape"] {
            assert!(transport.file_url(path).is_err(), "{path}");
        }
    }
}
