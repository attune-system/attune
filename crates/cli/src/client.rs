use anyhow::{Context, Result};
use reqwest::{
    header::{self, HeaderMap},
    multipart, Client as HttpClient, Method, RequestBuilder, StatusCode,
};
use serde::{de::DeserializeOwned, Serialize};
use std::env;
use std::path::PathBuf;
use std::time::Duration;

use crate::config::CliConfig;

/// API client for interacting with Attune API
pub struct ApiClient {
    client: HttpClient,
    base_url: String,
    auth_token: Option<String>,
    refresh_token: Option<String>,
    credential_origin: Option<(PathBuf, String)>,
}

/// Standard API response wrapper
#[derive(Debug, serde::Deserialize)]
pub struct ApiResponse<T> {
    pub data: T,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct PaginatedResponse<T> {
    pub items: Vec<T>,
    #[serde(default)]
    pub pagination: serde_json::Value,
}

/// API error response
#[derive(Debug, serde::Deserialize)]
pub struct ApiError {
    pub error: String,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApiRequestError {
    pub status: StatusCode,
    message: String,
    pub code: Option<String>,
    pub details: Option<serde_json::Value>,
    pub request_id: Option<String>,
}

impl ApiRequestError {
    pub fn from_response(status: StatusCode, request_id: Option<&str>, body: &str) -> Self {
        let parsed = serde_json::from_str::<ApiError>(body).ok();
        Self {
            status,
            message: api_error_message("API error", status, request_id, body),
            code: parsed.as_ref().and_then(|error| error.code.clone()),
            details: parsed.and_then(|error| error.details),
            request_id: request_id.map(str::to_string),
        }
    }

    pub fn envelope(&self) -> serde_json::Value {
        serde_json::json!({ "error": self.message, "code": self.code, "details": self.details,
            "status": self.status.as_u16(), "request_id": self.request_id })
    }
}

pub fn format_deployment_details(details: &serde_json::Value) -> String {
    let Ok(details) = serde_json::from_value::<
        attune_common::pack_registry::diagnostics::DeploymentDetails,
    >(details.clone()) else {
        return String::new();
    };
    let mut lines = Vec::new();
    if let Some(reference) = &details.pack_ref {
        lines.push(format!(
            "Pack '{reference}'{}",
            details
                .version
                .as_ref()
                .map(|version| format!(" {version}"))
                .unwrap_or_default()
        ));
    }
    lines.push(format!("Stage: {}", details.stage.replace('_', " ")));
    lines.push(match details.outcome.as_str() {
        "active_release_unchanged" => "The active release is unchanged.".into(),
        "activation_committed_projection_unavailable" => "Activation committed, but the filesystem projection is unavailable. Ask the operator to reconcile pack storage.".into(),
        "activation_committed" => "Activation committed. Check install status before retrying.".into(),
        "activation_committed_cleanup_failed" => "Activation committed and the projection is available, but storage cleanup failed. Ask the operator to clean up pack storage.".into(),
        "deployed" => "Deployment completed.".into(),
        "deployed_with_warnings" => "Deployment completed with warnings.".into(),
        _ => "Deployment outcome is unknown. Check install status before retrying.".into(),
    });
    for diagnostic in details.diagnostics {
        let mut location = diagnostic.path.unwrap_or_default();
        if let Some(path) = diagnostic.metadata_path {
            if !path.is_empty() {
                location.push_str(&format!(" at {path}"));
            }
        }
        if let Some(line) = diagnostic.line {
            location.push_str(&format!(" line {line}"));
        }
        lines.push(format!("{location}: {}", diagnostic.message));
        if let Some(hint) = diagnostic.hint {
            lines.push(hint);
        }
    }
    if let Some(id) = details.install_id {
        lines.push(format!(
            "Install {id}. Check /api/v1/packs/install/{id} before retrying."
        ));
    }
    lines.join("\n")
}

fn build_http_client(timeout: Duration) -> HttpClient {
    let builder = HttpClient::builder().timeout(timeout);
    match builder.build() {
        Ok(client) => client,
        Err(err) => {
            tracing::debug!(error = %err, "Default API TLS initialization failed; trying bundled root certificates");
            let certs = webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .map(|cert| reqwest::Certificate::from_der(cert.as_ref()))
                .collect::<std::result::Result<Vec<_>, _>>()
                .expect("Failed to load bundled root certificates");

            HttpClient::builder()
                .timeout(timeout)
                .tls_certs_only(certs)
                .build()
                .unwrap_or_else(|_| panic!("Could not initialize API TLS. Check certificate configuration; no request was sent."))
        }
    }
}

fn request_transport_error(error: reqwest::Error) -> anyhow::Error {
    let message = if error.is_timeout() {
        "The API request timed out. Deployment outcome is unknown; check pack/install status before retrying."
    } else if error.is_connect() {
        "Could not connect to the API. Check the configured API URL, DNS, proxy, and TLS settings. Check deployment status before retrying."
    } else {
        "The API request did not complete. Check API availability and pack/install status before retrying; deployment outcome may be unknown."
    };
    anyhow::Error::from(error.without_url()).context(message)
}

fn parse_json_response<T: DeserializeOwned>(
    body: &str,
    description: &str,
    status: StatusCode,
    request_id: Option<&str>,
) -> Result<T> {
    let mut deserializer = serde_json::Deserializer::from_str(body);
    serde_path_to_error::deserialize(&mut deserializer).map_err(|err| {
        anyhow::anyhow!(
            "{} ({}{}) at JSON path '{}': response does not match the expected API schema. Check CLI/API versions; this is not a pack YAML validation error.",
            description,
            status,
            format_request_id(request_id),
            err.path()
        )
    })
}

fn response_request_id(headers: &HeaderMap) -> Option<&str> {
    ["x-request-id", "x-attune-request-id", "request-id"]
        .into_iter()
        .find_map(|name| headers.get(name).and_then(|value| value.to_str().ok()))
}

fn format_request_id(request_id: Option<&str>) -> String {
    request_id
        .map(|id| format!(", request ID {id}"))
        .unwrap_or_default()
}

fn api_error_message(
    label: &str,
    status: StatusCode,
    request_id: Option<&str>,
    body: &str,
) -> String {
    if let Ok(api_error) = serde_json::from_str::<ApiError>(body) {
        let code = api_error
            .code
            .map(|code| format!(", code {code}"))
            .unwrap_or_default();
        let message = format!(
            "{label} ({status}{code}{}): {}",
            format_request_id(request_id),
            api_error.error
        );
        let diagnostics = api_error
            .details
            .as_ref()
            .map(format_deployment_details)
            .unwrap_or_default();
        if diagnostics.is_empty() {
            message
        } else {
            format!("{message}\n{diagnostics}")
        }
    } else {
        format!(
            "{label} ({status}{}): response did not contain a valid API error",
            format_request_id(request_id)
        )
    }
}

#[cfg(test)]
mod deployment_diagnostic_tests {
    use super::*;

