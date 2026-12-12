//! Configuration management for Attune services
//!
//! This module provides configuration loading and validation for all services.
//! Configuration is loaded from YAML files with environment variable overrides.
//!
//! ## Configuration Loading Priority
//!
//! 1. Default YAML file (`config.yaml` or path from `ATTUNE_CONFIG` env var)
//! 2. Environment-specific YAML file (`config.{environment}.yaml`)
//! 3. Environment variables with `ATTUNE__` prefix (e.g., `ATTUNE__DATABASE__URL`)
//!
//! ## Example YAML Configuration
//!
//! ```yaml
//! service_name: attune
//! environment: development
//!
//! database:
//!   url: postgresql://postgres:postgres@localhost:5432/attune
//!   max_connections: 50
//!   min_connections: 5
//!
//! server:
//!   host: 0.0.0.0
//!   port: 8080
//!   cors_origins:
//!     - http://localhost:3000
//!     - http://localhost:5173
//!
//! security:
//!   jwt_secret: your-secret-key-here
//!   jwt_access_expiration: 3600
//!
//! log:
//!   level: info
//!   format: json
//! ```

use config as config_crate;
use serde::{Deserialize, Serialize};
use std::{num::NonZeroUsize, path::PathBuf};
use utoipa::ToSchema;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum BlobStorageConfig {
    Filesystem {
        root: PathBuf,
    },
    S3 {
        bucket: String,
        region: String,
        #[serde(default)]
        prefix: String,
        endpoint: Option<String>,
        kms_key: Option<String>,
    },
    Gcs {
        bucket: String,
        #[serde(default)]
        prefix: String,
        endpoint: Option<String>,
    },
}

impl Default for BlobStorageConfig {
    fn default() -> Self {
        Self::Filesystem {
            root: PathBuf::from("/opt/attune/blobs"),
        }
    }
}

impl BlobStorageConfig {
    fn validate(&self) -> crate::Result<()> {
        match self {
            Self::Filesystem { root } if root.as_os_str().is_empty() => Err(
                crate::Error::validation("storage filesystem root cannot be empty"),
            ),
            Self::S3 { bucket, region, .. }
                if bucket.trim().is_empty() || region.trim().is_empty() =>
            {
                Err(crate::Error::validation(
                    "storage S3 bucket and region are required",
                ))
            }
            Self::Gcs { bucket, .. } if bucket.trim().is_empty() => {
                Err(crate::Error::validation("storage GCS bucket is required"))
            }
            _ => Ok(()),
        }
    }
}

/// Custom deserializer for fields that can be either a comma-separated string or an array
mod string_or_vec {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StringOrVec {
            String(String),
            Vec(Vec<String>),
        }

        match StringOrVec::deserialize(deserializer)? {
            StringOrVec::String(s) => {
                // Split by comma and trim whitespace
                Ok(s.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect())
            }
            StringOrVec::Vec(v) => Ok(v),
        }
    }
}

/// Database configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// PostgreSQL connection URL
    #[serde(default = "default_database_url")]
    pub url: String,

    /// Maximum number of connections in the pool
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,

    /// Minimum number of connections in the pool
    #[serde(default = "default_min_connections")]
    pub min_connections: u32,

    /// Connection timeout in seconds
    #[serde(default = "default_connection_timeout")]
    pub connect_timeout: u64,

    /// Idle timeout in seconds
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout: u64,

    /// Enable SQL statement logging
    #[serde(default)]
    pub log_statements: bool,

    /// PostgreSQL schema name (defaults to "attune")
    pub schema: Option<String>,
}

fn default_database_url() -> String {
    "postgresql://postgres:postgres@localhost:5432/attune".to_string()
}

fn default_max_connections() -> u32 {
    50
}

fn default_min_connections() -> u32 {
    5
}

fn default_connection_timeout() -> u64 {
    30
}

fn default_idle_timeout() -> u64 {
    600
}

/// Message queue configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageQueueConfig {
    /// AMQP connection URL (RabbitMQ)
    #[serde(default = "default_amqp_url")]
    pub url: String,

    /// Exchange name
    #[serde(default = "default_exchange")]
    pub exchange: String,

    /// Enable dead letter queue
    #[serde(default = "default_true")]
    pub enable_dlq: bool,

    /// Message TTL in seconds
    #[serde(default = "default_message_ttl")]
    pub message_ttl: u64,
}

fn default_amqp_url() -> String {
    "amqp://guest:guest@localhost:5672/%2f".to_string()
}

fn default_exchange() -> String {
    "attune".to_string()
}

fn default_message_ttl() -> u64 {
    3600
}

fn default_true() -> bool {
    true
}

/// Server configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Networks of operator-controlled proxies allowed to supply X-Forwarded-For.
    #[serde(default, deserialize_with = "string_or_vec::deserialize")]
    pub webhook_trusted_proxies: Vec<String>,

    /// Host to bind to
    #[serde(default = "default_host")]
    pub host: String,

    /// Port to bind to
    #[serde(default = "default_port")]
    pub port: u16,

    /// Request timeout in seconds
    #[serde(default = "default_request_timeout")]
    pub request_timeout: u64,

    /// Enable CORS
    #[serde(default = "default_true")]
    pub enable_cors: bool,

    /// Allowed origins for CORS
    /// Can be specified as a comma-separated string or array
    #[serde(default, deserialize_with = "string_or_vec::deserialize")]
    pub cors_origins: Vec<String>,

    /// Maximum request body size in bytes
    #[serde(default = "default_max_body_size")]
    pub max_body_size: usize,

    /// Maximum number of items accepted by one bulk work queue enqueue request
    #[serde(default = "default_max_bulk_enqueue_items")]
    pub max_bulk_enqueue_items: usize,

    /// Maximum active execution-log SSE streams served by one API replica.
    #[serde(default = "default_execution_log_stream_global_limit")]
    pub execution_log_stream_global_limit: usize,

    /// Maximum active execution-log SSE streams for one authenticated identity.
    #[serde(default = "default_execution_log_stream_per_identity_limit")]
    pub execution_log_stream_per_identity_limit: usize,

    /// PostgreSQL admission lease lifetime in seconds.
    #[serde(default = "default_execution_log_stream_lease_seconds")]
    pub execution_log_stream_lease_seconds: u64,

    /// PostgreSQL admission lease renewal interval in seconds.
    #[serde(default = "default_execution_log_stream_heartbeat_seconds")]
    pub execution_log_stream_heartbeat_seconds: u64,

    /// Time allowed for in-flight HTTP requests to drain during shutdown.
    #[serde(default = "default_shutdown_grace_period")]
    pub shutdown_grace_period: u64,
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    8080
}

fn default_request_timeout() -> u64 {
    30
}

fn default_max_body_size() -> usize {
    10 * 1024 * 1024 // 10MB
}

fn default_max_bulk_enqueue_items() -> usize {
    1_000
}

fn default_execution_log_stream_global_limit() -> usize {
    100
}

fn default_execution_log_stream_per_identity_limit() -> usize {
    5
}

fn default_execution_log_stream_lease_seconds() -> u64 {
    45
}

fn default_execution_log_stream_heartbeat_seconds() -> u64 {
    10
}

fn default_shutdown_grace_period() -> u64 {
    25
}

/// Notifier service configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifierConfig {
    /// Host to bind to
    #[serde(default = "default_notifier_host")]
    pub host: String,

    /// Port to bind to
    #[serde(default = "default_notifier_port")]
    pub port: u16,

    /// Maximum number of concurrent WebSocket connections
    #[serde(default = "default_max_connections_notifier")]
    pub max_connections: usize,
}

fn default_notifier_host() -> String {
    "0.0.0.0".to_string()
}

fn default_notifier_port() -> u16 {
    8081
}

fn default_max_connections_notifier() -> usize {
    10000
}

/// Logging configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogConfig {
    /// Log level (trace, debug, info, warn, error)
    #[serde(default = "default_log_level")]
    pub level: String,

    /// Log format (json, pretty)
    #[serde(default = "default_log_format")]
    pub format: String,

    /// Reserved sink toggle. Services currently always emit logs to stdout/stderr;
    /// this flag is informational until alternate sinks are implemented.
    #[serde(default = "default_true")]
    pub console: bool,

    /// Reserved file sink path. File logging is not currently implemented.
    pub file: Option<PathBuf>,

    /// Mirror action and managed sensor stdout to structured process stdout.
    /// Artifact-backed runtime logs remain authoritative.
    #[serde(default)]
    pub mirror_runtime_stdout_to_stdio: bool,

    /// Mirror action and managed sensor stderr to structured process stderr.
    /// Artifact-backed runtime logs remain authoritative.
    #[serde(default)]
    pub mirror_runtime_stderr_to_stdio: bool,
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_log_format() -> String {
    "json".to_string()
}

/// Security configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    /// JWT secret key
    pub jwt_secret: Option<String>,

    /// JWT access token expiration in seconds
    #[serde(default = "default_jwt_access_expiration")]
    pub jwt_access_expiration: u64,

    /// JWT refresh token expiration in seconds
    #[serde(default = "default_jwt_refresh_expiration")]
    pub jwt_refresh_expiration: u64,

    /// Encryption key for secrets
    pub encryption_key: Option<String>,

    /// Enable authentication
    #[serde(default = "default_true")]
    pub enable_auth: bool,

    /// Allow unauthenticated self-service user registration
    #[serde(default)]
    pub allow_self_registration: bool,

    /// Optional public, plain-text notice shown before login.
    pub login_disclosure: Option<String>,

    /// Login page visibility defaults for the web UI.
    #[serde(default)]
    pub login_page: LoginPageConfig,

    /// Optional OpenID Connect configuration for browser login.
    #[serde(default)]
    pub oidc: Option<OidcConfig>,

    /// Optional LDAP configuration for username/password login against a directory.
    #[serde(default)]
    pub ldap: Option<LdapConfig>,
}

fn default_jwt_access_expiration() -> u64 {
    3600 // 1 hour
}

fn default_jwt_refresh_expiration() -> u64 {
    604800 // 7 days
}

/// Web login page configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginPageConfig {
    /// Show the local username/password form by default.
    #[serde(default = "default_true")]
    pub show_local_login: bool,

    /// Show the OIDC/SSO option by default when configured.
    #[serde(default = "default_true")]
    pub show_oidc_login: bool,

    /// Show the LDAP option by default when configured.
    #[serde(default = "default_true")]
    pub show_ldap_login: bool,
}

impl Default for LoginPageConfig {
    fn default() -> Self {
        Self {
            show_local_login: true,
            show_oidc_login: true,
            show_ldap_login: true,
        }
    }
}

/// Public image URLs for installation branding in the web UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct BrandingConfig {
    /// Logo for the sign-in page and expanded sidebar.
    pub logo_url: Option<String>,
    /// Compact logo for the collapsed sidebar.
    pub icon_url: Option<String>,
    /// Browser tab icon.
    pub favicon_url: Option<String>,
    /// Tiled watermark for the workflow builder canvas.
    pub workflow_watermark_url: Option<String>,
}

impl BrandingConfig {
    fn validate(&self) -> crate::Result<()> {
        for (field, value) in [
            ("logo_url", &self.logo_url),
            ("icon_url", &self.icon_url),
            ("favicon_url", &self.favicon_url),
            ("workflow_watermark_url", &self.workflow_watermark_url),
        ] {
            if let Some(value) = value {
                let same_origin_path = value.starts_with('/') && !value.starts_with("//");
                let https_url = value.starts_with("https://")
                    && url::Url::parse(value).is_ok_and(|url| {
                        url.has_host() && url.username().is_empty() && url.password().is_none()
                    });
                if (!same_origin_path && !https_url)
                    || value.contains('\\')
                    || value.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(crate::Error::validation(format!(
                        "branding.{field} must be a same-origin absolute path or an HTTPS URL without credentials"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// OpenID Connect configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcConfig {
    /// Enable OpenID Connect login flow.
    #[serde(default)]
    pub enabled: bool,

    /// OpenID Provider discovery document URL.
    /// Required when `enabled` is true; ignored otherwise.
    #[serde(default)]
    pub discovery_url: Option<String>,

    /// Client ID registered with the provider.
    /// Required when `enabled` is true; ignored otherwise.
    #[serde(default)]
    pub client_id: Option<String>,

    /// Provider name used in login-page overrides such as `?auth=<provider_name>`.
    #[serde(default = "default_oidc_provider_name")]
    pub provider_name: String,

    /// User-facing provider label shown on the login page.
    pub provider_label: Option<String>,

    /// Optional icon URL shown beside the provider label on the login page.
    pub provider_icon_url: Option<String>,

    /// Client secret. Required for confidential clients; omit for public clients
    /// that use PKCE-only (e.g., Okta browser-type apps with `pkce_required=true`).
    pub client_secret: Option<String>,

    /// Redirect URI registered with the provider.
    /// Required when `enabled` is true; ignored otherwise.
    /// HTTP is allowed only for loopback callbacks outside production.
    #[serde(default)]
    pub redirect_uri: Option<String>,

    /// Optional post-logout redirect URI.
    pub post_logout_redirect_uri: Option<String>,

    /// Optional requested scopes in addition to `openid email profile`.
    #[serde(default)]
    pub scopes: Vec<String>,

    /// Require a groups claim even when the provider does not use a groups scope.
    /// Requesting the groups scope also requires the claim, including an empty list.
    #[serde(default)]
    pub require_groups: bool,

    /// Optional separately registered device client. Omit to reuse the web client.
    /// Its verified subjects bind to the primary client identity realm.
    #[serde(default)]
    pub device_client: Option<OidcDeviceClientConfig>,
}

impl OidcConfig {
    /// Validate the callback URL while retaining its exact registered spelling
    /// for the authorization and token requests.
    pub fn browser_redirect_uri(&self, production: bool) -> crate::Result<&str> {
        let raw = self
            .redirect_uri
            .as_deref()
            .filter(|uri| !uri.trim().is_empty())
            .ok_or_else(|| {
                crate::Error::validation("OIDC redirect URI is required when OIDC is enabled")
            })?;
        let invalid = || {
            crate::Error::validation(
                "OIDC redirect URI must be an absolute HTTP(S) URL without credentials or a fragment",
            )
        };
        let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
        if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
            || rest.is_empty()
            || rest.starts_with('/')
            || raw.contains('\\')
            || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(invalid());
        }
        let uri = url::Url::parse(raw).map_err(|_| invalid())?;
        if !uri.username().is_empty() || uri.password().is_some() || uri.fragment().is_some() {
            return Err(invalid());
        }
        let loopback = match uri.host().ok_or_else(invalid)? {
            url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip.is_loopback(),
        };
        if uri.scheme() == "http" && (production || !loopback) {
            return Err(crate::Error::validation(
                "OIDC redirect URI must use HTTPS except for loopback callbacks outside production",
            ));
        }
        Ok(raw)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcDeviceClientConfig {
    pub client_id: String,
    /// Omit for a public native client. Never inherits the web client's secret.
    pub client_secret: Option<String>,
}

fn default_oidc_provider_name() -> String {
    "oidc".to_string()
}

/// LDAP authentication configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LdapConfig {
    /// Enable LDAP login flow.
    #[serde(default)]
    pub enabled: bool,

    /// LDAP server URL (e.g., "ldap://ldap.example.com:389" or "ldaps://ldap.example.com:636").
    /// Required when `enabled` is true; ignored otherwise.
    #[serde(default)]
    pub url: Option<String>,

    /// Bind DN template. Use `{login}` as placeholder for the user-supplied login.
    /// Example: "uid={login},ou=users,dc=example,dc=com"
    /// If not set, an anonymous bind is attempted first to search for the user.
    pub bind_dn_template: Option<String>,

    /// Base DN for user searches when bind_dn_template is not set.
    /// Example: "ou=users,dc=example,dc=com"
    pub user_search_base: Option<String>,

    /// LDAP search filter template. Use `{login}` as placeholder.
    /// Default: "(uid={login})"
    #[serde(default = "default_ldap_user_filter")]
    pub user_filter: String,

    /// DN of a service account used to search for users (required when using search-based auth).
    pub search_bind_dn: Option<String>,

    /// Password for the search service account.
    pub search_bind_password: Option<String>,

    /// LDAP attribute to use as the login name. Default: "uid"
    #[serde(default = "default_ldap_login_attr")]
    pub login_attr: String,

    /// LDAP attribute to use as the email. Default: "mail"
    #[serde(default = "default_ldap_email_attr")]
    pub email_attr: String,

    /// LDAP attribute to use as the display name. Default: "cn"
    #[serde(default = "default_ldap_display_name_attr")]
    pub display_name_attr: String,

    /// LDAP attribute that contains group membership. Default: "memberOf"
    #[serde(default = "default_ldap_group_attr")]
    pub group_attr: String,

    /// Whether to use STARTTLS. Default: false
    #[serde(default)]
    pub starttls: bool,

    /// Whether to skip TLS certificate verification (insecure!). Default: false
    #[serde(default)]
    pub danger_skip_tls_verify: bool,

    /// Provider name used in login-page overrides such as `?auth=<provider_name>`.
    #[serde(default = "default_ldap_provider_name")]
    pub provider_name: String,

    /// User-facing provider label shown on the login page.
    pub provider_label: Option<String>,

    /// Optional icon URL shown beside the provider label on the login page.
    pub provider_icon_url: Option<String>,
}

fn default_ldap_provider_name() -> String {
    "ldap".to_string()
}

fn default_ldap_user_filter() -> String {
    "(uid={login})".to_string()
}

fn default_ldap_login_attr() -> String {
    "uid".to_string()
}

fn default_ldap_email_attr() -> String {
    "mail".to_string()
}

fn default_ldap_display_name_attr() -> String {
    "cn".to_string()
}

fn default_ldap_group_attr() -> String {
    "memberOf".to_string()
}

/// Bounded persistent worker spool. Node/volume loss makes pending logs incomplete.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LogDeliveryConfig {
    pub enabled: bool,
    /// Optional private persistent root; defaults below runtime_envs_dir.
    pub spool_dir: Option<String>,
    /// File containing a dedicated worker spool key. Keep it stable with the spool.
    pub spool_key_file: Option<PathBuf>,
    pub max_spool_bytes: u64,
    pub max_finalizers: usize,
}
impl Default for LogDeliveryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            spool_dir: None,
            spool_key_file: None,
            max_spool_bytes: 1024 * 1024 * 1024,
            max_finalizers: 64,
        }
    }
}
/// Worker configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConfig {
    /// Persistent local custody for asynchronous object logs. Shared-file logs
    /// retain synchronous delivery. Local custody requires an encryption key.
    #[serde(default)]
    pub log_delivery: LogDeliveryConfig,

    /// Exact parent environment names to expose to actions and dependency installers.
    #[serde(default)]
    pub passthrough_env: Vec<String>,

    /// Worker name/identifier (optional, defaults to hostname)
    pub name: Option<String>,

    /// Worker type (local, remote, container)
    pub worker_type: Option<crate::models::WorkerType>,

    /// Runtime ID this worker is associated with
    pub runtime_id: Option<i64>,

    /// Worker host (optional, defaults to hostname)
    pub host: Option<String>,

    /// Worker port
    pub port: Option<i32>,

    /// Worker capabilities (runtimes, max_concurrent_executions, etc.)
    /// Can be overridden by ATTUNE_WORKER_RUNTIMES environment variable
    pub capabilities: Option<std::collections::HashMap<String, serde_json::Value>>,

    /// Worker placement labels used by executor scheduling constraints.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,

    /// Worker taints that require matching action tolerations.
    #[serde(default)]
    pub taints: Vec<crate::scheduling::WorkerTaint>,

    /// Maximum concurrent tasks
    #[serde(default = "default_max_concurrent_tasks")]
    pub max_concurrent_tasks: usize,

    /// Heartbeat interval in seconds
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval: u64,

    /// Task timeout in seconds
    #[serde(default = "default_task_timeout")]
    pub task_timeout: u64,

    /// Maximum stdout size in bytes (default 10MB)
    #[serde(default = "default_max_stdout_bytes")]
    pub max_stdout_bytes: usize,

    /// Maximum stderr size in bytes (default 10MB)
    #[serde(default = "default_max_stderr_bytes")]
    pub max_stderr_bytes: usize,

    /// Retention policy for per-execution stdout/stderr log artifacts (default: keep 7 days).
    #[serde(default = "default_execution_log_retention_policy")]
    pub execution_log_retention_policy: crate::models::enums::RetentionPolicyType,

    /// Retention limit for per-execution stdout/stderr log artifacts (default: 7 days).
    /// Interpreted according to `execution_log_retention_policy`.
    #[serde(default = "default_execution_log_retention_limit")]
    pub execution_log_retention_limit: i32,

    /// Execution drain budget in seconds, including up to five seconds for forced cancellation.
    #[serde(default = "default_shutdown_timeout")]
    pub shutdown_timeout: Option<u64>,

    /// Enable log streaming instead of buffering
    #[serde(default = "default_true")]
    pub stream_logs: bool,
}

fn default_max_concurrent_tasks() -> usize {
    10
}

fn default_heartbeat_interval() -> u64 {
    30
}

/// Worker and native agent default, including the cancellation cleanup reserve.
pub const DEFAULT_WORKER_SHUTDOWN_TIMEOUT_SECS: u64 = 90;

fn default_shutdown_timeout() -> Option<u64> {
    Some(DEFAULT_WORKER_SHUTDOWN_TIMEOUT_SECS)
}

fn default_task_timeout() -> u64 {
    300 // 5 minutes
}

fn default_max_stdout_bytes() -> usize {
    10 * 1024 * 1024 // 10MB
}

fn default_max_stderr_bytes() -> usize {
    10 * 1024 * 1024 // 10MB
}

fn default_execution_log_retention_policy() -> crate::models::enums::RetentionPolicyType {
    crate::models::enums::RetentionPolicyType::Days
}

fn default_execution_log_retention_limit() -> i32 {
    7
}

/// Sensor service configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensorConfig {
    /// Exact parent environment names to expose to sensors and dependency installers.
    #[serde(default)]
    pub passthrough_env: Vec<String>,

