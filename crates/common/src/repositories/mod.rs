//! Repository layer for database operations
//!
//! This module provides the repository pattern for all database entities in Attune.
//! Repositories abstract database operations and provide a clean interface for CRUD
//! operations and queries.
//!
//! # Architecture
//!
//! - Each entity has its own repository module (e.g., `pack`, `action`, `trigger`)
//! - Repositories use SQLx for database operations
//! - Transaction support is provided through SQLx's transaction types
//! - All operations return `Result<T, Error>` for consistent error handling
//!
//! # Example
//!
//! ```rust,no_run
//! use attune_common::repositories::{PackRepository, FindByRef};
//! use attune_common::db::Database;
//!
//! async fn example(db: &Database) -> attune_common::Result<()> {
//!     if let Some(pack) = PackRepository::find_by_ref(db.pool(), "core").await? {
//!         println!("Found pack: {}", pack.label);
//!     }
//!     Ok(())
//! }
//! ```

use sqlx::{Executor, Postgres, Transaction};

pub mod accepted_batch_dependency;
mod accepted_execution_source;
pub mod accepted_input;
pub mod action;
mod action_launch;
pub mod ad_hoc_queue_admission;
pub mod analytics;
pub mod artifact;
pub mod artifact_read_diagnostics;
pub mod artifact_upload_grant;
pub mod cache;
pub mod candidate_effect;
pub mod component_configuration;
pub mod component_lifecycle;
pub mod dashboard;
pub mod dashboard_iam;
pub mod declared_input;
pub mod declared_input_materialization;
pub mod delegated_execution;
pub mod encryption_conversion;
pub mod entity_history;
pub mod event;
pub mod event_origin;
pub mod event_schema;
pub mod executable_snapshot;
pub mod execution;
pub mod execution_admission;
pub mod execution_event_emitter;
pub mod execution_key_read;
pub mod execution_log_stream_lease;
pub mod execution_program;
pub mod execution_runtime_admission;
mod execution_runtime_control;
pub mod execution_secret_value;
pub mod external_identity_mapping;
pub mod file_evidence_retention;
pub mod file_legacy_audit;
pub mod file_native_setup;
pub mod file_origin;
pub mod health;
pub mod identity;
pub mod immutable_input_origin;
pub mod inherited_input;
pub mod inquiry;
pub mod inquiry_callback_delivery;
pub mod inquiry_schema;
pub mod integration_token;
pub mod interactive_session;
pub mod interoperability_inspection;
pub mod key;
pub mod key_schema;
pub mod log_delivery;
pub mod log_stream;
pub mod maintenance;
pub mod maintenance_admission;
pub mod managed_component_readmission;
pub mod managed_executable;
pub mod managed_sensor_metadata;
pub mod manager_assignment;
pub mod manager_db_login;
pub mod manager_log;
pub mod manager_pack_job;
pub mod manager_runtime;
pub mod manager_sensor;
pub mod manager_session;
pub mod native_cache_materialization;
pub mod native_failure_materialization;
pub mod native_generation_origin;
pub mod native_input_disclosure;
pub mod native_input_origin;
pub mod native_input_snapshot;
pub mod native_iteration_materialization;
pub mod native_maintenance;
pub mod native_retry_materialization;
pub mod native_transition_materialization;
pub mod native_wait_materialization;
pub mod native_workflow_materialization;
pub mod notification;
pub mod object_maintenance;
pub mod pack;
pub mod pack_install;
pub mod pack_registry_index;
pub mod pack_release;
pub mod pack_retention;
pub mod pack_test;
pub mod platform_catalog;
pub mod public_input_approval;
pub mod queue_stats;
pub mod reclamation_cancellation;
pub mod recorded_consumer_observations;
pub mod recorded_input_authority;
pub mod recorded_input_origins;
pub mod recorded_rollout;
pub mod requested_execution_publication;
pub mod retention;
pub mod rollout_admin;
pub mod rule;
pub mod rule_authority;
pub mod runtime;
pub mod runtime_authority;
pub mod runtime_log_completion;
pub mod runtime_preparation;
pub mod runtime_read;
pub mod runtime_target;
mod runtime_target_binding;
pub mod runtime_version;
mod schema_consumer;
pub(crate) use schema_consumer::validate_output_policy as validate_action_output_policy;
pub mod schema_contract;
pub mod schema_type;
pub mod sensor_admission;
pub mod sensor_process;
pub mod sensor_read_origin;
pub mod sensor_rule_origin;
pub mod sensor_schema;
pub mod sensor_workload;
pub mod sensor_workload_admission;
pub mod storage_maintenance;
pub mod storage_probe_inspection;
pub mod trigger;
pub mod trigger_rollout;
pub mod work_queue;
pub mod work_queue_bulk;
pub mod worker_delivery;
pub mod workflow;
pub mod workflow_cache_iteration;
pub mod workflow_log_outbox;
pub mod workflow_policy;
pub mod workflow_recovery;
pub mod workflow_task_wait;

