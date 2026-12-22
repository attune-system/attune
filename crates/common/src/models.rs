//! Data models for Attune services
//!
//! This module contains the data models that map to the database schema.
//! Models are organized by functional area and use SQLx for database operations.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use sqlx::FromRow;

// Re-export common types
pub use action::*;
pub use artifact::Artifact;
pub use artifact_upload_grant::ArtifactUploadGrant;
pub use artifact_version::ArtifactVersion;
pub use cache::*;
pub use entity_history::*;
pub use enums::*;
pub use event::*;
pub use execution::*;
pub use identity::*;
pub use inquiry::*;
pub use key::*;
pub use notification::*;
pub use pack::*;
pub use pack_install::*;
pub use pack_registry_index::*;
pub use pack_release::*;
pub use pack_test::*;
pub use rule::*;
pub use runtime::*;
pub use trigger::*;
pub use work_queue::*;
pub use workflow::dashboard::*;
pub use workflow::*;

/// Common ID type used throughout the system
pub type Id = i64;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type, utoipa::ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[sqlx(type_name = "management_origin", rename_all = "snake_case")]
pub enum ManagementOriginKind {
    Platform,
    Pack,
    AdHoc,
}

/// Lifecycle ownership is independent of the namespace in a component ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagementOrigin {
    Platform {
        catalog_revision: i32,
    },
    /// Legacy installations can have no immutable release until their upgrade.
    Pack {
        pack_id: Id,
        release_id: Option<Id>,
    },
    AdHoc,
}

#[derive(Debug, Clone, FromRow)]
pub struct IntrinsicHandler {
    pub r#ref: String,
    pub catalog_revision: i32,
    pub allowed_component_refs: Vec<String>,
    pub param_schema: JsonSchema,
    pub out_schema: JsonSchema,
}

/// JSON dictionary type
pub type JsonDict = JsonValue;

/// JSON schema type
pub type JsonSchema = JsonValue;

pub mod schema_type {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct SchemaType {
        pub id: Id,
        pub r#ref: String,
        pub pack: Id,
        pub pack_ref: String,
        pub label: String,
        pub description: Option<String>,
        pub schema: JsonSchema,
        pub reference_visibility: ActionReferenceVisibility,
        pub reference_allowed_pack_refs: Vec<String>,
        pub managed_release: Option<Id>,
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct SchemaTypeRevision {
        pub id: Id,
        pub release: Id,
        pub type_ref: String,
        pub definition: JsonValue,
        pub content_digest: String,
        pub created: DateTime<Utc>,
    }
}

/// Enumeration types
pub mod enums {
    use serde::{Deserialize, Serialize};
    use sqlx::Type;
    use std::fmt;
    use std::str::FromStr;
    use utoipa::ToSchema;

    /// How parameters should be delivered to an action
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "lowercase")]
    pub enum ParameterDelivery {
        /// Do not deliver an input document; argv still uses explicit public bindings.
        None,
        /// Pass parameters via stdin (secure, recommended for most cases)
        #[default]
        Stdin,
        /// Pass parameters via temporary file (secure, best for large payloads)
        File,
    }

    impl fmt::Display for ParameterDelivery {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::None => write!(f, "none"),
                Self::Stdin => write!(f, "stdin"),
                Self::File => write!(f, "file"),
            }
        }
    }

    impl FromStr for ParameterDelivery {
        type Err = String;

        fn from_str(s: &str) -> Result<Self, Self::Err> {
            match s.to_lowercase().as_str() {
                "none" => Ok(Self::None),
                "stdin" => Ok(Self::Stdin),
                "file" => Ok(Self::File),
                _ => Err(format!("Invalid parameter delivery method: {}", s)),
            }
        }
    }

    impl sqlx::Type<sqlx::Postgres> for ParameterDelivery {
        fn type_info() -> sqlx::postgres::PgTypeInfo {
            <String as sqlx::Type<sqlx::Postgres>>::type_info()
        }
    }

    impl<'r> sqlx::Decode<'r, sqlx::Postgres> for ParameterDelivery {
        fn decode(value: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
            let s = <String as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
            s.parse().map_err(|e: String| e.into())
        }
    }

    impl<'q> sqlx::Encode<'q, sqlx::Postgres> for ParameterDelivery {
        fn encode_by_ref(
            &self,
            buf: &mut sqlx::postgres::PgArgumentBuffer,
        ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
            <String as sqlx::Encode<sqlx::Postgres>>::encode(self.to_string(), buf)
        }
    }

    /// Format for parameter serialization
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "lowercase")]
    pub enum ParameterFormat {
        /// KEY='VALUE' format (one per line)
        Dotenv,
        /// JSON object
        #[default]
        Json,
        /// YAML format
        Yaml,
    }

    impl fmt::Display for ParameterFormat {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Json => write!(f, "json"),
                Self::Dotenv => write!(f, "dotenv"),
                Self::Yaml => write!(f, "yaml"),
            }
        }
    }

    impl FromStr for ParameterFormat {
        type Err = String;

        fn from_str(s: &str) -> Result<Self, Self::Err> {
            match s.to_lowercase().as_str() {
                "json" => Ok(Self::Json),
                "dotenv" => Ok(Self::Dotenv),
                "yaml" => Ok(Self::Yaml),
                _ => Err(format!("Invalid parameter format: {}", s)),
            }
        }
    }

    impl sqlx::Type<sqlx::Postgres> for ParameterFormat {
        fn type_info() -> sqlx::postgres::PgTypeInfo {
            <String as sqlx::Type<sqlx::Postgres>>::type_info()
        }
    }

    impl<'r> sqlx::Decode<'r, sqlx::Postgres> for ParameterFormat {
        fn decode(value: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
            let s = <String as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
            s.parse().map_err(|e: String| e.into())
        }
    }

    impl<'q> sqlx::Encode<'q, sqlx::Postgres> for ParameterFormat {
        fn encode_by_ref(
            &self,
            buf: &mut sqlx::postgres::PgArgumentBuffer,
        ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
            <String as sqlx::Encode<sqlx::Postgres>>::encode(self.to_string(), buf)
        }
    }

    /// Format for action output parsing
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "lowercase")]
    pub enum OutputFormat {
        /// Plain text (no parsing)
        #[default]
        Text,
        /// Parse as JSON
        Json,
        /// Parse as YAML
        Yaml,
        /// Parse as JSON Lines (each line is a separate JSON object/value)
        Jsonl,
    }

    impl fmt::Display for OutputFormat {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Text => write!(f, "text"),
                Self::Json => write!(f, "json"),
                Self::Yaml => write!(f, "yaml"),
                Self::Jsonl => write!(f, "jsonl"),
            }
        }
    }

    impl FromStr for OutputFormat {
        type Err = String;

        fn from_str(s: &str) -> Result<Self, Self::Err> {
            match s.to_lowercase().as_str() {
                "text" => Ok(Self::Text),
                "json" => Ok(Self::Json),
                "yaml" => Ok(Self::Yaml),
                "jsonl" => Ok(Self::Jsonl),
                _ => Err(format!("Invalid output format: {}", s)),
            }
        }
    }

    impl sqlx::Type<sqlx::Postgres> for OutputFormat {
        fn type_info() -> sqlx::postgres::PgTypeInfo {
            <String as sqlx::Type<sqlx::Postgres>>::type_info()
        }
    }

    impl<'r> sqlx::Decode<'r, sqlx::Postgres> for OutputFormat {
        fn decode(value: sqlx::postgres::PgValueRef<'r>) -> Result<Self, sqlx::error::BoxDynError> {
            let s = <String as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
            s.parse().map_err(|e: String| e.into())
        }
    }

    impl<'q> sqlx::Encode<'q, sqlx::Postgres> for OutputFormat {
        fn encode_by_ref(
            &self,
            buf: &mut sqlx::postgres::PgArgumentBuffer,
        ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
            <String as sqlx::Encode<sqlx::Postgres>>::encode(self.to_string(), buf)
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "worker_type_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum WorkerType {
        Local,
        Remote,
        Container,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "worker_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum WorkerStatus {
        Active,
        Inactive,
        Busy,
        Error,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "sensor_process_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum SensorProcessStatus {
        Starting,
        Running,
        Stopped,
        Failed,
        Backoff,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "worker_role_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum WorkerRole {
        Action,
        Sensor,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "enforcement_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum EnforcementStatus {
        Created,
        Processed,
        Disabled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "enforcement_condition_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum EnforcementCondition {
        Any,
        All,
    }

    #[derive(
        Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema, Default,
    )]
    #[sqlx(type_name = "execution_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum ExecutionStatus {
        #[default]
        Requested,
        Scheduling,
        Scheduled,
        Running,
        Completed,
        Failed,
        Canceling,
        Cancelled,
        Timeout,
        Abandoned,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "inquiry_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum InquiryStatus {
        Pending,
        Responded,
        Timeout,
        Cancelled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "policy_method_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum PolicyMethod {
        Cancel,
        Enqueue,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "owner_type_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum OwnerType {
        System,
        Identity,
        Pack,
        Action,
        Sensor,
    }

    /// Cache mutation contract, fixed when the namespace is created.
    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(type_name = "cache_mode_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum CacheMode {
        #[default]
        Snapshot,
        Live,
    }

    /// Admission behavior when a namespace has an unpublished refresh.
    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(type_name = "cache_refresh_concurrency_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum CacheRefreshConcurrency {
        Reuse,
        Conflict,
        #[default]
        Parallel,
    }

    /// Lifecycle state for an immutable cache generation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "cache_generation_state_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum CacheGenerationState {
        Staging,
        Ready,
        Active,
        Retired,
        Failed,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(
        type_name = "workflow_cache_iteration_state_enum",
        rename_all = "lowercase"
    )]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowCacheIterationState {
        Scanning,
        Completed,
        Failed,
        Cancelled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "workflow_task_wait_kind_enum", rename_all = "snake_case")]
    #[serde(rename_all = "snake_case")]
    pub enum WorkflowTaskWaitKind {
        Inquiry,
        Execution,
        WorkQueueItem,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "workflow_task_wait_state_enum", rename_all = "snake_case")]
    #[serde(rename_all = "snake_case")]
    pub enum WorkflowTaskWaitState {
        Waiting,
        Failed,
        TimedOut,
        Cancelled,
        Released,
    }

    impl WorkflowTaskWaitState {
        pub fn is_terminal(self) -> bool {
            self != Self::Waiting
        }
    }

    impl WorkflowCacheIterationState {
        pub fn is_terminal(self) -> bool {
            self != Self::Scanning
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "notification_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum NotificationState {
        Created,
        Queued,
        Processing,
        Error,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "artifact_type_enum", rename_all = "snake_case")]
    #[serde(rename_all = "snake_case")]
    pub enum ArtifactType {
        FileBinary,
        #[serde(rename = "file_datatable")]
        #[sqlx(rename = "file_datatable")]
        FileDataTable,
        FileImage,
        FileText,
        Other,
        Progress,
        Url,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "artifact_retention_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum RetentionPolicyType {
        Versions,
        Days,
        Hours,
        Minutes,
    }

    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(
        type_name = "action_reference_visibility_enum",
        rename_all = "lowercase"
    )]
    #[serde(rename_all = "lowercase")]
    pub enum ActionReferenceVisibility {
        #[default]
        Public,
        Private,
        Restricted,
    }

    impl fmt::Display for ActionReferenceVisibility {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(match self {
                Self::Public => "public",
                Self::Private => "private",
                Self::Restricted => "restricted",
            })
        }
    }

    /// Visibility level for artifacts.
    /// - `Public`: viewable by all authenticated users on the platform.
    /// - `Private`: restricted based on the artifact's `scope` and `owner` fields.
    ///   Full RBAC enforcement is deferred; for now the field enables filtering.
    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(type_name = "artifact_visibility_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum ArtifactVisibility {
        Public,
        #[default]
        Private,
    }

    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(type_name = "artifact_classification_enum", rename_all = "snake_case")]
    #[serde(rename_all = "snake_case")]
    pub enum ArtifactClassification {
        #[default]
        General,
        RuntimeLog,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "artifact_body_state_enum", rename_all = "snake_case")]
    #[serde(rename_all = "snake_case")]
    pub enum ArtifactBodyState {
        Pending,
        Ready,
        Deleting,
        CleanupClaimed,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(
        type_name = "artifact_upload_grant_state_enum",
        rename_all = "snake_case"
    )]
    #[serde(rename_all = "snake_case")]
    pub enum ArtifactUploadGrantState {
        Issued,
        Completed,
        Expired,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "log_stream_backend_enum", rename_all = "snake_case")]
    #[serde(rename_all = "snake_case")]
    pub enum LogStreamBackend {
        ObjectSegments,
        SharedFile,
    }

    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(type_name = "dashboard_scope_type_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum DashboardScopeType {
        #[default]
        Global,
        Pack,
        Identity,
    }

    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(type_name = "dashboard_visibility_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum DashboardVisibility {
        #[default]
        Private,
        Pack,
        Public,
    }

    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(
        type_name = "work_queue_update_strategy_enum",
        rename_all = "snake_case"
    )]
    #[serde(rename_all = "snake_case")]
    pub enum WorkQueueUpdateStrategy {
        Immutable,
        #[default]
        Replace,
        MergePatch,
    }

    #[derive(
        Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema,
    )]
    #[sqlx(type_name = "work_queue_batch_mode_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum WorkQueueBatchMode {
        #[default]
        Single,
        Batch,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "work_queue_item_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum WorkQueueItemStatus {
        Queued,
        Leased,
        Retry,
        Completed,
        Failed,
        Skipped,
        Cancelled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(
        type_name = "work_queue_dispatch_status_enum",
        rename_all = "lowercase"
    )]
    #[serde(rename_all = "lowercase")]
    pub enum WorkQueueDispatchStatus {
        Leased,
        Dispatched,
        Completed,
        Failed,
        Released,
        Cancelled,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, sqlx::Type)]
    #[serde(rename_all = "lowercase")]
    #[sqlx(type_name = "work_queue_bulk_outcome_status", rename_all = "lowercase")]
    pub enum WorkQueueAckItemStatus {
        Completed,
        Retry,
        Failed,
        Skipped,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum WorkQueueTunableSource {
        Literal,
        PackConfig,
        Keystore,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, ToSchema)]
    #[sqlx(type_name = "workflow_task_status_enum", rename_all = "lowercase")]
    #[serde(rename_all = "lowercase")]
    pub enum WorkflowTaskStatus {
        Pending,
        Running,
        Completed,
        Failed,
        Skipped,
        Cancelled,
    }
}