    /// Notifier websocket client URL. Secure `wss://` is required unless the
    /// URL is loopback or `allow_insecure_notifier_ws` is explicitly enabled.
    pub notifier_ws_url: Option<String>,

    /// Allow the sensor client to connect to a non-loopback `ws://` endpoint. // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Documentation for the explicit insecure-transport opt-in, not a connection endpoint.
    #[serde(default)]
    pub allow_insecure_notifier_ws: bool,

    /// Exact trusted HTTP origin for sensor artifact requests, including its port.
    /// Without this exception, the sensor artifact API must use HTTPS.
    pub insecure_artifact_http_origin: Option<String>,

    /// Sensor worker name/identifier (optional, defaults to hostname)
    pub worker_name: Option<String>,

    /// Sensor worker host (optional, defaults to hostname)
    pub host: Option<String>,

    /// Sensor worker capabilities (runtimes, max_concurrent_sensors, etc.)
    /// Can be overridden by ATTUNE_SENSOR_RUNTIMES environment variable
    pub capabilities: Option<std::collections::HashMap<String, serde_json::Value>>,

    /// Sensor worker placement labels used by sensor scheduling constraints.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,

    /// Sensor worker taints that require matching sensor tolerations.
    #[serde(default)]
    pub taints: Vec<crate::scheduling::WorkerTaint>,

    /// Maximum concurrent sensors
    pub max_concurrent_sensors: Option<usize>,

    /// Heartbeat interval in seconds
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval: u64,

    /// Sensor poll interval in seconds
    #[serde(default = "default_sensor_poll_interval")]
    pub poll_interval: u64,

    /// Sensor execution timeout in seconds
    #[serde(default = "default_sensor_timeout")]
    pub sensor_timeout: u64,

    /// Graceful shutdown timeout in seconds
    #[serde(default = "default_sensor_shutdown_timeout")]
    pub shutdown_timeout: u64,
}

fn default_sensor_poll_interval() -> u64 {
    30
}

fn default_sensor_timeout() -> u64 {
    30
}

fn default_sensor_shutdown_timeout() -> u64 {
    30
}

/// Exact source origins mapped to HTTP headers for registry archives and Git clones.
pub type RegistrySourceHeaders =
    std::collections::HashMap<String, std::collections::HashMap<String, String>>;

/// Pack registry index configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryIndexConfig {
    /// Registry index URL (https://, http://, or file://)
    pub url: String,

    /// Registry priority (lower number = higher priority)
    #[serde(default = "default_registry_priority")]
    pub priority: u32,

    /// Whether this registry is enabled
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Human-readable registry name
    pub name: Option<String>,

    /// Custom HTTP headers for the index and its same-origin registry sources.
    /// Never inherited by cross-origin sources or direct installs.
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,

    /// Exact HTTPS origins mapped to archive/Git headers. Same-origin values
    /// override index headers; other origins receive only their own headers.
    #[serde(default)]
    pub source_headers: RegistrySourceHeaders,
}

fn default_registry_priority() -> u32 {
    100
}

/// Pack registry configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackRegistryConfig {
    /// Enable pack registry system
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// List of registry indices
    #[serde(default)]
    pub indices: Vec<RegistryIndexConfig>,

    /// Cache TTL in seconds (how long to cache index files)
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl: u64,

    /// Enable registry index caching
    #[serde(default = "default_true")]
    pub cache_enabled: bool,

    /// Download timeout in seconds
    #[serde(default = "default_registry_timeout")]
    pub timeout: u64,

    /// Verify checksums during installation
    #[serde(default = "default_true")]
    pub verify_checksums: bool,

    /// Permit direct remote Git/archive installs without registry-supplied checksums.
    #[serde(default)]
    pub allow_unverified_direct_remote_installs: bool,

    /// Public DNS names approved for registry indices and pack sources.
    #[serde(default = "default_pack_registry_approved_public_hosts")]
    pub approved_public_hosts: Vec<String>,

    /// Hostnames or IP literals explicitly approved for private/special networks.
    #[serde(default)]
    pub approved_private_hosts: Vec<String>,

    /// Private/special network ranges explicitly approved for pack traffic.
    #[serde(default)]
    pub approved_private_cidrs: Vec<String>,

    /// Allow HTTP (non-HTTPS) registries
    #[serde(default)]
    pub allow_http: bool,

    /// TCP connection timeout in seconds.
    #[serde(default = "default_registry_connect_timeout")]
    pub connect_timeout: u64,

    /// Maximum registry index response size in bytes.
    #[serde(default = "default_registry_index_max_bytes")]
    pub index_max_bytes: u64,

    /// Maximum pack archive response size in bytes.
    #[serde(default = "default_registry_archive_max_bytes")]
    pub archive_max_bytes: u64,
}

fn default_cache_ttl() -> u64 {
    3600 // 1 hour
}

fn default_registry_timeout() -> u64 {
    120 // 2 minutes
}

fn default_registry_connect_timeout() -> u64 {
    10
}

fn default_registry_index_max_bytes() -> u64 {
    10 * 1024 * 1024
}

fn default_registry_archive_max_bytes() -> u64 {
    100 * 1024 * 1024
}

fn default_pack_registry_approved_public_hosts() -> Vec<String> {
    [
        "raw.githubusercontent.com",
        "github.com",
        "codeload.github.com",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

impl Default for PackRegistryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            indices: Vec::new(),
            cache_ttl: default_cache_ttl(),
            cache_enabled: true,
            timeout: default_registry_timeout(),
            verify_checksums: true,
            allow_unverified_direct_remote_installs: false,
            approved_public_hosts: default_pack_registry_approved_public_hosts(),
            approved_private_hosts: Vec::new(),
            approved_private_cidrs: Vec::new(),
            allow_http: false,
            connect_timeout: default_registry_connect_timeout(),
            index_max_bytes: default_registry_index_max_bytes(),
            archive_max_bytes: default_registry_archive_max_bytes(),
        }
    }
}

/// Agent binary distribution configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Directory containing agent binary files
    pub binary_dir: String,
    /// Optional bootstrap token for authenticating agent binary downloads
    pub bootstrap_token: Option<String>,
}

/// Configuration for artifact file transport.
///
/// Controls how file content (not metadata) is transferred between
/// workers/sensors and the API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactsConfig {
    /// Operator-owned native storage management API for explicit legacy audits.
    /// Absent configuration leaves an invokable, diagnosed manual quarantine.
    #[serde(default)]
    pub legacy_audit_controller: Option<LegacyAuditControllerConfig>,
    /// Transport mode: "auto" (default), "volume", or "api".
    ///
    /// - `auto`: detect shared volume via sentinel file, fall back to API
    /// - `volume`: always use shared filesystem
    /// - `api`: always use HTTP API for file transfer
    #[serde(default)]
    pub transport: crate::artifact_transport::TransportMode,

    /// Maximum file upload size in bytes for API transport (default: 100 MB).
    #[serde(default = "default_max_upload_size")]
    pub max_upload_size: u64,

    /// Per-API-instance budget for protected file codec/response buffers.
    #[serde(default = "default_protected_file_memory_budget_bytes")]
    pub protected_file_memory_budget_bytes: u64,
    /// Maximum active file publications/whole-file plaintext responses.
    #[serde(default = "default_file_transfer_concurrency")]
    pub file_transfer_concurrency: usize,

    /// Buffer flush interval in milliseconds for streaming writes (default: 500).
    #[serde(default = "default_flush_interval_ms")]
    pub flush_interval_ms: u64,

    /// Maximum buffered bytes per immutable log segment.
    #[serde(default = "default_log_segment_max_bytes")]
    pub log_segment_max_bytes: usize,

    /// Initial immutable log segment size before sustained output grows it.
    #[serde(default = "default_log_segment_initial_bytes")]
    pub log_segment_initial_bytes: usize,

    /// Total attempts for a retryable immutable segment commit or log seal.
    #[serde(default = "default_log_segment_retry_max_attempts")]
    pub log_segment_retry_max_attempts: u32,

    /// Deadline for each immutable segment commit or log seal attempt.
    #[serde(default = "default_log_segment_retry_attempt_timeout_ms")]
    pub log_segment_retry_attempt_timeout_ms: u64,

    /// Initial retry delay for immutable segment commits and log seals.
    #[serde(default = "default_log_segment_retry_initial_backoff_ms")]
    pub log_segment_retry_initial_backoff_ms: u64,

    /// Maximum retry delay for immutable segment commits and log seals.
    #[serde(default = "default_log_segment_retry_max_backoff_ms")]
    pub log_segment_retry_max_backoff_ms: u64,

    /// Total time allowed to drain and seal runtime logs after process exit.
    #[serde(default = "default_log_finalization_timeout_ms")]
    pub log_finalization_timeout_ms: u64,

    /// Sensor log rotation: max bytes per log file (default: 10 MB).
    #[serde(default = "default_sensor_log_max_bytes")]
    pub sensor_log_max_bytes: u64,

    /// Sensor log rotation: number of rotated files to keep (default: 4).
    #[serde(default = "default_sensor_log_max_files")]
    pub sensor_log_max_files: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyAuditControllerConfig {
    /// HTTPS management endpoint, not the S3 data endpoint or a caller URL.
    pub endpoint: String,
    pub issuer: String,
    pub audience: String,
    /// Pinned RS256 public key. This must not be an execution JWT signing key.
    pub verification_key_file: PathBuf,
    /// PEM client certificate and private key for management API mutual TLS.
    pub client_identity_file: PathBuf,
    pub ca_certificate_file: PathBuf,
}

/// Configuration for pack file transport and publication policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacksConfig {
    /// Operator-trusted API-host sources. Empty disables HTTP local ingestion.
    #[serde(default)]
    pub local_source_roots: Vec<std::path::PathBuf>,

    /// Transport mode: "auto" for local compatibility, "volume", or "api".
    #[serde(default)]
    pub transport: crate::artifact_transport::TransportMode,

    /// Policy for accepting a new digest under an existing pack version.
    #[serde(default)]
    pub republish: PackRepublishConfig,
}

impl Default for PacksConfig {
    fn default() -> Self {
        Self {
            local_source_roots: Vec::new(),
            transport: crate::artifact_transport::TransportMode::Auto,
            republish: PackRepublishConfig::default(),
        }
    }
}