    #[test]
    fn malformed_success_responses_do_not_quote_values() {
        let error = parse_json_response::<ApiResponse<Vec<i64>>>(
            r#"{"data":["SECRET_CANARY"]}"#,
            "Invalid API response",
            StatusCode::OK,
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("data[0]"));
        assert!(error
            .to_string()
            .contains("not a pack YAML validation error"));
        assert!(!error.to_string().contains("SECRET_CANARY"));
    }

    #[test]
    fn details_survive_text_and_machine_readable_output() {
        let body = serde_json::json!({"error": "Pack metadata is invalid", "code": "PACK_METADATA_INVALID", "details": {
            "stage": "metadata_validation", "outcome": "active_release_unchanged", "install_id": 42,
            "diagnostics": [{"severity": "error", "code": "action.timeout_invalid", "path": "actions/send.yaml",
                "metadata_path": "/timeout_seconds", "message": "Timeout must be positive", "hint": "Use seconds"}]
        }});
        let error = ApiRequestError::from_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("request-42"),
            &body.to_string(),
        );
        assert!(error
            .to_string()
            .contains("actions/send.yaml at /timeout_seconds"));
        assert!(error.to_string().contains("Use seconds"));
        assert!(error.to_string().contains("Install 42"));
        assert_eq!(
            error.envelope()["details"]["diagnostics"][0]["metadata_path"],
            "/timeout_seconds"
        );
        assert_eq!(error.envelope()["request_id"], "request-42");
    }
}

pub fn sanitize_url_for_display(raw_url: &str) -> String {
    let Ok(url) = url::Url::parse(raw_url) else {
        return "[invalid URL]".to_string();
    };
    let Some(host) = url.host_str() else {
        return "[invalid URL]".to_string();
    };

    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

fn sanitize_request_url(raw_url: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw_url) else {
        return "[invalid URL]".to_string();
    };
    if url.host_str().is_none() {
        return "[invalid URL]".to_string();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// Log request destinations without credentials, query strings, or fragments.
pub fn log_http_request(method: &str, url: &str) {
    tracing::debug!(method, url = %sanitize_request_url(url), "Sending HTTP request");
}

impl ApiClient {
    pub fn from_config_with_timeout(
        config: &CliConfig,
        api_url_override: &Option<String>,
        timeout: Duration,
    ) -> Result<Self> {
        let mut client = Self::from_config(config, api_url_override)?;
        client.client = build_http_client(timeout);
        Ok(client)
    }

    /// Resolve an explicit runtime pair or unlock one persisted profile. Tokens
    /// from different origins must never be combined.
    pub fn from_config(config: &CliConfig, api_url_override: &Option<String>) -> Result<Self> {
        let base_url = crate::credentials::endpoint(&config.effective_api_url(api_url_override))?;
        let explicit_access = env::var("ATTUNE_API_TOKEN")
            .ok()
            .or_else(|| env::var("ATTUNE_AUTH_TOKEN").ok());
        let explicit_refresh = env::var("ATTUNE_REFRESH_TOKEN").ok();
        let runtime =
            explicit_access.is_some() || explicit_refresh.is_some() || config.ephemeral_auth;
        let tokens = if config.ephemeral_auth {
            // MCP has already resolved argument/environment precedence, including
            // execution tokens that must never acquire a refresh token.
            let profile = config.current_profile()?;
            crate::credentials::Tokens {
                access_token: profile.auth_token.clone(),
                refresh_token: profile.refresh_token.clone(),
            }
        } else if explicit_access.is_some() || explicit_refresh.is_some() {
            crate::credentials::Tokens {
                access_token: explicit_access,
                refresh_token: explicit_refresh,
            }
        } else if crate::credentials::endpoint(&config.current_profile()?.api_url)? == base_url {
            config.tokens()?
        } else {
            if config.current_profile()?.has_credentials() {
                anyhow::bail!("Saved credentials belong to a different endpoint; supply credentials or log in to the new endpoint");
            }
            crate::credentials::Tokens::default()
        };
        let credential_origin = if !runtime && config.is_persisted() {
            Some((config.path()?, config.current_profile.clone()))
        } else {
            None
        };
        Ok(Self {
            client: build_http_client(Duration::from_secs(300)),
            base_url,
            auth_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            credential_origin,
        })
    }

    /// Create a new API client
    /// Return the base URL this client is configured to talk to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn auth_token(&self) -> Option<&str> {
        self.auth_token.as_deref()
    }

    #[cfg(test)]
    pub fn new(base_url: String, auth_token: Option<String>) -> Self {
        Self {
            client: build_http_client(Duration::from_secs(300)),
            base_url,
            auth_token,
            refresh_token: None,
            credential_origin: None,
        }
    }

    /// Request-owned authority for HTTP MCP. Never reads profiles, environment
    /// credentials or refresh state, and never follows API redirects.
    pub fn for_caller(base_url: &str, token: Option<String>) -> Result<Self> {
        let url = url::Url::parse(base_url).context("Invalid MCP API origin")?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.path() == "/",
            "MCP API URL must be an HTTP(S) origin without credentials, path, query or fragment"
        );
        Ok(Self {
            client: HttpClient::builder()
                .timeout(Duration::from_secs(300))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("Could not initialize caller API client")?,
            base_url: url.as_str().trim_end_matches('/').to_owned(),
            auth_token: token,
            refresh_token: None,
            credential_origin: None,
        })
    }

    /// Set the authentication token
    pub fn set_auth_token(&mut self, token: String) {
        self.credential_origin = None;
        self.refresh_token = None;
        self.auth_token = Some(token);
    }

    /// Replace both auth and refresh tokens (e.g. after re-login).
    pub fn set_tokens(&mut self, access_token: String, refresh_token: String) {
        self.credential_origin = None;
        self.auth_token = Some(access_token);
        self.refresh_token = Some(refresh_token);
    }

    /// Clear the authentication token
    #[cfg(test)]
    pub fn clear_auth_token(&mut self) {
        self.auth_token = None;
    }

    /// Refresh the authentication token using the refresh token.
    ///
    /// Returns `Ok(true)` if refresh succeeded, `Ok(false)` if no refresh token
    /// is available or the server rejected it.
    pub async fn refresh_auth_token(&mut self) -> Result<bool> {
        let mut persistence = None;
        let _refresh_lock = if let Some((path, profile_name)) = self.credential_origin.clone() {
            let lock_path = crate::credentials::storage::refresh_path(&path, &profile_name);
            let guard =
                tokio::task::spawn_blocking(move || crate::credentials::storage::lock(&lock_path))
                    .await??;
            let mut latest = CliConfig::load_at(&path)?;
            latest.select_profile(&profile_name)?;
            if crate::credentials::endpoint(&latest.current_profile()?.api_url)? != self.base_url {
                anyhow::bail!("Profile endpoint changed; log in again");
            }
            let tokens = latest.tokens()?;
            if tokens.access_token != self.auth_token || tokens.refresh_token != self.refresh_token
            {
                self.auth_token = tokens.access_token;
                self.refresh_token = tokens.refresh_token;
                // Another process refreshed (or logged out) while we waited.
                return Ok(self.auth_token.is_some());
            }
            persistence = Some(latest);
            Some(guard)
        } else {
            None
        };
        let refresh_token = match &self.refresh_token {
            Some(token) => token.clone(),
            None => return Ok(false),
        };

        #[derive(Serialize)]
        struct RefreshRequest {
            refresh_token: String,
        }

        #[derive(serde::Deserialize)]
        struct TokenResponse {
            access_token: String,
            refresh_token: String,
        }

        let req = self
            .build_anonymous_request(Method::POST, "/auth/refresh")
            .json(&RefreshRequest { refresh_token });

        let response = req.send().await.context("Failed to refresh token")?;

        if !response.status().is_success() {
            // Refresh failed — clear tokens so we don't keep retrying
            self.auth_token = None;
            self.refresh_token = None;
            return Ok(false);
        }

        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);
        let body = response
            .text()
            .await
            .context("Failed to read refresh response body")?;
        let api_response: ApiResponse<TokenResponse> = parse_json_response(
            &body,
            "Failed to parse refresh response",
            status,
            request_id.as_deref(),
        )?;

        if let Some(mut config) = persistence {
            config
                .set_auth(
                    api_response.data.access_token.clone(),
                    api_response.data.refresh_token.clone(),
                )
                .context(
                    "Token refresh succeeded but credentials could not be saved; log in again",
                )?;
        }
        self.auth_token = Some(api_response.data.access_token);
        self.refresh_token = Some(api_response.data.refresh_token);

        Ok(true)
    }