pub(crate) fn ref_filter_like_pattern(filter: &str) -> Option<String> {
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

/// Turns a user-entered catalog query into bounded, escaped `LIKE` patterns.
///
/// Each whitespace-separated token becomes an independently AND-matched
/// pattern. Escape `%`, `_`, and `\` so text search treats them literally.
pub(crate) fn text_search_patterns(query: Option<&str>) -> Vec<String> {
    const MAX_TOKENS: usize = 16;

    query
        .into_iter()
        .flat_map(str::split_whitespace)
        .take(MAX_TOKENS)
        .map(|token| {
            let mut escaped = String::with_capacity(token.len());
            for ch in token.to_lowercase().chars() {
                match ch {
                    '\\' | '%' | '_' => {
                        escaped.push('\\');
                        escaped.push(ch);
                    }
                    _ => escaped.push(ch),
                }
            }
            format!("%{escaped}%")
        })
        .collect()
}

#[cfg(test)]
mod text_search_tests {
    use super::text_search_patterns;

    #[test]
    fn text_search_patterns_tokenizes_and_escapes_like_wildcards() {
        assert_eq!(
            text_search_patterns(Some(" Core%  foo_bar\\baz ")),
            vec!["%core\\%%", "%foo\\_bar\\\\baz%"]
        );
    }
}

// Re-export repository types
pub use action::{ActionRepository, PolicyRepository};
pub use analytics::AnalyticsRepository;
pub use artifact::{ArtifactRepository, ArtifactVersionRepository};
pub use artifact_upload_grant::ArtifactUploadGrantRepository;
pub use cache::{
    CacheEntryRepository, CacheGenerationRepository, CacheIngestRepository,
    CacheNamespaceRepository,
};
pub use component_lifecycle::{
    ComponentLifecycleRepository, PackProjectionIds, RetiredPackComponent,
};
pub use dashboard::{DashboardRepository, DashboardVersionRepository};
pub use entity_history::EntityHistoryRepository;
pub use event::{EnforcementRepository, EventRepository};
pub use execution::ExecutionRepository;
pub use execution_admission::ExecutionAdmissionRepository;
pub use execution_log_stream_lease::ExecutionLogStreamLeaseRepository;
pub use execution_secret_value::ExecutionSecretValueRepository;
pub use external_identity_mapping::ExternalIdentityMappingRepository;
pub use health::HealthRepository;
pub use identity::{
    DeleteIdentityOutcome, IdentityRepository, PermissionAssignmentRepository,
    PermissionSetRepository,
};
pub use inquiry::InquiryRepository;
pub use inquiry_callback_delivery::InquiryCallbackDeliveryRepository;
pub use integration_token::IntegrationTokenRepository;
pub use key::KeyRepository;
pub use maintenance::MaintenanceRepository;
pub use notification::NotificationRepository;
pub use object_maintenance::ObjectMaintenanceRepository;
pub use pack::PackRepository;
pub use pack_install::{pack_install_is_terminal, PackInstallRepository};
pub use pack_registry_index::PackRegistryIndexRepository;
pub use pack_release::PackReleaseRepository;
pub use pack_retention::PackRetentionRepository;
pub use pack_test::PackTestRepository;
pub use queue_stats::QueueStatsRepository;
pub use retention::RetentionRepository;
pub use rule::RuleRepository;
pub use runtime::{RuntimeRepository, WorkerRepository};
pub use runtime_version::RuntimeVersionRepository;
pub use sensor_admission::SensorAdmissionRepository;
pub use sensor_process::SensorProcessRepository;
pub use sensor_workload::SensorWorkloadRepository;
pub use sensor_workload_admission::SensorWorkloadAdmissionRepository;
pub use trigger::{SensorRepository, TriggerRepository};
pub use work_queue::{WorkQueueDispatchRepository, WorkQueueItemRepository, WorkQueueRepository};
pub use workflow::{WorkflowDefinitionRepository, WorkflowExecutionRepository};
pub use workflow_cache_iteration::WorkflowCacheIterationRepository;
pub use workflow_task_wait::WorkflowTaskWaitRepository;

/// Explicit patch operation for update inputs where callers must distinguish
/// between "leave unchanged", "set value", and "clear to NULL".
#[derive(Debug, Clone, PartialEq)]
pub enum Patch<T> {
    Set(T),
    Clear,
}

/// Type alias for database connection/transaction
pub type DbConnection<'c> = &'c mut Transaction<'c, Postgres>;

/// Base repository trait providing common functionality
///
/// This trait is not meant to be used directly, but serves as a foundation
/// for specific repository implementations.
pub trait Repository {
    /// The entity type this repository manages
    type Entity;

    /// Get the name of the table for this repository
    fn table_name() -> &'static str;
}

/// Trait for repositories that support finding by ID
#[async_trait::async_trait]
pub trait FindById: Repository {
    /// Find an entity by its ID
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    /// * `id` - The ID to search for
    ///
    /// # Returns
    ///
    /// * `Ok(Some(entity))` if found
    /// * `Ok(None)` if not found
    /// * `Err(error)` on database error
    async fn find_by_id<'e, E>(executor: E, id: i64) -> crate::Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e;

    /// Get an entity by its ID, returning an error if not found
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    /// * `id` - The ID to search for
    ///
    /// # Returns
    ///
    /// * `Ok(entity)` if found
    /// * `Err(NotFound)` if not found
    /// * `Err(error)` on database error
    async fn get_by_id<'e, E>(executor: E, id: i64) -> crate::Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::find_by_id(executor, id)
            .await?
            .ok_or_else(|| crate::Error::not_found(Self::table_name(), "id", id.to_string()))
    }
}