impl PacksConfig {
    pub fn allows_version_republish(&self, version: &str) -> bool {
        self.republish.allows_version_republish(version)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackRepublishMode {
    #[default]
    Off,
    On,
    Suffix,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PackRepublishConfig {
    /// Off rejects new digests; on allows them for any valid semantic version.
    pub mode: PackRepublishMode,
    /// Suffix mode matches this literal, case-sensitive version ending.
    pub suffix: String,
}

impl Default for PackRepublishConfig {
    fn default() -> Self {
        Self {
            mode: PackRepublishMode::Off,
            suffix: "-dev".to_string(),
        }
    }
}

impl PackRepublishConfig {
    pub fn validate(&self) -> crate::Result<()> {
        if self.suffix.is_empty() || self.suffix.chars().any(char::is_whitespace) {
            return Err(crate::Error::configuration(
                "packs.republish.suffix must be non-empty and contain no whitespace",
            ));
        }
        Ok(())
    }

    pub fn allows_version_republish(&self, version: &str) -> bool {
        if semver::Version::parse(version).is_err() {
            return false;
        }
        match self.mode {
            PackRepublishMode::Off => false,
            PackRepublishMode::On => true,
            PackRepublishMode::Suffix => self.validate().is_ok() && version.ends_with(&self.suffix),
        }
    }
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self {
            legacy_audit_controller: None,
            transport: crate::artifact_transport::TransportMode::Auto,
            max_upload_size: default_max_upload_size(),
            protected_file_memory_budget_bytes: default_protected_file_memory_budget_bytes(),
            file_transfer_concurrency: default_file_transfer_concurrency(),
            flush_interval_ms: default_flush_interval_ms(),
            log_segment_max_bytes: default_log_segment_max_bytes(),
            log_segment_initial_bytes: default_log_segment_initial_bytes(),
            log_segment_retry_max_attempts: default_log_segment_retry_max_attempts(),
            log_segment_retry_attempt_timeout_ms: default_log_segment_retry_attempt_timeout_ms(),
            log_segment_retry_initial_backoff_ms: default_log_segment_retry_initial_backoff_ms(),
            log_segment_retry_max_backoff_ms: default_log_segment_retry_max_backoff_ms(),
            log_finalization_timeout_ms: default_log_finalization_timeout_ms(),
            sensor_log_max_bytes: default_sensor_log_max_bytes(),
            sensor_log_max_files: default_sensor_log_max_files(),
        }
    }
}

impl ArtifactsConfig {
    pub fn validate_file_memory(&self) -> crate::Result<()> {
        let minimum = crate::runtime_file_body::allocation_budget(self.max_upload_size)
            .ok_or_else(|| {
                crate::Error::configuration(
                    "artifacts.max_upload_size exceeds codec allocation accounting",
                )
            })?;
        if self.protected_file_memory_budget_bytes < minimum
            || !self
                .protected_file_memory_budget_bytes
                .is_multiple_of(1024 * 1024)
            || self.protected_file_memory_budget_bytes / (1024 * 1024) > u32::MAX as u64
            || self.file_transfer_concurrency == 0
            || self.file_transfer_concurrency > 1024
        {
            return Err(crate::Error::configuration(format!("artifacts.protected_file_memory_budget_bytes must cover {minimum} bytes for max_upload_size in whole MiB units and fit u32 permits; file_transfer_concurrency must be 1..=1024. Provision memory explicitly rather than lowering file authority or allocating unbounded buffers")));
        }
        Ok(())
    }
    pub fn log_segment_writer_config(&self) -> crate::log_stream::SegmentedLogConfig {
        crate::log_stream::SegmentedLogConfig {
            initial_segment_bytes: self.log_segment_initial_bytes,
            max_segment_bytes: self.log_segment_max_bytes,
            flush_interval_ms: self.flush_interval_ms,
            retry_max_attempts: self.log_segment_retry_max_attempts,
            retry_attempt_timeout_ms: self.log_segment_retry_attempt_timeout_ms,
            retry_initial_backoff_ms: self.log_segment_retry_initial_backoff_ms,
            retry_max_backoff_ms: self.log_segment_retry_max_backoff_ms,
            finalization_timeout_ms: self.log_finalization_timeout_ms,
        }
    }
}

fn default_max_upload_size() -> u64 {
    100 * 1024 * 1024 // 100 MB
}
fn default_protected_file_memory_budget_bytes() -> u64 {
    2 * 1024 * 1024 * 1024
}
fn default_file_transfer_concurrency() -> usize {
    4
}

fn default_flush_interval_ms() -> u64 {
    500
}

fn default_log_segment_max_bytes() -> usize {
    1024 * 1024
}

fn default_log_segment_initial_bytes() -> usize {
    64 * 1024
}

fn default_log_segment_retry_max_attempts() -> u32 {
    5
}

fn default_log_segment_retry_attempt_timeout_ms() -> u64 {
    10_000
}

fn default_log_segment_retry_initial_backoff_ms() -> u64 {
    100
}

fn default_log_segment_retry_max_backoff_ms() -> u64 {
    2_000
}

fn default_log_finalization_timeout_ms() -> u64 {
    60_000
}

fn default_sensor_log_max_bytes() -> u64 {
    10 * 1024 * 1024 // 10 MB
}

fn default_sensor_log_max_files() -> u32 {
    4
}

/// Runtime database row retention settings.
///
/// A target with `max_age_seconds: None` keeps rows forever (purging disabled).
/// A target with `max_age_seconds: Some(n)` purges rows older than `n` seconds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct RetentionTargetConfig {
    /// Maximum row age in seconds. `None` means keep forever (no purging).
    #[serde(default)]
    pub max_age_seconds: Option<u64>,
}

impl RetentionTargetConfig {
    pub fn with_days(days: u64) -> Self {
        Self {
            max_age_seconds: Some(days * 24 * 60 * 60),
        }
    }

    pub fn keep_forever() -> Self {
        Self {
            max_age_seconds: None,
        }
    }
}

/// Per-table runtime retention targets.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct RetentionTargetsConfig {
    #[serde(default = "default_retention_events")]
    pub events: RetentionTargetConfig,
    #[serde(default = "default_retention_enforcements")]
    pub enforcements: RetentionTargetConfig,
    #[serde(default = "default_retention_executions")]
    pub executions: RetentionTargetConfig,
    #[serde(default = "default_retention_execution_history")]
    pub execution_history: RetentionTargetConfig,
    #[serde(default = "default_retention_worker_history")]
    pub worker_history: RetentionTargetConfig,
    #[serde(default = "default_retention_sensor_process_history")]
    pub sensor_process_history: RetentionTargetConfig,
    #[serde(default = "default_retention_audit_events")]
    pub audit_events: RetentionTargetConfig,
    #[serde(default = "default_retention_notifications")]
    pub notifications: RetentionTargetConfig,
    #[serde(default = "default_retention_webhook_event_logs")]
    pub webhook_event_logs: RetentionTargetConfig,
    #[serde(default = "default_retention_inquiries")]
    pub inquiries: RetentionTargetConfig,
    #[serde(default = "default_retention_work_queue_items")]
    pub work_queue_items: RetentionTargetConfig,
    #[serde(default = "default_retention_work_queue_dispatches")]
    pub work_queue_dispatches: RetentionTargetConfig,
    #[serde(default = "default_retention_pack_test_executions")]
    pub pack_test_executions: RetentionTargetConfig,
    #[serde(default = "default_retention_execution_admission")]
    pub execution_admission: RetentionTargetConfig,
    #[serde(default = "default_retention_workers")]
    pub workers: RetentionTargetConfig,
    #[serde(default = "default_retention_sensor_processes")]
    pub sensor_processes: RetentionTargetConfig,
}

impl Default for RetentionTargetsConfig {
    fn default() -> Self {
        Self {
            events: default_retention_events(),
            enforcements: default_retention_enforcements(),
            executions: default_retention_executions(),
            execution_history: default_retention_execution_history(),
            worker_history: default_retention_worker_history(),
            sensor_process_history: default_retention_sensor_process_history(),
            audit_events: default_retention_audit_events(),
            notifications: default_retention_notifications(),
            webhook_event_logs: default_retention_webhook_event_logs(),
            inquiries: default_retention_inquiries(),
            work_queue_items: default_retention_work_queue_items(),
            work_queue_dispatches: default_retention_work_queue_dispatches(),
            pack_test_executions: default_retention_pack_test_executions(),
            execution_admission: default_retention_execution_admission(),
            workers: default_retention_workers(),
            sensor_processes: default_retention_sensor_processes(),
        }
    }
}

fn retention_days(days: u64) -> RetentionTargetConfig {
    RetentionTargetConfig::with_days(days)
}

fn default_retention_events() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_enforcements() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_executions() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_execution_history() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_worker_history() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_sensor_process_history() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_audit_events() -> RetentionTargetConfig {
    retention_days(90)
}

fn default_retention_notifications() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_webhook_event_logs() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_inquiries() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_work_queue_items() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_work_queue_dispatches() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_pack_test_executions() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_execution_admission() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_workers() -> RetentionTargetConfig {
    retention_days(30)
}

fn default_retention_sensor_processes() -> RetentionTargetConfig {
    retention_days(30)
}

/// Bounded native partition and hourly-summary maintenance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
#[serde(default)]
pub struct NativeMaintenanceConfig {
    pub enabled: bool,
    pub partition_interval_seconds: u64,
    pub summary_interval_seconds: u64,
    pub partition_lookahead_days: i64,
    pub max_partition_operations_per_cycle: i64,
    pub default_repair_row_limit: i64,
    pub lock_timeout_milliseconds: u64,
    pub operation_timeout_milliseconds: u64,
    pub max_partition_cycle_milliseconds: u64,
    pub max_summary_buckets_per_cycle: i64,
    pub max_summary_invalidations_per_bucket: i64,
    pub summary_bootstrap_hours: i64,
    pub max_summary_cycle_milliseconds: u64,
}

impl Default for NativeMaintenanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            partition_interval_seconds: 3600,
            summary_interval_seconds: 300,
            partition_lookahead_days: 7,
            max_partition_operations_per_cycle: 32,
            default_repair_row_limit: 1000,
            lock_timeout_milliseconds: 250,
            operation_timeout_milliseconds: 1000,
            max_partition_cycle_milliseconds: 5000,
            max_summary_buckets_per_cycle: 128,
            max_summary_invalidations_per_bucket: 10_000,
            summary_bootstrap_hours: 24,
            max_summary_cycle_milliseconds: 5000,
        }
    }
}

impl NativeMaintenanceConfig {
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (name, value) in [
            (
                "partition_interval_seconds",
                self.partition_interval_seconds,
            ),
            ("summary_interval_seconds", self.summary_interval_seconds),
            ("lock_timeout_milliseconds", self.lock_timeout_milliseconds),
            (
                "operation_timeout_milliseconds",
                self.operation_timeout_milliseconds,
            ),
            (
                "max_partition_cycle_milliseconds",
                self.max_partition_cycle_milliseconds,
            ),
            (
                "max_summary_cycle_milliseconds",
                self.max_summary_cycle_milliseconds,
            ),
        ] {
            if value == 0 || value > i64::MAX as u64 {
                return Err(format!(
                    "native_maintenance.{name} must be a positive BIGINT"
                ));
            }
        }
        for (name, value) in [
            ("partition_lookahead_days", self.partition_lookahead_days),
            (
                "max_partition_operations_per_cycle",
                self.max_partition_operations_per_cycle,
            ),
            ("default_repair_row_limit", self.default_repair_row_limit),
            (
                "max_summary_buckets_per_cycle",
                self.max_summary_buckets_per_cycle,
            ),
            (
                "max_summary_invalidations_per_bucket",
                self.max_summary_invalidations_per_bucket,
            ),
            ("summary_bootstrap_hours", self.summary_bootstrap_hours),
        ] {
            if value <= 0 {
                return Err(format!("native_maintenance.{name} must be positive"));
            }
        }
        if self.default_repair_row_limit == i64::MAX {
            return Err(
                "native_maintenance.default_repair_row_limit must be below BIGINT maximum"
                    .to_string(),
            );
        }
        for (name, value) in [
            ("lock_timeout_milliseconds", self.lock_timeout_milliseconds),
            (
                "operation_timeout_milliseconds",
                self.operation_timeout_milliseconds,
            ),
        ] {
            if value > i32::MAX as u64 {
                return Err(format!(
                    "native_maintenance.{name} exceeds PostgreSQL's timeout range"
                ));
            }
        }
        Ok(())
    }
}

/// Supervisor-owned runtime retention configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct RetentionConfig {
    /// Enable runtime row retention globally.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// How often the supervisor runs retention, in seconds.
    #[serde(default = "default_retention_check_interval_seconds")]
    pub check_interval_seconds: u64,

    /// Maximum rows to delete in each committed batch.
    #[serde(default = "default_retention_batch_size")]
    pub batch_size: i64,

    /// Maximum committed batches per target per cycle. Each target can delete
    /// at most batch_size * max_batches_per_target rows per cycle.
    #[serde(default = "default_retention_max_batches_per_target")]
    pub max_batches_per_target: i64,

    /// Report candidate rows without deleting them.
    #[serde(default)]
    pub dry_run: bool,

    /// Advisory lock key used to make accidental multi-supervisor deployments safe.
    #[serde(default = "default_retention_advisory_lock_key")]
    pub advisory_lock_key: i64,

    /// Per-target retention settings.
    #[serde(default)]
    pub targets: RetentionTargetsConfig,

    /// Cache generation/entry retention and freshness maintenance. Persisted
    /// with the runtime retention singleton and reloaded every cycle.
    #[serde(default)]
    pub cache_retention: CacheRetentionConfig,

    /// Independent native partition/summary jobs. Persisted and reloaded with
    /// retention settings; raw reads remain available during materialization.
    #[serde(default)]
    pub native_maintenance: NativeMaintenanceConfig,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_seconds: default_retention_check_interval_seconds(),
            batch_size: default_retention_batch_size(),
            max_batches_per_target: default_retention_max_batches_per_target(),
            dry_run: false,
            advisory_lock_key: default_retention_advisory_lock_key(),
            targets: RetentionTargetsConfig::default(),
            cache_retention: CacheRetentionConfig::default(),
            native_maintenance: NativeMaintenanceConfig::default(),
        }
    }
}

fn default_retention_check_interval_seconds() -> u64 {
    3600
}

fn default_retention_batch_size() -> i64 {
    1000
}

fn default_retention_max_batches_per_target() -> i64 {
    // Provisional capacity: 100,000 rows per target per hourly cycle.
    // Confirm against the declared ingestion/backlog workload before rollout.
    100
}

fn default_retention_advisory_lock_key() -> i64 {
    7_821_001
}

/// Supervisor maintenance jobs beyond runtime row retention.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupervisorMaintenanceConfig {
    /// Master switch for non-retention supervisor maintenance jobs.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Delete expired artifact versions according to per-artifact time policies.
    #[serde(default = "default_true")]
    pub artifact_cleanup_enabled: bool,

    /// Maximum expired artifact versions to clean per supervisor cycle.
    #[serde(default = "default_artifact_cleanup_batch_size")]
    pub artifact_cleanup_batch_size: i64,

    /// Enable bounded retention of inactive pack releases.
    #[serde(default = "default_true")]
    pub pack_release_retention_enabled: bool,

    /// Number of newest inactive releases retained for each pack.
    #[serde(default = "default_pack_release_newest_inactive")]
    pub pack_release_newest_inactive: i64,

    /// Minimum rollback period after a release becomes inactive.
    #[serde(default = "default_pack_release_rollback_seconds")]
    pub pack_release_rollback_seconds: u64,

    /// Maximum inactive releases removed in one cycle.
    #[serde(default = "default_pack_release_cleanup_batch_size")]
    pub pack_release_cleanup_batch_size: i64,

    /// Age at which an unfinished object upload is treated as abandoned.
    #[serde(default = "default_object_upload_abandon_seconds")]
    pub object_upload_abandon_seconds: u64,

    /// Delay between marking an object unreferenced and deleting its exact version.
    #[serde(default = "default_object_delete_grace_seconds")]
    pub object_delete_grace_seconds: u64,

    /// Period for retaining filesystem sources after storage migration.
    #[serde(default = "default_storage_rollback_snapshot_seconds")]
    pub storage_rollback_snapshot_seconds: u64,

    /// Detect stuck executions, queue leases, dispatches, and retention lag.
    #[serde(default = "default_true")]
    pub monitoring_enabled: bool,

    /// Apply guarded corrective actions for stale runtime state.
    #[serde(default = "default_true")]
    pub corrective_actions_enabled: bool,

    /// Optional file containing the dedicated PostgreSQL URL for manager
    /// credential reconciliation. Absent by default.
    #[serde(default)]
    pub manager_database_credentials_file: Option<std::path::PathBuf>,

    /// Alert when non-terminal executions are older than this many seconds.
    #[serde(default = "default_stuck_execution_seconds")]
    pub stuck_execution_seconds: u64,

    /// Correct executions that remain stuck beyond this many seconds.
    #[serde(default = "default_execution_remediation_seconds")]
    pub execution_remediation_seconds: u64,

    /// Maximum stale executions to reconcile per supervisor cycle.
    #[serde(default = "default_execution_remediation_batch_size")]
    pub execution_remediation_batch_size: i64,

    /// Republish Requested executions older than this many seconds before
    /// abandoning them as stale.
    #[serde(default = "default_execution_reschedule_grace_seconds")]
    pub execution_reschedule_grace_seconds: u64,

    /// Maximum automatic/manual reschedule attempts recorded for one execution.
    #[serde(default = "default_execution_reschedule_max_attempts")]
    pub execution_reschedule_max_attempts: u32,

    /// Alert when queue leases/dispatches are stale beyond this many seconds.
    #[serde(default = "default_stuck_queue_seconds")]
    pub stuck_queue_seconds: u64,

    /// Correct queue leases/dispatches that remain stale beyond this many seconds.
    #[serde(default = "default_queue_remediation_seconds")]
    pub queue_remediation_seconds: u64,

    /// Correct execution admission entries older than this many seconds when
    /// their executions are terminal.
    #[serde(default = "default_admission_remediation_seconds")]
    pub admission_remediation_seconds: u64,

    /// Alert when retention-eligible rows remain this long beyond their policy.
    #[serde(default = "default_retention_lag_alert_seconds")]
    pub retention_lag_alert_seconds: u64,

    /// Maximum monitoring alerts emitted per supervisor cycle.
    #[serde(default = "default_maintenance_alert_limit")]
    pub alert_limit_per_cycle: i64,

    /// Suppress duplicate alerts with the same correlation id for this duration.
    #[serde(default = "default_maintenance_alert_cooldown_seconds")]
    pub alert_cooldown_seconds: u64,
}