    // ── Request building helpers ────────────────────────────────────────

    /// Build a full URL from a path.
    fn url_for(&self, path: &str) -> String {
        if path.starts_with("/auth") {
            format!("{}{}", self.base_url, path)
        } else {
            format!("{}/api/v1{}", self.base_url, path)
        }
    }

    fn build_anonymous_request(&self, method: Method, path: &str) -> RequestBuilder {
        let url = self.url_for(path);
        log_http_request(method.as_str(), &url);
        self.client.request(method, &url)
    }

    /// Build a `RequestBuilder` with auth header applied.
    fn build_request(&self, method: Method, path: &str) -> RequestBuilder {
        let mut req = self.build_anonymous_request(method, path);
        if let Some(token) = &self.auth_token {
            req = req.bearer_auth(token);
        }
        req
    }

    // ── Core execute-with-retry machinery ──────────────────────────────

    /// Send a request that carries a JSON body.  On a 401 response the token
    /// is refreshed and the request is rebuilt & retried exactly once.
    async fn execute_json<T, B>(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize,
    {
        // First attempt
        let req = self.attach_body(self.build_request(method.clone(), path), body);
        let response = req.send().await.map_err(request_transport_error)?;

        if response.status() == StatusCode::UNAUTHORIZED
            && self.refresh_token.is_some()
            && self.refresh_auth_token().await?
        {
            // Retry with new token
            let req = self.attach_body(self.build_request(method, path), body);
            let response = req.send().await.map_err(request_transport_error)?;
            return self.handle_response(response).await;
        }

        self.handle_response(response).await
    }

    /// Send a request that carries a JSON body and expects no response body.
    async fn execute_json_no_response<B: Serialize>(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<()> {
        let req = self.attach_body(self.build_request(method.clone(), path), body);
        let response = req.send().await.context("Failed to send request to API")?;

        if response.status() == StatusCode::UNAUTHORIZED
            && self.refresh_token.is_some()
            && self.refresh_auth_token().await?
        {
            let req = self.attach_body(self.build_request(method, path), body);
            let response = req
                .send()
                .await
                .context("Failed to send request to API (retry)")?;
            return self.handle_empty_response(response).await;
        }

        self.handle_empty_response(response).await
    }

    /// Optionally attach a JSON body to a request builder.
    fn attach_body<B: Serialize>(&self, req: RequestBuilder, body: Option<&B>) -> RequestBuilder {
        match body {
            Some(b) => req.json(b),
            None => req,
        }
    }

    // ── Response handling ──────────────────────────────────────────────

    /// Login requests never send an existing bearer token or trigger automatic refresh.
    pub async fn post_anonymous<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let response = self
            .build_anonymous_request(Method::POST, path)
            .json(body)
            .send()
            .await
            .map_err(|error| {
                anyhow::Error::from(error.without_url())
                    .context("Failed to contact authentication API")
            })?;
        self.handle_response(response).await
    }

    /// Parse a successful API response or return a descriptive error.
    async fn handle_response<T: DeserializeOwned>(&self, response: reqwest::Response) -> Result<T> {
        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);

        if status.is_success() {
            let body = response
                .text()
                .await
                .context("Failed to read API response body")?;
            let api_response: ApiResponse<T> = parse_json_response(
                &body,
                "Failed to parse API response",
                status,
                request_id.as_deref(),
            )?;
            Ok(api_response.data)
        } else {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());

            Err(ApiRequestError::from_response(status, request_id.as_deref(), &error_text).into())
        }
    }

    /// Parse a cache API response.
    ///
    /// Cache endpoints use purpose-specific envelopes for cursor metadata and
    /// bulk lifecycle responses. During the API transition, accept either the
    /// normal `{ "data": ... }` envelope or an endpoint-specific top-level
    /// response without making the cache command depend on a second client.
    async fn handle_cache_response<T: DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<T> {
        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);
        let body = response
            .text()
            .await
            .context("Failed to read cache API response body")?;

        if !status.is_success() {
            anyhow::bail!(api_error_message(
                "Cache API error",
                status,
                request_id.as_deref(),
                &body
            ));
        }

        let value: serde_json::Value = parse_json_response(
            &body,
            "Failed to parse cache API response",
            status,
            request_id.as_deref(),
        )?;
        let payload = value.get("data").unwrap_or(&value);
        serde_json::from_value(payload.clone()).context("Failed to parse cache API response data")
    }

    async fn execute_cache_json<T, B>(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize,
    {
        let req = self.attach_body(self.build_request(method.clone(), path), body);
        let response = req
            .send()
            .await
            .context("Failed to send request to cache API")?;

        if response.status() == StatusCode::UNAUTHORIZED
            && self.refresh_token.is_some()
            && self.refresh_auth_token().await?
        {
            let req = self.attach_body(self.build_request(method, path), body);
            let response = req
                .send()
                .await
                .context("Failed to send request to cache API (retry)")?;
            return self.handle_cache_response(response).await;
        }

        self.handle_cache_response(response).await
    }

    async fn handle_paginated_response_full<T: DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> Result<PaginatedResponse<T>> {
        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);
        if status.is_success() {
            let body = response
                .text()
                .await
                .context("Failed to read paginated API response body")?;
            let paginated: PaginatedResponse<T> = parse_json_response(
                &body,
                "Failed to parse paginated API response",
                status,
                request_id.as_deref(),
            )?;
            Ok(paginated)
        } else {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());

            anyhow::bail!(api_error_message(
                "API error",
                status,
                request_id.as_deref(),
                &error_text
            ));
        }
    }

    /// Handle a response where we only care about success/failure, not a body.
    async fn handle_empty_response(&self, response: reqwest::Response) -> Result<()> {
        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);
        if status.is_success() {
            Ok(())
        } else {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());

            Err(ApiRequestError::from_response(status, request_id.as_deref(), &error_text).into())
        }
    }

    // ── Public convenience methods ─────────────────────────────────────

    /// GET request
    pub async fn get<T: DeserializeOwned>(&mut self, path: &str) -> Result<T> {
        self.execute_json::<T, ()>(Method::GET, path, None).await
    }

    /// GET an endpoint whose JSON body has no API response envelope.
    pub async fn get_bare<T: DeserializeOwned>(&mut self, path: &str) -> Result<T> {
        self.execute_bare(Method::GET, path).await
    }

    async fn execute_bare<T: DeserializeOwned>(&mut self, method: Method, path: &str) -> Result<T> {
        let mut response = self
            .build_request(method.clone(), path)
            .send()
            .await
            .context("Failed to send request to API")?;
        if response.status() == StatusCode::UNAUTHORIZED
            && self.refresh_token.is_some()
            && self.refresh_auth_token().await?
        {
            response = self
                .build_request(method, path)
                .send()
                .await
                .context("Failed to send request to API (retry)")?;
        }
        if !response.status().is_success() {
            return self.handle_response(response).await;
        }
        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);
        let body = response
            .text()
            .await
            .context("Failed to read API response body")?;
        parse_json_response(
            &body,
            "Failed to parse API response",
            status,
            request_id.as_deref(),
        )
    }

    pub async fn get_paginated<T: DeserializeOwned>(&mut self, path: &str) -> Result<Vec<T>> {
        Ok(self.get_paginated_response(path).await?.items)
    }

    /// GET a paginated endpoint while retaining its pagination metadata.
    pub async fn get_paginated_response<T: DeserializeOwned>(
        &mut self,
        path: &str,
    ) -> Result<PaginatedResponse<T>> {
        let req = self.build_request(Method::GET, path);
        let response = req.send().await.context("Failed to send request to API")?;

        if response.status() == StatusCode::UNAUTHORIZED
            && self.refresh_token.is_some()
            && self.refresh_auth_token().await?
        {
            let req = self.build_request(Method::GET, path);
            let response = req
                .send()
                .await
                .context("Failed to send request to API (retry)")?;
            return self.handle_paginated_response_full(response).await;
        }

        self.handle_paginated_response_full(response).await
    }

    /// GET request with query parameters (query string must be in path)
    ///
    /// Part of REST client API - reserved for future advanced filtering/search features.
    /// Example: `client.get_with_query("/actions?enabled=true&pack=core").await`
    #[allow(dead_code)]
    pub async fn get_with_query<T: DeserializeOwned>(&mut self, path: &str) -> Result<T> {
        self.execute_json::<T, ()>(Method::GET, path, None).await
    }

    /// POST request with JSON body
    pub async fn post<T: DeserializeOwned, B: Serialize>(
        &mut self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.execute_json(Method::POST, path, Some(body)).await
    }

    /// POST without a request body to an endpoint with a bare JSON response.
    pub async fn post_without_body<T: DeserializeOwned>(&mut self, path: &str) -> Result<T> {
        self.execute_bare(Method::POST, path).await
    }

    /// PUT request with JSON body
    ///
    /// Part of REST client API - will be used for update operations
    pub async fn put<T: DeserializeOwned, B: Serialize>(
        &mut self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.execute_json(Method::PUT, path, Some(body)).await
    }

    /// PATCH request with JSON body
    pub async fn patch<T: DeserializeOwned, B: Serialize>(
        &mut self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.execute_json(Method::PATCH, path, Some(body)).await
    }

    /// GET a cache API response. Cache handlers may return a direct payload or
    /// the standard API `data` envelope.
    pub async fn cache_get<T: DeserializeOwned>(&mut self, path: &str) -> Result<T> {
        self.execute_cache_json::<T, ()>(Method::GET, path, None)
            .await
    }

    /// POST a cache API request. Refresh chunk replays intentionally retain
    /// their supplied idempotency fields on the one auth-refresh retry.
    pub async fn cache_post<T: DeserializeOwned, B: Serialize>(
        &mut self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.execute_cache_json(Method::POST, path, Some(body))
            .await
    }

    /// PATCH cache namespace policy fields.
    pub async fn cache_patch<T: DeserializeOwned, B: Serialize>(
        &mut self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.execute_cache_json(Method::PATCH, path, Some(body))
            .await
    }

    /// PUT a bounded cache ingest chunk.
    pub async fn cache_put<T: DeserializeOwned, B: Serialize>(
        &mut self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.execute_cache_json(Method::PUT, path, Some(body)).await
    }

    /// DELETE a cache resource. A successful empty body is accepted.
    pub async fn cache_delete(&mut self, path: &str) -> Result<()> {
        let req = self.build_request(Method::DELETE, path);
        let response = req
            .send()
            .await
            .context("Failed to send request to cache API")?;

        if response.status() == StatusCode::UNAUTHORIZED
            && self.refresh_token.is_some()
            && self.refresh_auth_token().await?
        {
            let response = self
                .build_request(Method::DELETE, path)
                .send()
                .await
                .context("Failed to send request to cache API (retry)")?;
            return self.handle_cache_delete_response(response).await;
        }

        self.handle_cache_delete_response(response).await
    }

    async fn handle_cache_delete_response(&self, response: reqwest::Response) -> Result<()> {
        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);
        if status.is_success() {
            return Ok(());
        }

        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "Unknown error".to_string());
        anyhow::bail!(api_error_message(
            "Cache API error",
            status,
            request_id.as_deref(),
            &body
        ));
    }

    /// DELETE request with response parsing
    ///
    /// Part of REST client API - reserved for delete operations that return data.
    /// Currently we use `delete_no_response()` for all delete operations.
    /// This method is kept for API completeness and future use cases where
    /// delete operations return metadata (e.g., cascade deletion summaries).
    #[allow(dead_code)]
    pub async fn delete<T: DeserializeOwned>(&mut self, path: &str) -> Result<T> {
        self.execute_json::<T, ()>(Method::DELETE, path, None).await
    }

    /// POST request without expecting response body
    ///
    /// Part of REST client API - reserved for fire-and-forget operations.
    /// Example use cases: webhook notifications, event submissions, audit logging.
    /// Kept for API completeness even though not currently used.
    #[allow(dead_code)]
    pub async fn post_no_response<B: Serialize>(&mut self, path: &str, body: &B) -> Result<()> {
        self.execute_json_no_response(Method::POST, path, Some(body))
            .await
    }

    /// DELETE request without expecting response body
    pub async fn delete_no_response(&mut self, path: &str) -> Result<()> {
        self.execute_json_no_response::<()>(Method::DELETE, path, None)
            .await
    }

    /// GET request that returns raw bytes and optional filename from Content-Disposition.
    ///
    /// Used for downloading binary content (e.g., artifact files).
    /// Returns `(bytes, content_type, optional_filename)`.
    pub async fn download_bytes(
        &mut self,
        path: &str,
    ) -> Result<(Vec<u8>, String, Option<String>)> {
        // Only an exact version may be retried. A mutable latest selector can
        // resolve to another execution while a previous log is finalizing.
        let immutable = path.split_once('?').is_some_and(|(_, query)| {
            query.split('&').any(|field| {
                field
                    .strip_prefix("version_id=")
                    .is_some_and(|id| id.parse::<i64>().is_ok_and(|id| id > 0))
            })
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(65);
        let mut attempt = 0u32;
        loop {
            let request = self.build_request(Method::GET, path);
            let response = tokio::time::timeout_at(deadline, request.send())
                .await
                .context("Log availability wait expired; logs may still be finalizing")?
                .context("Failed to send request to API")?;
            let response = if response.status() == StatusCode::UNAUTHORIZED
                && attempt == 0
                && self.refresh_token.is_some()
                && self.refresh_auth_token().await?
            {
                self.build_request(Method::GET, path)
                    .send()
                    .await
                    .context("Failed to send authenticated request")?
            } else {
                response
            };
            let retry_after = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .map(|seconds| Duration::from_secs(seconds.clamp(1, 2)));
            let result = self.handle_bytes_response(response).await;
            let pending = result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<ApiRequestError>())
                .is_some_and(|e| {
                    e.status == StatusCode::CONFLICT && e.code.as_deref() == Some("LOG_FINALIZING")
                });
            if !immutable || !pending || tokio::time::Instant::now() >= deadline {
                return result;
            }
            let backoff = retry_after
                .unwrap_or_else(|| Duration::from_millis((500_u64 << attempt.min(2)).min(2000)));
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            tokio::time::sleep(backoff.min(remaining)).await;
            attempt = attempt.saturating_add(1);
            if tokio::time::Instant::now() >= deadline {
                return result;
            }
        }
    }

    /// Parse a binary response, extracting content type and optional filename.
    async fn handle_bytes_response(
        &self,
        response: reqwest::Response,
    ) -> Result<(Vec<u8>, String, Option<String>)> {
        let status = response.status();
        let request_id = response_request_id(response.headers()).map(ToOwned::to_owned);

        if status.is_success() {
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();

            let filename = response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| {
                    // Parse filename from Content-Disposition: attachment; filename="name.ext"
                    v.split("filename=")
                        .nth(1)
                        .map(|f| f.trim_matches('"').trim_matches('\'').to_string())
                });

            let bytes = response
                .bytes()
                .await
                .context("Failed to read response bytes")?;

            Ok((bytes.to_vec(), content_type, filename))
        } else {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());

            Err(ApiRequestError::from_response(status, request_id.as_deref(), &error_text).into())
        }
    }

    /// POST a multipart/form-data request with a file field and optional text fields.
    ///
    /// - `file_field_name`: the multipart field name for the file
    /// - `file_bytes`: raw bytes of the file content
    /// - `file_name`: filename hint sent in the Content-Disposition header
    /// - `mime_type`: MIME type of the file (e.g. `"application/gzip"`)
    /// - `extra_fields`: additional text key/value fields to include in the form
    pub async fn multipart_post<T: DeserializeOwned>(
        &mut self,
        path: &str,
        file_field_name: &str,
        file_bytes: Vec<u8>,
        file_name: &str,
        mime_type: &str,
        extra_fields: Vec<(&str, String)>,
    ) -> Result<T> {
        // Closure-like helper to build the multipart request from scratch.
        // We need this because reqwest::multipart::Form is not Clone, so we
        // must rebuild it for the retry attempt.
        let build_multipart_request =
            |client: &ApiClient, bytes: &[u8]| -> Result<reqwest::RequestBuilder> {
                let file_part = multipart::Part::bytes(bytes.to_vec())
                    .file_name(file_name.to_string())
                    .mime_str(mime_type)
                    .context("Invalid MIME type")?;

                let mut form = multipart::Form::new().part(file_field_name.to_string(), file_part);

                for (key, value) in &extra_fields {
                    form = form.text(key.to_string(), value.clone());
                }

                Ok(client.build_request(Method::POST, path).multipart(form))
            };

        // First attempt
        let req = build_multipart_request(self, &file_bytes)?;
        let response = req.send().await.map_err(request_transport_error)?;

        if response.status() == StatusCode::UNAUTHORIZED
            && self.refresh_token.is_some()
            && self.refresh_auth_token().await?
        {
            // Retry with new token
            let req = build_multipart_request(self, &file_bytes)?;
            let response = req.send().await.map_err(request_transport_error)?;
            return self.handle_response(response).await;
        }

        self.handle_response(response).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::{
        matchers::{body_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[test]
    fn test_client_creation() {
        let client = ApiClient::new("http://localhost:8080".to_string(), None);
        assert_eq!(client.base_url, "http://localhost:8080");
        assert!(client.auth_token.is_none());
    }

    #[test]
    fn test_set_auth_token() {
        let mut client = ApiClient::new("http://localhost:8080".to_string(), None);
        assert!(client.auth_token.is_none());

        client.set_auth_token("test_token".to_string());
        assert_eq!(client.auth_token, Some("test_token".to_string()));

        client.clear_auth_token();
        assert!(client.auth_token.is_none());
    }

    #[test]
    fn test_url_for_api_path() {
        let client = ApiClient::new("http://localhost:8080".to_string(), None);
        assert_eq!(
            client.url_for("/actions"),
            "http://localhost:8080/api/v1/actions"
        );
    }

    #[test]
    fn test_url_for_auth_path() {
        let client = ApiClient::new("http://localhost:8080".to_string(), None);
        assert_eq!(
            client.url_for("/auth/login"),
            "http://localhost:8080/auth/login"
        );
    }

    #[test]
    fn parse_error_does_not_include_response_body() {
        let secret = "returned-secret-value";
        let body = format!(r#"{{"data":{{"token":"{secret}"}}"#);

        let error = parse_json_response::<ApiResponse<serde_json::Value>>(
            &body,
            "Failed to parse API response",
            StatusCode::OK,
            Some("request-123"),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("200 OK"));
        assert!(error.contains("request-123"));
        assert!(!error.contains(secret));
        assert!(!error.contains("Response body"));
    }

    #[test]
    fn unstructured_api_error_does_not_include_response_body() {
        let secret = "returned-secret-value";
        let error = api_error_message(
            "API error",
            StatusCode::BAD_GATEWAY,
            Some("request-456"),
            secret,
        );

        assert!(error.contains("502 Bad Gateway"));
        assert!(error.contains("request-456"));
        assert!(!error.contains(secret));
    }

    #[test]
    fn structured_api_error_keeps_stable_fields_but_omits_details() {
        let error = api_error_message(
            "API error",
            StatusCode::BAD_REQUEST,
            None,
            r#"{"error":"invalid request","code":"invalid_input","details":{"token":"returned-secret-value"}}"#,
        );

        assert!(error.contains("invalid request"));
        assert!(error.contains("invalid_input"));
        assert!(!error.contains("returned-secret-value"));
    }

    #[test]
    fn display_url_retains_only_origin() {
        assert_eq!(
            sanitize_url_for_display(
                "https://user:password@example.com:8443/private/tenant/token?access_token=secret#fragment"
            ),
            "https://example.com:8443"
        );
        assert_eq!(
            sanitize_url_for_display(
                "wss://user:password@[2001:db8::1]:9443/ws/session/secret?token=secret#fragment"
            ),
            "wss://[2001:db8::1]:9443"
        );
    }

    #[test]
    fn request_url_retains_path_but_omits_credentials_query_and_fragment() {
        assert_eq!(
            sanitize_request_url(
                "https://user:password@example.com:8443/auth/oidc/device/start?token=secret#fragment"
            ),
            "https://example.com:8443/auth/oidc/device/start"
        );
        assert_eq!(
            sanitize_request_url("https://[2001:db8::1]:9443/api/v1/packs?name=demo"),
            "https://[2001:db8::1]:9443/api/v1/packs"
        );
        assert_eq!(sanitize_request_url("not a URL"), "[invalid URL]");
    }

    #[tokio::test]
    async fn cache_put_unwraps_a_cache_data_envelope() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path(
                "/api/v1/cache/namespaces/users/generations/7/chunks/0",
            ))
            .and(body_json(json!({
                "owner_type": "pack",
                "owner_ref": "salesforce",
                "entries": [{"external_id": "005xx", "value": {"name": "Ada"}}],
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {"generation_id": 7, "chunk_index": 0, "replayed": false}
            })))
            .mount(&server)
            .await;

        let mut client = ApiClient::new(server.uri(), None);
        let response: serde_json::Value = client
            .cache_put(
                "/cache/namespaces/users/generations/7/chunks/0",
                &json!({
                    "owner_type": "pack",
                    "owner_ref": "salesforce",
                    "entries": [{"external_id": "005xx", "value": {"name": "Ada"}}],
                }),
            )
            .await
            .unwrap();

        assert_eq!(response["generation_id"], 7);
        assert_eq!(response["chunk_index"], 0);
    }
}

#[cfg(test)]
mod credential_refresh_tests {
    use super::*;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn refresh_reports_persistence_failure_and_keeps_new_tokens_out_of_memory() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut config = CliConfig::load_at(&path).unwrap();
        config.current_profile_mut().unwrap().api_url = server.uri();
        config
            .set_auth("old-access".into(), "old-refresh".into())
            .unwrap();
        let obstruct = path.clone();
        Mock::given(method("POST")).and(wiremock::matchers::path("/auth/refresh"))
            .respond_with(move |_: &wiremock::Request| {
                // Own this path; invalidate the persistence target after the
                // server receives the request, without timing-based coordination.
                std::fs::remove_file(&obstruct).unwrap();
                std::fs::create_dir(&obstruct).unwrap();
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"access_token":"new-access","refresh_token":"new-refresh"}}))
            }).expect(1).mount(&server).await;
        let mut client = ApiClient {
            client: build_http_client(Duration::from_secs(5)),
            base_url: server.uri(),
            auth_token: Some("old-access".into()),
            refresh_token: Some("old-refresh".into()),
            credential_origin: Some((path, "default".into())),
        };
        let error = client.refresh_auth_token().await.unwrap_err();
        assert!(error.to_string().contains("could not be saved"));
        assert_eq!(client.auth_token.as_deref(), Some("old-access"));
    }

    #[tokio::test]
    async fn concurrent_clients_refresh_once_and_preserve_the_active_profile() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.yaml");
        let mut config = CliConfig::load_at(&config_path).unwrap();
        let other = config.current_profile().unwrap().clone();
        config.set_profile("other".into(), other).unwrap();
        config.select_profile("other").unwrap();
        config.current_profile_mut().unwrap().api_url = server.uri();
        config
            .set_auth("old-access".into(), "old-refresh".into())
            .unwrap();
        Mock::given(method("POST")).and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data":{"access_token":"new-access","refresh_token":"new-refresh"}})))
            .expect(1).mount(&server).await;
        let make = || ApiClient {
            client: build_http_client(Duration::from_secs(5)),
            base_url: server.uri(),
            auth_token: Some("old-access".into()),
            refresh_token: Some("old-refresh".into()),
            credential_origin: Some((config_path.clone(), "other".into())),
        };
        let mut a = make();
        let mut b = make();
        let (a_result, b_result) = tokio::join!(a.refresh_auth_token(), b.refresh_auth_token());
        assert!(a_result.unwrap());
        assert!(b_result.unwrap());
        assert_eq!(a.auth_token.as_deref(), Some("new-access"));
        assert_eq!(b.auth_token.as_deref(), Some("new-access"));
        let mut loaded = CliConfig::load_at(&config_path).unwrap();
        assert_eq!(loaded.current_profile, "default");
        assert!(loaded.tokens().unwrap().access_token.is_none());
        loaded.select_profile("other").unwrap();
        assert_eq!(loaded.auth_token().unwrap().as_deref(), Some("new-access"));
    }
}