/// Pack model
pub mod pack {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Pack {
        pub id: Id,
        #[serde(default)]
        pub owner_roles: Vec<String>,
        pub r#ref: String,
        pub label: String,
        pub description: Option<String>,
        pub version: String,
        pub conf_schema: JsonSchema,
        pub config: JsonDict,
        pub meta: JsonDict,
        pub tags: Vec<String>,
        pub runtime_deps: Vec<String>,
        pub dependencies: Vec<String>,
        pub is_standard: bool,
        pub installers: JsonDict,
        #[sqlx(default)]
        pub worker_selector: JsonDict,
        #[sqlx(default)]
        pub worker_tolerations: JsonDict,
        #[sqlx(default)]
        pub worker_affinity: JsonDict,
        // Installation metadata (nullable for non-installed packs)
        pub source_type: Option<String>,
        pub source_url: Option<String>,
        pub source_ref: Option<String>,
        pub checksum: Option<String>,
        pub checksum_verified: Option<bool>,
        pub installed_at: Option<DateTime<Utc>>,
        pub installed_by: Option<Id>,
        pub installation_method: Option<String>,
        pub storage_path: Option<String>,
        pub install_status: String,
        pub active_release: Option<Id>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl Pack {
        pub fn worker_selector_labels(&self) -> std::collections::BTreeMap<String, String> {
            crate::scheduling::parse_worker_selector(&self.worker_selector).unwrap_or_default()
        }

        pub fn worker_toleration_specs(&self) -> Vec<crate::scheduling::WorkerToleration> {
            crate::scheduling::parse_worker_tolerations(&self.worker_tolerations)
                .unwrap_or_default()
        }

        pub fn worker_affinity_spec(&self) -> crate::scheduling::WorkerAffinity {
            crate::scheduling::parse_worker_affinity(&self.worker_affinity).unwrap_or_default()
        }
    }
}

pub mod pack_release {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct PackRelease {
        pub id: Id,
        pub pack: Id,
        pub pack_ref: String,
        pub version: String,
        pub digest: String,
        pub object_key: Option<String>,
        pub provider_version: Option<String>,
        pub content_path: String,
        pub archive_size: i64,
        pub manifest: JsonDict,
        pub created: DateTime<Utc>,
        pub inactive_since: Option<DateTime<Utc>>,
    }
}

pub mod pack_registry_index {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct PackRegistryIndex {
        pub id: Id,
        pub name: Option<String>,
        pub url: String,
        pub position: i32,
        pub enabled: bool,
        pub is_standard: bool,
        pub headers: JsonDict,
        pub source_headers: JsonDict,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }
}

/// Runtime model
pub mod runtime {
    use super::*;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use tracing::{debug, warn};

    /// Configuration for how a runtime executes actions.
    ///
    /// Stored as JSONB in the `runtime.execution_config` column.
    /// Caller admission metadata `permitted_caller_env` is validated separately
    /// by `execution_env` against the raw immutable runtime/version snapshot;
    /// it is not a process-construction or template-expansion setting.
    /// Uses template variables that are resolved at execution time:
    /// - `{pack_dir}` — absolute path to the pack directory
    /// - `{env_dir}` — resolved environment directory
    ///   When an external `env_dir` is provided (e.g., from `runtime_envs_dir`
    ///   config), that path is used directly. Otherwise falls back to
    ///   `pack_dir/dir_name` for backward compatibility.
    /// - `{interpreter}` — resolved interpreter path
    /// - `{action_file}` — absolute path to the action script file
    /// - `{manifest_path}` — absolute path to the dependency manifest file
    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    pub struct RuntimeExecutionConfig {
        /// Canonical pack-defined toolchain. Exact digest admission is required.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lifecycle: Option<crate::runtime_lifecycle::RuntimeRecipe>,

        /// Interpreter configuration (how to invoke the action script)
        #[serde(default)]
        pub interpreter: InterpreterConfig,

        /// Strategy for inline code execution.
        #[serde(default)]
        pub inline_execution: InlineExecutionConfig,

        /// Optional isolated environment configuration (venv, node_modules, etc.)
        #[serde(default)]
        pub environment: Option<EnvironmentConfig>,

        /// Optional dependency management configuration
        #[serde(default)]
        pub dependencies: Option<DependencyConfig>,

        /// Optional environment variables to set during action execution.
        ///
        /// Entries support the same template variables as other fields:
        /// `{pack_dir}`, `{env_dir}`, `{interpreter}`, `{manifest_path}`.
        ///
        /// The shorthand string form replaces the variable entirely:
        /// `{"NODE_PATH": "{env_dir}/node_modules"}`
        ///
        /// The object form supports declarative merge semantics:
        /// `{"PYTHONPATH": {"value": "{pack_dir}/lib", "operation": "prepend"}}`
        #[serde(default)]
        pub env_vars: HashMap<String, RuntimeEnvVarConfig>,
    }

    /// Declarative configuration for a single runtime environment variable.
    ///
    /// The string form is shorthand for `{ "value": "...", "operation": "set" }`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(untagged)]
    pub enum RuntimeEnvVarConfig {
        Value(String),
        Spec(RuntimeEnvVarSpec),
    }

    /// Full configuration for a runtime environment variable.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    pub struct RuntimeEnvVarSpec {
        /// Template value to resolve for this variable.
        pub value: String,

        /// How the resolved value should be merged with any existing value.
        #[serde(default)]
        pub operation: RuntimeEnvVarOperation,

        /// Separator used for prepend/append operations.
        #[serde(default = "default_env_var_separator")]
        pub separator: String,
    }

    /// Merge behavior for runtime-provided environment variables.
    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum RuntimeEnvVarOperation {
        #[default]
        Set,
        Prepend,
        Append,
    }

    fn default_env_var_separator() -> String {
        ":".to_string()
    }

    /// Controls how inline code is materialized before execution.
    #[derive(Debug, Clone, Serialize, Deserialize, Default)]
    pub struct InlineExecutionConfig {
        /// Whether inline code is passed directly to the interpreter or first
        /// written to a temporary file.
        #[serde(default)]
        pub strategy: InlineExecutionStrategy,

        /// Optional extension for temporary inline files (e.g. ".sh").
        #[serde(default)]
        pub extension: Option<String>,

        /// When true, inline wrapper files export the merged input map as shell
        /// environment variables (`PARAM_*` and bare names) before executing the
        /// script body.
        #[serde(default)]
        pub inject_shell_helpers: bool,
    }

    #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
    #[serde(rename_all = "snake_case")]
    pub enum InlineExecutionStrategy {
        #[default]
        Direct,
        TempFile,
    }

    /// Describes the interpreter binary and how it invokes action scripts.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct InterpreterConfig {
        /// Path or name of the interpreter binary (e.g., "python3", "/bin/bash").
        #[serde(default = "default_interpreter_binary")]
        pub binary: String,

        /// Additional arguments inserted before the action file path
        /// (e.g., `["-u"]` for unbuffered Python output).
        #[serde(default)]
        pub args: Vec<String>,