impl Default for SupervisorMaintenanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            artifact_cleanup_enabled: true,
            artifact_cleanup_batch_size: default_artifact_cleanup_batch_size(),
            pack_release_retention_enabled: true,
            pack_release_newest_inactive: default_pack_release_newest_inactive(),
            pack_release_rollback_seconds: default_pack_release_rollback_seconds(),
            pack_release_cleanup_batch_size: default_pack_release_cleanup_batch_size(),
            object_upload_abandon_seconds: default_object_upload_abandon_seconds(),
            object_delete_grace_seconds: default_object_delete_grace_seconds(),
            storage_rollback_snapshot_seconds: default_storage_rollback_snapshot_seconds(),
            monitoring_enabled: true,
            corrective_actions_enabled: true,
            manager_database_credentials_file: None,
            stuck_execution_seconds: default_stuck_execution_seconds(),
            execution_remediation_seconds: default_execution_remediation_seconds(),
            execution_remediation_batch_size: default_execution_remediation_batch_size(),
            execution_reschedule_grace_seconds: default_execution_reschedule_grace_seconds(),
            execution_reschedule_max_attempts: default_execution_reschedule_max_attempts(),
            stuck_queue_seconds: default_stuck_queue_seconds(),
            queue_remediation_seconds: default_queue_remediation_seconds(),
            admission_remediation_seconds: default_admission_remediation_seconds(),
            retention_lag_alert_seconds: default_retention_lag_alert_seconds(),
            alert_limit_per_cycle: default_maintenance_alert_limit(),
            alert_cooldown_seconds: default_maintenance_alert_cooldown_seconds(),
        }
    }
}

fn default_artifact_cleanup_batch_size() -> i64 {
    100
}

fn default_pack_release_newest_inactive() -> i64 {
    2
}

fn default_pack_release_rollback_seconds() -> u64 {
    7 * 24 * 60 * 60
}

fn default_pack_release_cleanup_batch_size() -> i64 {
    100
}

fn default_object_upload_abandon_seconds() -> u64 {
    24 * 60 * 60
}

fn default_object_delete_grace_seconds() -> u64 {
    24 * 60 * 60
}

fn default_storage_rollback_snapshot_seconds() -> u64 {
    7 * 24 * 60 * 60
}

fn default_stuck_execution_seconds() -> u64 {
    60 * 60
}

fn default_execution_remediation_batch_size() -> i64 {
    100
}

fn default_execution_remediation_seconds() -> u64 {
    2 * 60 * 60
}

fn default_execution_reschedule_grace_seconds() -> u64 {
    5 * 60
}

fn default_execution_reschedule_max_attempts() -> u32 {
    5
}

fn default_stuck_queue_seconds() -> u64 {
    15 * 60
}

fn default_queue_remediation_seconds() -> u64 {
    30 * 60
}

fn default_admission_remediation_seconds() -> u64 {
    30 * 60
}

fn default_retention_lag_alert_seconds() -> u64 {
    24 * 60 * 60
}

fn default_maintenance_alert_limit() -> i64 {
    25
}

fn default_maintenance_alert_cooldown_seconds() -> u64 {
    60 * 60
}

/// Supervisor-owned cache generation/entry retention configuration.
///
/// Persisted as the `cache_retention` JSON object on
/// `runtime_retention_config`, exposed through the retention API, and reloaded
/// at the start of every supervisor cycle. Cache cleanup runs as a distinct
/// step inside the existing retention cycle and reuses its advisory lock and
/// cadence rather than electing a second leader.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, ToSchema)]
pub struct CacheRetentionConfig {
    /// Enable cache generation/entry cleanup as part of the retention cycle.
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Generation-reclamation business-work budget per supervisor cycle.
    /// An interrupted repository attempt may spend at most another 500ms on
    /// protocol drain and rollback acknowledgement, never additional business work.
    #[serde(default = "default_cache_cleanup_cycle_milliseconds")]
    pub max_cleanup_cycle_milliseconds: u64,

    /// Maximum wait for cache partition DDL locks.
    #[serde(default = "default_cache_ddl_lock_timeout_milliseconds")]
    pub ddl_lock_timeout_milliseconds: u64,

    /// Server-side statement deadline for refresh partition creation, independent of cleanup.
    #[serde(default = "default_cache_ddl_creation_statement_timeout_milliseconds")]
    pub ddl_creation_statement_timeout_milliseconds: u64,

    /// Server-side deadline for one atomic generation reclamation.
    #[serde(default = "default_cache_ddl_statement_timeout_milliseconds")]
    pub ddl_statement_timeout_milliseconds: u64,

    /// Minimum interval between successful parent/leaf cache statistics refreshes.
    #[serde(default = "default_cache_statistics_interval_seconds")]
    pub statistics_interval_seconds: u64,

    /// Independent statement deadline for cache parent/leaf ANALYZE.
    #[serde(default = "default_cache_statistics_statement_timeout_milliseconds")]
    pub statistics_statement_timeout_milliseconds: u64,

    /// Maximum cleanup-candidate generations (failed, or retired past
    /// `readable_until`) processed in a single supervisor cycle.
    #[serde(default = "default_cache_retention_max_generations_per_cycle")]
    pub max_generations_per_cycle: i64,

    /// Maximum namespaces inspected for staging expiry/freshness per cycle,
    /// and maximum tombstoned-and-emptied namespaces deleted per cycle.
    #[serde(default = "default_cache_retention_max_namespaces_per_cycle")]
    pub max_namespaces_per_cycle: i64,

    /// Minimum time a retired generation remains readable after retirement.
    /// Enforced defensively by the supervisor in addition to the generation's
    /// own stored `readable_until`, so cleanup never races a traversal that
    /// began while the generation was still active.
    #[serde(default = "default_cache_retention_min_traversal_window_seconds")]
    pub min_traversal_window_seconds: u64,

    /// Unpublished staging or ready generations older than this many seconds
    /// are treated as abandoned; the supervisor marks them `failed` so the
    /// normal cleanup path reclaims them.
    #[serde(default = "default_cache_retention_staging_expiry_seconds")]
    pub staging_expiry_seconds: u64,

    /// Report cleanup candidates and metrics without deleting rows.
    #[serde(default)]
    pub dry_run: bool,

    /// Emit a `core.alert` when a namespace's active generation exceeds its
    /// freshness target, or a namespace repeatedly fails to publish a
    /// staging generation.
    #[serde(default = "default_true")]
    pub freshness_alerts_enabled: bool,

    /// Extra grace beyond a namespace's own `freshness_target_seconds` before
    /// a stale active generation is treated as alert-worthy.
    #[serde(default = "default_cache_freshness_alert_grace_seconds")]
    pub freshness_alert_grace_seconds: u64,

    /// Consecutive staging failures observed for the same namespace within
    /// the freshness lookback before a repeated-failure alert is emitted.
    #[serde(default = "default_cache_staging_failure_alert_threshold")]
    pub staging_failure_alert_threshold: u32,

    /// Suppress duplicate cache alerts sharing a correlation id for this long.
    #[serde(default = "default_cache_alert_cooldown_seconds")]
    pub alert_cooldown_seconds: u64,

    /// Maximum cache alerts emitted per supervisor cycle.
    #[serde(default = "default_cache_alert_limit_per_cycle")]
    pub alert_limit_per_cycle: i64,
}

impl Default for CacheRetentionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_cleanup_cycle_milliseconds: default_cache_cleanup_cycle_milliseconds(),
            ddl_lock_timeout_milliseconds: default_cache_ddl_lock_timeout_milliseconds(),
            ddl_creation_statement_timeout_milliseconds:
                default_cache_ddl_creation_statement_timeout_milliseconds(),
            ddl_statement_timeout_milliseconds: default_cache_ddl_statement_timeout_milliseconds(),
            statistics_interval_seconds: default_cache_statistics_interval_seconds(),
            statistics_statement_timeout_milliseconds:
                default_cache_statistics_statement_timeout_milliseconds(),
            max_generations_per_cycle: default_cache_retention_max_generations_per_cycle(),
            max_namespaces_per_cycle: default_cache_retention_max_namespaces_per_cycle(),
            min_traversal_window_seconds: default_cache_retention_min_traversal_window_seconds(),
            staging_expiry_seconds: default_cache_retention_staging_expiry_seconds(),
            dry_run: false,
            freshness_alerts_enabled: true,
            freshness_alert_grace_seconds: default_cache_freshness_alert_grace_seconds(),
            staging_failure_alert_threshold: default_cache_staging_failure_alert_threshold(),
            alert_cooldown_seconds: default_cache_alert_cooldown_seconds(),
            alert_limit_per_cycle: default_cache_alert_limit_per_cycle(),
        }
    }
}

fn default_cache_cleanup_cycle_milliseconds() -> u64 {
    30_000
}

fn default_cache_ddl_lock_timeout_milliseconds() -> u64 {
    250
}

fn default_cache_ddl_statement_timeout_milliseconds() -> u64 {
    1_000
}

fn default_cache_ddl_creation_statement_timeout_milliseconds() -> u64 {
    5_000
}

fn default_cache_statistics_interval_seconds() -> u64 {
    300
}

fn default_cache_statistics_statement_timeout_milliseconds() -> u64 {
    5_000
}

impl CacheRetentionConfig {
    pub fn validate_storage_maintenance(&self) -> std::result::Result<(), String> {
        for (name, value) in [
            (
                "max_cleanup_cycle_milliseconds",
                self.max_cleanup_cycle_milliseconds,
            ),
            (
                "ddl_lock_timeout_milliseconds",
                self.ddl_lock_timeout_milliseconds,
            ),
            (
                "ddl_creation_statement_timeout_milliseconds",
                self.ddl_creation_statement_timeout_milliseconds,
            ),
            (
                "ddl_statement_timeout_milliseconds",
                self.ddl_statement_timeout_milliseconds,
            ),
            (
                "statistics_statement_timeout_milliseconds",
                self.statistics_statement_timeout_milliseconds,
            ),
        ] {
            if value == 0 || value > 3_600_000 {
                return Err(format!(
                    "cache_retention.{name} must be between 1 and 3600000"
                ));
            }
        }
        if self.statistics_interval_seconds == 0 || self.statistics_interval_seconds > 86_400 {
            return Err(
                "cache_retention.statistics_interval_seconds must be between 1 and 86400"
                    .to_owned(),
            );
        }
        Ok(())
    }
}

fn default_cache_retention_max_generations_per_cycle() -> i64 {
    50
}

fn default_cache_retention_max_namespaces_per_cycle() -> i64 {
    50
}

fn default_cache_retention_min_traversal_window_seconds() -> u64 {
    60 * 60
}

fn default_cache_retention_staging_expiry_seconds() -> u64 {
    24 * 60 * 60
}

fn default_cache_freshness_alert_grace_seconds() -> u64 {
    15 * 60
}

fn default_cache_staging_failure_alert_threshold() -> u32 {
    3
}

fn default_cache_alert_cooldown_seconds() -> u64 {
    60 * 60
}

fn default_cache_alert_limit_per_cycle() -> i64 {
    25
}

/// Executor service configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutorConfig {
    /// Requested concurrent completion handlers per executor. Defaults to one.
    /// The executor also limits this by its database pool and a ceiling of four.
    #[serde(default)]
    pub completion_concurrency: Option<NonZeroUsize>,

    /// How long an execution can remain in SCHEDULED status before timing out (seconds)
    #[serde(default)]
    pub scheduled_timeout: Option<u64>,

    /// How often to check for stale executions (seconds)
    #[serde(default)]
    pub timeout_check_interval: Option<u64>,

    /// Whether to enable the execution timeout monitor
    #[serde(default)]
    pub enable_timeout_monitor: Option<bool>,
}

impl Default for ExecutorConfig {
    fn default() -> Self {
        Self {
            completion_concurrency: None,
            scheduled_timeout: Some(300),     // 5 minutes
            timeout_check_interval: Some(60), // 1 minute
            enable_timeout_monitor: Some(true),
        }
    }
}

/// Allowed Pod identities for Kubernetes-backed manager database credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagerKubernetesDatabaseConfig {
    pub namespace: String,
    pub audience: String,
    pub pools: Vec<ManagerKubernetesPool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagerKubernetesPool {
    pub role: crate::models::WorkerRole,
    pub pool: String,
    pub service_account: String,
}

/// Main application configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Service name
    #[serde(default = "default_service_name")]
    pub service_name: String,

    /// Environment (development, staging, production)
    #[serde(default = "default_environment")]
    pub environment: String,

    /// Database configuration
    #[serde(default)]
    pub database: DatabaseConfig,

    /// Message queue configuration
    #[serde(default)]
    pub message_queue: Option<MessageQueueConfig>,

    /// Server configuration
    #[serde(default)]
    pub server: ServerConfig,

    /// Logging configuration
    #[serde(default)]
    pub log: LogConfig,

    /// Security configuration
    #[serde(default)]
    pub security: SecurityConfig,

    /// Operator-provided web branding.
    #[serde(default)]
    pub branding: BrandingConfig,

    /// Worker configuration (optional, for worker services)
    pub worker: Option<WorkerConfig>,

    /// Sensor configuration (optional, for sensor services)
    pub sensor: Option<SensorConfig>,

    /// Packs base directory (where pack directories are located)
    #[serde(default = "default_packs_base_dir")]
    pub packs_base_dir: String,

    /// Pack file transport configuration.
    #[serde(default)]
    pub packs: PacksConfig,

    /// Runtime environments directory (isolated envs like virtualenvs, node_modules).
    /// Pattern: {runtime_envs_dir}/{pack_ref}/{runtime_name}
    /// e.g., /opt/attune/runtime_envs/python_example/python
    #[serde(default = "default_runtime_envs_dir")]
    pub runtime_envs_dir: String,

    /// Artifacts directory (shared volume for file-based artifact storage).
    /// File-type artifacts (FileBinary, FileDatatable, FileText, Log) are stored
    /// on disk at this location rather than in the database.
    /// Pattern: {artifacts_dir}/{ref_slug}/v{version}.{ext}
    #[serde(default = "default_artifacts_dir")]
    pub artifacts_dir: String,

    /// Artifact file transport configuration.
    #[serde(default)]
    pub artifacts: ArtifactsConfig,

    /// Immutable pack, artifact, and log body storage.
    #[serde(default)]
    pub storage: BlobStorageConfig,

    /// Notifier configuration (optional, for notifier service)
    pub notifier: Option<NotifierConfig>,

    /// Pack registry configuration
    #[serde(default)]
    pub pack_registry: PackRegistryConfig,

    /// Executor configuration (optional, for executor service)
    pub executor: Option<ExecutorConfig>,

    /// Agent configuration (optional, for agent binary distribution)
    pub agent: Option<AgentConfig>,

    /// API-side enrollment grants for action and sensor manager pools.
    #[serde(default)]
    pub manager_enrollments: Vec<crate::manager_control::ManagerEnrollmentGrant>,

    /// Enable Kubernetes identity verification for these manager pools.
    #[serde(default)]
    pub manager_kubernetes_database: Option<ManagerKubernetesDatabaseConfig>,

    /// Pack upload safety limits (optional; sensible defaults are used when absent).
    #[serde(default)]
    pub pack_upload: PackUploadConfig,

    /// Runtime database row retention configuration.
    #[serde(default)]
    pub retention: RetentionConfig,

    /// Supervisor maintenance jobs beyond runtime row retention.
    #[serde(default)]
    pub maintenance: SupervisorMaintenanceConfig,

    /// First-start bootstrap for the database-backed cache-retention object.
    /// Once seeded, `retention.cache_retention` loaded from PostgreSQL is the
    /// supervisor's runtime source of truth.
    #[serde(default)]
    pub cache_retention: CacheRetentionConfig,

    /// Deployment-wide cache admission limits. All values must be positive;
    /// aggregate admission cannot be disabled with zero.
    #[serde(default)]
    pub cache_admission: CacheAdmissionConfig,

    /// Default execution timeout in seconds, applied when neither an explicit
    /// execution override, a workflow task timeout, nor an action-level
    /// `timeout_seconds` is set. Snapshotted onto `execution.timeout_seconds`
    /// at execution creation time.
    #[serde(default = "default_execution_timeout_seconds")]
    pub default_execution_timeout_seconds: u64,

    /// Largest stdout stream to keep in the result unless the action overrides it.
    #[serde(default = "default_stdout_log_inline_max_bytes")]
    pub default_stdout_log_inline_max_bytes: i32,
}