#[cfg(test)]
mod log_delivery_tests {
    use super::*;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };
    #[tokio::test]
    async fn immutable_download_waits_for_finalizing_then_uses_same_version() {
        let server = MockServer::start().await;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = calls.clone();
        Mock::given(method("GET"))
            .and(path("/api/v1/artifacts/1/versions/2/download"))
            .respond_with(move |request: &wiremock::Request| {
                assert_eq!(request.url.query(), Some("version_id=3"));
                if seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    ResponseTemplate::new(409).set_body_json(
                        serde_json::json!({"error":"Log is finalizing","code":"LOG_FINALIZING"}),
                    )
                } else {
                    ResponseTemplate::new(200).set_body_string("echo output")
                }
            })
            .expect(2)
            .mount(&server)
            .await;
        let mut client = ApiClient::new(server.uri(), None);
        let result = client
            .download_bytes("/artifacts/1/versions/2/download?version_id=3")
            .await
            .unwrap();
        assert_eq!(result.0, b"echo output");
    }
    #[tokio::test]
    async fn mutable_latest_and_incomplete_and_auth_failures_are_not_retried() {
        for (status, code, exact) in [
            (409, "LOG_FINALIZING", false),
            (409, "LOG_INCOMPLETE", true),
            (403, "forbidden", true),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(serde_json::json!({"error":"unavailable","code":code})),
                )
                .expect(1)
                .mount(&server)
                .await;
            let mut client = ApiClient::new(server.uri(), None);
            let target = if exact {
                "/artifacts/1/versions/2/download?version_id=3"
            } else {
                "/artifacts/1/download"
            };
            let error = client.download_bytes(target).await.unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<ApiRequestError>()
                    .unwrap()
                    .code
                    .as_deref(),
                Some(code)
            );
        }
    }
}