/// Trait for repositories that support finding by reference
#[async_trait::async_trait]
pub trait FindByRef: Repository {
    /// Find an entity by its reference string
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    /// * `ref_str` - The reference string to search for
    ///
    /// # Returns
    ///
    /// * `Ok(Some(entity))` if found
    /// * `Ok(None)` if not found
    /// * `Err(error)` on database error
    async fn find_by_ref<'e, E>(executor: E, ref_str: &str) -> crate::Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e;

    /// Get an entity by its reference, returning an error if not found
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    /// * `ref_str` - The reference string to search for
    ///
    /// # Returns
    ///
    /// * `Ok(entity)` if found
    /// * `Err(NotFound)` if not found
    /// * `Err(error)` on database error
    async fn get_by_ref<'e, E>(executor: E, ref_str: &str) -> crate::Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Self::find_by_ref(executor, ref_str)
            .await?
            .ok_or_else(|| crate::Error::not_found(Self::table_name(), "ref", ref_str))
    }
}

/// Trait for repositories that support listing all entities
#[async_trait::async_trait]
pub trait List: Repository {
    /// List all entities
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<entity>)` - List of all entities
    /// * `Err(error)` on database error
    async fn list<'e, E>(executor: E) -> crate::Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e;
}

/// Trait for repositories that support creating entities
#[async_trait::async_trait]
pub trait Create: Repository {
    /// Input type for creating a new entity
    type CreateInput;

    /// Create a new entity
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    /// * `input` - The data for creating the entity
    ///
    /// # Returns
    ///
    /// * `Ok(entity)` - The created entity
    /// * `Err(error)` on database error or validation failure
    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> crate::Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e;
}

/// Trait for repositories that support updating entities
#[async_trait::async_trait]
pub trait Update: Repository {
    /// Input type for updating an entity
    type UpdateInput;

    /// Update an existing entity by ID
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    /// * `id` - The ID of the entity to update
    /// * `input` - The data for updating the entity
    ///
    /// # Returns
    ///
    /// * `Ok(entity)` - The updated entity
    /// * `Err(NotFound)` if the entity doesn't exist
    /// * `Err(error)` on database error or validation failure
    async fn update<'e, E>(
        executor: E,
        id: i64,
        input: Self::UpdateInput,
    ) -> crate::Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e;
}

/// Trait for repositories that support deleting entities
#[async_trait::async_trait]
pub trait Delete: Repository {
    /// Delete an entity by ID
    ///
    /// # Arguments
    ///
    /// * `executor` - Database executor (pool or transaction)
    /// * `id` - The ID of the entity to delete
    ///
    /// # Returns
    ///
    /// * `Ok(true)` if the entity was deleted
    /// * `Ok(false)` if the entity didn't exist
    /// * `Err(error)` on database error
    async fn delete<'e, E>(executor: E, id: i64) -> crate::Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e;
}

/// Helper struct for pagination parameters
#[derive(Debug, Clone, Copy)]
pub struct Pagination {
    /// Page number (0-based)
    pub page: i64,
    /// Number of items per page
    pub per_page: i64,
}

impl Pagination {
    /// Create a new Pagination instance
    pub fn new(page: i64, per_page: i64) -> Self {
        Self { page, per_page }
    }

    /// Calculate the OFFSET for SQL queries
    pub fn offset(&self) -> i64 {
        self.page * self.per_page
    }

    /// Get the LIMIT for SQL queries
    pub fn limit(&self) -> i64 {
        self.per_page
    }
}

impl Default for Pagination {
    fn default() -> Self {
        Self {
            page: 0,
            per_page: 50,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pagination() {
        let p = Pagination::new(0, 10);
        assert_eq!(p.offset(), 0);
        assert_eq!(p.limit(), 10);

        let p = Pagination::new(2, 10);
        assert_eq!(p.offset(), 20);
        assert_eq!(p.limit(), 10);
    }

    #[test]
    fn test_pagination_default() {
        let p = Pagination::default();
        assert_eq!(p.page, 0);
        assert_eq!(p.per_page, 50);
    }

    #[test]
    fn ref_filter_like_pattern_supports_glob_wildcards() {
        assert_eq!(
            ref_filter_like_pattern("core.*"),
            Some("core.%".to_string())
        );
        assert_eq!(
            ref_filter_like_pattern("core.queue_*"),
            Some(r"core.queue\_%".to_string())
        );
        assert_eq!(ref_filter_like_pattern("core.timer"), None);
    }

    #[test]
    fn ref_filter_like_pattern_escapes_like_metacharacters() {
        assert_eq!(
            ref_filter_like_pattern("pack%_name.*"),
            Some(r"pack\%\_name.%".to_string())
        );
    }
}
pub mod iam_ownership;

pub mod work_queue_output;

pub mod queue_configuration_input;