/// Aggregate cache admission limits enforced across live namespaces and all
/// physically retained cache entries. Defaults allow normal development and
/// tests while bounding accidental unbounded deployment growth.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CacheAdmissionConfig {
    /// Provisional small-deployment safety cap, including every retained state.
    #[serde(default = "default_cache_max_entry_partitions")]
    pub max_entry_partitions: i64,
    #[serde(default = "default_cache_max_live_namespaces")]
    pub max_live_namespaces: i64,
    #[serde(default = "default_cache_max_live_namespaces_per_owner")]
    pub max_live_namespaces_per_owner: i64,
    #[serde(default = "default_cache_max_physical_bytes")]
    pub max_physical_bytes: i64,
    #[serde(default = "default_cache_max_physical_bytes_per_owner")]
    pub max_physical_bytes_per_owner: i64,
    #[serde(default = "default_cache_max_unpublished_generations_per_owner")]
    pub max_unpublished_generations_per_owner: i64,
}

impl Default for CacheAdmissionConfig {
    fn default() -> Self {
        Self {
            max_entry_partitions: default_cache_max_entry_partitions(),
            max_live_namespaces: default_cache_max_live_namespaces(),
            max_live_namespaces_per_owner: default_cache_max_live_namespaces_per_owner(),
            max_physical_bytes: default_cache_max_physical_bytes(),
            max_physical_bytes_per_owner: default_cache_max_physical_bytes_per_owner(),
            max_unpublished_generations_per_owner:
                default_cache_max_unpublished_generations_per_owner(),
        }
    }
}

fn default_cache_max_live_namespaces() -> i64 {
    10_000
}

fn default_cache_max_entry_partitions() -> i64 {
    128
}

fn default_cache_max_live_namespaces_per_owner() -> i64 {
    1_000
}

fn default_cache_max_physical_bytes() -> i64 {
    100 * 1024 * 1024 * 1024
}

fn default_cache_max_physical_bytes_per_owner() -> i64 {
    10 * 1024 * 1024 * 1024
}

fn default_cache_max_unpublished_generations_per_owner() -> i64 {
    100
}

/// Safety limits applied during `POST /api/v1/packs/upload` archive extraction.
///
/// Defaults (used when the field is `None`):
/// * `max_extracted_size_bytes`: 100 MB
/// * `max_file_count`:           10_000 entries
/// * `max_per_entry_size_bytes`: 50 MB
///
/// Symlinks and hardlinks are always rejected.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PackUploadConfig {
    pub max_extracted_size_bytes: Option<u64>,
    pub max_file_count: Option<u32>,
    pub max_per_entry_size_bytes: Option<u64>,
}

impl PackUploadConfig {
    pub const DEFAULT_MAX_EXTRACTED_SIZE_BYTES: u64 = 100 * 1024 * 1024;
    pub const DEFAULT_MAX_FILE_COUNT: u32 = 10_000;
    pub const DEFAULT_MAX_PER_ENTRY_SIZE_BYTES: u64 = 50 * 1024 * 1024;

    pub fn max_extracted_size_bytes(&self) -> u64 {
        self.max_extracted_size_bytes
            .unwrap_or(Self::DEFAULT_MAX_EXTRACTED_SIZE_BYTES)
    }

    pub fn max_file_count(&self) -> u32 {
        self.max_file_count.unwrap_or(Self::DEFAULT_MAX_FILE_COUNT)
    }

    pub fn max_per_entry_size_bytes(&self) -> u64 {
        self.max_per_entry_size_bytes
            .unwrap_or(Self::DEFAULT_MAX_PER_ENTRY_SIZE_BYTES)
    }
}

fn default_service_name() -> String {
    "attune".to_string()
}

fn default_environment() -> String {
    "development".to_string()
}

fn default_packs_base_dir() -> String {
    "/opt/attune/packs".to_string()
}

fn default_runtime_envs_dir() -> String {
    "/opt/attune/runtime_envs".to_string()
}

fn default_artifacts_dir() -> String {
    "/opt/attune/artifacts".to_string()
}

fn default_execution_timeout_seconds() -> u64 {
    600 // 10 minutes
}

pub const MAX_STDOUT_LOG_INLINE_BYTES: i32 = 1024 * 1024;

const fn default_stdout_log_inline_max_bytes() -> i32 {
    4096
}

static STDOUT_LOG_INLINE_DEFAULT: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(default_stdout_log_inline_max_bytes());

pub fn validate_stdout_log_inline_max_bytes(bytes: i32) -> crate::Result<()> {
    if !(0..=MAX_STDOUT_LOG_INLINE_BYTES).contains(&bytes) {
        return Err(crate::Error::validation(
            "stdout_log_inline_max_bytes must be between 0 and 1048576",
        ));
    }
    Ok(())
}

/// Publish the validated deployment default to execution admission repositories.
pub fn set_app_default_stdout_log_inline_max_bytes(bytes: i32) {
    STDOUT_LOG_INLINE_DEFAULT.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn app_default_stdout_log_inline_max_bytes() -> i32 {
    STDOUT_LOG_INLINE_DEFAULT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Process-global snapshot of the app-level default execution timeout (seconds).
///
/// Set at service startup from the loaded [`Config`]. Code paths that
/// snapshot execution timeouts but do not have direct access to the `Config`
/// (e.g. the executor's static workflow-scheduling helpers) read this value via
/// [`app_default_execution_timeout_seconds`]. Falls back to 600 if never set.
static APP_DEFAULT_EXECUTION_TIMEOUT_SECONDS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(600);

/// Record the app-level default execution timeout for global access.
pub fn set_app_default_execution_timeout_seconds(seconds: u64) {
    if seconds > 0 {
        APP_DEFAULT_EXECUTION_TIMEOUT_SECONDS.store(seconds, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Return the app-level default execution timeout in seconds, falling back to
/// 600 when it has not been initialized.
pub fn app_default_execution_timeout_seconds() -> u64 {
    APP_DEFAULT_EXECUTION_TIMEOUT_SECONDS.load(std::sync::atomic::Ordering::Relaxed)
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: default_database_url(),
            max_connections: default_max_connections(),
            min_connections: default_min_connections(),
            connect_timeout: default_connection_timeout(),
            idle_timeout: default_idle_timeout(),
            log_statements: false,
            schema: None,
        }
    }
}

fn attune_environment_source() -> config_crate::Environment {
    config_crate::Environment::with_prefix("ATTUNE")
        .prefix_separator("__")
        .separator("__")
        .try_parsing(true)
        .list_separator(",")
        .with_list_parse_key("worker.passthrough_env")
        .with_list_parse_key("sensor.passthrough_env")
}

impl Default for NotifierConfig {
    fn default() -> Self {
        Self {
            host: default_notifier_host(),
            port: default_notifier_port(),
            max_connections: default_max_connections_notifier(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            webhook_trusted_proxies: Vec::new(),
            host: default_host(),
            port: default_port(),
            request_timeout: default_request_timeout(),
            enable_cors: true,
            cors_origins: vec![],
            max_body_size: default_max_body_size(),
            max_bulk_enqueue_items: default_max_bulk_enqueue_items(),
            execution_log_stream_global_limit: default_execution_log_stream_global_limit(),
            execution_log_stream_per_identity_limit:
                default_execution_log_stream_per_identity_limit(),
            execution_log_stream_lease_seconds: default_execution_log_stream_lease_seconds(),
            execution_log_stream_heartbeat_seconds: default_execution_log_stream_heartbeat_seconds(
            ),
            shutdown_grace_period: default_shutdown_grace_period(),
        }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: default_log_format(),
            console: true,
            file: None,
            mirror_runtime_stdout_to_stdio: false,
            mirror_runtime_stderr_to_stdio: false,
        }
    }
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            jwt_secret: None,
            jwt_access_expiration: default_jwt_access_expiration(),
            jwt_refresh_expiration: default_jwt_refresh_expiration(),
            encryption_key: None,
            enable_auth: true,
            allow_self_registration: false,
            login_disclosure: None,
            login_page: LoginPageConfig::default(),
            oidc: None,
            ldap: None,
        }
    }
}

impl Config {
    /// Require an explicit pack transport when this config starts a deployed
    /// worker or sensor. Development and test retain sentinel-based detection.
    pub fn validate_deployed_pack_transport(&self) -> crate::Result<()> {
        let allows_legacy_auto_detection =
            matches!(self.environment.as_str(), "development" | "test");
        if !allows_legacy_auto_detection
            && self.packs.transport == crate::artifact_transport::TransportMode::Auto
        {
            return Err(crate::Error::validation(
                "packs.transport must be set to 'volume' or 'api' for deployed workers and sensors",
            ));
        }

        Ok(())
    }

    /// Require an explicit artifact transport for deployed workers and sensors.
    pub fn validate_deployed_artifact_transport(&self) -> crate::Result<()> {
        let allows_legacy_auto_detection =
            matches!(self.environment.as_str(), "development" | "test");
        if !allows_legacy_auto_detection
            && self.artifacts.transport == crate::artifact_transport::TransportMode::Auto
        {
            return Err(crate::Error::validation(
                "artifacts.transport must be set to 'volume' or 'api' for deployed workers and sensors",
            ));
        }

        Ok(())
    }

    /// Load configuration from YAML files and environment variables
    ///
    /// Loading priority (later sources override earlier ones):
    /// 1. Base config file (config.yaml or ATTUNE_CONFIG env var)
    /// 2. Environment-specific config (config.{environment}.yaml)
    /// 3. Environment variables (ATTUNE__ prefix)
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use attune_common::config::Config;
    /// // Load from default config.yaml
    /// let config = Config::load().unwrap();
    ///
    /// // Load from custom path
    /// std::env::set_var("ATTUNE_CONFIG", "/path/to/config.yaml");
    /// let config = Config::load().unwrap();
    ///
    /// // Override with environment variables
    /// std::env::set_var("ATTUNE__DATABASE__URL", "postgresql://localhost/mydb");
    /// let config = Config::load().unwrap();
    /// ```
    pub fn load() -> crate::Result<Self> {
        let mut builder = config_crate::Config::builder();

        // 1. Load base config file
        let config_path =
            std::env::var("ATTUNE_CONFIG").unwrap_or_else(|_| "config.yaml".to_string());

        // Try to load the base config file (optional)
        if std::path::Path::new(&config_path).exists() {
            builder =
                builder.add_source(config_crate::File::with_name(&config_path).required(false));
        }

        // 2. Load environment-specific config file (e.g., config.development.yaml)
        // First, we need to get the environment from env var or default
        let environment =
            std::env::var("ATTUNE__ENVIRONMENT").unwrap_or_else(|_| default_environment());

        let env_config_path = format!("config.{}.yaml", environment);
        if std::path::Path::new(&env_config_path).exists() {
            builder =
                builder.add_source(config_crate::File::with_name(&env_config_path).required(false));
        }

        // 3. Load environment variables (highest priority)
        builder = builder.add_source(attune_environment_source());

        let config: config_crate::Config = builder
            .build()
            .map_err(|e: config_crate::ConfigError| crate::Error::configuration(e.to_string()))?;

        config
            .try_deserialize::<Self>()
            .map_err(|e: config_crate::ConfigError| crate::Error::configuration(e.to_string()))
    }

    /// Load configuration from a specific file path
    ///
    /// This bypasses the default config file discovery and loads directly from the specified path.
    /// Environment variables can still override values.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the YAML configuration file
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # use attune_common::config::Config;
    /// let config = Config::load_from_file("./config.production.yaml").unwrap();
    /// ```
    pub fn load_from_file(path: &str) -> crate::Result<Self> {
        let mut builder = config_crate::Config::builder();

        // Load from specified file
        builder = builder.add_source(config_crate::File::with_name(path).required(true));

        // Load environment variables (for overrides)
        builder = builder.add_source(attune_environment_source());

        let config: config_crate::Config = builder
            .build()
            .map_err(|e: config_crate::ConfigError| crate::Error::configuration(e.to_string()))?;

        config
            .try_deserialize::<Self>()
            .map_err(|e: config_crate::ConfigError| crate::Error::configuration(e.to_string()))
    }

    /// Validate configuration
    pub fn validate(&self) -> crate::Result<()> {
        self.branding.validate()?;
        if let Some(kubernetes) = &self.manager_kubernetes_database {
            use crate::manager_control::valid_manager_name;
            if !valid_manager_name(&kubernetes.namespace)
                || kubernetes.audience.is_empty()
                || kubernetes.audience.len() > 255
                || kubernetes.pools.is_empty()
                || kubernetes.pools.iter().enumerate().any(|(index, pool)| {
                    !valid_manager_name(&pool.pool)
                        || !valid_manager_name(&pool.service_account)
                        || kubernetes.pools.iter().skip(index + 1).any(|other| {
                            (pool.role == other.role && pool.pool == other.pool)
                                || pool.service_account == other.service_account
                        })
                })
            {
                return Err(crate::Error::configuration(
                    "Invalid Kubernetes manager database pool configuration",
                ));
            }
        }
        crate::manager_control::ManagerEnrollmentGrant::validate_all(&self.manager_enrollments)?;
        if !self.manager_enrollments.is_empty()
            && !self
                .security
                .jwt_secret
                .as_deref()
                .is_some_and(|key| key.trim().len() >= 32)
        {
            return Err(crate::Error::configuration(
                "Workload manager enrollment requires an explicit signing key",
            ));
        }
        self.packs.republish.validate()?;
        self.artifacts.validate_file_memory()?;
        if let Some(worker) = &self.worker {
            crate::child_process_environment::validate_passthrough_env(&worker.passthrough_env)?;
        }
        if let Some(sensor) = &self.sensor {
            crate::child_process_environment::validate_passthrough_env(&sensor.passthrough_env)?;
        }
        self.storage.validate()?;
        if self.server.execution_log_stream_global_limit == 0
            || self.server.execution_log_stream_per_identity_limit == 0
        {
            return Err(crate::Error::validation(
                "server execution log stream limits must be greater than zero",
            ));
        }
        if self.server.execution_log_stream_per_identity_limit
            > self.server.execution_log_stream_global_limit
        {
            return Err(crate::Error::validation(
                "server.execution_log_stream_per_identity_limit cannot exceed server.execution_log_stream_global_limit",
            ));
        }
        if self.server.execution_log_stream_heartbeat_seconds == 0
            || self.server.execution_log_stream_lease_seconds
                <= self
                    .server
                    .execution_log_stream_heartbeat_seconds
                    .saturating_mul(2)
        {
            return Err(crate::Error::validation(
                "server.execution_log_stream_lease_seconds must exceed twice the non-zero heartbeat interval",
            ));
        }
        if self.server.shutdown_grace_period == 0 {
            return Err(crate::Error::validation(
                "server.shutdown_grace_period must be greater than zero",
            ));
        }
        let log_segments = self.artifacts.log_segment_writer_config();
        if log_segments.initial_segment_bytes == 0
            || log_segments.max_segment_bytes == 0
            || log_segments.flush_interval_ms == 0
            || log_segments.retry_max_attempts == 0
            || log_segments.retry_attempt_timeout_ms == 0
            || log_segments.retry_initial_backoff_ms == 0
            || log_segments.retry_max_backoff_ms == 0
        {
            return Err(crate::Error::validation(
                "artifact log segment sizes, flush interval, retry attempts, timeout, and backoffs must be greater than zero",
            ));
        }
        if log_segments.initial_segment_bytes > log_segments.max_segment_bytes {
            return Err(crate::Error::validation(
                "artifacts.log_segment_initial_bytes cannot exceed artifacts.log_segment_max_bytes",
            ));
        }
        u32::try_from(log_segments.max_segment_bytes).map_err(|_| {
            crate::Error::validation(
                "artifacts.log_segment_max_bytes must fit in a 32-bit semaphore",
            )
        })?;
        if log_segments.retry_initial_backoff_ms > log_segments.retry_max_backoff_ms {
            return Err(crate::Error::validation(
                "artifacts.log_segment_retry_initial_backoff_ms cannot exceed artifacts.log_segment_retry_max_backoff_ms",
            ));
        }
        log_segments.maximum_retry_delay_ms()?;
        if self.artifacts.log_finalization_timeout_ms == 0 {
            return Err(crate::Error::validation(
                "artifacts.log_finalization_timeout_ms must be greater than zero",
            ));
        }

        if self.worker.is_some() || self.sensor.is_some() {
            self.validate_deployed_pack_transport()?;
            self.validate_deployed_artifact_transport()?;
        }

        // Validate database URL
        if self.database.url.is_empty() {
            return Err(crate::Error::validation("Database URL cannot be empty"));
        }

        // Validate JWT secret if auth is enabled
        if self.security.enable_auth && self.security.jwt_secret.is_none() {
            return Err(crate::Error::validation(
                "JWT secret is required when authentication is enabled",
            ));
        }

        if let Some(oidc) = &self.security.oidc {
            if oidc.enabled {
                if oidc
                    .discovery_url
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .is_empty()
                {
                    return Err(crate::Error::validation(
                        "OIDC discovery URL is required when OIDC is enabled",
                    ));
                }
                if oidc.client_id.as_deref().unwrap_or("").trim().is_empty() {
                    return Err(crate::Error::validation(
                        "OIDC client ID is required when OIDC is enabled",
                    ));
                }
                if oidc
                    .device_client
                    .as_ref()
                    .is_some_and(|client| client.client_id.trim().is_empty())
                {
                    return Err(crate::Error::validation(
                        "OIDC device client ID cannot be empty",
                    ));
                }
                oidc.browser_redirect_uri(self.is_production())?;
            }
        }

        if let Some(ldap) = &self.security.ldap {
            if ldap.enabled && ldap.url.as_deref().unwrap_or("").trim().is_empty() {
                return Err(crate::Error::validation(
                    "LDAP server URL is required when LDAP is enabled",
                ));
            }
        }

        // Validate encryption key if provided
        if let Some(ref key) = self.security.encryption_key {
            if key.len() < 32 {
                return Err(crate::Error::validation(
                    "Encryption key must be at least 32 characters",
                ));
            }
        }

        // Validate log level
        let valid_levels = ["trace", "debug", "info", "warn", "error"];
        if !valid_levels.contains(&self.log.level.as_str()) {
            return Err(crate::Error::validation(format!(
                "Invalid log level: {}. Must be one of: {:?}",
                self.log.level, valid_levels
            )));
        }

        // Validate log format
        let valid_formats = ["json", "pretty"];
        if !valid_formats.contains(&self.log.format.as_str()) {
            return Err(crate::Error::validation(format!(
                "Invalid log format: {}. Must be one of: {:?}",
                self.log.format, valid_formats
            )));
        }

        if self.retention.check_interval_seconds == 0 {
            return Err(crate::Error::validation(
                "retention.check_interval_seconds must be greater than zero",
            ));
        }

        if self.retention.batch_size <= 0 {
            return Err(crate::Error::validation(
                "retention.batch_size must be greater than zero",
            ));
        }

        if self.retention.max_batches_per_target <= 0 {
            return Err(crate::Error::validation(
                "retention.max_batches_per_target must be greater than zero",
            ));
        }

        if self.maintenance.artifact_cleanup_batch_size <= 0 {
            return Err(crate::Error::validation(
                "maintenance.artifact_cleanup_batch_size must be greater than zero",
            ));
        }

        if self.maintenance.pack_release_newest_inactive < 0
            || self.maintenance.pack_release_cleanup_batch_size <= 0
            || self.maintenance.pack_release_rollback_seconds == 0
        {
            return Err(crate::Error::validation(
                "maintenance pack release retention values are invalid",
            ));
        }

        if self.maintenance.object_upload_abandon_seconds == 0
            || self.maintenance.object_delete_grace_seconds == 0
            || self.maintenance.storage_rollback_snapshot_seconds == 0
        {
            return Err(crate::Error::validation(
                "maintenance object and rollback durations must be greater than zero",
            ));
        }

        if self.maintenance.execution_remediation_batch_size <= 0 {
            return Err(crate::Error::validation(
                "maintenance.execution_remediation_batch_size must be greater than zero",
            ));
        }

        validate_stdout_log_inline_max_bytes(self.default_stdout_log_inline_max_bytes)?;
        if self.default_execution_timeout_seconds == 0 {
            return Err(crate::Error::validation(
                "default_execution_timeout_seconds must be greater than zero",
            ));
        }

        if self.cache_admission.max_entry_partitions <= 0
            || self.cache_admission.max_live_namespaces <= 0
            || self.cache_admission.max_live_namespaces_per_owner <= 0
            || self.cache_admission.max_physical_bytes <= 0
            || self.cache_admission.max_physical_bytes_per_owner <= 0
            || self.cache_admission.max_unpublished_generations_per_owner <= 0
        {
            return Err(crate::Error::validation(
                "cache_admission limits must be greater than zero",
            ));
        }

        self.cache_retention
            .validate_storage_maintenance()
            .map_err(crate::Error::validation)?;

        if self.maintenance.alert_limit_per_cycle <= 0 {
            return Err(crate::Error::validation(
                "maintenance.alert_limit_per_cycle must be greater than zero",
            ));
        }

        if self.maintenance.stuck_execution_seconds == 0
            || self.maintenance.execution_remediation_seconds == 0
            || self.maintenance.execution_reschedule_grace_seconds == 0
            || self.maintenance.stuck_queue_seconds == 0
            || self.maintenance.queue_remediation_seconds == 0
            || self.maintenance.admission_remediation_seconds == 0
            || self.maintenance.retention_lag_alert_seconds == 0
            || self.maintenance.alert_cooldown_seconds == 0
        {
            return Err(crate::Error::validation(
                "maintenance durations must be greater than zero",
            ));
        }

        if self.maintenance.execution_reschedule_max_attempts == 0 {
            return Err(crate::Error::validation(
                "maintenance.execution_reschedule_max_attempts must be greater than zero",
            ));
        }

        if self.maintenance.execution_reschedule_grace_seconds
            >= self.maintenance.execution_remediation_seconds
        {
            return Err(crate::Error::validation(
                "maintenance.execution_reschedule_grace_seconds must be less than maintenance.execution_remediation_seconds",
            ));
        }

        Ok(())
    }

    /// Check if running in production
    pub fn is_production(&self) -> bool {
        self.environment == "production"
    }

    /// Check if running in development
    pub fn is_development(&self) -> bool {
        self.environment == "development"
    }

    /// Emit non-fatal warnings about insecure secret-management practices.
    ///
    /// This is a best-effort heuristic check intended to nudge operators toward
    /// injecting secrets via environment variables (e.g.
    /// `ATTUNE__SECURITY__LDAP__SEARCH_BIND_PASSWORD`) or a secrets manager
    /// rather than committing literal values to YAML files.
    ///
    /// The function never fails startup — it only logs `WARN` messages.
    pub fn warn_about_insecure_secrets(&self) {
        if let Some(ldap) = &self.security.ldap {
            if ldap.enabled {
                if let Some(password) = ldap.search_bind_password.as_deref() {
                    if let Some(reason) = looks_like_literal_secret(password) {
                        tracing::warn!(
                            field = "security.ldap.search_bind_password",
                            reason = reason,
                            "LDAP search-bind password appears to be a literal value in config. \
                             Inject it via the environment variable \
                             ATTUNE__SECURITY__LDAP__SEARCH_BIND_PASSWORD or your platform's \
                             secrets manager (Docker secrets, Kubernetes Secrets, systemd \
                             credentials, etc.) instead of committing it to YAML. \
                             See docs/authentication/ldap-secrets.md."
                        );
                    }
                }
            }
        }
    }
}

/// Heuristic that returns `Some(reason)` when a string looks like a literal
/// placeholder or weak secret committed to a config file.
///
/// Returns `None` when the value looks like a real, env-injected secret.
fn looks_like_literal_secret(value: &str) -> Option<&'static str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Unresolved `${VAR}` placeholder — the `config` crate does not expand
    // these natively, so the application would attempt to bind with the
    // literal `${VAR}` string. Flag it as a clear configuration mistake.
    if trimmed.starts_with("${") && trimmed.ends_with('}') {
        return Some("unresolved ${VAR} placeholder; env-var override likely missing");
    }

    if trimmed.len() < 8 {
        return Some("value is shorter than 8 characters");
    }

    let lower = trimmed.to_ascii_lowercase();
    let placeholder_markers = [
        "password",
        "change-me",
        "changeme",
        "change_me",
        "placeholder",
        "example",
        "secret",
        "todo",
    ];
    for marker in placeholder_markers {
        if lower.contains(marker) {
            return Some("value contains a placeholder-looking substring");
        }
    }

    None
}