        /// File extension this runtime handles (e.g., ".py", ".sh").
        /// Used to match actions to runtimes when runtime_name is not explicit.
        #[serde(default)]
        pub file_extension: Option<String>,
    }

    fn default_interpreter_binary() -> String {
        String::new()
    }

    impl Default for InterpreterConfig {
        fn default() -> Self {
            Self {
                binary: default_interpreter_binary(),
                args: Vec::new(),
                file_extension: None,
            }
        }
    }

    /// Describes how to create and manage an isolated runtime environment
    /// (e.g., Python virtualenv, Node.js node_modules).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct EnvironmentConfig {
        /// Type of environment: "virtualenv", "node_modules", "none".
        pub env_type: String,

        /// Fallback directory name relative to the pack directory (e.g., ".venv").
        /// Only used when no external `env_dir` is provided (legacy/bare-metal).
        /// In production, the env_dir is computed externally as
        /// `{runtime_envs_dir}/{pack_ref}/{runtime_name}`.
        #[serde(default = "super::runtime::default_env_dir_name")]
        pub dir_name: String,

        /// Command(s) to create the environment.
        /// Template variables: `{env_dir}`, `{pack_dir}`.
        /// Example: `["python3", "-m", "venv", "{env_dir}"]`
        #[serde(default)]
        pub create_command: Vec<String>,

        /// Path to the interpreter inside the environment.
        /// When the environment exists, this overrides `interpreter.binary`.
        /// Template variables: `{env_dir}`.
        /// Example: `"{env_dir}/bin/python3"`
        pub interpreter_path: Option<String>,
    }

    /// Describes how to detect and install dependencies for a pack.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct DependencyConfig {
        /// Name of the manifest file to look for in the pack directory
        /// (e.g., "requirements.txt", "package.json").
        pub manifest_file: String,

        /// Command to install dependencies.
        /// Template variables: `{interpreter}`, `{env_dir}`, `{manifest_path}`, `{pack_dir}`.
        /// Example: `["{interpreter}", "-m", "pip", "install", "-r", "{manifest_path}"]`
        #[serde(default)]
        pub install_command: Vec<String>,
    }

    fn default_env_dir_name() -> String {
        ".venv".to_string()
    }

    impl RuntimeExecutionConfig {
        /// Resolve template variables in a single string.
        pub fn resolve_template(template: &str, vars: &HashMap<&str, String>) -> String {
            let mut result = template.to_string();
            for (key, value) in vars {
                result = result.replace(&format!("{{{}}}", key), value);
            }
            result
        }

        /// Resolve the interpreter binary path using a pack-relative env_dir
        /// (legacy fallback — prefers [`resolve_interpreter_with_env`]).
        pub fn resolve_interpreter(&self, pack_dir: &Path) -> PathBuf {
            let fallback_env_dir = self
                .environment
                .as_ref()
                .map(|cfg| pack_dir.join(&cfg.dir_name));
            self.resolve_interpreter_with_env(pack_dir, fallback_env_dir.as_deref())
        }

        /// Resolve the interpreter binary path for a given pack directory and
        /// an explicit environment directory.
        ///
        /// If `env_dir` is provided and exists on disk, returns the
        /// environment's interpreter. Otherwise returns the system interpreter.
        pub fn resolve_interpreter_with_env(
            &self,
            pack_dir: &Path,
            env_dir: Option<&Path>,
        ) -> PathBuf {
            if let Some(ref env_cfg) = self.environment {
                if let Some(ref interp_path_template) = env_cfg.interpreter_path {
                    if let Some(env_dir) = env_dir {
                        if env_dir.exists() {
                            let mut vars = HashMap::new();
                            vars.insert("env_dir", env_dir.to_string_lossy().to_string());
                            vars.insert("pack_dir", pack_dir.to_string_lossy().to_string());
                            let resolved = Self::resolve_template(interp_path_template, &vars);
                            let resolved_path = PathBuf::from(&resolved);
                            // Path::exists() follows symlinks — returns true only
                            // if the final target is reachable. A valid symlink to
                            // an existing executable passes this check just fine.
                            if resolved_path.exists() {
                                debug!(
                                    "Using environment interpreter: {} (template: '{}', env_dir: {})",
                                    resolved_path.display(),
                                    interp_path_template,
                                    env_dir.display(),
                                );
                                return resolved_path;
                            }
                            // exists() returned false — check whether the path is
                            // a broken symlink (symlink_metadata succeeds for the
                            // link itself even when its target is missing).
                            let is_broken_symlink = std::fs::symlink_metadata(&resolved_path)
                                .map(|m| m.file_type().is_symlink())
                                .unwrap_or(false);
                            if is_broken_symlink {
                                // Read the dangling target for the diagnostic
                                let target = std::fs::read_link(&resolved_path)
                                    .map(|t| t.display().to_string())
                                    .unwrap_or_else(|_| "<unreadable>".to_string());
                                warn!(
                                    "Environment interpreter at '{}' is a broken symlink \
                                     (target '{}' does not exist). This typically happens \
                                     when the venv was created by a different container \
                                     where python3 lives at a different path. \
                                     Recreate the venv with `--copies` or delete '{}' \
                                     and restart the worker. \
                                     Falling back to system interpreter '{}'",
                                    resolved_path.display(),
                                    target,
                                    env_dir.display(),
                                    self.interpreter.binary,
                                );
                            } else {
                                warn!(
                                    "Environment interpreter not found at resolved path '{}' \
                                     (template: '{}', env_dir: {}). \
                                     Falling back to system interpreter '{}'",
                                    resolved_path.display(),
                                    interp_path_template,
                                    env_dir.display(),
                                    self.interpreter.binary,
                                );
                            }
                        } else {
                            warn!(
                                "Environment directory does not exist: {}. \
                                 Expected interpreter template '{}' cannot be resolved. \
                                 Falling back to system interpreter '{}'",
                                env_dir.display(),
                                interp_path_template,
                                self.interpreter.binary,
                            );
                        }
                    } else {
                        debug!(
                            "No env_dir provided; skipping environment interpreter resolution. \
                             Using system interpreter '{}'",
                            self.interpreter.binary,
                        );
                    }
                } else {
                    debug!(
                        "No interpreter_path configured in environment config. \
                         Using system interpreter '{}'",
                        self.interpreter.binary,
                    );
                }
            } else {
                debug!(
                    "No environment config present. Using system interpreter '{}'",
                    self.interpreter.binary,
                );
            }
            PathBuf::from(&self.interpreter.binary)
        }

        /// Resolve the working directory for action execution.
        /// Returns the pack directory.
        pub fn resolve_working_dir(&self, pack_dir: &Path) -> PathBuf {
            pack_dir.to_path_buf()
        }

        /// Resolve the environment directory for a pack (legacy pack-relative
        /// fallback — callers should prefer computing `env_dir` externally
        /// from `runtime_envs_dir`).
        pub fn resolve_env_dir(&self, pack_dir: &Path) -> Option<PathBuf> {
            self.environment
                .as_ref()
                .map(|env_cfg| pack_dir.join(&env_cfg.dir_name))
        }

        /// Check whether the pack directory has a dependency manifest file.
        pub fn has_dependencies(&self, pack_dir: &Path) -> bool {
            match self.dependency_manifest_path(pack_dir) {
                Ok(path) => path.is_some(),
                Err(error) => {
                    tracing::warn!(%error, "Ignoring an invalid runtime dependency manifest");
                    false
                }
            }
        }

        pub fn dependency_manifest_path(&self, pack_dir: &Path) -> crate::Result<Option<PathBuf>> {
            let Some(dependencies) = &self.dependencies else {
                return Ok(None);
            };
            let path = crate::runtime_paths::validate_manifest_name(&dependencies.manifest_file)?;
            crate::runtime_paths::pack_file(pack_dir, path)
        }

        pub async fn dependency_manifest_checksum(
            &self,
            pack_dir: &Path,
        ) -> crate::Result<Option<String>> {
            let Some(path) = self.dependency_manifest_path(pack_dir)? else {
                return Ok(None);
            };
            use tokio::io::AsyncReadExt;
            let file = crate::runtime_paths::open_pack_file(pack_dir, &path)?;
            let mut bytes = Vec::new();
            tokio::fs::File::from_std(file)
                .read_to_end(&mut bytes)
                .await
                .map_err(|error| crate::Error::io(error.to_string()))?;
            Ok(Some(crate::runtime_cache::sha256_bytes(&bytes)))
        }

        /// Build template variables using a pack-relative env_dir
        /// (legacy fallback — prefers [`build_template_vars_with_env`]).
        pub fn build_template_vars(&self, pack_dir: &Path) -> HashMap<&'static str, String> {
            let fallback_env_dir = self
                .environment
                .as_ref()
                .map(|cfg| pack_dir.join(&cfg.dir_name));
            self.build_template_vars_with_env(pack_dir, fallback_env_dir.as_deref())
        }

        /// Build template variables for a given pack directory and an explicit
        /// environment directory.
        ///
        /// The `env_dir` should be the external runtime environment path
        /// (e.g., `/opt/attune/runtime_envs/{pack_ref}/{runtime_name}`).
        /// If `None`, falls back to the pack-relative `dir_name`.
        pub fn build_template_vars_with_env(
            &self,
            pack_dir: &Path,
            env_dir: Option<&Path>,
        ) -> HashMap<&'static str, String> {
            let mut vars = HashMap::new();
            vars.insert("pack_dir", pack_dir.to_string_lossy().to_string());

            if let Some(env_dir) = env_dir {
                vars.insert("env_dir", env_dir.to_string_lossy().to_string());
            } else if let Some(ref env_cfg) = self.environment {
                let fallback = pack_dir.join(&env_cfg.dir_name);
                vars.insert("env_dir", fallback.to_string_lossy().to_string());
            }

            let interpreter = self.resolve_interpreter_with_env(pack_dir, env_dir);
            vars.insert("interpreter", interpreter.to_string_lossy().to_string());

            if let Ok(Some(manifest_path)) = self.dependency_manifest_path(pack_dir) {
                vars.insert("manifest_path", manifest_path.to_string_lossy().to_string());
            }

            vars
        }

        /// Resolve a command template (Vec<String>) with the given variables.
        pub fn resolve_command(
            cmd_template: &[String],
            vars: &HashMap<&str, String>,
        ) -> Vec<String> {
            cmd_template
                .iter()
                .map(|part| Self::resolve_template(part, vars))
                .collect()
        }

        /// Check if this runtime can execute a file based on its extension.
        pub fn matches_file_extension(&self, file_path: &Path) -> bool {
            if let Some(ref ext) = self.interpreter.file_extension {
                let expected = ext.trim_start_matches('.');
                file_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.eq_ignore_ascii_case(expected))
                    .unwrap_or(false)
            } else {
                false
            }
        }
    }

    impl RuntimeEnvVarConfig {
        /// Resolve this environment variable against the current template
        /// variables and any existing value already present in the process env.
        pub fn resolve(
            &self,
            vars: &HashMap<&str, String>,
            existing_value: Option<&str>,
        ) -> String {
            match self {
                Self::Value(value) => RuntimeExecutionConfig::resolve_template(value, vars),
                Self::Spec(spec) => {
                    let resolved = RuntimeExecutionConfig::resolve_template(&spec.value, vars);
                    match spec.operation {
                        RuntimeEnvVarOperation::Set => resolved,
                        RuntimeEnvVarOperation::Prepend => {
                            join_env_var_values(&resolved, existing_value, &spec.separator)
                        }
                        RuntimeEnvVarOperation::Append => join_env_var_values(
                            existing_value.unwrap_or_default(),
                            Some(&resolved),
                            &spec.separator,
                        ),
                    }
                }
            }
        }
    }

    fn join_env_var_values(left: &str, right: Option<&str>, separator: &str) -> String {
        match (left.is_empty(), right.unwrap_or_default().is_empty()) {
            (true, true) => String::new(),
            (false, true) => left.to_string(),
            (true, false) => right.unwrap_or_default().to_string(),
            (false, false) => format!("{}{}{}", left, separator, right.unwrap_or_default()),
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Runtime {
        pub id: Id,
        pub r#ref: String,
        pub pack: Option<Id>,
        pub pack_ref: Option<String>,
        pub description: Option<String>,
        pub name: String,
        pub aliases: Vec<String>,
        pub distributions: JsonDict,
        pub installation: Option<JsonDict>,
        pub installers: JsonDict,
        pub execution_config: JsonDict,
        pub auto_detected: bool,
        pub detection_config: JsonDict,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl Runtime {
        /// Parse the `execution_config` JSONB into a typed `RuntimeExecutionConfig`.
        pub fn parsed_execution_config(&self) -> RuntimeExecutionConfig {
            serde_json::from_value(self.execution_config.clone()).unwrap_or_default()
        }
    }

    /// A specific version of a runtime (e.g., Python 3.12.1, Node.js 20.11.0).
    ///
    /// Each version stores its own complete `execution_config` so the worker can
    /// use a version-specific interpreter binary, environment commands, etc.
    /// Actions and sensors declare an optional version constraint (semver range)
    /// which is matched against available `RuntimeVersion` rows at execution time.
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct RuntimeVersion {
        pub id: Id,
        /// Parent runtime ID (FK → runtime.id)
        pub runtime: Id,
        /// Parent runtime ref for display/filtering (e.g., "core.python")
        pub runtime_ref: String,
        /// Semantic version string (e.g., "3.12.1", "20.11.0")
        pub version: String,
        /// Major version component (nullable for non-numeric schemes)
        pub version_major: Option<i32>,
        /// Minor version component
        pub version_minor: Option<i32>,
        /// Patch version component
        pub version_patch: Option<i32>,
        /// Complete execution configuration for this version
        /// (same structure as `runtime.execution_config`)
        pub execution_config: JsonDict,
        /// Version-specific distribution/verification metadata
        pub distributions: JsonDict,
        /// Whether this is the default version for the parent runtime
        pub is_default: bool,
        /// Whether this version is verified as available on the system
        pub available: bool,
        /// When this version was last verified
        pub verified_at: Option<DateTime<Utc>>,
        /// Arbitrary version-specific metadata
        pub meta: JsonDict,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl RuntimeVersion {
        /// Parse the `execution_config` JSONB into a typed `RuntimeExecutionConfig`.
        pub fn parsed_execution_config(&self) -> RuntimeExecutionConfig {
            serde_json::from_value(self.execution_config.clone()).unwrap_or_default()
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Worker {
        pub id: Id,
        pub name: String,
        pub worker_type: WorkerType,
        pub worker_role: WorkerRole,
        pub runtime: Option<Id>,
        pub host: Option<String>,
        pub port: Option<i32>,
        pub status: Option<WorkerStatus>,
        pub capabilities: Option<JsonDict>,
        pub meta: Option<JsonDict>,
        pub last_heartbeat: Option<DateTime<Utc>>,
        #[sqlx(default)]
        pub cordoned: bool,
        pub cordon_reason: Option<String>,
        pub cordoned_by: Option<Id>,
        pub cordoned_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }
}

/// Trigger model
pub mod trigger {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct SensorExecutableSnapshot {
        pub release: PackReleasePin,
        pub sensor: Sensor,
        pub runtime: Runtime,
        #[serde(default)]
        pub runtime_versions: Vec<RuntimeVersion>,
        pub triggers: Vec<Trigger>,
        pub cache_permission_set_refs: Vec<String>,
        pub cache_grants: Vec<crate::rbac::Grant>,
        pub signing_permission_set_refs: Vec<String>,
        pub signing_grants: Vec<crate::rbac::Grant>,
        pub input_permission_set_refs: Vec<String>,
        pub input_grants: Vec<crate::rbac::Grant>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Trigger {
        pub id: Id,
        pub r#ref: String,
        pub pack: Option<Id>,
        pub pack_ref: Option<String>,
        pub label: String,
        pub description: Option<String>,
        pub enabled: bool,
        #[serde(default)]
        pub enabled_override: Option<bool>,
        pub param_schema: Option<JsonSchema>,
        pub out_schema: Option<JsonSchema>,
        #[serde(default)]
        pub event_config_schema: Option<JsonSchema>,
        pub webhook_enabled: bool,
        pub webhook_key: Option<String>,
        pub webhook_config: Option<JsonDict>,
        /// The sensor that emits events for this trigger (nullable — webhook triggers have no sensor)
        pub sensor: Option<Id>,
        pub sensor_ref: Option<String>,
        pub is_adhoc: bool,
        pub reference_visibility: ActionReferenceVisibility,
        pub reference_allowed_pack_refs: Vec<String>,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Sensor {
        pub id: Id,
        pub r#ref: String,
        pub pack: Option<Id>,
        pub pack_ref: Option<String>,
        pub label: String,
        pub description: Option<String>,
        pub entrypoint: String,
        pub runtime: Id,
        pub runtime_ref: String,
        /// Optional semver version constraint for the runtime
        /// (e.g., ">=3.12", ">=3.12,<4.0", "~18.0"). NULL means any version.
        pub runtime_version_constraint: Option<String>,
        pub enabled: bool,
        #[serde(default)]
        pub enabled_override: Option<bool>,
        pub param_schema: Option<JsonSchema>,
        pub config: Option<JsonValue>,
        #[sqlx(default)]
        pub worker_selector: JsonDict,
        #[sqlx(default)]
        pub worker_tolerations: JsonDict,
        #[sqlx(default)]
        pub worker_affinity: JsonDict,
        pub log_retention_policy: Option<RetentionPolicyType>,
        pub log_retention_limit: Option<i32>,
        pub artifact_retention_policy: Option<RetentionPolicyType>,
        pub artifact_retention_limit: Option<i32>,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl Sensor {
        pub fn has_transport_demand(&self) -> bool {
            crate::inquiry_callback_adapter::sensor_has_callback_demand(self.config.as_ref())
        }

        pub fn worker_selector_labels(&self) -> std::collections::BTreeMap<String, String> {
            crate::scheduling::parse_worker_selector(&self.worker_selector).unwrap_or_default()
        }

        pub fn worker_toleration_specs(&self) -> Vec<crate::scheduling::WorkerToleration> {
            crate::scheduling::parse_worker_tolerations(&self.worker_tolerations)
                .unwrap_or_default()
        }

        pub fn worker_affinity_spec(&self) -> crate::scheduling::WorkerAffinity {
            crate::scheduling::parse_worker_affinity(&self.worker_affinity).unwrap_or_default()
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct SensorProcess {
        pub id: Id,
        pub sensor: Id,
        pub sensor_ref: String,
        pub worker: Id,
        pub worker_name: String,
        pub status: SensorProcessStatus,
        pub pid: Option<i32>,
        pub consecutive_failures: i32,
        pub last_exit_code: Option<i32>,
        pub last_signal: Option<i32>,
        pub last_started_at: Option<DateTime<Utc>>,
        pub last_stopped_at: Option<DateTime<Utc>>,
        pub next_restart_at: Option<DateTime<Utc>>,
        pub stderr_excerpt: Option<String>,
        pub log_artifact_ref: Option<String>,
        pub active_rule_count: i32,
        pub last_alerted_failure_count: i32,
        pub last_alerted_at: Option<DateTime<Utc>>,
        pub meta: JsonDict,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct SensorWorkload {
        pub id: Id,
        pub sensor: Id,
        pub workload_key: String,
        pub pack_release: Option<Id>,
        pub pack_release_digest: Option<String>,
        #[serde(skip_serializing)]
        pub executable_snapshot: Option<JsonDict>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct SensorWorkloadAssignment {
        pub workload: Id,
        pub worker: Option<Id>,
        pub worker_instance: Option<uuid::Uuid>,
        pub generation: i64,
        pub lease_expires_at: Option<DateTime<Utc>>,
        pub assigned_at: Option<DateTime<Utc>>,
        pub renewed_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct SensorWorkloadFence {
        pub workload_id: Id,
        pub worker_id: Id,
        pub worker_instance: uuid::Uuid,
        pub generation: i64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, FromRow)]
    pub struct SensorWorkloadLease {
        pub workload_id: Id,
        pub sensor_id: Id,
        pub worker_id: Id,
        pub worker_instance: uuid::Uuid,
        pub generation: i64,
        pub lease_expires_at: DateTime<Utc>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, FromRow)]
    pub struct OwnedSensorWorkload {
        pub workload_id: Id,
        pub sensor_id: Id,
        pub worker_id: Id,
        pub worker_instance: uuid::Uuid,
        pub generation: i64,
        pub lease_expires_at: DateTime<Utc>,
        pub definition_updated: DateTime<Utc>,
        pub pack_release: Option<Id>,
        pub pack_release_digest: Option<String>,
        pub executable_snapshot: Option<JsonDict>,
    }

    impl OwnedSensorWorkload {
        pub fn fence(&self) -> SensorWorkloadFence {
            SensorWorkloadFence {
                workload_id: self.workload_id,
                worker_id: self.worker_id,
                worker_instance: self.worker_instance,
                generation: self.generation,
            }
        }
    }
}

/// Action model
pub mod action {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Action {
        pub id: Id,
        pub r#ref: String,
        pub pack: Id,
        pub pack_ref: String,
        pub label: String,
        pub description: Option<String>,
        pub entrypoint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[sqlx(json(nullable))]
        pub launch: Option<crate::pack_format::LaunchSpec>,
        pub runtime: Option<Id>,
        pub enabled: bool,
        #[serde(default)]
        pub enabled_override: Option<bool>,
        /// Optional semver version constraint for the runtime
        /// (e.g., ">=3.12", ">=3.12,<4.0", "~18.0"). NULL means any version.
        pub runtime_version_constraint: Option<String>,
        #[sqlx(default)]
        pub required_worker_runtimes: JsonDict,
        #[sqlx(default)]
        pub worker_selector: JsonDict,
        #[sqlx(default)]
        pub worker_tolerations: JsonDict,
        #[sqlx(default)]
        pub worker_affinity: JsonDict,
        pub param_schema: Option<JsonSchema>,
        pub out_schema: Option<JsonSchema>,
        #[sqlx(json)]
        pub output_policy: crate::output_policy::OutputPolicy,
        pub workflow_def: Option<Id>,
        pub is_adhoc: bool,
        #[sqlx(default)]
        pub accesses_mcp: bool,
        #[sqlx(default)]
        pub default_execution_permission_set_refs: Vec<String>,
        #[sqlx(default)]
        pub reference_visibility: ActionReferenceVisibility,
        #[sqlx(default)]
        pub reference_allowed_pack_refs: Vec<String>,
        pub log_retention_policy: Option<RetentionPolicyType>,
        pub log_retention_limit: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[sqlx(default)]
        pub stdout_log_inline_max_bytes: Option<i32>,
        pub artifact_retention_policy: Option<RetentionPolicyType>,
        pub artifact_retention_limit: Option<i32>,
        /// Default execution timeout in seconds for this action. Snapshotted onto
        /// `execution.timeout_seconds` at execution creation time. NULL means the
        /// app-level `default_execution_timeout_seconds` is used.
        pub timeout_seconds: Option<i32>,
        #[sqlx(default)]
        pub parameter_delivery: ParameterDelivery,
        #[sqlx(default)]
        pub parameter_format: ParameterFormat,
        #[sqlx(default)]
        pub output_format: OutputFormat,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl Action {
        pub fn required_worker_runtime_constraints(&self) -> BTreeMap<String, String> {
            self.required_worker_runtimes
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(runtime, constraint)| {
                    constraint
                        .as_str()
                        .map(|constraint| (runtime.clone(), constraint.to_string()))
                })
                .collect()
        }

        pub fn worker_selector_labels(&self) -> BTreeMap<String, String> {
            crate::scheduling::parse_worker_selector(&self.worker_selector).unwrap_or_default()
        }

        pub fn worker_toleration_specs(&self) -> Vec<crate::scheduling::WorkerToleration> {
            crate::scheduling::parse_worker_tolerations(&self.worker_tolerations)
                .unwrap_or_default()
        }

        pub fn worker_affinity_spec(&self) -> crate::scheduling::WorkerAffinity {
            crate::scheduling::parse_worker_affinity(&self.worker_affinity).unwrap_or_default()
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Policy {
        pub id: Id,
        pub r#ref: String,
        pub pack: Option<Id>,
        pub pack_ref: Option<String>,
        pub action: Option<Id>,
        pub action_ref: Option<String>,
        pub enabled: bool,
        #[serde(default)]
        pub enabled_override: Option<bool>,
        pub priority: i32,
        pub parameters: Vec<String>,
        pub method: Option<PolicyMethod>,
        pub threshold: Option<i32>,
        pub rate_limit_max_executions: Option<i32>,
        pub rate_limit_window_seconds: Option<i32>,
        pub quotas: JsonValue,
        pub resource_concurrency:
            Option<sqlx::types::Json<crate::resource_concurrency::ResourceConcurrency>>,
        pub name: String,
        pub description: Option<String>,
        pub tags: Vec<String>,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }
}

/// Rule model
pub mod rule {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Rule {
        pub id: Id,
        pub r#ref: String,
        pub pack: Id,
        pub pack_ref: String,
        pub label: String,
        pub description: Option<String>,
        pub action: Option<Id>,
        pub action_ref: String,
        pub trigger: Option<Id>,
        pub trigger_ref: String,
        pub conditions: JsonValue,
        pub action_params: JsonValue,
        pub trigger_params: JsonValue,
        pub sensor_worker_selector: JsonValue,
        pub sensor_worker_tolerations: JsonValue,
        pub sensor_worker_affinity: JsonValue,
        /// Optional template used to resolve an execution trace tag for
        /// rule-triggered executions. When absent, executor defaults to
        /// `<trigger_ref>.<event_id>`.
        pub trace_tag_template: Option<String>,
        pub permission_set_refs: Option<Vec<String>>,
        pub enabled: bool,
        #[serde(default)]
        pub enabled_override: Option<bool>,
        pub is_adhoc: bool,
        /// Identity that registered the rule. Used to attribute rule-triggered
        /// executions. NULL for system-loaded rules (init pack loader); those
        /// fall back to the system identity at execution-creation time.
        pub owner_identity: Option<Id>,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    /// Webhook event log for auditing and analytics
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WebhookEventLog {
        pub id: Id,
        pub trigger_id: Id,
        pub trigger_ref: String,
        pub webhook_key: String,
        pub event_id: Option<Id>,
        pub source_ip: Option<String>,
        pub user_agent: Option<String>,
        pub payload_size_bytes: Option<i32>,
        pub headers: Option<JsonValue>,
        pub status_code: i32,
        pub error_message: Option<String>,
        pub processing_time_ms: Option<i32>,
        pub hmac_verified: Option<bool>,
        pub rate_limited: bool,
        pub ip_allowed: Option<bool>,
        pub created: DateTime<Utc>,
    }
}

pub mod event {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Event {
        pub id: Id,
        pub trigger: Option<Id>,
        pub trigger_ref: String,
        pub config: Option<JsonDict>,
        pub payload: Option<JsonDict>,
        pub trace_tag: Option<String>,
        pub source: Option<Id>,
        pub source_ref: Option<String>,
        pub created: DateTime<Utc>,
        pub rule: Option<Id>,
        pub rule_ref: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Enforcement {
        pub id: Id,
        pub rule: Option<Id>,
        pub rule_ref: String,
        pub trigger_ref: String,
        pub pack_release: Option<Id>,
        pub pack_release_digest: Option<String>,
        #[serde(skip_serializing)]
        pub executable_snapshot: Option<JsonDict>,
        pub config: Option<JsonDict>,
        pub event: Option<Id>,
        pub status: EnforcementStatus,
        pub payload: JsonDict,
        pub condition: EnforcementCondition,
        pub conditions: JsonValue,
        pub created: DateTime<Utc>,
        pub resolved_at: Option<DateTime<Utc>>,
    }
}

/// Execution model
pub mod execution {
    use super::*;

    #[derive(Debug, Clone, FromRow)]
    pub struct ManagerExecutionAssignment {
        pub id: Id,
        pub execution: Id,
        pub worker: Id,
        pub manager_session: Id,
        pub instance: uuid::Uuid,
        pub scheduled_at: DateTime<Utc>,
        pub pack_release: Id,
        pub pack_release_digest: String,
        pub deadline: DateTime<Utc>,
        pub claim_request: Option<uuid::Uuid>,
        pub closed_at: Option<DateTime<Utc>>,
        pub finish_digest: Option<String>,
        pub final_status: Option<ExecutionStatus>,
    }

    #[derive(Debug, Clone, FromRow)]
    pub struct ManagerExecutionCompletion {
        pub assignment: Id,
        pub message_id: uuid::Uuid,
        pub execution: Id,
        pub action: Id,
        pub action_ref: String,
        pub status: ExecutionStatus,
        pub completed_at: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct PackReleasePin {
        pub id: Id,
        pub digest: String,
        pub content_path: String,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ActionExecutableSnapshot {
        pub action: Action,
        pub runtime: Option<Runtime>,
        #[serde(default)]
        pub runtime_versions: Vec<RuntimeVersion>,
        pub workflow_definition: Option<WorkflowDefinition>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ReleasedActionExecutableSnapshot {
        pub release: PackReleasePin,
        pub executable: ActionExecutableSnapshot,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ExecutionExecutableSnapshot {
        pub release: PackReleasePin,
        pub executable: ActionExecutableSnapshot,
        #[serde(default)]
        pub pack_executables: std::collections::BTreeMap<String, ReleasedActionExecutableSnapshot>,
    }

    /// Workflow-specific task metadata
    /// Stored as JSONB in the execution table's workflow_task column
    ///
    /// This metadata is only populated for workflow task executions.
    /// It provides a direct link to the workflow_execution record for efficient queries.
    ///
    /// Note: The `workflow_execution` field here is separate from `Execution.parent`.
    /// - `parent`: Generic execution hierarchy (used for all execution types)
    /// - `workflow_execution`: Specific link to workflow orchestration state
    ///
    /// See docs/execution-hierarchy.md for detailed explanation.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(test, derive(Eq))]
    pub struct WorkflowTaskMetadata {
        /// ID of the workflow_execution record (orchestration state)
        pub workflow_execution: Id,

        /// Task name within the workflow
        pub task_name: String,

        /// Name of the predecessor task whose completion triggered this task's
        /// dispatch.  `None` for entry-point tasks (dispatched at workflow
        /// start).  Used by the timeline UI to draw only the transitions that
        /// actually fired rather than every possible transition from the
        /// workflow definition.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub triggered_by: Option<String>,

        /// Index for with-items iteration (0-based)
        pub task_index: Option<i32>,

        /// Batch number for batched with-items processing
        pub task_batch: Option<i32>,

        /// Current retry attempt count
        pub retry_count: i32,

        /// Maximum retries allowed
        pub max_retries: i32,

        /// Scheduled time for next retry
        pub next_retry_at: Option<DateTime<Utc>>,

        /// Timeout in seconds
        pub timeout_seconds: Option<i32>,

        /// Whether task timed out
        pub timed_out: bool,

        /// Task execution duration in milliseconds
        pub duration_ms: Option<i64>,

        /// When task started executing
        pub started_at: Option<DateTime<Utc>>,

        /// When task completed
        pub completed_at: Option<DateTime<Utc>>,
    }

    /// Represents an action execution with support for hierarchical relationships
    ///
    /// Executions support two types of parent-child relationships:
    ///
    /// 1. **Generic hierarchy** (`parent` field):
    ///    - Used for all execution types (workflows, actions, nested workflows)
    ///    - Enables generic tree traversal queries
    ///    - Example: action spawning child actions
    ///
    /// 2. **Workflow-specific** (`workflow_task` metadata):
    ///    - Only populated for workflow task executions
    ///    - Provides direct link to workflow orchestration state
    ///    - Example: task within a workflow execution
    ///
    /// For workflow tasks, both fields are populated and serve different purposes.
    /// See docs/execution-hierarchy.md for detailed explanation.
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Execution {
        pub id: Id,
        pub action: Option<Id>,
        pub action_ref: String,
        pub pack_release: Option<Id>,
        pub pack_release_digest: Option<String>,
        #[sqlx(json(nullable), default)]
        #[serde(skip_serializing)]
        pub executable_snapshot: Option<ExecutionExecutableSnapshot>,
        pub config: Option<JsonDict>,

        /// Environment variables for this execution (string -> string mapping)
        /// These are set as environment variables in the action's process.
        /// Separate from parameters which are passed via stdin/file.
        pub env_vars: Option<JsonDict>,

        /// Parent execution ID (generic hierarchy for all execution types)
        ///
        /// Used for:
        /// - Workflow tasks: parent is the workflow's execution
        /// - Child actions: parent is the spawning action
        /// - Nested workflows: parent is the outer workflow
        pub parent: Option<Id>,

        pub enforcement: Option<Id>,
        pub executor: Option<Id>,
        #[sqlx(default)]
        pub permission_set_refs: Vec<String>,
        pub artifact_retention_policy: Option<RetentionPolicyType>,
        pub artifact_retention_limit: Option<i32>,
        pub worker_selector: Option<JsonDict>,
        pub worker_tolerations: Option<JsonDict>,
        pub worker_affinity: Option<JsonDict>,
        pub worker: Option<Id>,
        pub status: ExecutionStatus,
        /// Resolved execution timeout in seconds, snapshotted at creation time.
        /// Resolution order: explicit execution override -> workflow task timeout
        /// (for task children) -> action.timeout_seconds -> app config
        /// default_execution_timeout_seconds. NULL only for legacy/incomplete rows.
        pub timeout_seconds: Option<i32>,
        /// Effective stdout log threshold, fixed when the execution is admitted.
        #[serde(default)]
        #[sqlx(default)]
        pub stdout_log_inline_max_bytes: i32,
        /// Immutable trace tag snapshotted at execution creation time.
        pub trace_tag: Option<String>,
        pub result: Option<JsonDict>,
        pub retry_count: i32,
        pub max_retries: Option<i32>,
        pub retry_reason: Option<String>,
        pub original_execution: Option<Id>,

        /// When the execution actually started running (worker picked it up).
        /// Set when status transitions to `Running`. Used to compute accurate
        /// duration that excludes queue/scheduling wait time.
        pub started_at: Option<DateTime<Utc>>,

        /// Workflow task metadata (only populated for workflow task executions)
        ///
        /// Provides direct access to workflow orchestration state without JOINs.
        /// The `workflow_execution` field within this metadata is separate from
        /// the `parent` field above, as they serve different query patterns.
        #[sqlx(json(nullable), default)]
        pub workflow_task: Option<WorkflowTaskMetadata>,

        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl Execution {
        /// Check if this execution is a workflow task
        ///
        /// Returns `true` if this execution represents a task within a workflow,
        /// as opposed to a standalone action execution or the workflow itself.
        pub fn is_workflow_task(&self) -> bool {
            self.workflow_task.is_some()
        }

        /// Get the workflow execution ID if this is a workflow task
        ///
        /// Returns the ID of the workflow_execution record that contains
        /// the orchestration state (task graph, variables, etc.) for this task.
        pub fn workflow_execution_id(&self) -> Option<Id> {
            self.workflow_task.as_ref().map(|wt| wt.workflow_execution)
        }

        /// Check if this execution has child executions
        ///
        /// Note: This only checks if the parent field is populated.
        /// To actually query for children, use ExecutionRepository::find_by_parent().
        pub fn is_parent(&self) -> bool {
            // This would need a query to check, so we provide a helper for the inverse
            self.parent.is_some()
        }

        /// Get the task name if this is a workflow task
        pub fn task_name(&self) -> Option<&str> {
            self.workflow_task.as_ref().map(|wt| wt.task_name.as_str())
        }
    }
}

/// Inquiry model
pub mod inquiry {
    use super::*;
    use utoipa::ToSchema;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum InquiryResponseOptionStyle {
        Default,
        Positive,
        Destructive,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
    #[serde(deny_unknown_fields)]
    pub struct InquiryResponseOption {
        pub r#ref: String,
        pub label: String,
        pub style: InquiryResponseOptionStyle,
        #[schema(value_type = Object)]
        pub response: JsonDict,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Inquiry {
        pub id: Id,
        pub created_by_execution: Id,
        pub workflow_execution: Option<Id>,
        pub workflow_task_name: Option<String>,
        pub action_attempt_family: Option<Id>,
        pub purpose: Option<String>,
        pub prompt: String,
        pub response_schema: Option<JsonSchema>,
        #[sqlx(json)]
        pub response_options: Vec<InquiryResponseOption>,
        pub assigned_to: Option<Id>,
        pub status: InquiryStatus,
        pub response: Option<JsonDict>,
        pub timeout_at: Option<DateTime<Utc>>,
        pub timeout_seconds: Option<i64>,
        pub responded_by: Option<Id>,
        pub external_actor: Option<JsonValue>,
        pub responded_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    pub const INQUIRY_SELECT_COLUMNS: &str =
        "id, created_by_execution, workflow_execution, workflow_task_name, \
        action_attempt_family, purpose, prompt, response_schema, response_options, assigned_to, status, response, \
        timeout_at, timeout_seconds, responded_by, external_actor, responded_at, created, updated";
}

/// Identity and permissions
pub mod identity {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Identity {
        pub id: Id,
        pub login: String,
        pub display_name: Option<String>,
        pub password_hash: Option<String>,
        pub attributes: JsonDict,
        pub frozen: bool,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct PermissionSet {
        pub id: Id,
        pub r#ref: String,
        pub pack: Option<Id>,
        pub pack_ref: Option<String>,
        pub label: Option<String>,
        pub description: Option<String>,
        pub grants: JsonValue,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> for PermissionSet {
        fn from_row(row: &'r sqlx::postgres::PgRow) -> std::result::Result<Self, sqlx::Error> {
            use sqlx::Row;
            let pack = row.try_get("pack")?;
            let authored: JsonValue = row.try_get("grants")?;
            let grants = crate::runtime_authority::normalize_iam_grants(authored, pack).map_err(
                |error| sqlx::Error::ColumnDecode {
                    index: "grants".into(),
                    source: Box::new(error),
                },
            )?;
            Ok(Self {
                id: row.try_get("id")?,
                r#ref: row.try_get("ref")?,
                pack,
                pack_ref: row.try_get("pack_ref")?,
                label: row.try_get("label")?,
                description: row.try_get("description")?,
                grants,
                retired_at: row.try_get("retired_at")?,
                created: row.try_get("created")?,
                updated: row.try_get("updated")?,
            })
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct PermissionAssignment {
        pub id: Id,
        pub identity: Id,
        pub permset: Id,
        pub created: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct IdentityRoleAssignment {
        pub id: Id,
        pub identity: Id,
        pub role: String,
        pub source: String,
        pub managed: bool,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct PermissionSetRoleAssignment {
        pub id: Id,
        pub permset: Id,
        pub role: String,
        pub created: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct IntegrationToken {
        pub id: Id,
        pub identity: Id,
        pub label: String,
        pub description: Option<String>,
        #[serde(skip_serializing)]
        pub token_hash: String,
        pub token_prefix: String,
        pub token_suffix: String,
        pub created_by: Option<Id>,
        pub expires_at: Option<DateTime<Utc>>,
        pub last_used_at: Option<DateTime<Utc>>,
        pub last_used_ip: Option<String>,
        pub revoked_at: Option<DateTime<Utc>>,
        pub revoked_by: Option<Id>,
        pub revocation_reason: Option<String>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct ExternalIdentityMapping {
        pub id: Id,
        pub integration_identity: Id,
        pub mapped_identity: Id,
        pub provider: String,
        pub tenant: String,
        pub subject_kind: String,
        pub external_subject: String,
        pub created_by: Option<Id>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }
}

/// Key/Value storage
pub mod key {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Key {
        pub id: Id,
        pub r#ref: String,
        pub local_ref: String,
        pub owner_type: OwnerType,
        pub owner: Option<String>,
        pub owner_identity: Option<Id>,
        pub owner_pack: Option<Id>,
        pub owner_pack_ref: Option<String>,
        pub owner_action: Option<Id>,
        pub owner_action_ref: Option<String>,
        pub owner_sensor: Option<Id>,
        pub owner_sensor_ref: Option<String>,
        pub name: String,
        pub encrypted: bool,
        pub encryption_key_hash: Option<String>,
        pub value: JsonValue,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }
}

/// Owner-scoped, generation-based external data cache models.
pub mod cache {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct CacheNamespace {
        pub id: Id,
        pub owner_type: OwnerType,
        /// Canonical owner ID rendered by the database trigger (`system` for system scope).
        pub owner: String,
        pub owner_identity: Option<Id>,
        pub owner_pack: Option<Id>,
        pub owner_pack_ref: Option<String>,
        pub owner_action: Option<Id>,
        pub owner_action_ref: Option<String>,
        pub owner_sensor: Option<Id>,
        pub owner_sensor_ref: Option<String>,
        /// Stable declarative component ref for pack-managed namespaces.
        pub definition_ref: Option<String>,
        /// Current database ID of the pack managing this definition.
        pub managing_pack: Option<Id>,
        /// Durable pack ref retained after the managing pack is deleted.
        pub managing_pack_ref: Option<String>,
        pub namespace: String,
        pub active_generation: Option<Id>,
        pub mode: CacheMode,
        pub live_revision: i64,
        pub live_updated_at: Option<DateTime<Utc>>,
        pub consecutive_refresh_failures: i32,
        pub last_refresh_failure_at: Option<DateTime<Utc>>,
        pub freshness_target_seconds: i64,
        pub max_records_per_generation: i64,
        pub max_generation_bytes: i64,
        pub max_retained_bytes: i64,
        pub max_retained_generations: i32,
        pub max_staging_generations: i32,
        pub refresh_concurrency: CacheRefreshConcurrency,
        pub tombstoned_at: Option<DateTime<Utc>>,
        pub tombstone_reason: Option<String>,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    pub const CACHE_NAMESPACE_SELECT_COLUMNS: &str = "id, owner_type, owner, owner_identity, \
            owner_pack, owner_pack_ref, owner_action, owner_action_ref, owner_sensor, owner_sensor_ref, \
            definition_ref, managing_pack, managing_pack_ref, namespace, active_generation, mode, live_revision, live_updated_at, \
            consecutive_refresh_failures, last_refresh_failure_at, \
            freshness_target_seconds, max_records_per_generation, \
            max_generation_bytes, max_retained_bytes, max_retained_generations, max_staging_generations, refresh_concurrency, \
            tombstoned_at, tombstone_reason, retired_at, created, updated";

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct CacheGeneration {
        pub id: Id,
        pub namespace: Id,
        pub state: CacheGenerationState,
        pub client_refresh_id: String,
        pub expected_active_generation: Option<Id>,
        /// Historical base snapshot ID; copies do not depend on its retention.
        pub source_generation: Option<Id>,
        pub expected_chunk_count: i32,
        pub expected_count: Option<i64>,
        pub expected_bytes: Option<i64>,
        pub record_count: i64,
        pub size_bytes: i64,
        pub checksum_algorithm: Option<String>,
        pub checksum: Option<String>,
        pub source_revision: Option<String>,
        pub created_by: Option<Id>,
        /// Historical producer attribution, not a lease or execution-access grant.
        pub created_by_execution: Option<Id>,
        pub created: DateTime<Utc>,
        pub sealed: Option<DateTime<Utc>>,
        pub activated: Option<DateTime<Utc>>,
        pub retired: Option<DateTime<Utc>>,
        pub readable_until: Option<DateTime<Utc>>,
        pub failed: Option<DateTime<Utc>>,
        pub failure_reason: Option<String>,
    }

    pub const CACHE_GENERATION_SELECT_COLUMNS: &str = "id, namespace, state, client_refresh_id, \
            expected_active_generation, source_generation, expected_chunk_count, expected_count, expected_bytes, \
            record_count, size_bytes, checksum_algorithm, checksum, source_revision, created_by, created_by_execution, \
            created, sealed, activated, retired, readable_until, failed, failure_reason";

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct CacheEntry {
        pub id: Id,
        pub generation: Id,
        pub external_id: String,
        pub value: JsonValue,
        pub source_updated_at: Option<DateTime<Utc>>,
        pub source_checksum: Option<String>,
        pub size_bytes: i64,
        pub created: DateTime<Utc>,
    }

    pub const CACHE_ENTRY_SELECT_COLUMNS: &str = "id, generation, external_id, value, \
            source_updated_at, source_checksum, size_bytes, created";

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct CacheIngestChunk {
        pub id: Id,
        pub generation: Id,
        pub chunk_index: i32,
        pub request_checksum: String,
        pub record_count: i64,
        pub size_bytes: i64,
        pub created: DateTime<Utc>,
    }

    pub const CACHE_INGEST_CHUNK_SELECT_COLUMNS: &str =
        "id, generation, chunk_index, request_checksum, record_count, size_bytes, created";
}

/// Notification model
pub mod notification {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Notification {
        pub id: Id,
        pub channel: String,
        pub entity_type: String,
        pub entity: String,
        pub activity: String,
        pub state: NotificationState,
        pub content: Option<JsonDict>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }
}

/// Artifact model
pub mod artifact {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct Artifact {
        pub id: Id,
        pub r#ref: String,
        pub scope: OwnerType,
        pub owner: String,
        pub r#type: ArtifactType,
        pub visibility: ArtifactVisibility,
        pub classification: ArtifactClassification,
        pub retention_policy: RetentionPolicyType,
        pub retention_limit: i32,
        /// Human-readable name (e.g. "Build Log", "Test Results")
        pub name: Option<String>,
        /// Optional longer description
        pub description: Option<String>,
        /// MIME content type (e.g. "application/json", "text/plain")
        pub content_type: Option<String>,
        /// Size of the latest version's content in bytes
        pub size_bytes: Option<i64>,
        /// Structured JSONB data for progress artifacts or metadata
        pub data: Option<serde_json::Value>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    /// Select columns for Artifact queries (excludes DB-only columns if any arise).
    /// Must be kept in sync with the Artifact struct field order.
    pub const SELECT_COLUMNS: &str =
        "id, ref, scope, owner, type, visibility, classification, retention_policy, retention_limit, \
         name, description, content_type, size_bytes, data, \
         created, updated";
}

pub mod artifact_upload_grant {
    use super::*;
    use uuid::Uuid;

    #[derive(Debug, Clone, FromRow)]
    pub struct ArtifactUploadGrant {
        pub id: Id,
        pub token: Uuid,
        pub artifact_version: Id,
        pub segment_sequence: Option<i64>,
        pub object_key: String,
        pub expected_size: i64,
        pub expected_sha256: String,
        pub content_type: String,
        pub state: ArtifactUploadGrantState,
        pub expires_at: DateTime<Utc>,
        pub settle_until: DateTime<Utc>,
        pub staged_provider_version: Option<String>,
        pub completed_provider_version: Option<String>,
        pub completed_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    pub const SELECT_COLUMNS: &str =
        "id, token, artifact_version, segment_sequence, object_key, expected_size, \
         expected_sha256, content_type, state, expires_at, settle_until, \
         staged_provider_version, completed_provider_version, completed_at, created, updated";
}

/// Artifact version model — immutable content snapshots
pub mod artifact_version {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct ArtifactVersion {
        pub id: Id,
        /// Parent artifact
        pub artifact: Id,
        /// Version ordinal. Execution-scoped logs use a sparse sequence order.
        pub version: i64,
        /// Optional producing execution. No FK, so the version can outlive execution retention.
        pub execution: Option<Id>,
        /// MIME content type for this version
        pub content_type: Option<String>,
        /// Size of content in bytes
        pub size_bytes: Option<i64>,
        /// Binary content (file data) — not included in default queries for performance
        #[serde(skip_serializing)]
        pub content: Option<Vec<u8>>,
        /// Structured JSON content
        pub content_json: Option<serde_json::Value>,
        /// Relative path from `artifacts_dir` root for disk-stored content.
        /// When set, `content` BYTEA is NULL — the file lives on a shared volume.
        /// Pattern: `{ref_slug}/v{version}.{ext}`
        pub file_path: Option<String>,
        /// Object-backed body lifecycle. NULL identifies an unmigrated row.
        pub body_state: Option<enums::ArtifactBodyState>,
        /// Immutable object-store locator reserved before upload.
        pub object_key: Option<String>,
        /// Opaque provider generation, version ID, or ETag.
        pub provider_version: Option<String>,
        /// Lowercase SHA-256 digest for a ready object.
        pub sha256: Option<String>,
        /// Free-form metadata about this version
        pub meta: Option<serde_json::Value>,
        /// Who created this version
        pub created_by: Option<String>,
        pub created: DateTime<Utc>,
    }

    /// Select columns WITHOUT the potentially large `content` BYTEA column.
    /// Use `SELECT_COLUMNS_WITH_CONTENT` when you need the binary payload.
    pub const SELECT_COLUMNS: &str = "id, artifact, version, execution, content_type, size_bytes, \
         NULL::bytea AS content, content_json, file_path, body_state, object_key, provider_version, sha256, meta, created_by, created";

    /// Select columns INCLUDING the binary `content` column.
    pub const SELECT_COLUMNS_WITH_CONTENT: &str =
        "id, artifact, version, execution, content_type, size_bytes, \
         content, content_json, file_path, body_state, object_key, provider_version, sha256, meta, created_by, created";
}

pub mod log_stream {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct LogStream {
        pub id: Id,
        pub artifact_version: Id,
        pub backend: enums::LogStreamBackend,
        pub max_unflushed_bytes: i64,
        pub max_unflushed_milliseconds: i64,
        pub next_sequence: i64,
        pub total_bytes: i64,
        pub truncated: bool,
        pub sealed: bool,
        pub created: DateTime<Utc>,
        pub sealed_at: Option<DateTime<Utc>>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct LogSegment {
        pub id: Id,
        pub stream: Id,
        pub sequence: i64,
        pub byte_start: i64,
        pub byte_end: i64,
        pub size_bytes: i64,
        pub sha256: String,
        pub object_key: String,
        pub provider_version: String,
        pub created: DateTime<Utc>,
    }

    #[derive(Debug, Clone, FromRow)]
    pub struct LogDeliveryState {
        pub stream_id: Id,
        pub backend: enums::LogStreamBackend,
        pub next_sequence: i64,
        pub sealed: bool,
        pub segment_size: Option<i64>,
        pub segment_sha256: Option<String>,
    }

    pub const STREAM_COLUMNS: &str = "id, artifact_version, backend, max_unflushed_bytes, \
        max_unflushed_milliseconds, next_sequence, total_bytes, truncated, sealed, created, sealed_at";
    pub const SEGMENT_COLUMNS: &str = "id, stream, sequence, byte_start, byte_end, size_bytes, \
        sha256, object_key, provider_version, created";

    #[derive(Debug, Clone, FromRow)]
    pub struct WorkflowLogOutboxRecord {
        pub id: Id,
        pub workflow_execution: Id,
        pub sequence: i64,
        pub kind: String,
        pub payload: Option<Vec<u8>>,
        pub parent_execution: Id,
        pub action_ref: String,
        pub claimed_by: uuid::Uuid,
        pub attempt_count: i32,
    }
}

/// Work queue models
pub mod work_queue {
    use super::*;
    use uuid::Uuid;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WorkQueue {
        pub id: Id,
        pub r#ref: String,
        pub pack: Option<Id>,
        pub pack_ref: Option<String>,
        pub is_adhoc: bool,
        pub label: String,
        pub description: Option<String>,
        pub enabled: bool,
        #[serde(default)]
        pub enabled_override: Option<bool>,
        pub accepting_new_items: bool,
        pub dispatch_action: Option<Id>,
        pub dispatch_action_ref: String,
        pub default_priority: i32,
        pub allow_pending_update: bool,
        pub update_strategy: WorkQueueUpdateStrategy,
        pub batch_mode: WorkQueueBatchMode,
        pub item_schema: JsonDict,
        pub action_params: JsonDict,
        /// Optional template used to resolve a trace tag for queue-dispatched
        /// executions. When absent, dispatcher defaults to
        /// `<queue_ref>.<work_item_id>` (single mode) or `<queue_ref>.<dispatch_id>`
        /// (batch mode).
        pub trace_tag_template: Option<String>,
        pub permission_set_refs: Option<Vec<String>>,
        pub config: JsonDict,
        pub reference_visibility: ActionReferenceVisibility,
        pub reference_allowed_pack_refs: Vec<String>,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    pub const WORK_QUEUE_SELECT_COLUMNS: &str = "id, ref, pack, pack_ref, is_adhoc, label, \
         description, effective_enabled AS enabled, enabled_override, accepting_new_items, dispatch_action, dispatch_action_ref, default_priority, \
         allow_pending_update, update_strategy, batch_mode, item_schema, action_params, trace_tag_template, permission_set_refs, config, \
         reference_visibility, reference_allowed_pack_refs, retired_at, created, updated";

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WorkQueueItem {
        pub id: Id,
        pub queue: Id,
        pub queue_ref: String,
        pub pack_release: Option<Id>,
        pub pack_release_digest: Option<String>,
        #[serde(skip_serializing)]
        pub executable_snapshot: Option<JsonDict>,
        pub item_key: Option<String>,
        pub priority: i32,
        pub status: WorkQueueItemStatus,
        pub payload: JsonDict,
        #[serde(default, skip_serializing)]
        pub schema_binding: Option<JsonDict>,
        pub metadata: JsonDict,
        pub trace_tag: Option<String>,
        pub enqueue_source: String,
        pub requested_by_identity: Option<Id>,
        pub requested_by_execution: Option<Id>,
        pub requested_by_enforcement: Option<Id>,
        pub leased_execution: Option<Id>,
        pub lease_token: Option<Uuid>,
        pub lease_expires_at: Option<DateTime<Utc>>,
        pub attempt_count: i32,
        pub last_error: Option<JsonDict>,
        pub ack_summary: Option<JsonDict>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    impl WorkQueueItem {
        pub fn payload_binding(&self) -> crate::Result<crate::value_schema::ValueSchemaBinding> {
            let body = self.schema_binding.clone().ok_or_else(|| {
                crate::Error::validation("Queue item is missing its admission schema binding")
            })?;
            let binding: crate::value_schema::ValueSchemaBinding = serde_json::from_value(body)
                .map_err(|_| {
                    crate::Error::validation("Invalid queue item admission schema binding")
                })?;
            binding
                .validate(crate::value_schema::SchemaContext::FlatDocument)
                .map_err(|error| {
                    crate::Error::validation(format!(
                        "Invalid queue item admission schema binding: {error}"
                    ))
                })?;
            if binding.contract.source.component_ref() != self.queue_ref {
                return Err(crate::Error::validation(
                    "Queue item schema binding does not match its queue",
                ));
            }
            Ok(binding)
        }

        pub fn payload_secret_paths(&self) -> crate::Result<Vec<String>> {
            let binding = self.payload_binding()?;
            crate::value_schema::CompiledContract::new(&binding.contract)
                .and_then(|contract| contract.secret_paths(&self.payload))
                .map_err(|error| {
                    crate::Error::validation(format!(
                        "Invalid bound queue secret traversal: {error}"
                    ))
                })
        }
    }

    pub const WORK_QUEUE_ITEM_SELECT_COLUMNS: &str = "id, queue, queue_ref, pack_release, pack_release_digest, executable_snapshot, item_key, priority, \
         status, payload, schema_binding, metadata, trace_tag, enqueue_source, requested_by_identity, \
         requested_by_execution, requested_by_enforcement, leased_execution, lease_token, \
         lease_expires_at, attempt_count, last_error, ack_summary, created, updated";

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WorkQueueDispatch {
        pub id: Id,
        pub queue: Id,
        pub queue_ref: String,
        pub execution: Id,
        pub status: WorkQueueDispatchStatus,
        pub leased_item_count: i32,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    pub const MAX_WHOLE_BULK_BACKLOG_ITEMS: u32 = 256;

    pub const WORK_QUEUE_DISPATCH_SELECT_COLUMNS: &str =
        "id, queue, queue_ref, execution, status, leased_item_count, created, updated";

    #[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub dispatch: Option<WorkQueueDispatchConfig>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ack_contract: Option<WorkQueueAckContractConfig>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueDispatchConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub bulk: Option<WorkQueueBulkDispatchConfig>,
        /// Opt in to grouping batches by requester identity. The default
        /// aggregates otherwise eligible items without transferring visibility.
        #[serde(default)]
        pub separate_requesters: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub concurrency: Option<WorkQueueTunableValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub batch_size: Option<WorkQueueTunableValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub retry_limit: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub inter_execution_delay_seconds: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub coalescing: Option<WorkQueueBatchCoalescingConfig>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueBulkDispatchConfig {
        pub action_ref: String,
        pub threshold: u32,
        #[serde(default, skip_serializing_if = "WorkQueueBulkDelivery::is_inline")]
        pub delivery: WorkQueueBulkDelivery,
        /// Opt in to successive API bulk runs with this many members at most.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_items_per_run: Option<u32>,
        #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
        pub action_params: serde_json::Map<String, JsonValue>,
    }

    #[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
    #[serde(rename_all = "snake_case")]
    pub enum WorkQueueBulkDelivery {
        #[default]
        Inline,
        Api,
    }

    impl WorkQueueBulkDelivery {
        fn is_inline(&self) -> bool {
            *self == Self::Inline
        }
    }

    impl WorkQueueBulkDispatchConfig {
        pub(crate) fn action_params_from_config(config: &JsonValue) -> JsonValue {
            config
                .pointer("/dispatch/bulk/action_params")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}))
        }
    }

    impl WorkQueue {
        pub fn uses_bulk_binding(&self) -> bool {
            self.config
                .pointer("/dispatch/bulk/action_ref")
                .and_then(JsonValue::as_str)
                == Some(self.dispatch_action_ref.as_str())
        }

        pub fn uses_api_bulk_delivery(&self) -> bool {
            self.uses_bulk_binding()
                && self
                    .config
                    .pointer("/dispatch/bulk/delivery")
                    .and_then(JsonValue::as_str)
                    == Some("api")
        }

        pub fn for_bulk_dispatch(&self, action: &Action) -> crate::Result<Self> {
            if self
                .config
                .pointer("/dispatch/bulk/action_ref")
                .and_then(JsonValue::as_str)
                != Some(action.r#ref.as_str())
                || self.dispatch_action_ref == action.r#ref
            {
                return Err(crate::Error::validation(
                    "Bulk queue action differs from the configured target",
                ));
            }
            let mut queue = self.clone();
            queue.dispatch_action = Some(action.id);
            queue.dispatch_action_ref = action.r#ref.clone();
            queue.batch_mode = WorkQueueBatchMode::Batch;
            queue.action_params =
                WorkQueueBulkDispatchConfig::action_params_from_config(&self.config);
            queue.trace_tag_template = None;
            Ok(queue)
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueBatchCoalescingConfig {
        #[serde(default)]
        pub enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub group_by_path: Option<String>,
        #[serde(default)]
        pub across_priorities: bool,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueAckContractConfig {
        #[serde(default)]
        pub version: i32,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueAck {
        #[serde(default = "default_work_queue_ack_version")]
        pub version: i32,
        pub items: Vec<WorkQueueAckItem>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueAckItem {
        pub id: Id,
        pub status: WorkQueueAckItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub summary: Option<JsonDict>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<JsonDict>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct WorkQueueTunableValue {
        pub source: WorkQueueTunableSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub value: Option<JsonDict>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub key_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub fallback: Option<JsonDict>,
    }

    fn default_work_queue_ack_version() -> i32 {
        1
    }

    impl WorkQueueAck {
        pub fn from_execution_result(
            result: &JsonValue,
        ) -> std::result::Result<Option<Self>, String> {
            let Some(object) = result.as_object() else {
                return Ok(None);
            };

            let Some(queue_ack) = object.get("queue_ack") else {
                return Ok(None);
            };

            serde_json::from_value(queue_ack.clone())
                .map(Some)
                .map_err(|error| format!("invalid execution.result.queue_ack: {error}"))
        }

        pub fn validate_for_items(
            &self,
            expected_item_ids: &[Id],
            expected_version: i32,
        ) -> std::result::Result<(), String> {
            use std::collections::BTreeSet;

            if self.version != expected_version {
                return Err(format!(
                    "queue_ack.version must be {expected_version}, got {}",
                    self.version
                ));
            }

            if self.items.is_empty() {
                return Err("queue_ack.items cannot be empty".to_string());
            }

            let expected: BTreeSet<_> = expected_item_ids.iter().copied().collect();
            if expected.len() != expected_item_ids.len() {
                return Err("expected queue item ids contain duplicates".to_string());
            }

            let mut seen = BTreeSet::new();
            for item in &self.items {
                if !expected.contains(&item.id) {
                    return Err(format!(
                        "queue_ack.items contains unexpected leased item id {}",
                        item.id
                    ));
                }
                if !seen.insert(item.id) {
                    return Err(format!(
                        "queue_ack.items contains duplicate acknowledgement for item {}",
                        item.id
                    ));
                }
            }

            let missing: Vec<_> = expected.difference(&seen).copied().collect();
            if !missing.is_empty() {
                return Err(format!(
                    "queue_ack.items is missing acknowledgements for leased item ids {:?}",
                    missing
                ));
            }

            Ok(())
        }

        pub fn item_for(&self, item_id: Id) -> Option<&WorkQueueAckItem> {
            self.items.iter().find(|item| item.id == item_id)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn queue_ack_parses_from_reserved_execution_result_field() {
            let result = json!({
                "succeeded": true,
                "data": {
                    "queue_ack": {
                        "version": 1,
                        "items": [
                            { "id": 10, "status": "completed" }
                        ]
                    }
                },
                "queue_ack": {
                    "version": 1,
                    "items": [
                        { "id": 10, "status": "completed" }
                    ]
                }
            });

            let queue_ack = WorkQueueAck::from_execution_result(&result)
                .expect("queue ack should parse")
                .expect("queue ack should exist");

            assert_eq!(queue_ack.version, 1);
            assert_eq!(queue_ack.items.len(), 1);
            assert_eq!(queue_ack.items[0].id, 10);
            assert_eq!(queue_ack.items[0].status, WorkQueueAckItemStatus::Completed);
        }

        #[test]
        fn queue_ack_validation_requires_all_expected_ids_once() {
            let queue_ack = WorkQueueAck {
                version: 1,
                items: vec![WorkQueueAckItem {
                    id: 10,
                    status: WorkQueueAckItemStatus::Completed,
                    summary: None,
                    error: None,
                }],
            };

            let error = queue_ack
                .validate_for_items(&[10, 11], 1)
                .expect_err("validation should fail when ids are missing");

            assert!(error.contains("missing acknowledgements"));
        }

        #[test]
        fn queue_ack_validation_rejects_duplicate_ids() {
            let queue_ack = WorkQueueAck {
                version: 1,
                items: vec![
                    WorkQueueAckItem {
                        id: 10,
                        status: WorkQueueAckItemStatus::Completed,
                        summary: None,
                        error: None,
                    },
                    WorkQueueAckItem {
                        id: 10,
                        status: WorkQueueAckItemStatus::Retry,
                        summary: None,
                        error: None,
                    },
                ],
            };

            let error = queue_ack
                .validate_for_items(&[10], 1)
                .expect_err("validation should fail when ids are duplicated");

            assert!(error.contains("duplicate acknowledgement"));
        }
    }
}

/// Workflow orchestration models
pub mod workflow {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WorkflowDefinition {
        pub id: Id,
        pub r#ref: String,
        pub pack: Id,
        pub pack_ref: String,
        pub label: String,
        pub description: Option<String>,
        pub version: String,
        pub param_schema: Option<JsonSchema>,
        pub out_schema: Option<JsonSchema>,
        pub definition: JsonDict,
        pub tags: Vec<String>,
        #[serde(default)]
        pub retired_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    /// Dashboard metadata and versioning models
    pub mod dashboard {
        use super::*;

        #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
        pub struct Dashboard {
            pub id: Id,
            pub r#ref: String,
            pub scope_type: DashboardScopeType,
            pub scope_ref: String,
            pub pack: Option<Id>,
            pub owner_identity: Option<Id>,
            pub visibility: DashboardVisibility,
            pub is_adhoc: bool,
            pub label: String,
            pub description: Option<String>,
            pub enabled: bool,
            #[serde(default)]
            pub enabled_override: Option<bool>,
            pub is_default_home: bool,
            pub revision: i32,
            pub spec_version: i32,
            pub spec: JsonDict,
            pub tags: Vec<String>,
            #[serde(default)]
            pub retired_at: Option<DateTime<Utc>>,
            pub created: DateTime<Utc>,
            pub updated: DateTime<Utc>,
        }

        pub const DASHBOARD_SELECT_COLUMNS: &str = "id, ref, scope_type, scope_ref, pack, owner_identity, \
             visibility, is_adhoc, label, description, effective_enabled AS enabled, enabled_override, is_default_home, revision, spec_version, \
             spec, tags, retired_at, created, updated";
        pub const DASHBOARD_RETURNING_COLUMNS: &str = "id, ref, scope_type, scope_ref, pack, owner_identity, \
             visibility, is_adhoc, label, description, effective_enabled, enabled_override, is_default_home, revision, spec_version, \
             spec, tags, retired_at, created, updated";

        #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
        pub struct DashboardVersion {
            pub id: Id,
            pub dashboard: Id,
            pub revision: i32,
            pub spec_version: i32,
            pub spec: JsonDict,
            pub created_by: Option<Id>,
            pub created: DateTime<Utc>,
        }

        pub const DASHBOARD_VERSION_SELECT_COLUMNS: &str =
            "id, dashboard, revision, spec_version, spec, created_by, created";
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WorkflowExecution {
        pub id: Id,
        pub execution: Id,
        pub workflow_def: Id,
        pub current_tasks: Vec<String>,
        pub completed_tasks: Vec<String>,
        pub failed_tasks: Vec<String>,
        pub skipped_tasks: Vec<String>,
        pub variables: JsonDict,
        pub task_graph: JsonDict,
        pub status: ExecutionStatus,
        pub error_message: Option<String>,
        pub paused: bool,
        pub pause_reason: Option<String>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WorkflowTaskWait {
        pub id: Id,
        pub workflow_execution: Id,
        pub task_name: String,
        pub kind: WorkflowTaskWaitKind,
        pub state: WorkflowTaskWaitState,
        pub inquiry: Option<Id>,
        pub target_execution: Option<Id>,
        pub work_queue_item: Option<Id>,
        pub result: Option<JsonValue>,
        pub resolved_at: Option<DateTime<Utc>>,
        pub released_at: Option<DateTime<Utc>>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum WorkflowTaskWaitTarget {
        Inquiry(Id),
        Execution(Id),
        WorkQueueItem(Id),
    }

    impl WorkflowTaskWaitTarget {
        pub fn kind(self) -> WorkflowTaskWaitKind {
            match self {
                Self::Inquiry(_) => WorkflowTaskWaitKind::Inquiry,
                Self::Execution(_) => WorkflowTaskWaitKind::Execution,
                Self::WorkQueueItem(_) => WorkflowTaskWaitKind::WorkQueueItem,
            }
        }

        pub fn id(self) -> Id {
            match self {
                Self::Inquiry(id) | Self::Execution(id) | Self::WorkQueueItem(id) => id,
            }
        }
    }

    impl WorkflowTaskWait {
        pub fn target(&self) -> crate::Result<WorkflowTaskWaitTarget> {
            match (
                self.kind,
                self.inquiry,
                self.target_execution,
                self.work_queue_item,
            ) {
                (WorkflowTaskWaitKind::Inquiry, Some(id), None, None) => {
                    Ok(WorkflowTaskWaitTarget::Inquiry(id))
                }
                (WorkflowTaskWaitKind::Execution, None, Some(id), None) => {
                    Ok(WorkflowTaskWaitTarget::Execution(id))
                }
                (WorkflowTaskWaitKind::WorkQueueItem, None, None, Some(id)) => {
                    Ok(WorkflowTaskWaitTarget::WorkQueueItem(id))
                }
                _ => Err(crate::Error::invalid_state(format!(
                    "workflow task wait {} has invalid target columns for kind {:?}",
                    self.id, self.kind
                ))),
            }
        }
    }

    pub const WORKFLOW_TASK_WAIT_SELECT_COLUMNS: &str = "id, workflow_execution, task_name, kind, \
        state, inquiry, target_execution, work_queue_item, result, resolved_at, released_at, created, updated";

    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct WorkflowCacheIteration {
        pub id: Id,
        pub workflow_execution: Id,
        pub task_name: String,
        pub namespace: Id,
        pub generation: Id,
        pub state: WorkflowCacheIterationState,
        pub last_external_id: Option<String>,
        pub next_batch_index: i64,
        pub scanned_count: i64,
        pub dispatched_count: i64,
        pub page_size: i32,
        pub batch_size: i32,
        pub concurrency: i32,
        pub completed_at: Option<DateTime<Utc>>,
        pub error_summary: Option<String>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }

    pub const WORKFLOW_CACHE_ITERATION_SELECT_COLUMNS: &str = "id, workflow_execution, task_name, \
        namespace, generation, state, last_external_id, next_batch_index, scanned_count, \
        dispatched_count, page_size, batch_size, concurrency, completed_at, error_summary, \
        created, updated";
}

/// Pack installation tracking models
pub mod pack_install {
    use super::*;
    use utoipa::ToSchema;

    /// How an installation handles pack-managed metadata omitted by the new release.
    #[derive(
        Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type, ToSchema,
    )]
    #[serde(rename_all = "lowercase")]
    #[sqlx(type_name = "absent_metadata_policy", rename_all = "lowercase")]
    pub enum AbsentMetadataPolicy {
        /// Retire omitted metadata. This preserves stable IDs and relationships.
        #[default]
        Remove,
        /// Keep omitted metadata but suppress toggleable components.
        Disable,
        /// Do not change omitted metadata.
        Retain,
    }

    /// Installation lifecycle status
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "lowercase")]
    pub enum PackInstallStatus {
        /// Installation activities started but not yet complete
        Pending,
        /// Installation activities (including tests) currently running
        Running,
        /// Tests passed and the API is activating pack files and metadata
        Activating,
        /// Installation finished successfully
        Succeeded,
        /// Installation failed (e.g., tests did not pass)
        Failed,
        /// A new-pack install failed and was rolled back
        RolledBack,
    }

    impl PackInstallStatus {
        /// Serialized string form used in the database.
        pub fn as_str(&self) -> &'static str {
            match self {
                Self::Pending => "pending",
                Self::Running => "running",
                Self::Activating => "activating",
                Self::Succeeded => "succeeded",
                Self::Failed => "failed",
                Self::RolledBack => "rolled_back",
            }
        }
    }

    /// A single pack installation attempt
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema)]
    #[serde(rename_all = "camelCase")]
    pub struct PackInstall {
        pub id: Id,
        pub pack_ref: String,
        pub pack_version: String,
        pub status: String,
        pub trigger_reason: String,
        pub absent_metadata_policy: AbsentMetadataPolicy,
        pub pack_id: Option<Id>,
        pub requested_by: Option<Id>,
        pub assigned_worker_id: Option<Id>,
        #[serde(skip_serializing)]
        pub candidate_access_token_hash: Option<String>,
        #[serde(skip_serializing)]
        pub candidate_object_key: Option<String>,
        #[serde(skip_serializing)]
        pub candidate_provider_version: Option<String>,
        #[serde(skip_serializing)]
        pub candidate_archive_size: Option<i64>,
        #[serde(skip_serializing)]
        pub candidate_digest: Option<String>,
        pub test_execution_id: Option<Id>,
        pub test_result: Option<JsonValue>,
        pub error_message: Option<String>,
        pub diagnostic_details: Option<JsonValue>,
        pub started_at: DateTime<Utc>,
        pub updated_at: DateTime<Utc>,
        pub finished_at: Option<DateTime<Utc>>,
    }
}

/// Pack testing models
pub mod pack_test {
    use super::*;
    use utoipa::ToSchema;

    /// Pack test execution record
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema)]
    #[serde(rename_all = "camelCase")]
    pub struct PackTestExecution {
        pub id: Id,
        pub pack_id: Id,
        pub pack_version: String,
        pub execution_time: DateTime<Utc>,
        pub trigger_reason: String,
        pub total_tests: i32,
        pub passed: i32,
        pub failed: i32,
        pub skipped: i32,
        pub pass_rate: f64,
        pub duration_ms: i64,
        pub result: JsonValue,
        pub created: DateTime<Utc>,
    }

    /// Pack test result structure (not from DB, used for test execution)
    #[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "camelCase")]
    pub struct PackTestResult {
        pub pack_ref: String,
        pub pack_version: String,
        pub execution_time: DateTime<Utc>,
        pub status: String,
        pub total_tests: i32,
        pub passed: i32,
        pub failed: i32,
        pub skipped: i32,
        pub pass_rate: f64,
        pub duration_ms: i64,
        pub test_suites: Vec<TestSuiteResult>,
    }

    /// Test suite result (collection of test cases)
    #[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "camelCase")]
    pub struct TestSuiteResult {
        pub name: String,
        pub runner_type: String,
        pub total: i32,
        pub passed: i32,
        pub failed: i32,
        pub skipped: i32,
        pub duration_ms: i64,
        pub test_cases: Vec<TestCaseResult>,
    }

    /// Individual test case result
    #[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "camelCase")]
    pub struct TestCaseResult {
        pub name: String,
        pub status: TestStatus,
        pub duration_ms: i64,
        pub error_message: Option<String>,
        pub stdout: Option<String>,
        pub stderr: Option<String>,
    }

    /// Test status enum
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "lowercase")]
    pub enum TestStatus {
        Passed,
        Failed,
        Skipped,
        Error,
    }

    /// Pack test summary view
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema)]
    #[serde(rename_all = "camelCase")]
    pub struct PackTestSummary {
        pub pack_id: Id,
        pub pack_ref: String,
        pub pack_label: String,
        pub test_execution_id: Id,
        pub pack_version: String,
        pub test_time: DateTime<Utc>,
        pub trigger_reason: String,
        pub total_tests: i32,
        pub passed: i32,
        pub failed: i32,
        pub skipped: i32,
        pub pass_rate: f64,
        pub duration_ms: i64,
    }

    /// Pack latest test view
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow, ToSchema)]
    #[serde(rename_all = "camelCase")]
    pub struct PackLatestTest {
        pub pack_id: Id,
        pub pack_ref: String,
        pub pack_label: String,
        pub test_execution_id: Id,
        pub pack_version: String,
        pub test_time: DateTime<Utc>,
        pub trigger_reason: String,
        pub total_tests: i32,
        pub passed: i32,
        pub failed: i32,
        pub skipped: i32,
        pub pass_rate: f64,
        pub duration_ms: i64,
    }

    /// Pack test statistics
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    #[serde(rename_all = "camelCase")]
    pub struct PackTestStats {
        pub total_executions: i64,
        pub successful_executions: i64,
        pub failed_executions: i64,
        pub avg_pass_rate: Option<f64>,
        pub avg_duration_ms: Option<i64>,
        pub last_test_time: Option<DateTime<Utc>>,
        pub last_test_passed: Option<bool>,
    }
}

/// Entity history tracking models for ordinary PostgreSQL tables.
///
/// These models represent rows in the `<entity>_history` append-only tables
/// that track field-level changes to operational tables via PostgreSQL triggers.
pub mod entity_history {
    use super::*;

    /// A single history record capturing a field-level change to an entity.
    ///
    /// PostgreSQL triggers append history records. Retention can delete expired
    /// records; application code does not create or update them.
    #[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
    pub struct EntityHistoryRecord {
        /// When the change occurred. History queries and retention use this timestamp.
        pub time: DateTime<Utc>,

        /// The operation that produced this record: `INSERT`, `UPDATE`, or `DELETE`
        pub operation: String,

        /// The primary key of the changed row in the source table
        pub entity_id: Id,

        /// Denormalized human-readable identifier (e.g., `action_ref`, `worker.name`, `rule_ref`, `trigger_ref`)
        pub entity_ref: Option<String>,

        /// Names of fields that changed in this operation (empty for INSERT/DELETE)
        pub changed_fields: Vec<String>,

        /// Previous values of the changed fields (NULL for INSERT)
        pub old_values: Option<JsonValue>,

        /// New values of the changed fields (NULL for DELETE)
        pub new_values: Option<JsonValue>,
    }

    /// Supported entity types that have history tracking.
    ///
    /// Each variant maps to a `<name>_history` table in the database.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum HistoryEntityType {
        Execution,
        Worker,
    }

    impl HistoryEntityType {
        /// Returns the history table name for this entity type.
        pub fn table_name(&self) -> &'static str {
            match self {
                Self::Execution => "execution_history",
                Self::Worker => "worker_history",
            }
        }
    }

    impl std::fmt::Display for HistoryEntityType {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Execution => write!(f, "execution"),
                Self::Worker => write!(f, "worker"),
            }
        }
    }

    impl std::str::FromStr for HistoryEntityType {
        type Err = String;

        fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
            match s.to_lowercase().as_str() {
                "execution" => Ok(Self::Execution),
                "worker" => Ok(Self::Worker),
                other => Err(format!(
                    "unknown history entity type '{}'; expected one of: execution, worker",
                    other
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::runtime::{
        RuntimeEnvVarConfig, RuntimeEnvVarOperation, RuntimeEnvVarSpec, RuntimeExecutionConfig,
    };
    use super::SensorProcessStatus;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn runtime_execution_config_env_vars_accept_string_and_object_forms() {
        let config: RuntimeExecutionConfig = serde_json::from_value(json!({
            "env_vars": {
                "NODE_PATH": "{env_dir}/node_modules",
                "PYTHONPATH": {
                    "value": "{pack_dir}/lib",
                    "operation": "prepend",
                    "separator": ":"
                }
            }
        }))
        .expect("runtime execution config should deserialize");

        assert!(matches!(
            config.env_vars.get("NODE_PATH"),
            Some(RuntimeEnvVarConfig::Value(value)) if value == "{env_dir}/node_modules"
        ));

        assert!(matches!(
            config.env_vars.get("PYTHONPATH"),
            Some(RuntimeEnvVarConfig::Spec(RuntimeEnvVarSpec {
                value,
                operation: RuntimeEnvVarOperation::Prepend,
                separator,
            })) if value == "{pack_dir}/lib" && separator == ":"
        ));
    }

    #[test]
    fn runtime_env_var_config_resolves_prepend_and_append_against_existing_values() {
        let mut vars = HashMap::new();
        vars.insert("pack_dir", "/packs/example".to_string());
        vars.insert("env_dir", "/runtime_envs/example/python".to_string());

        let prepend = RuntimeEnvVarConfig::Spec(RuntimeEnvVarSpec {
            value: "{pack_dir}/lib".to_string(),
            operation: RuntimeEnvVarOperation::Prepend,
            separator: ":".to_string(),
        });
        assert_eq!(
            prepend.resolve(&vars, Some("/already/set")),
            "/packs/example/lib:/already/set"
        );

        let append = RuntimeEnvVarConfig::Spec(RuntimeEnvVarSpec {
            value: "{env_dir}/node_modules".to_string(),
            operation: RuntimeEnvVarOperation::Append,
            separator: ":".to_string(),
        });
        assert_eq!(
            append.resolve(&vars, Some("/base/modules")),
            "/base/modules:/runtime_envs/example/python/node_modules"
        );
    }

    #[test]
    fn sensor_process_status_serializes_as_lowercase() {
        let cases = [
            (SensorProcessStatus::Starting, "starting"),
            (SensorProcessStatus::Running, "running"),
            (SensorProcessStatus::Stopped, "stopped"),
            (SensorProcessStatus::Failed, "failed"),
            (SensorProcessStatus::Backoff, "backoff"),
        ];

        for (status, expected) in cases {
            assert_eq!(serde_json::to_value(status).unwrap(), json!(expected));
            assert_eq!(
                serde_json::from_value::<SensorProcessStatus>(json!(expected)).unwrap(),
                status
            );
        }
    }
}

/// Log availability is independent of the frozen execution outcome.
pub mod log_availability {
    use super::*;
    use utoipa::ToSchema;
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
    #[serde(rename_all = "snake_case")]
    pub enum LogAvailabilityState {
        Empty,
        Inline,
        Finalizing,
        Ready,
        Incomplete,
        Unknown,
    }
    #[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
    pub struct LogAvailability {
        pub state: LogAvailabilityState,
        pub artifact_version: Option<Id>,
        pub stream: Option<Id>,
        pub revision: Option<i64>,
        pub finalize_by: Option<DateTime<Utc>>,
        pub retry_after_ms: Option<u64>,
    }
}

/// Immutable, exact-byte custody accepted from a worker before completion.
pub mod log_delivery {
    use super::*;
    use uuid::Uuid;
    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct DeliverySegment {
        pub sequence: i64,
        pub size_bytes: i64,
        pub sha256: String,
    }
    #[derive(Clone, Debug, sqlx::FromRow)]
    pub struct LogDeliveryIntent {
        pub id: i64,
        pub execution: i64,
        pub artifact_version: i64,
        pub stream: i64,
        pub worker: i64,
        pub source_instance: Uuid,
        pub delivery_instance: Uuid,
        pub attempt: Uuid,
        pub owner: i64,
        pub custody: Uuid,
        pub state: String,
        pub revision: i64,
        pub segments: sqlx::types::Json<Vec<DeliverySegment>>,
        pub total_bytes: i64,
        pub sha256: String,
        pub truncated: bool,
        pub authenticated_manifest: Option<String>,
        pub finalize_by: DateTime<Utc>,
        pub failure: Option<String>,
        pub created: DateTime<Utc>,
        pub updated: DateTime<Utc>,
    }
}