#[cfg(test)]
mod __secret_heuristic_tests {
    use super::looks_like_literal_secret;

    #[test]
    fn flags_short_values() {
        assert!(looks_like_literal_secret("short").is_some());
    }

    #[test]
    fn flags_placeholder_substrings() {
        assert!(looks_like_literal_secret("readonly-password").is_some());
        assert!(looks_like_literal_secret("change-me-please").is_some());
        assert!(looks_like_literal_secret("my-example-value-x").is_some());
    }

    #[test]
    fn flags_unresolved_env_placeholder() {
        assert!(looks_like_literal_secret("${LDAP_PASSWORD}").is_some());
    }

    #[test]
    fn passes_realistic_secret() {
        // High-entropy-looking value with no placeholder markers.
        assert!(looks_like_literal_secret("p9k2qX7vBn4mZ8tL").is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attune_environment_keeps_scalar_strings_scalar() {
        #[derive(Deserialize)]
        struct Probe {
            environment: String,
            database: ProbeDatabase,
        }

        #[derive(Deserialize)]
        struct ProbeDatabase {
            url: String,
        }

        let source = attune_environment_source().source(Some(
            [
                ("ATTUNE__ENVIRONMENT".to_string(), "test".to_string()),
                (
                    "ATTUNE__DATABASE__URL".to_string(),
                    "postgresql://localhost/test".to_string(),
                ),
            ]
            .into_iter()
            .collect(),
        ));
        let probe = config_crate::Config::builder()
            .add_source(source)
            .build()
            .unwrap()
            .try_deserialize::<Probe>()
            .unwrap();

        assert_eq!(probe.environment, "test");
        assert_eq!(probe.database.url, "postgresql://localhost/test");
    }

    #[test]
    fn passthrough_lists_parse_without_turning_other_strings_into_lists() {
        #[derive(Deserialize)]
        struct Probe {
            worker: WorkerConfig,
            sensor: SensorConfig,
            service_name: String,
        }
        let source = attune_environment_source().source(Some(
            [
                (
                    "ATTUNE__WORKER__PASSTHROUGH_ENV".into(),
                    "HTTP_PROXY,SSL_CERT_FILE".into(),
                ),
                ("ATTUNE__SENSOR__PASSTHROUGH_ENV".into(), "NO_PROXY".into()),
                ("ATTUNE__SERVICE_NAME".into(), "worker,sensor".into()),
            ]
            .into_iter()
            .collect(),
        ));
        let probe: Probe = config_crate::Config::builder()
            .add_source(source)
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();
        assert_eq!(
            probe.worker.passthrough_env,
            ["HTTP_PROXY", "SSL_CERT_FILE"]
        );
        assert_eq!(probe.sensor.passthrough_env, ["NO_PROXY"]);
        assert_eq!(probe.service_name, "worker,sensor");
        let worker: WorkerConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        let sensor: SensorConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(worker.passthrough_env.is_empty());
        assert!(sensor.passthrough_env.is_empty());
    }

    #[test]
    fn worker_shutdown_budget_defaults_and_explicit_overrides() {
        for (value, expected) in [
            (serde_json::json!({}), DEFAULT_WORKER_SHUTDOWN_TIMEOUT_SECS),
            (
                serde_json::json!({"shutdown_timeout": null}),
                DEFAULT_WORKER_SHUTDOWN_TIMEOUT_SECS,
            ),
            (serde_json::json!({"shutdown_timeout": 30}), 30),
        ] {
            let worker: WorkerConfig = serde_json::from_value(value).unwrap();
            assert_eq!(
                worker
                    .shutdown_timeout
                    .unwrap_or(DEFAULT_WORKER_SHUTDOWN_TIMEOUT_SECS),
                expected
            );
        }
        // These are independent service budgets: sensor's explicit 30 must not
        // be mistaken for an override of the worker's absent setting.
        let development: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(include_str!("../../../config.development.yaml")).unwrap();
        assert!(development["worker"]["shutdown_timeout"].is_null());
        assert_eq!(development["sensor"]["shutdown_timeout"].as_u64(), Some(30));
        let shipped: serde_yaml_ng::Value = serde_yaml_ng::from_str(include_str!(
            "../../../docker/distributable/config.docker.yaml"
        ))
        .unwrap();
        assert_eq!(shipped["worker"]["shutdown_timeout"].as_u64(), Some(30));
    }

    #[test]
    fn test_default_config() {
        let config = Config {
            service_name: default_service_name(),
            environment: default_environment(),
            database: DatabaseConfig::default(),
            message_queue: None,
            server: ServerConfig::default(),
            log: LogConfig::default(),
            security: SecurityConfig::default(),
            branding: BrandingConfig::default(),
            worker: None,
            sensor: None,
            packs_base_dir: default_packs_base_dir(),
            packs: PacksConfig::default(),
            runtime_envs_dir: default_runtime_envs_dir(),
            artifacts_dir: default_artifacts_dir(),
            artifacts: ArtifactsConfig::default(),
            storage: BlobStorageConfig::default(),
            notifier: None,
            pack_registry: PackRegistryConfig::default(),
            executor: None,
            agent: None,
            manager_enrollments: Vec::new(),
            manager_kubernetes_database: None,
            pack_upload: PackUploadConfig::default(),
            retention: RetentionConfig::default(),
            maintenance: SupervisorMaintenanceConfig::default(),
            cache_retention: CacheRetentionConfig::default(),
            cache_admission: CacheAdmissionConfig::default(),
            default_execution_timeout_seconds: default_execution_timeout_seconds(),
            default_stdout_log_inline_max_bytes: 4096,
        };

        assert_eq!(config.service_name, "attune");
        assert_eq!(config.environment, "development");
        assert!(config.is_development());
        assert!(!config.is_production());
    }

    #[test]
    fn runtime_log_mirror_streams_default_off_and_configure_independently() {
        let defaults: LogConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!defaults.mirror_runtime_stdout_to_stdio);
        assert!(!defaults.mirror_runtime_stderr_to_stdio);

        let stdout_only: LogConfig = serde_json::from_value(serde_json::json!({
            "mirror_runtime_stdout_to_stdio": true
        }))
        .unwrap();
        assert!(stdout_only.mirror_runtime_stdout_to_stdio);
        assert!(!stdout_only.mirror_runtime_stderr_to_stdio);

        let stderr_only: LogConfig = serde_json::from_value(serde_json::json!({
            "mirror_runtime_stderr_to_stdio": true
        }))
        .unwrap();
        assert!(!stderr_only.mirror_runtime_stdout_to_stdio);
        assert!(stderr_only.mirror_runtime_stderr_to_stdio);
    }

    #[test]
    fn rejects_invalid_log_segment_retry_configuration() {
        let valid: Config = serde_json::from_value(serde_json::json!({
            "security": {"enable_auth": false}
        }))
        .unwrap();
        assert_eq!(
            valid
                .artifacts
                .log_segment_writer_config()
                .maximum_retry_delay_ms()
                .unwrap(),
            51_500
        );
        let invalid = [
            ("initial bytes", {
                let mut config = valid.clone();
                config.artifacts.log_segment_initial_bytes = 0;
                config
            }),
            ("maximum bytes", {
                let mut config = valid.clone();
                config.artifacts.log_segment_max_bytes = 0;
                config
            }),
            ("flush interval", {
                let mut config = valid.clone();
                config.artifacts.flush_interval_ms = 0;
                config
            }),
            ("attempts", {
                let mut config = valid.clone();
                config.artifacts.log_segment_retry_max_attempts = 0;
                config
            }),
            ("attempt timeout", {
                let mut config = valid.clone();
                config.artifacts.log_segment_retry_attempt_timeout_ms = 0;
                config
            }),
            ("initial backoff", {
                let mut config = valid.clone();
                config.artifacts.log_segment_retry_initial_backoff_ms = 0;
                config
            }),
            ("maximum backoff", {
                let mut config = valid.clone();
                config.artifacts.log_segment_retry_max_backoff_ms = 0;
                config
            }),
            ("segment order", {
                let mut config = valid.clone();
                config.artifacts.log_segment_initial_bytes = 2;
                config.artifacts.log_segment_max_bytes = 1;
                config
            }),
            ("backoff order", {
                let mut config = valid.clone();
                config.artifacts.log_segment_retry_initial_backoff_ms = 2;
                config.artifacts.log_segment_retry_max_backoff_ms = 1;
                config
            }),
            ("aggregate timeout", {
                let mut config = valid.clone();
                config.artifacts.log_segment_retry_max_attempts = 2;
                config.artifacts.log_segment_retry_attempt_timeout_ms = u64::MAX;
                config
            }),
            ("aggregate backoff", {
                let mut config = valid.clone();
                config.artifacts.log_segment_retry_max_attempts = u32::MAX;
                config.artifacts.log_segment_retry_initial_backoff_ms = u64::MAX;
                config.artifacts.log_segment_retry_max_backoff_ms = u64::MAX;
                config
            }),
            ("log finalization timeout", {
                let mut config = valid.clone();
                config.artifacts.log_finalization_timeout_ms = 0;
                config
            }),
        ];

        for (name, config) in invalid {
            assert!(config.validate().is_err(), "accepted invalid {name}");
        }

        #[cfg(target_pointer_width = "64")]
        {
            let mut config = valid;
            config.artifacts.log_segment_max_bytes = u32::MAX as usize + 1;
            assert!(config.validate().is_err(), "accepted semaphore overflow");
        }
    }

    #[test]
    fn deployed_worker_requires_explicit_pack_transport() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "environment": "production",
            "security": {"enable_auth": false},
            "worker": {}
        }))
        .unwrap();

        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("packs.transport"));
        assert!(error.to_string().contains("'volume' or 'api'"));
    }

    #[test]
    fn distributed_docker_configuration_passes_deployed_transport_validation() {
        let mut config: Config = serde_yaml_ng::from_str(include_str!(
            "../../../docker/distributable/config.docker.yaml"
        ))
        .expect("distributed Docker configuration must parse");
        assert!(config.security.jwt_secret.is_none());
        assert!(config.database.url.is_empty());
        assert!(config.message_queue.as_ref().unwrap().url.is_empty());
        config.security.jwt_secret = Some("distributable-config-test-signing-key".into());
        config.database.url = "postgresql://attune@postgres:5432/attune".into();
        config.message_queue.as_mut().unwrap().url = "amqp://attune@rabbitmq:5672".into();
        config
            .validate()
            .expect("distributed Docker configuration must start deployed services");
    }

    #[test]
    fn compose_sensors_can_initialize_their_artifact_clients() {
        use crate::artifact_transport::{ApiTransport, TransportMode};
        let config: Config = serde_yaml_ng::from_str(include_str!(
            "../../../docker/distributable/config.docker.yaml"
        ))
        .unwrap();
        assert_eq!(config.artifacts.transport, TransportMode::Volume);
        for (compose, service, expected_origin) in [
            (
                include_str!("../../../docker-compose.yaml"),
                "sensor",
                "http://127.0.0.1:8080",
            ),
            (
                include_str!("../../../docker-compose.standalone.yaml"),
                "sensor-standalone",
                "http://127.0.0.1:8080",
            ),
            (
                include_str!("../../../docker/distributable/docker-compose.yaml"),
                "sensor",
                "http://127.0.0.1:8080",
            ),
        ] {
            let compose: serde_yaml_ng::Value = serde_yaml_ng::from_str(compose).unwrap();
            let service = &compose["services"][service];
            assert_eq!(service["init"].as_bool(), Some(true));
            assert_eq!(service["network_mode"].as_str(), Some("service:api"));
            let env = &service["environment"];
            let url = env["ATTUNE_API_URL"].as_str().unwrap();
            let origin = env["ATTUNE__SENSOR__INSECURE_ARTIFACT_HTTP_ORIGIN"].as_str();
            assert_eq!(origin, Some(expected_origin));
            assert_eq!(origin, Some(url));
            ApiTransport::validate_staged_recovery_endpoint(url, origin).unwrap();
            assert!(
                ApiTransport::new_for_sensor(url, "fixture", &config.artifacts_dir, origin).is_ok()
            );
            assert!(
                ApiTransport::new_for_sensor(url, "fixture", &config.artifacts_dir, None).is_err()
            );
        }
    }

    #[test]
    fn deployed_sensor_accepts_explicit_pack_transport() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "environment": "production",
            "security": {"enable_auth": false},
            "sensor": {},
            "packs": {"transport": "api"},
            "artifacts": {"transport": "volume"}
        }))
        .unwrap();

        assert!(config.validate().is_ok());
    }

    #[test]
    fn deployed_consumer_validation_does_not_depend_on_optional_service_sections() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "environment": "production",
            "security": {"enable_auth": false}
        }))
        .unwrap();

        assert!(config.validate_deployed_pack_transport().is_err());
    }

    #[test]
    fn development_keeps_pack_sentinel_compatibility() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "environment": "development",
            "security": {"enable_auth": false},
            "worker": {}
        }))
        .unwrap();

        assert_eq!(
            config.packs.transport,
            crate::artifact_transport::TransportMode::Auto
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn deployed_sensor_requires_explicit_artifact_transport() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "environment": "production",
            "security": {"enable_auth": false},
            "sensor": {},
            "packs": {"transport": "volume"}
        }))
        .unwrap();

        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains("artifacts.transport"));
        assert!(error.to_string().contains("'volume' or 'api'"));
    }

    #[test]
    fn object_storage_provider_configuration_fails_closed() {
        let missing_region = serde_json::from_value::<Config>(serde_json::json!({
            "security": {"enable_auth": false},
            "storage": {"provider": "s3", "bucket": "attune"}
        }));
        assert!(missing_region.is_err());

        let empty_s3: Config = serde_json::from_value(serde_json::json!({
            "security": {"enable_auth": false},
            "storage": {
                "provider": "s3",
                "bucket": " ",
                "region": "us-east-1",
                "endpoint": null,
                "kms_key": null
            }
        }))
        .unwrap();
        assert!(empty_s3.validate().is_err());

        let empty_gcs: Config = serde_json::from_value(serde_json::json!({
            "security": {"enable_auth": false},
            "storage": {
                "provider": "gcs",
                "bucket": "",
                "endpoint": null
            }
        }))
        .unwrap();
        assert!(empty_gcs.validate().is_err());
    }

    #[test]
    fn worker_log_retention_defaults_to_seven_days() {
        let worker: WorkerConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(
            worker.execution_log_retention_policy,
            crate::models::enums::RetentionPolicyType::Days
        );
        assert_eq!(worker.execution_log_retention_limit, 7);
    }

    #[test]
    fn sensor_notifier_security_defaults_are_secure() {
        let sensor: SensorConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(sensor.notifier_ws_url.is_none());
        assert!(!sensor.allow_insecure_notifier_ws);
        assert!(sensor.insecure_artifact_http_origin.is_none());
    }

    #[test]
    fn pack_republish_defaults_to_off_with_dev_suffix() {
        let partial: PacksConfig = serde_json::from_value(serde_json::json!({
            "transport": "volume"
        }))
        .unwrap();
        let nested: PacksConfig = serde_json::from_value(serde_json::json!({
            "republish": {}
        }))
        .unwrap();
        for config in [PacksConfig::default(), partial, nested] {
            assert_eq!(config.republish.mode, PackRepublishMode::Off);
            assert_eq!(config.republish.suffix, "-dev");
            assert!(!config.allows_version_republish("1.2.3-dev"));
            assert!(!config.allows_version_republish("1.2.3"));
        }
    }

    #[test]
    fn pack_republish_suffix_matches_literal_version_endings() {
        let config: PacksConfig = serde_json::from_value(serde_json::json!({
            "republish": {"mode": "suffix"}
        }))
        .unwrap();
        for version in [
            "0.0.0-dev",
            "1.2.3-dev",
            "10.20.30-dev",
            "1.2.3-alpha-dev",
            "1.2.3+build-dev",
        ] {
            assert!(config.allows_version_republish(version), "{version}");
        }
        for version in [
            "1.2.3",
            "1.2.3-rc",
            "1.2.3-dev.1",
            "1.2.3-DEV",
            "1.2.3-dev+build",
            "01.2.3-dev",
            "1.2-dev",
            "v1.2.3-dev",
            "1.2.3-dev ",
            "not-a-version-dev",
        ] {
            assert!(!config.allows_version_republish(version), "{version}");
        }
    }

    #[test]
    fn pack_republish_supports_custom_suffixes() {
        let config: PacksConfig = serde_json::from_value(serde_json::json!({
            "republish": {"mode": "suffix", "suffix": "-snapshot"}
        }))
        .unwrap();
        assert!(config.allows_version_republish("1.2.3-snapshot"));
        assert!(config.allows_version_republish("1.2.3-alpha-snapshot"));
        for version in ["1.2.3-dev", "1.2.3", "1.2.3-SNAPSHOT", "1.2.3-snapshot.1"] {
            assert!(!config.allows_version_republish(version), "{version}");
        }
    }

    #[test]
    fn pack_republish_on_allows_any_valid_semantic_version() {
        let config: PacksConfig = serde_json::from_value(serde_json::json!({
            "republish": {"mode": "on"}
        }))
        .unwrap();
        for version in ["1.2.3", "1.2.3-rc", "1.2.3-dev", "1.2.3+build"] {
            assert!(config.allows_version_republish(version), "{version}");
        }
        for version in ["", "1.2", "01.2.3-dev", "v1.2.3", "not-a-version"] {
            assert!(!config.allows_version_republish(version), "{version}");
        }
    }

    #[test]
    fn pack_republish_environment_overrides_mode_and_suffix() {
        #[derive(Deserialize)]
        struct Probe {
            packs: PacksConfig,
        }
        for (mode, allowed) in [("off", false), ("on", true), ("suffix", true)] {
            let source = attune_environment_source().source(Some(
                [
                    (
                        "ATTUNE__PACKS__REPUBLISH__MODE".to_string(),
                        mode.to_string(),
                    ),
                    (
                        "ATTUNE__PACKS__REPUBLISH__SUFFIX".to_string(),
                        "-snapshot".to_string(),
                    ),
                ]
                .into_iter()
                .collect(),
            ));
            let probe: Probe = config_crate::Config::builder()
                .add_source(source)
                .build()
                .unwrap()
                .try_deserialize()
                .unwrap();
            assert_eq!(probe.packs.republish.suffix, "-snapshot");
            assert_eq!(
                probe.packs.allows_version_republish("1.2.3-snapshot"),
                allowed
            );
            assert_eq!(
                probe.packs.allows_version_republish("1.2.3-dev"),
                mode == "on"
            );
        }
    }

    #[test]
    fn pack_republish_rejects_invalid_configuration() {
        for republish in [
            serde_json::json!({"mode": "invalid"}),
            serde_json::json!({"mode": true}),
            serde_json::json!({"mode": "suffix", "sufix": "-dev"}),
        ] {
            assert!(serde_json::from_value::<PacksConfig>(serde_json::json!({
                "republish": republish
            }))
            .is_err());
        }
        assert!(serde_json::from_value::<PacksConfig>(serde_json::json!({
            "allow_dev_version_republish": true
        }))
        .is_err());
        for suffix in ["", " ", "-dev ", "-dev\n"] {
            let config: Config = serde_json::from_value(serde_json::json!({
                "security": {"enable_auth": false},
                "packs": {"republish": {"mode": "suffix", "suffix": suffix}}
            }))
            .unwrap();
            assert!(!config.packs.allows_version_republish("1.2.3-dev"));
            let error = config.validate().unwrap_err();
            assert!(error.to_string().contains("packs.republish.suffix"));
        }
    }

    #[test]
    fn pack_registry_defaults_approve_standard_index_hosts() {
        let expected = vec![
            "raw.githubusercontent.com".to_string(),
            "github.com".to_string(),
            "codeload.github.com".to_string(),
        ];

        assert_eq!(
            PackRegistryConfig::default().approved_public_hosts,
            expected
        );

        let partial: PackRegistryConfig = serde_json::from_value(serde_json::json!({
            "cache_ttl": 60
        }))
        .unwrap();
        assert_eq!(partial.approved_public_hosts, expected);
    }

    #[test]
    fn pack_registry_allows_explicit_public_host_opt_out() {
        let config: PackRegistryConfig = serde_json::from_value(serde_json::json!({
            "approved_public_hosts": []
        }))
        .unwrap();

        assert!(config.approved_public_hosts.is_empty());
    }

    #[test]
    fn pack_registry_requires_opt_in_for_unverified_direct_remote_installs() {
        assert!(!PackRegistryConfig::default().allow_unverified_direct_remote_installs);

        let defaulted: PackRegistryConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!defaulted.allow_unverified_direct_remote_installs);

        let enabled: PackRegistryConfig = serde_json::from_value(serde_json::json!({
            "allow_unverified_direct_remote_installs": true
        }))
        .unwrap();
        assert!(enabled.allow_unverified_direct_remote_installs);
    }

    #[test]
    fn test_cors_origins_deserializer() {
        use serde_json::json;

        // Test with comma-separated string
        let json_str = json!({
            "cors_origins": "http://localhost:3000,http://localhost:5173,http://test.com"
        });
        let config: ServerConfig = serde_json::from_value(json_str).unwrap();
        assert_eq!(config.cors_origins.len(), 3);
        assert_eq!(config.cors_origins[0], "http://localhost:3000");
        assert_eq!(config.cors_origins[1], "http://localhost:5173");
        assert_eq!(config.cors_origins[2], "http://test.com");

        // Test with array format
        let json_array = json!({
            "cors_origins": ["http://localhost:3000", "http://localhost:5173"]
        });
        let config: ServerConfig = serde_json::from_value(json_array).unwrap();
        assert_eq!(config.cors_origins.len(), 2);
        assert_eq!(config.cors_origins[0], "http://localhost:3000");
        assert_eq!(config.cors_origins[1], "http://localhost:5173");

        // Test with empty string
        let json_empty = json!({
            "cors_origins": ""
        });
        let config: ServerConfig = serde_json::from_value(json_empty).unwrap();
        assert_eq!(config.cors_origins.len(), 0);

        // Test with string containing spaces - should trim properly
        let json_spaces = json!({
            "cors_origins": "http://localhost:3000 , http://localhost:5173 , http://test.com"
        });
        let config: ServerConfig = serde_json::from_value(json_spaces).unwrap();
        assert_eq!(config.cors_origins.len(), 3);
        assert_eq!(config.cors_origins[0], "http://localhost:3000");
        assert_eq!(config.cors_origins[1], "http://localhost:5173");
        assert_eq!(config.cors_origins[2], "http://test.com");
    }

    #[test]
    fn server_config_defaults_bulk_enqueue_limit() {
        assert_eq!(ServerConfig::default().max_bulk_enqueue_items, 1_000);

        let config: ServerConfig =
            serde_json::from_value(serde_json::json!({"max_bulk_enqueue_items": 25}))
                .expect("deserialize server config");
        assert_eq!(config.max_bulk_enqueue_items, 25);
    }

    #[test]
    fn server_config_defaults_and_deserializes_execution_log_stream_limits() {
        let defaults = ServerConfig::default();
        assert_eq!(defaults.execution_log_stream_global_limit, 100);
        assert_eq!(defaults.execution_log_stream_per_identity_limit, 5);
        assert_eq!(defaults.execution_log_stream_lease_seconds, 45);
        assert_eq!(defaults.execution_log_stream_heartbeat_seconds, 10);
        assert_eq!(defaults.shutdown_grace_period, 25);

        let config: ServerConfig = serde_json::from_value(serde_json::json!({
            "execution_log_stream_global_limit": 20,
            "execution_log_stream_per_identity_limit": 3,
            "execution_log_stream_lease_seconds": 60,
            "execution_log_stream_heartbeat_seconds": 12,
            "shutdown_grace_period": 15
        }))
        .expect("deserialize server config");
        assert_eq!(config.execution_log_stream_global_limit, 20);
        assert_eq!(config.execution_log_stream_per_identity_limit, 3);
        assert_eq!(config.execution_log_stream_lease_seconds, 60);
        assert_eq!(config.execution_log_stream_heartbeat_seconds, 12);
        assert_eq!(config.shutdown_grace_period, 15);
    }

    #[test]
    fn test_config_validation() {
        let mut config = Config {
            service_name: default_service_name(),
            environment: default_environment(),
            database: DatabaseConfig::default(),
            message_queue: None,
            server: ServerConfig::default(),
            log: LogConfig::default(),
            security: SecurityConfig {
                jwt_secret: Some("test_secret".to_string()),
                jwt_access_expiration: 3600,
                jwt_refresh_expiration: 604800,
                encryption_key: Some("a".repeat(32)),
                enable_auth: true,
                allow_self_registration: false,
                login_disclosure: None,
                login_page: LoginPageConfig::default(),
                oidc: None,
                ldap: None,
            },
            branding: BrandingConfig::default(),
            worker: None,
            sensor: None,
            packs_base_dir: default_packs_base_dir(),
            packs: PacksConfig::default(),
            runtime_envs_dir: default_runtime_envs_dir(),
            artifacts_dir: default_artifacts_dir(),
            artifacts: ArtifactsConfig::default(),
            storage: BlobStorageConfig::default(),
            notifier: None,
            pack_registry: PackRegistryConfig::default(),
            executor: None,
            agent: None,
            manager_enrollments: Vec::new(),
            manager_kubernetes_database: None,
            pack_upload: PackUploadConfig::default(),
            retention: RetentionConfig::default(),
            maintenance: SupervisorMaintenanceConfig::default(),
            cache_retention: CacheRetentionConfig::default(),
            cache_admission: CacheAdmissionConfig::default(),
            default_execution_timeout_seconds: default_execution_timeout_seconds(),
            default_stdout_log_inline_max_bytes: 4096,
        };

        assert!(config.validate().is_ok());

        config.server.execution_log_stream_per_identity_limit = 101;
        assert!(config.validate().is_err());
        config.server.execution_log_stream_per_identity_limit = 5;
        config.server.execution_log_stream_heartbeat_seconds = 0;
        assert!(config.validate().is_err());
        config.server.execution_log_stream_heartbeat_seconds = 10;
        config.server.execution_log_stream_lease_seconds = 20;
        assert!(config.validate().is_err());
        config.server.execution_log_stream_lease_seconds = 21;
        assert!(config.validate().is_ok());
        config.server.execution_log_stream_lease_seconds = 11;
        assert!(config.validate().is_err());
        config.server.execution_log_stream_lease_seconds = 45;
        config.server.shutdown_grace_period = 0;
        assert!(config.validate().is_err());
        config.server.shutdown_grace_period = 25;

        // Test invalid encryption key
        config.security.encryption_key = Some("short".to_string());
        assert!(config.validate().is_err());

        // Test missing JWT secret
        config.security.encryption_key = Some("a".repeat(32));
        config.security.jwt_secret = None;
        assert!(config.validate().is_err());
    }

    #[test]
    fn supervisor_reschedule_config_validation() {
        let mut config = Config {
            service_name: default_service_name(),
            environment: default_environment(),
            database: DatabaseConfig::default(),
            message_queue: None,
            server: ServerConfig::default(),
            log: LogConfig::default(),
            security: SecurityConfig {
                jwt_secret: Some("test_secret".to_string()),
                encryption_key: Some("a".repeat(32)),
                ..SecurityConfig::default()
            },
            branding: BrandingConfig::default(),
            worker: None,
            sensor: None,
            packs_base_dir: default_packs_base_dir(),
            packs: PacksConfig::default(),
            runtime_envs_dir: default_runtime_envs_dir(),
            artifacts_dir: default_artifacts_dir(),
            artifacts: ArtifactsConfig::default(),
            storage: BlobStorageConfig::default(),
            notifier: None,
            pack_registry: PackRegistryConfig::default(),
            executor: None,
            agent: None,
            manager_enrollments: Vec::new(),
            manager_kubernetes_database: None,
            pack_upload: PackUploadConfig::default(),
            retention: RetentionConfig::default(),
            maintenance: SupervisorMaintenanceConfig::default(),
            cache_retention: CacheRetentionConfig::default(),
            cache_admission: CacheAdmissionConfig::default(),
            default_execution_timeout_seconds: default_execution_timeout_seconds(),
            default_stdout_log_inline_max_bytes: 4096,
        };

        assert!(config.validate().is_ok());

        config.maintenance.execution_reschedule_grace_seconds =
            config.maintenance.execution_remediation_seconds;
        assert!(config.validate().is_err());

        config.maintenance.execution_reschedule_grace_seconds = 60;
        config.maintenance.execution_reschedule_max_attempts = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn runtime_retention_defaults_are_safe() {
        let retention = RetentionConfig::default();
        assert!(retention.enabled);
        assert_eq!(retention.check_interval_seconds, 3600);
        assert_eq!(retention.batch_size, 1000);
        assert_eq!(retention.max_batches_per_target, 100);
        assert_eq!(
            retention.targets.events.max_age_seconds,
            Some(30 * 24 * 60 * 60)
        );
        assert_eq!(
            retention.targets.audit_events.max_age_seconds,
            Some(90 * 24 * 60 * 60)
        );
    }

    #[test]
    fn cache_admission_defaults_and_validation_are_safe() {
        let defaults = CacheAdmissionConfig::default();
        assert_eq!(defaults.max_live_namespaces, 10_000);
        assert_eq!(defaults.max_live_namespaces_per_owner, 1_000);
        assert_eq!(defaults.max_physical_bytes, 100 * 1024 * 1024 * 1024);
        assert_eq!(
            defaults.max_physical_bytes_per_owner,
            10 * 1024 * 1024 * 1024
        );
        assert_eq!(defaults.max_unpublished_generations_per_owner, 100);

        let mut config: Config = serde_json::from_value(serde_json::json!({
            "security": {"enable_auth": false}
        }))
        .unwrap();
        assert!(config.validate().is_ok());
        config.cache_admission.max_live_namespaces = 0;
        assert!(matches!(
            config.validate(),
            Err(crate::Error::Validation(_))
        ));
    }

    #[test]
    fn retention_target_keep_forever() {
        let retention: RetentionConfig = serde_json::from_value(serde_json::json!({
            "targets": {
                "events": {
                    "max_age_seconds": null
                },
                "audit_events": {
                    "max_age_seconds": null
                }
            }
        }))
        .unwrap();

        assert_eq!(retention.targets.events.max_age_seconds, None);
        assert_eq!(retention.targets.audit_events.max_age_seconds, None);
    }

    #[test]
    fn retention_batch_budget_is_positive_and_defaults_when_omitted() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "security": {"enable_auth": false},
            "retention": {}
        }))
        .unwrap();
        assert_eq!(config.retention.max_batches_per_target, 100);
        assert!(config.validate().is_ok());
        for budget in [0, -1] {
            config.retention.max_batches_per_target = budget;
            assert!(
                matches!(config.validate(), Err(crate::Error::Validation(message))
                if message.contains("max_batches_per_target"))
            );
        }
    }

    #[test]
    fn test_oidc_config_disabled_no_urls_required() {
        let yaml = r#"
enabled: false
"#;
        let cfg: OidcConfig = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(!cfg.enabled);
        assert!(cfg.discovery_url.is_none());
        assert!(cfg.client_id.is_none());
        assert!(cfg.redirect_uri.is_none());
        assert!(cfg.client_secret.is_none());
        assert_eq!(cfg.provider_name, "oidc");
        assert!(!cfg.require_groups);
    }

    #[test]
    fn oidc_browser_redirect_policy_validates_transport() {
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "security": {
                "enable_auth": false,
                "oidc": {
                    "enabled": true,
                    "discovery_url": "https://login.example.com/discovery",
                    "client_id": "browser",
                },
            },
        }))
        .unwrap();

        for (environment, uri, valid) in [
            ("development", "http://localhost:3000/callback", true),
            ("development", "http://127.0.0.1:3000/callback", true),
            ("development", "http://[::1]:3000/callback", true),
            ("development", "HTTPS://app.example.com/callback", true),
            ("production", "https://app.example.com/callback", true),
            ("production", "http://localhost:3000/callback", false),
            ("development", "http://app.example.com/callback", false),
            (
                "development",
                "http://localhost.example.com/callback",
                false,
            ),
            ("development", "http://192.0.2.1/callback", false),
            ("development", "http://[2001:db8::1]/callback", false),
            ("development", "ftp://localhost/callback", false),
            ("development", "/auth/callback", false),
            ("development", "https://", false),
            (
                "development",
                "https://user@app.example.com/callback",
                false,
            ),
            (
                "development",
                "https://app.example.com/callback#fragment",
                false,
            ),
        ] {
            config.environment = environment.into();
            let oidc = config.security.oidc.as_mut().unwrap();
            oidc.redirect_uri = Some(uri.into());
            let validation = config.validate();
            if valid {
                assert!(validation.is_ok(), "{environment} {uri}: {validation:?}");
            } else {
                assert!(
                    matches!(validation, Err(crate::Error::Validation(message))
                        if message.contains("OIDC redirect URI")),
                    "{environment} {uri}"
                );
            }
        }
    }

    #[test]
    fn test_ldap_config_disabled_no_url_required() {
        let yaml = r#"
enabled: false
"#;
        let cfg: LdapConfig = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(!cfg.enabled);
        assert!(cfg.url.is_none());
        assert_eq!(cfg.provider_name, "ldap");
    }

    #[test]
    fn test_ldap_config_defaults() {
        let yaml = r#"
enabled: true
url: "ldap://localhost:389"
client_id: "test"
"#;
        let cfg: LdapConfig = serde_yaml_ng::from_str(yaml).unwrap();

        assert!(cfg.enabled);
        assert_eq!(cfg.url.as_deref(), Some("ldap://localhost:389"));
        assert_eq!(cfg.user_filter, "(uid={login})");
        assert_eq!(cfg.login_attr, "uid");
        assert_eq!(cfg.email_attr, "mail");
        assert_eq!(cfg.display_name_attr, "cn");
        assert_eq!(cfg.group_attr, "memberOf");
        assert_eq!(cfg.provider_name, "ldap");
        assert!(!cfg.starttls);
        assert!(!cfg.danger_skip_tls_verify);
        assert!(cfg.bind_dn_template.is_none());
        assert!(cfg.user_search_base.is_none());
        assert!(cfg.search_bind_dn.is_none());
        assert!(cfg.search_bind_password.is_none());
        assert!(cfg.provider_label.is_none());
        assert!(cfg.provider_icon_url.is_none());
    }

    #[test]
    fn test_ldap_config_full_deserialization() {
        let yaml = r#"
enabled: true
url: "ldaps://ldap.corp.com:636"
bind_dn_template: "uid={login},ou=people,dc=corp,dc=com"
user_search_base: "ou=people,dc=corp,dc=com"
user_filter: "(sAMAccountName={login})"
search_bind_dn: "cn=svc,dc=corp,dc=com"
search_bind_password: "secret"
login_attr: "sAMAccountName"
email_attr: "userPrincipalName"
display_name_attr: "displayName"
group_attr: "memberOf"
starttls: true
danger_skip_tls_verify: true
provider_name: "corpldap"
provider_label: "Corporate Directory"
provider_icon_url: "https://corp.com/icon.svg"
"#;
        let cfg: LdapConfig = serde_yaml_ng::from_str(yaml).unwrap();

        assert!(cfg.enabled);
        assert_eq!(cfg.url.as_deref(), Some("ldaps://ldap.corp.com:636"));
        assert_eq!(
            cfg.bind_dn_template.as_deref(),
            Some("uid={login},ou=people,dc=corp,dc=com")
        );
        assert_eq!(
            cfg.user_search_base.as_deref(),
            Some("ou=people,dc=corp,dc=com")
        );
        assert_eq!(cfg.user_filter, "(sAMAccountName={login})");
        assert_eq!(cfg.search_bind_dn.as_deref(), Some("cn=svc,dc=corp,dc=com"));
        assert_eq!(cfg.search_bind_password.as_deref(), Some("secret"));
        assert_eq!(cfg.login_attr, "sAMAccountName");
        assert_eq!(cfg.email_attr, "userPrincipalName");
        assert_eq!(cfg.display_name_attr, "displayName");
        assert_eq!(cfg.group_attr, "memberOf");
        assert!(cfg.starttls);
        assert!(cfg.danger_skip_tls_verify);
        assert_eq!(cfg.provider_name, "corpldap");
        assert_eq!(cfg.provider_label.as_deref(), Some("Corporate Directory"));
        assert_eq!(
            cfg.provider_icon_url.as_deref(),
            Some("https://corp.com/icon.svg")
        );
    }

    #[test]
    fn test_security_config_ldap_none_by_default() {
        let yaml = r#"jwt_secret: "s""#;
        let cfg: SecurityConfig = serde_yaml_ng::from_str(yaml).unwrap();

        assert!(cfg.ldap.is_none());
    }

    #[test]
    fn test_login_page_show_ldap_default_true() {
        let cfg: LoginPageConfig = serde_yaml_ng::from_str("{}").unwrap();

        assert!(cfg.show_ldap_login);
    }

    #[test]
    fn installation_branding_accepts_only_browser_image_locations() {
        for (url, valid) in [
            ("/branding/favicon.png", true),
            ("https://assets.example/attune/logo.svg?revision=2", true),
            ("https://user:secret@assets.example/logo.svg", false),
            ("http://assets.example/logo.svg", false),
            ("//assets.example/logo.svg", false),
            ("/\\assets.example/logo.svg", false),
            ("/branding/invalid\nlogo.svg", false),
            ("data:image/png;base64,...", false),
        ] {
            let branding = BrandingConfig {
                logo_url: Some(url.into()),
                ..BrandingConfig::default()
            };
            assert_eq!(branding.validate().is_ok(), valid, "{url}");
        }
    }

    #[test]
    fn cache_retention_config_defaults_match_expected_values() {
        let cfg = CacheRetentionConfig::default();

        assert!(cfg.enabled);
        assert_eq!(cfg.max_cleanup_cycle_milliseconds, 30_000);
        assert_eq!(cfg.ddl_lock_timeout_milliseconds, 250);
        assert_eq!(cfg.ddl_creation_statement_timeout_milliseconds, 5_000);
        assert_eq!(cfg.ddl_statement_timeout_milliseconds, 1_000);
        assert_eq!(cfg.statistics_interval_seconds, 300);
        assert_eq!(cfg.statistics_statement_timeout_milliseconds, 5_000);
        assert_eq!(cfg.max_generations_per_cycle, 50);
        assert_eq!(cfg.max_namespaces_per_cycle, 50);
        assert_eq!(cfg.min_traversal_window_seconds, 60 * 60);
        assert_eq!(cfg.staging_expiry_seconds, 24 * 60 * 60);
        assert!(!cfg.dry_run);
        assert!(cfg.freshness_alerts_enabled);
        assert_eq!(cfg.freshness_alert_grace_seconds, 15 * 60);
        assert_eq!(cfg.staging_failure_alert_threshold, 3);
        assert_eq!(cfg.alert_cooldown_seconds, 60 * 60);
        assert_eq!(cfg.alert_limit_per_cycle, 25);
    }

    #[test]
    fn cache_retention_config_empty_object_deserializes_to_defaults() {
        let cfg: CacheRetentionConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(cfg, CacheRetentionConfig::default());
    }

    #[test]
    fn cache_retention_config_serialization_round_trips() {
        let original = CacheRetentionConfig {
            enabled: false,
            max_cleanup_cycle_milliseconds: 5_000,
            ddl_lock_timeout_milliseconds: 100,
            ddl_creation_statement_timeout_milliseconds: 2_000,
            ddl_statement_timeout_milliseconds: 500,
            statistics_interval_seconds: 60,
            statistics_statement_timeout_milliseconds: 2_000,
            max_generations_per_cycle: 10,
            max_namespaces_per_cycle: 7,
            min_traversal_window_seconds: 120,
            staging_expiry_seconds: 3600,
            dry_run: true,
            freshness_alerts_enabled: false,
            freshness_alert_grace_seconds: 30,
            staging_failure_alert_threshold: 9,
            alert_cooldown_seconds: 42,
            alert_limit_per_cycle: 3,
        };

        let json = serde_json::to_value(&original).expect("serialize cache retention config");
        let reloaded: CacheRetentionConfig =
            serde_json::from_value(json).expect("deserialize cache retention config");

        assert_eq!(reloaded, original);
    }

    /// Simulates reloading a persisted config value that predates a newly
    /// added field: only a subset of fields is present, and the rest must
    /// fall back to their defaults rather than failing to deserialize.
    #[test]
    fn cache_retention_config_partial_json_fills_defaults_on_reload() {
        let cfg: CacheRetentionConfig = serde_json::from_value(serde_json::json!({
            "max_cleanup_cycle_milliseconds": 42,
            "dry_run": true,
        }))
        .expect("partial cache retention config should deserialize");

        assert_eq!(cfg.max_cleanup_cycle_milliseconds, 42);
        assert!(cfg.dry_run);
        // Untouched fields fall back to defaults.
        assert!(cfg.enabled);
        assert_eq!(cfg.ddl_creation_statement_timeout_milliseconds, 5_000);
        assert_eq!(
            cfg.ddl_statement_timeout_milliseconds,
            default_cache_ddl_statement_timeout_milliseconds()
        );
        assert_eq!(
            cfg.max_generations_per_cycle,
            default_cache_retention_max_generations_per_cycle()
        );
        assert_eq!(
            cfg.max_namespaces_per_cycle,
            default_cache_retention_max_namespaces_per_cycle()
        );
        assert_eq!(
            cfg.min_traversal_window_seconds,
            default_cache_retention_min_traversal_window_seconds()
        );
        assert_eq!(
            cfg.staging_expiry_seconds,
            default_cache_retention_staging_expiry_seconds()
        );
        assert!(cfg.freshness_alerts_enabled);
        assert_eq!(
            cfg.freshness_alert_grace_seconds,
            default_cache_freshness_alert_grace_seconds()
        );
        assert_eq!(
            cfg.staging_failure_alert_threshold,
            default_cache_staging_failure_alert_threshold()
        );
        assert_eq!(
            cfg.alert_cooldown_seconds,
            default_cache_alert_cooldown_seconds()
        );
        assert_eq!(
            cfg.alert_limit_per_cycle,
            default_cache_alert_limit_per_cycle()
        );
    }

    #[test]
    fn cache_retention_config_disabled_via_partial_override() {
        let cfg: CacheRetentionConfig =
            serde_json::from_value(serde_json::json!({"enabled": false})).unwrap();
        assert!(!cfg.enabled);
        // Everything else keeps its default even though the object only
        // overrides one field, exercising the same defaulting path used
        // when the supervisor reloads its config each cycle.
        assert_eq!(
            cfg.max_cleanup_cycle_milliseconds,
            default_cache_cleanup_cycle_milliseconds()
        );
    }

    #[test]
    fn config_embeds_cache_retention_defaults() {
        // `cache_retention` is optional in serialized configuration; a
        // config document that omits it entirely must still produce the
        // documented defaults so the supervisor cycle has a usable object
        // on first load.
        let cfg: Config = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(cfg.cache_retention, CacheRetentionConfig::default());
    }

    #[test]
    fn test_login_page_show_ldap_explicit_false() {
        let cfg: LoginPageConfig = serde_yaml_ng::from_str("show_ldap_login: false").unwrap();

        assert!(!cfg.show_ldap_login);
    }
}
