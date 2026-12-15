//! Persistence operations for owner-scoped external data caches.
//!
//! Published snapshots are immutable. Snapshot writers stage, seal and promote;
//! live writers atomically mutate one durable backing generation by external ID.

use chrono::{DateTime, Utc};
use serde_json::Value as JsonValue;
use sqlx::{Acquire, Executor, PgPool, Postgres, QueryBuilder};
use std::collections::HashSet;

use crate::{
    config::{CacheAdmissionConfig, CacheRetentionConfig},
    models::{
        cache::{
            CacheEntry, CacheGeneration, CacheIngestChunk, CacheNamespace,
            CACHE_ENTRY_SELECT_COLUMNS, CACHE_GENERATION_SELECT_COLUMNS,
            CACHE_INGEST_CHUNK_SELECT_COLUMNS, CACHE_NAMESPACE_SELECT_COLUMNS,
        },
        CacheGenerationState, CacheMode, CacheRefreshConcurrency, Id, OwnerType,
    },
    rbac::OwnerConstraint,
    Error, Result,
};

use super::{Create, FindById, List, Repository};

mod live;
mod storage;
pub use live::{ApplyLiveCacheInput, ApplyLiveCacheResult, CacheLiveRepository};
pub use storage::{CacheStatisticsRefreshOutcome, CacheStorageObservation, CacheStorageRepository};

/// Empty chunks count toward this metadata bound too.
pub const MAX_INGEST_CHUNKS_PER_GENERATION: i32 = 10_000;

/// Largest accepted record count in one request. Records are still inserted in
/// smaller SQL batches so request and transaction memory remain bounded.
pub const MAX_INGEST_CHUNK_RECORDS: usize = 10_000;
/// Largest approximate encoded request payload accepted for one ingest chunk.
pub const MAX_INGEST_CHUNK_BYTES: usize = 32 * 1024 * 1024;
/// Maximum rows written by an individual INSERT statement.
pub const INGEST_INSERT_BATCH_SIZE: usize = 1_000;
/// Maximum items accepted for multi-ID reads.
pub const MAX_MULTI_LOOKUP_IDS: usize = 1_000;
/// Maximum logical JSON/text bytes returned by one multi-ID lookup.
pub const MAX_MULTI_LOOKUP_BYTES: i64 = 4 * 1024 * 1024;
/// Maximum rows returned by a single keyset scan call.
pub const MAX_SCAN_PAGE_SIZE: i64 = 1_000;
/// Repository-side ceiling for rows materialized by a scan. The API applies a
/// smaller serialized response limit and can continue from the returned key.
pub const MAX_SCAN_MATERIALIZATION_BYTES: i64 = 8 * 1024 * 1024;
/// Maximum generations considered by one cleanup selection.
pub const MAX_CLEANUP_SELECTION: i64 = 1_000;
pub const MAX_CACHE_ENTRY_VALUE_BYTES: usize = 1024 * 1024;
pub const MAX_CACHE_TEXT_BYTES: usize = 1024;
pub const MAX_CACHE_REASON_BYTES: usize = 4096;
/// Serializes aggregate cache admissions across API instances. The lock is
/// transaction-scoped and released automatically on commit or rollback.
// Two-integer keys occupy a different PostgreSQL advisory-lock space from
// single-BIGINT workflow IDs, even when a workflow ID equals this class value.
const CACHE_ADMISSION_ADVISORY_LOCK_CLASS: i32 = 7_821_101;
const CACHE_ADMISSION_ADVISORY_LOCK_KEY: i32 = 0;

/// Canonical owner selector. API callers resolve owner references to these IDs
/// before calling cache repositories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheOwnerScope {
    pub owner_type: OwnerType,
    pub owner_identity: Option<Id>,
    pub owner_pack: Option<Id>,
    pub owner_pack_ref: Option<String>,
    pub owner_action: Option<Id>,
    pub owner_action_ref: Option<String>,
    pub owner_sensor: Option<Id>,
    pub owner_sensor_ref: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CacheNamespacePage {
    pub items: Vec<CacheNamespace>,
    pub next_after_id: Option<Id>,
}

/// SQL-translatable cache read authority for cross-owner namespace listings.
#[derive(Debug, Clone)]
pub struct CacheNamespaceReadVisibility {
    pub identity_id: Id,
    pub grants: Vec<CacheNamespaceGrantFilter>,
    pub owner_filter: Option<CacheNamespaceOwnerFilter>,
}

#[derive(Debug, Clone)]
pub enum CacheNamespaceOwnerFilter {
    System,
    Identity(Id),
    Pack(String),
    Action(String),
    Sensor(String),
}

#[derive(Debug, Clone, Copy, Default)]
pub enum CacheOwnershipScope {
    #[default]
    Any,
    ManagedPack(Id),
    Pack(Id),
    Action(Id),
}

#[derive(Debug, Clone, Copy, Default)]
pub enum CacheGrantContext {
    #[default]
    Delegation,
    Recorded,
}

/// The cache-row fields constrained by one readable RBAC grant.
#[derive(Debug, Clone, Default)]
pub struct CacheNamespaceGrantFilter {
    pub pinned_targets: Option<Vec<crate::runtime_authority::BoundRuntimeTarget>>,
    pub pinned_owners: Option<Vec<(String, Id, Option<Id>)>>,
    pub pinned_packs: Option<Vec<Id>>,
    pub ownership: CacheOwnershipScope,
    pub context: CacheGrantContext,
    pub ids: Option<Vec<Id>>,
    pub pack_refs: Option<Vec<String>>,
    pub owner: Option<OwnerConstraint>,
    pub owner_types: Option<Vec<OwnerType>>,
    pub owner_refs: Option<Vec<String>>,
    /// Canonical permission refs: definition_ref when present, otherwise namespace.
    pub namespace_refs: Option<Vec<String>>,
}

impl CacheNamespaceGrantFilter {
    pub fn from_recorded_grant(
        grant: &crate::rbac::Grant,
        ownership: CacheOwnershipScope,
    ) -> Option<Self> {
        use crate::rbac::{Action, ExecutionScopeConstraint, Resource};
        if grant.resource != Resource::Caches || !grant.actions.contains(&Action::Read) {
            return None;
        }
        let Some(scope) = &grant.constraints else {
            return Some(Self {
                ownership,
                context: CacheGrantContext::Recorded,
                ..Default::default()
            });
        };
        let ownership = if let Some(pack) = scope.managing_pack_id {
            match ownership {
                CacheOwnershipScope::Any => CacheOwnershipScope::ManagedPack(pack),
                CacheOwnershipScope::ManagedPack(existing) if existing == pack => ownership,
                _ => return None,
            }
        } else {
            ownership
        };
        if scope.pack_owner.is_some()
            || scope.pack_state.is_some()
            || scope.encrypted.is_some()
            || scope.visibility.is_some()
            || matches!(
                scope.execution_scope,
                Some(ExecutionScopeConstraint::SelfOnly | ExecutionScopeConstraint::Descendants)
            )
            || scope
                .attributes
                .as_ref()
                .is_some_and(|attributes| !attributes.is_empty())
        {
            return None;
        }
        Some(Self {
            pinned_targets: None,
            pinned_owners: None,
            pinned_packs: None,
            ownership,
            context: CacheGrantContext::Recorded,
            ids: scope.ids.clone(),
            pack_refs: scope.pack_refs.clone(),
            owner: scope.owner,
            owner_types: scope.owner_types.clone(),
            owner_refs: scope.owner_refs.clone(),
            namespace_refs: scope.refs.clone(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct CacheGenerationPage {
    pub items: Vec<CacheGeneration>,
    pub next_before: Option<(DateTime<Utc>, Id)>,
}

#[derive(Debug, Clone)]
pub struct CacheEntryPage {
    pub generation: CacheGeneration,
    pub entries: Vec<CacheEntry>,
    pub has_more: bool,
}

/// Acquire before owner, workflow, iteration, namespace, or generation row locks.
#[derive(Debug, Clone, Copy)]
pub enum CacheTransactionMode {
    Read,
    /// Coordinate pin admission and cascade release before workflow/source rows.
    /// Multiple generations may be mutated in one outer transaction.
    PinMutation,
    Write,
    Attach,
    Ingest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheGenerationCleanupOutcome {
    Dropped { records: u64, bytes: u64 },
    Ineligible,
    Absent,
    DeferredBusy,
    DeferredDeadline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheNamespaceFreshnessFilter {
    Fresh,
    Stale,
    Unpopulated,
}

impl CacheNamespaceFreshnessFilter {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Stale => "stale",
            Self::Unpopulated => "unpopulated",
        }
    }
}

impl CacheOwnerScope {
    pub fn system() -> Self {
        Self {
            owner_type: OwnerType::System,
            owner_identity: None,
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
        }
    }

    pub fn identity(id: Id) -> Self {
        Self {
            owner_type: OwnerType::Identity,
            owner_identity: Some(id),
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
        }
    }

    pub fn pack(id: Id, reference: Option<String>) -> Self {
        Self {
            owner_type: OwnerType::Pack,
            owner_identity: None,
            owner_pack: Some(id),
            owner_pack_ref: reference,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
        }
    }

    pub fn action(id: Id, reference: Option<String>) -> Self {
        Self {
            owner_type: OwnerType::Action,
            owner_identity: None,
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: Some(id),
            owner_action_ref: reference,
            owner_sensor: None,
            owner_sensor_ref: None,
        }
    }

    pub fn sensor(id: Id, reference: Option<String>) -> Self {
        Self {
            owner_type: OwnerType::Sensor,
            owner_identity: None,
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: Some(id),
            owner_sensor_ref: reference,
        }
    }

    /// Validates the selector and returns the database's canonical owner key.
    pub fn canonical_owner(&self) -> Result<String> {
        validate_optional_text(
            self.owner_pack_ref.as_deref(),
            MAX_CACHE_TEXT_BYTES,
            "cache owner pack ref",
        )?;
        validate_optional_text(
            self.owner_action_ref.as_deref(),
            MAX_CACHE_TEXT_BYTES,
            "cache owner action ref",
        )?;
        validate_optional_text(
            self.owner_sensor_ref.as_deref(),
            MAX_CACHE_TEXT_BYTES,
            "cache owner sensor ref",
        )?;
        let id_count = [
            self.owner_identity,
            self.owner_pack,
            self.owner_action,
            self.owner_sensor,
        ]
        .into_iter()
        .flatten()
        .count();

        let invalid_refs = match self.owner_type {
            OwnerType::System | OwnerType::Identity => {
                self.owner_pack_ref.is_some()
                    || self.owner_action_ref.is_some()
                    || self.owner_sensor_ref.is_some()
            }
            OwnerType::Pack => self.owner_action_ref.is_some() || self.owner_sensor_ref.is_some(),
            OwnerType::Action => self.owner_pack_ref.is_some() || self.owner_sensor_ref.is_some(),
            OwnerType::Sensor => self.owner_pack_ref.is_some() || self.owner_action_ref.is_some(),
        };

        if invalid_refs {
            return Err(Error::validation(
                "cache owner references do not match the selected owner type",
            ));
        }

        match self.owner_type {
            OwnerType::System if id_count == 0 => Ok("system".to_string()),
            OwnerType::Identity if id_count == 1 => self
                .owner_identity
                .map(|id| id.to_string())
                .ok_or_else(|| Error::validation("identity cache owner requires owner_identity")),
            OwnerType::Pack if id_count == 1 => self
                .owner_pack
                .map(|id| id.to_string())
                .ok_or_else(|| Error::validation("pack cache owner requires owner_pack")),
            OwnerType::Action if id_count == 1 => self
                .owner_action
                .map(|id| id.to_string())
                .ok_or_else(|| Error::validation("action cache owner requires owner_action")),
            OwnerType::Sensor if id_count == 1 => self
                .owner_sensor
                .map(|id| id.to_string())
                .ok_or_else(|| Error::validation("sensor cache owner requires owner_sensor")),
            OwnerType::System => Err(Error::validation(
                "system cache owner cannot include a canonical owner ID",
            )),
            _ => Err(Error::validation(
                "cache owner must include exactly one canonical ID matching owner_type",
            )),
        }
    }
}

/// Namespace lifecycle and storage limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheNamespacePolicy {
    pub freshness_target_seconds: i64,
    pub max_records_per_generation: i64,
    pub max_generation_bytes: i64,
    pub max_retained_bytes: i64,
    pub max_retained_generations: i32,
    pub max_staging_generations: i32,
    pub refresh_concurrency: CacheRefreshConcurrency,
}

impl Default for CacheNamespacePolicy {
    fn default() -> Self {
        Self {
            freshness_target_seconds: 3600,
            max_records_per_generation: 200_000,
            max_generation_bytes: 512 * 1024 * 1024,
            max_retained_bytes: 2 * 1024 * 1024 * 1024,
            max_retained_generations: 5,
            max_staging_generations: 2,
            refresh_concurrency: CacheRefreshConcurrency::Parallel,
        }
    }
}

impl CacheNamespacePolicy {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.freshness_target_seconds < 0
            || self.max_records_per_generation < 0
            || self.max_generation_bytes < 0
            || self.max_retained_bytes < 0
            || self.max_retained_generations < 2
            || self.max_staging_generations < 1
        {
            return Err(Error::validation(
                "cache namespace limits must be nonnegative, max_retained_generations must be at least 2, and max_staging_generations must be positive",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct CreateCacheNamespaceInput {
    pub mode: CacheMode,
    pub owner: CacheOwnerScope,
    pub namespace: String,
    pub policy: CacheNamespacePolicy,
}

/// Desired state for one namespace declared by a pack cache definition.
#[derive(Debug, Clone)]
pub struct ManagedCacheNamespaceDefinition {
    pub mode: CacheMode,
    pub definition_ref: String,
    pub owner: CacheOwnerScope,
    pub namespace: String,
    pub policy: CacheNamespacePolicy,
}

/// Aggregate result of applying pack-managed namespace definitions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ManagedCacheNamespaceUpsertSummary {
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
}

/// Atomic result of removing pack-owned action and sensor components together
/// with every live cache namespace they own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemovedCacheOwnerCleanupSummary {
    pub tombstoned_namespaces: u64,
    pub deleted_actions: u64,
    pub deleted_sensors: u64,
}

#[derive(Debug, Clone)]
pub struct CreateCacheGenerationInput {
    pub namespace: Id,
    pub client_refresh_id: String,
    pub expected_active_generation: Option<Id>,
    pub expected_chunk_count: i32,
    pub expected_count: Option<i64>,
    pub expected_bytes: Option<i64>,
    /// Whole-generation checksum verification is intentionally not supported
    /// until canonical JSON encoding is defined.
    pub checksum_algorithm: Option<String>,
    pub checksum: Option<String>,
    pub source_revision: Option<String>,
    pub created_by: Option<Id>,
    /// Server-supplied execution attribution. Retrying or reusing a generation
    /// never changes the original producer, even across different executions.
    pub created_by_execution: Option<Id>,
}

#[derive(Debug, Clone)]
pub enum CreateCacheGenerationResult {
    Created(CacheGeneration),
    Existing(CacheGeneration),
}

#[derive(Debug, Clone)]
pub struct CacheEntryInput {
    pub external_id: String,
    pub value: JsonValue,
    pub source_updated_at: Option<DateTime<Utc>>,
    pub source_checksum: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct SealCacheGenerationInput {
    pub expected_chunk_count: i32,
    pub expected_count: Option<i64>,
    pub expected_bytes: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum InsertCacheChunkResult {
    Inserted(CacheIngestChunk),
    Replayed(CacheIngestChunk),
}

#[derive(Debug, Clone)]
pub struct CachePromotionResult {
    pub namespace: CacheNamespace,
    pub activated_generation: CacheGeneration,
    pub retired_generation: Option<Id>,
    pub replayed: bool,
}

pub struct CacheNamespaceRepository;

impl Repository for CacheNamespaceRepository {
    type Entity = CacheNamespace;

    fn table_name() -> &'static str {
        "cache_namespace"
    }
}

#[async_trait::async_trait]
impl FindById for CacheNamespaceRepository {
    async fn find_by_id<'e, E>(executor: E, id: Id) -> Result<Option<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace WHERE id = $1 AND retired_at IS NULL"
        );
        sqlx::query_as::<_, CacheNamespace>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl List for CacheNamespaceRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
             WHERE tombstoned_at IS NULL AND retired_at IS NULL ORDER BY owner_type, owner, namespace LIMIT 1000"
        );
        sqlx::query_as::<_, CacheNamespace>(&query)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }
}

#[async_trait::async_trait]
impl Create for CacheNamespaceRepository {
    type CreateInput = CreateCacheNamespaceInput;

    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<CacheNamespace>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        validate_namespace_name(&input.namespace)?;
        input.policy.validate()?;
        input.owner.canonical_owner()?;
        insert_namespace(executor, &input, None, None, None).await
    }
}

impl CacheNamespaceRepository {
    /// Namespace-before-generation protection for a coherent live read request.
    pub async fn find_by_id_for_share_conn(
        conn: &mut sqlx::PgConnection,
        id: Id,
    ) -> Result<CacheNamespace> {
        CacheEntryRepository::protect_transaction(conn, CacheTransactionMode::Read).await?;
        let query = format!("SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace WHERE id = $1 AND tombstoned_at IS NULL AND retired_at IS NULL FOR SHARE");
        sqlx::query_as(&query)
            .bind(id)
            .fetch_optional(conn)
            .await?
            .ok_or_else(|| Error::cache_snapshot_expired("cache namespace is no longer readable"))
    }
    pub async fn find_by_id_including_retired<'e, E>(
        executor: E,
        id: Id,
    ) -> Result<Option<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query =
            format!("SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace WHERE id = $1");
        sqlx::query_as::<_, CacheNamespace>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    /// Creates an API-managed namespace while preserving the historical
    /// conflict behavior for owner/name slots still occupied by a tombstoned
    /// namespace. Pack deployment uses the provenance-aware upsert path below.
    pub async fn create_api(
        pool: &PgPool,
        input: CreateCacheNamespaceInput,
    ) -> Result<CacheNamespace> {
        Self::create_api_with_policy(pool, input, &CacheAdmissionConfig::default()).await
    }

    pub async fn create_api_with_policy(
        pool: &PgPool,
        input: CreateCacheNamespaceInput,
        admission: &CacheAdmissionConfig,
    ) -> Result<CacheNamespace> {
        let mut tx = pool.begin().await?;
        let created = Self::create_api_with_policy_conn(&mut tx, input, admission).await?;
        tx.commit().await?;
        Ok(created)
    }

    pub async fn create_api_with_policy_conn(
        connection: &mut sqlx::PgConnection,
        input: CreateCacheNamespaceInput,
        admission: &CacheAdmissionConfig,
    ) -> Result<CacheNamespace> {
        validate_namespace_name(&input.namespace)?;
        input.policy.validate()?;
        let canonical_owner = input.owner.canonical_owner()?;

        CacheEntryRepository::protect_transaction(connection, CacheTransactionMode::Write).await?;
        let existing_id = sqlx::query_scalar::<_, Id>(
            "SELECT id FROM cache_namespace \
             WHERE owner_type = $1 AND owner = $2 AND namespace = $3 \
             ORDER BY tombstoned_at NULLS FIRST, id DESC LIMIT 1 FOR UPDATE",
        )
        .bind(input.owner.owner_type)
        .bind(&canonical_owner)
        .bind(&input.namespace)
        .fetch_optional(&mut *connection)
        .await?;
        if existing_id.is_some() {
            return Err(Error::already_exists(
                "cache_namespace",
                "owner+namespace",
                input.namespace,
            ));
        }

        ensure_namespace_admission(
            connection,
            input.owner.owner_type,
            &canonical_owner,
            admission,
        )
        .await?;

        insert_namespace(connection, &input, None, None, None).await
    }

    /// Applies pack-managed definitions atomically. Existing live definitions
    /// retain their namespace ID and generations; only policy fields may
    /// change. A tombstoned predecessor is never resurrected.
    pub async fn upsert_managed_definitions(
        pool: &PgPool,
        managing_pack: Id,
        managing_pack_ref: &str,
        definitions: &[ManagedCacheNamespaceDefinition],
        admission: &CacheAdmissionConfig,
    ) -> Result<ManagedCacheNamespaceUpsertSummary> {
        let mut tx = pool.begin().await?;
        let summary = Self::upsert_managed_definitions_in_transaction(
            &mut tx,
            managing_pack,
            managing_pack_ref,
            definitions,
            admission,
        )
        .await?;
        tx.commit().await?;
        Ok(summary)
    }

    pub async fn upsert_managed_definitions_in_transaction(
        connection: &mut sqlx::PgConnection,
        managing_pack: Id,
        managing_pack_ref: &str,
        definitions: &[ManagedCacheNamespaceDefinition],
        admission: &CacheAdmissionConfig,
    ) -> Result<ManagedCacheNamespaceUpsertSummary> {
        if managing_pack_ref.trim().is_empty() {
            return Err(Error::validation(
                "managed cache namespaces require a managing pack ref",
            ));
        }
        validate_required_text(
            managing_pack_ref,
            MAX_CACHE_TEXT_BYTES,
            "managed cache namespace pack ref",
        )?;

        for definition in definitions {
            validate_managed_definition(definition)?;
        }

        CacheEntryRepository::protect_transaction(connection, CacheTransactionMode::Write).await?;
        let mut summary = ManagedCacheNamespaceUpsertSummary::default();

        for definition in definitions {
            let query = format!(
                "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
                 WHERE managing_pack_ref = $1 AND definition_ref = $2 \
                   AND tombstoned_at IS NULL FOR UPDATE"
            );
            let existing = sqlx::query_as::<_, CacheNamespace>(&query)
                .bind(managing_pack_ref)
                .bind(&definition.definition_ref)
                .fetch_optional(&mut *connection)
                .await?;

            if let Some(existing) = existing {
                let canonical_owner = definition.owner.canonical_owner()?;
                if existing.managing_pack != Some(managing_pack)
                    || existing.owner_type != definition.owner.owner_type
                    || existing.owner != canonical_owner
                    || existing.namespace != definition.namespace
                    || existing.mode != definition.mode
                {
                    return Err(Error::validation(format!(
                        "cache definition '{}' cannot change its namespace, owner, or mode",
                        definition.definition_ref
                    )));
                }

                if namespace_policy(&existing) == definition.policy {
                    summary.unchanged += 1;
                    continue;
                }

                let update = format!(
                    "UPDATE cache_namespace SET freshness_target_seconds = $2, \
                     max_records_per_generation = $3, max_generation_bytes = $4, \
                     max_retained_bytes = $5, max_retained_generations = $6, \
                      max_staging_generations = $7, refresh_concurrency = $8 \
                     WHERE id = $1 AND tombstoned_at IS NULL \
                     RETURNING {CACHE_NAMESPACE_SELECT_COLUMNS}"
                );
                sqlx::query_as::<_, CacheNamespace>(&update)
                    .bind(existing.id)
                    .bind(definition.policy.freshness_target_seconds)
                    .bind(definition.policy.max_records_per_generation)
                    .bind(definition.policy.max_generation_bytes)
                    .bind(definition.policy.max_retained_bytes)
                    .bind(definition.policy.max_retained_generations)
                    .bind(definition.policy.max_staging_generations)
                    .bind(definition.policy.refresh_concurrency)
                    .fetch_one(&mut *connection)
                    .await?;
                summary.updated += 1;
                continue;
            }

            let input = CreateCacheNamespaceInput {
                mode: definition.mode,
                owner: definition.owner.clone(),
                namespace: definition.namespace.clone(),
                policy: definition.policy.clone(),
            };
            let canonical_owner = input.owner.canonical_owner()?;
            ensure_namespace_admission(
                &mut *connection,
                input.owner.owner_type,
                &canonical_owner,
                admission,
            )
            .await?;
            insert_namespace(
                &mut *connection,
                &input,
                Some(&definition.definition_ref),
                Some(managing_pack),
                Some(managing_pack_ref),
            )
            .await?;
            summary.created += 1;
        }

        Ok(summary)
    }

    pub async fn resolve<'e, E>(
        executor: E,
        owner: &CacheOwnerScope,
        namespace: &str,
    ) -> Result<Option<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        validate_namespace_name(namespace)?;
        let canonical_owner = owner.canonical_owner()?;
        let query = format!(
            "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
             WHERE owner_type = $1 AND owner = $2 AND namespace = $3 AND tombstoned_at IS NULL AND retired_at IS NULL"
        );
        sqlx::query_as::<_, CacheNamespace>(&query)
            .bind(owner.owner_type)
            .bind(canonical_owner)
            .bind(namespace)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn resolve_managed_definition<'e, E>(
        executor: E,
        managing_pack_ref: &str,
        definition_ref: &str,
    ) -> Result<Option<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
             WHERE managing_pack_ref = $1 AND definition_ref = $2 \
               AND tombstoned_at IS NULL AND retired_at IS NULL"
        );
        sqlx::query_as::<_, CacheNamespace>(&query)
            .bind(managing_pack_ref)
            .bind(definition_ref)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    /// Resolves a namespace regardless of tombstone state. Callers must have
    /// already authorized the canonical owner scope and must handle
    /// `tombstoned_at` explicitly; normal read paths should use [`Self::resolve`].
    pub async fn resolve_including_tombstoned<'e, E>(
        executor: E,
        owner: &CacheOwnerScope,
        namespace: &str,
    ) -> Result<Option<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        validate_namespace_name(namespace)?;
        let canonical_owner = owner.canonical_owner()?;
        let query = format!(
            "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
             WHERE owner_type = $1 AND owner = $2 AND namespace = $3 \
             ORDER BY tombstoned_at NULLS FIRST, id DESC LIMIT 1"
        );
        sqlx::query_as::<_, CacheNamespace>(&query)
            .bind(owner.owner_type)
            .bind(canonical_owner)
            .bind(namespace)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    pub async fn list_metadata<'e, E>(
        executor: E,
        owner: Option<&CacheOwnerScope>,
        limit: i64,
    ) -> Result<Vec<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Ok(Self::list_metadata_page(executor, owner, None, limit)
            .await?
            .items)
    }

    /// Stable ID-keyset page for API metadata pagination and complete
    /// supervisor traversal.
    pub async fn list_metadata_page<'e, E>(
        executor: E,
        owner: Option<&CacheOwnerScope>,
        after_id: Option<Id>,
        limit: i64,
    ) -> Result<CacheNamespacePage>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let limit = bounded_limit(limit, MAX_CLEANUP_SELECTION, "namespace list")?;
        let fetch_limit = limit + 1;
        if let Some(owner) = owner {
            let canonical_owner = owner.canonical_owner()?;
            let query = format!(
                "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
                  WHERE owner_type = $1 AND owner = $2 AND tombstoned_at IS NULL AND retired_at IS NULL \
                   AND ($3::BIGINT IS NULL OR id > $3) \
                 ORDER BY id LIMIT $4"
            );
            let items = sqlx::query_as::<_, CacheNamespace>(&query)
                .bind(owner.owner_type)
                .bind(canonical_owner)
                .bind(after_id)
                .bind(fetch_limit)
                .fetch_all(executor)
                .await?;
            Ok(namespace_page(items, limit))
        } else {
            let query = format!(
                "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
                  WHERE tombstoned_at IS NULL AND retired_at IS NULL AND ($1::BIGINT IS NULL OR id > $1) \
                 ORDER BY id LIMIT $2"
            );
            let items = sqlx::query_as::<_, CacheNamespace>(&query)
                .bind(after_id)
                .bind(fetch_limit)
                .fetch_all(executor)
                .await?;
            Ok(namespace_page(items, limit))
        }
    }

    /// Lists one canonical owner scope while applying an authorization-derived
    /// namespace allow-list in SQL. `None` means every namespace in the owner
    /// scope is visible; `Some` is an exact namespace list and an empty list
    /// fails closed without querying rows.
    pub async fn list_metadata_visible<'e, E>(
        executor: E,
        owner: &CacheOwnerScope,
        visible_namespaces: Option<&[String]>,
        limit: i64,
    ) -> Result<Vec<CacheNamespace>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        Ok(
            Self::list_metadata_visible_page(executor, owner, visible_namespaces, None, limit)
                .await?
                .items,
        )
    }

    /// Authorization-filtered namespace metadata using the same stable ID
    /// keyset as [`Self::list_metadata_page`].
    pub async fn list_metadata_visible_page<'e, E>(
        executor: E,
        owner: &CacheOwnerScope,
        visible_namespaces: Option<&[String]>,
        after_id: Option<Id>,
        limit: i64,
    ) -> Result<CacheNamespacePage>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let limit = bounded_limit(limit, MAX_CLEANUP_SELECTION, "namespace list")?;
        let fetch_limit = limit + 1;
        let canonical_owner = owner.canonical_owner()?;
        match visible_namespaces {
            Some([]) => Ok(CacheNamespacePage {
                items: Vec::new(),
                next_after_id: None,
            }),
            Some(namespaces) => {
                let query = format!(
                    "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
                     WHERE owner_type = $1 AND owner = $2 AND tombstoned_at IS NULL AND retired_at IS NULL \
                       AND namespace = ANY($3) AND ($4::BIGINT IS NULL OR id > $4) \
                     ORDER BY id LIMIT $5"
                );
                let items = sqlx::query_as::<_, CacheNamespace>(&query)
                    .bind(owner.owner_type)
                    .bind(canonical_owner)
                    .bind(namespaces)
                    .bind(after_id)
                    .bind(fetch_limit)
                    .fetch_all(executor)
                    .await?;
                Ok(namespace_page(items, limit))
            }
            None => {
                let query = format!(
                    "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace \
                     WHERE owner_type = $1 AND owner = $2 AND tombstoned_at IS NULL AND retired_at IS NULL \
                       AND ($3::BIGINT IS NULL OR id > $3) \
                     ORDER BY id LIMIT $4"
                );
                let items = sqlx::query_as::<_, CacheNamespace>(&query)
                    .bind(owner.owner_type)
                    .bind(canonical_owner)
                    .bind(after_id)
                    .bind(fetch_limit)
                    .fetch_all(executor)
                    .await?;
                Ok(namespace_page(items, limit))
            }
        }
    }

    /// Authorization-filtered namespace metadata with server-side namespace
    /// and freshness filters. The stable ID keyset is applied after all
    /// filters so cursors never skip matching rows.
    #[allow(clippy::too_many_arguments)]
    pub async fn list_metadata_visible_filtered_page<'e, E>(
        executor: E,
        owner: &CacheOwnerScope,
        visible_namespaces: Option<&[String]>,
        after_id: Option<Id>,
        namespace_contains: Option<&str>,
        freshness: Option<CacheNamespaceFreshnessFilter>,
        limit: i64,
    ) -> Result<CacheNamespacePage>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let limit = bounded_limit(limit, MAX_CLEANUP_SELECTION, "namespace list")?;
        let fetch_limit = limit + 1;
        let canonical_owner = owner.canonical_owner()?;
        let namespace_pattern = namespace_contains.map(contains_like_pattern);
        let freshness = freshness.map(CacheNamespaceFreshnessFilter::as_str);
        let freshness_predicate = "\
            ($6::TEXT IS NULL \
             OR ($6 = 'unpopulated' AND n.active_generation IS NULL) \
             OR ($6 = 'fresh' AND n.active_generation IS NOT NULL \
                 AND active.id IS NOT NULL \
                 AND (n.freshness_target_seconds <= 0 OR COALESCE(n.live_updated_at, active.activated) IS NULL \
                      OR COALESCE(n.live_updated_at, active.activated) >= NOW() \
                         - n.freshness_target_seconds * INTERVAL '1 second')) \
             OR ($6 = 'stale' AND n.active_generation IS NOT NULL \
                 AND active.id IS NOT NULL AND n.freshness_target_seconds > 0 \
                 AND COALESCE(n.live_updated_at, active.activated) IS NOT NULL \
                 AND COALESCE(n.live_updated_at, active.activated) < NOW() \
                     - n.freshness_target_seconds * INTERVAL '1 second'))";

        match visible_namespaces {
            Some([]) => Ok(CacheNamespacePage {
                items: Vec::new(),
                next_after_id: None,
            }),
            Some(namespaces) => {
                let query = format!(
                    "SELECT {} FROM cache_namespace n \
                     LEFT JOIN cache_generation active ON active.id = n.active_generation \
                     WHERE n.owner_type = $1 AND n.owner = $2 AND n.tombstoned_at IS NULL AND n.retired_at IS NULL \
                       AND n.namespace = ANY($3) AND ($4::BIGINT IS NULL OR n.id > $4) \
                       AND ($5::TEXT IS NULL OR n.namespace LIKE $5 ESCAPE '\\') \
                       AND {freshness_predicate} \
                     ORDER BY n.id LIMIT $7",
                    qualified_columns("n", CACHE_NAMESPACE_SELECT_COLUMNS),
                );
                let items = sqlx::query_as::<_, CacheNamespace>(&query)
                    .bind(owner.owner_type)
                    .bind(canonical_owner)
                    .bind(namespaces)
                    .bind(after_id)
                    .bind(&namespace_pattern)
                    .bind(freshness)
                    .bind(fetch_limit)
                    .fetch_all(executor)
                    .await?;
                Ok(namespace_page(items, limit))
            }
            None => {
                let freshness_predicate = freshness_predicate.replace("$6", "$5");
                let query = format!(
                    "SELECT {} FROM cache_namespace n \
                     LEFT JOIN cache_generation active ON active.id = n.active_generation \
                     WHERE n.owner_type = $1 AND n.owner = $2 AND n.tombstoned_at IS NULL AND n.retired_at IS NULL \
                       AND ($3::BIGINT IS NULL OR n.id > $3) \
                       AND ($4::TEXT IS NULL OR n.namespace LIKE $4 ESCAPE '\\') \
                       AND {freshness_predicate} \
                     ORDER BY n.id LIMIT $6",
                    qualified_columns("n", CACHE_NAMESPACE_SELECT_COLUMNS),
                );
                let items = sqlx::query_as::<_, CacheNamespace>(&query)
                    .bind(owner.owner_type)
                    .bind(canonical_owner)
                    .bind(after_id)
                    .bind(&namespace_pattern)
                    .bind(freshness)
                    .bind(fetch_limit)
                    .fetch_all(executor)
                    .await?;
                Ok(namespace_page(items, limit))
            }
        }
    }

    /// Lists namespaces across all owner scopes while applying the caller's
    /// compiled RBAC visibility before keyset pagination.
    pub async fn list_metadata_all_owners_visible_filtered_page<'e, E>(
        executor: E,
        visibility: &CacheNamespaceReadVisibility,
        after_id: Option<Id>,
        namespace_contains: Option<&str>,
        freshness: Option<CacheNamespaceFreshnessFilter>,
        limit: i64,
    ) -> Result<CacheNamespacePage>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let limit = bounded_limit(limit, MAX_CLEANUP_SELECTION, "namespace list")?;
        if visibility.grants.is_empty() {
            return Ok(CacheNamespacePage {
                items: Vec::new(),
                next_after_id: None,
            });
        }

        let mut query: QueryBuilder<'_, Postgres> = QueryBuilder::new(format!(
            "SELECT {} FROM cache_namespace n \
             LEFT JOIN cache_generation active ON active.id = n.active_generation \
              WHERE n.tombstoned_at IS NULL AND n.retired_at IS NULL AND ",
            qualified_columns("n", CACHE_NAMESPACE_SELECT_COLUMNS),
        ));

        query.push("(n.owner_type <> ");
        query.push_bind(OwnerType::Identity);
        query.push(" OR n.owner_identity = ");
        query.push_bind(visibility.identity_id);
        query.push(") AND ");
        push_cache_namespace_visibility_clause(&mut query, visibility);

        if let Some(after_id) = after_id {
            query.push(" AND n.id > ");
            query.push_bind(after_id);
        }
        if let Some(namespace_contains) = namespace_contains {
            query.push(" AND n.namespace LIKE ");
            query.push_bind(contains_like_pattern(namespace_contains));
            query.push(" ESCAPE '\\'");
        }
        push_cache_namespace_freshness_clause(&mut query, freshness);

        query.push(" ORDER BY n.id LIMIT ");
        query.push_bind(limit + 1);
        let items = query
            .build_query_as::<CacheNamespace>()
            .fetch_all(executor)
            .await?;
        Ok(namespace_page(items, limit))
    }

    pub async fn update_policy<'e, E>(
        executor: E,
        namespace_id: Id,
        policy: &CacheNamespacePolicy,
    ) -> Result<CacheNamespace>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        policy.validate()?;
        let query = format!(
            "UPDATE cache_namespace SET freshness_target_seconds = $2, \
             max_records_per_generation = $3, max_generation_bytes = $4, \
             max_retained_bytes = $5, max_retained_generations = $6, \
              max_staging_generations = $7, refresh_concurrency = $8 \
             WHERE id = $1 AND tombstoned_at IS NULL AND retired_at IS NULL \
             RETURNING {CACHE_NAMESPACE_SELECT_COLUMNS}"
        );
        sqlx::query_as::<_, CacheNamespace>(&query)
            .bind(namespace_id)
            .bind(policy.freshness_target_seconds)
            .bind(policy.max_records_per_generation)
            .bind(policy.max_generation_bytes)
            .bind(policy.max_retained_bytes)
            .bind(policy.max_retained_generations)
            .bind(policy.max_staging_generations)
            .bind(policy.refresh_concurrency)
            .fetch_optional(executor)
            .await?
            .ok_or_else(|| Error::not_found("cache_namespace", "id", namespace_id.to_string()))
    }

    /// Makes a namespace unreadable immediately and moves unpublished
    /// generations to failed. Its data is reclaimed by bounded cleanup calls.
    pub async fn tombstone(pool: &PgPool, namespace_id: Id) -> Result<bool> {
        Self::tombstone_with_reason(pool, namespace_id, "namespace deleted").await
    }

    pub async fn tombstone_with_reason(
        pool: &PgPool,
        namespace_id: Id,
        reason: &str,
    ) -> Result<bool> {
        validate_tombstone_reason(reason)?;
        let mut tx = pool.begin().await?;
        let tombstoned = Self::tombstone_with_reason_conn(&mut tx, namespace_id, reason).await?;
        tx.commit().await?;
        Ok(tombstoned)
    }

    pub async fn tombstone_with_reason_conn(
        connection: &mut sqlx::PgConnection,
        namespace_id: Id,
        reason: &str,
    ) -> Result<bool> {
        tombstone_namespace_in_transaction(connection, namespace_id, reason).await
    }

    /// Tombstones live definitions removed from one pack's `caches/*.yaml`
    /// set. API-created namespaces have no definition provenance and are never
    /// selected by this operation.
    pub async fn tombstone_managed_by_pack_excluding(
        pool: &PgPool,
        managing_pack: Id,
        keep_definition_refs: &[String],
    ) -> Result<u64> {
        let mut tx = pool.begin().await?;
        let count = Self::tombstone_managed_by_pack_excluding_in_transaction(
            &mut tx,
            managing_pack,
            keep_definition_refs,
        )
        .await?;
        tx.commit().await?;
        Ok(count)
    }

    pub async fn tombstone_managed_by_pack_excluding_in_transaction(
        connection: &mut sqlx::PgConnection,
        managing_pack: Id,
        keep_definition_refs: &[String],
    ) -> Result<u64> {
        let ids = if keep_definition_refs.is_empty() {
            sqlx::query_scalar::<_, Id>(
                "SELECT id FROM cache_namespace \
                 WHERE managing_pack = $1 AND definition_ref IS NOT NULL \
                   AND tombstoned_at IS NULL ORDER BY id",
            )
            .bind(managing_pack)
            .fetch_all(&mut *connection)
            .await?
        } else {
            sqlx::query_scalar::<_, Id>(
                "SELECT id FROM cache_namespace \
                 WHERE managing_pack = $1 AND definition_ref IS NOT NULL \
                   AND definition_ref != ALL($2) AND tombstoned_at IS NULL ORDER BY id",
            )
            .bind(managing_pack)
            .bind(keep_definition_refs)
            .fetch_all(&mut *connection)
            .await?
        };

        let mut count = 0;
        for id in ids {
            if tombstone_namespace_in_transaction(connection, id, "pack cache definition removed")
                .await?
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Removes stale pack action/sensor components and tombstones every live
    /// namespace they own in one transaction.
    ///
    /// Owner rows are locked before namespace selection. That prevents a
    /// concurrent API request from attaching a new live namespace after the
    /// tombstone set has been determined but before the owners are deleted.
    /// API-created and pack-managed namespaces are both included.
    pub async fn delete_removed_pack_owners(
        pool: &PgPool,
        pack_id: Id,
        keep_action_refs: &[String],
        keep_sensor_refs: &[String],
    ) -> Result<RemovedCacheOwnerCleanupSummary> {
        let mut tx = pool.begin().await?;
        let summary = Self::delete_removed_pack_owners_in_transaction(
            &mut tx,
            pack_id,
            keep_action_refs,
            keep_sensor_refs,
        )
        .await?;
        tx.commit().await?;
        Ok(summary)
    }

    pub async fn delete_removed_pack_owners_in_transaction(
        connection: &mut sqlx::PgConnection,
        pack_id: Id,
        keep_action_refs: &[String],
        keep_sensor_refs: &[String],
    ) -> Result<RemovedCacheOwnerCleanupSummary> {
        let action_ids = sqlx::query_scalar::<_, Id>(
            "SELECT id FROM action \
             WHERE pack = $1 AND management_origin = 'pack' \
               AND (cardinality($2::TEXT[]) = 0 OR ref != ALL($2)) \
             ORDER BY id FOR UPDATE",
        )
        .bind(pack_id)
        .bind(keep_action_refs)
        .fetch_all(&mut *connection)
        .await?;
        let sensor_ids = sqlx::query_scalar::<_, Id>(
            "SELECT id FROM sensor \
             WHERE pack = $1 AND management_origin = 'pack' \
               AND (cardinality($2::TEXT[]) = 0 OR ref != ALL($2)) \
             ORDER BY id FOR UPDATE",
        )
        .bind(pack_id)
        .bind(keep_sensor_refs)
        .fetch_all(&mut *connection)
        .await?;

        let namespace_ids = sqlx::query_scalar::<_, Id>(
            "SELECT id FROM cache_namespace \
             WHERE tombstoned_at IS NULL \
               AND (owner_action = ANY($1::BIGINT[]) OR owner_sensor = ANY($2::BIGINT[])) \
             ORDER BY id",
        )
        .bind(&action_ids)
        .bind(&sensor_ids)
        .fetch_all(&mut *connection)
        .await?;

        let mut tombstoned_namespaces = 0;
        for id in namespace_ids {
            if tombstone_namespace_in_transaction(connection, id, "cache owner removed from pack")
                .await?
            {
                tombstoned_namespaces += 1;
            }
        }

        let deleted_sensors = sqlx::query("DELETE FROM sensor WHERE id = ANY($1::BIGINT[])")
            .bind(&sensor_ids)
            .execute(&mut *connection)
            .await?
            .rows_affected();
        let deleted_actions = sqlx::query("DELETE FROM action WHERE id = ANY($1::BIGINT[])")
            .bind(&action_ids)
            .execute(&mut *connection)
            .await?
            .rows_affected();

        Ok(RemovedCacheOwnerCleanupSummary {
            tombstoned_namespaces,
            deleted_actions,
            deleted_sensors,
        })
    }

    /// Tombstones every namespace affected by deleting a pack. The caller
    /// keeps this transaction open through the pack delete so owner FKs can be
    /// cleared only after all namespaces are unreadable.
    pub async fn tombstone_for_pack_deletion(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        pack_id: Id,
    ) -> Result<u64> {
        let ids = sqlx::query_scalar::<_, Id>(
            "SELECT n.id FROM cache_namespace n \
             WHERE n.tombstoned_at IS NULL AND ( \
                 n.managing_pack = $1 OR n.owner_pack = $1 \
                 OR n.owner_action IN (SELECT a.id FROM action a WHERE a.pack = $1) \
                 OR n.owner_sensor IN (SELECT s.id FROM sensor s WHERE s.pack = $1) \
             ) ORDER BY n.id",
        )
        .bind(pack_id)
        .fetch_all(&mut **tx)
        .await?;

        let mut count = 0;
        for id in ids {
            if tombstone_namespace_in_transaction(tx, id, "owning pack deleted").await? {
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn tombstone_for_action_deletion(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        action_id: Id,
    ) -> Result<u64> {
        let ids = sqlx::query_scalar::<_, Id>(
            "SELECT id FROM cache_namespace \
             WHERE owner_action = $1 AND tombstoned_at IS NULL ORDER BY id",
        )
        .bind(action_id)
        .fetch_all(&mut **tx)
        .await?;

        let mut count = 0;
        for id in ids {
            if tombstone_namespace_in_transaction(tx, id, "owning action deleted").await? {
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn tombstone_for_sensor_deletion(
        tx: &mut sqlx::Transaction<'_, Postgres>,
        sensor_id: Id,
    ) -> Result<u64> {
        let ids = sqlx::query_scalar::<_, Id>(
            "SELECT id FROM cache_namespace \
             WHERE owner_sensor = $1 AND tombstoned_at IS NULL ORDER BY id",
        )
        .bind(sensor_id)
        .fetch_all(&mut **tx)
        .await?;

        let mut count = 0;
        for id in ids {
            if tombstone_namespace_in_transaction(tx, id, "owning sensor deleted").await? {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Deletes only an already tombstoned namespace with no generations left.
    pub async fn delete_tombstoned_if_empty(pool: &PgPool, namespace_id: Id) -> Result<bool> {
        let mut tx = pool.begin().await?;
        super::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(&mut tx)
            .await?;
        let result = sqlx::query(
            "DELETE FROM cache_namespace n \
             WHERE n.id = $1 AND n.tombstoned_at IS NOT NULL \
             AND NOT file_evidence_pinned('cache_namespace',n.id) \
             AND NOT EXISTS (SELECT 1 FROM cache_generation g WHERE g.namespace = n.id)",
        )
        .bind(namespace_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    /// Independently removes a bounded batch of tombstoned namespaces that
    /// already have no generations, including namespaces that were never populated.
    pub async fn delete_empty_tombstoned_batch(pool: &PgPool, limit: i64) -> Result<u64> {
        let limit = bounded_limit(limit, MAX_CLEANUP_SELECTION, "tombstoned namespace cleanup")?;
        let mut tx = pool.begin().await?;
        super::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(&mut tx)
            .await?;
        let result = sqlx::query(
            "WITH candidates AS ( \
                 SELECT n.id FROM cache_namespace n \
                  WHERE n.tombstoned_at IS NOT NULL \
                    AND NOT file_evidence_pinned('cache_namespace',n.id) \
                    AND NOT EXISTS (SELECT 1 FROM cache_generation g WHERE g.namespace = n.id) \
                  ORDER BY n.tombstoned_at, n.id LIMIT $1 \
                  FOR UPDATE OF n SKIP LOCKED \
             ) \
             DELETE FROM cache_namespace n USING candidates c WHERE n.id = c.id",
        )
        .bind(limit)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected())
    }
}

pub struct CacheGenerationRepository;

impl Repository for CacheGenerationRepository {
    type Entity = CacheGeneration;

    fn table_name() -> &'static str {
        "cache_generation"
    }
}

#[async_trait::async_trait]
impl FindById for CacheGenerationRepository {
    async fn find_by_id<'e, E>(executor: E, id: Id) -> Result<Option<CacheGeneration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query =
            format!("SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation WHERE id = $1");
        sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }
}

impl CacheGenerationRepository {
    pub async fn min_traversal_window_seconds(connection: &mut sqlx::PgConnection) -> Result<u64> {
        let defaults = CacheRetentionConfig::default();
        sqlx::query(
            "INSERT INTO runtime_retention_config (id, cache_retention) VALUES (TRUE, $1) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(serde_json::to_value(&defaults)?)
        .execute(&mut *connection)
        .await?;
        let value: JsonValue = sqlx::query_scalar(
            "SELECT cache_retention FROM runtime_retention_config WHERE id = TRUE",
        )
        .fetch_one(&mut *connection)
        .await?;
        Ok(serde_json::from_value::<CacheRetentionConfig>(value)?.min_traversal_window_seconds)
    }

    /// Loads and share-locks a generation for transactional consumers that
    /// must establish a durable read pin before cleanup can begin.
    pub async fn find_by_id_for_share(
        conn: &mut sqlx::PgConnection,
        generation_id: Id,
    ) -> Result<Option<CacheGeneration>> {
        CacheEntryRepository::protect_transaction(conn, CacheTransactionMode::Read).await?;
        let query = format!(
            "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation \
             WHERE id = $1 FOR SHARE"
        );
        sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(generation_id)
            .fetch_optional(conn)
            .await
            .map_err(Into::into)
    }

    /// Batch-loads generation metadata for namespace list enrichment without
    /// one query per active generation.
    pub async fn find_by_ids<'e, E>(executor: E, ids: &[Id]) -> Result<Vec<CacheGeneration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let query = format!(
            "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation WHERE id = ANY($1)"
        );
        sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(ids)
            .fetch_all(executor)
            .await
            .map_err(Into::into)
    }

    /// Creates a staging generation or returns the prior matching generation
    /// for an idempotent client refresh retry. For a different refresh ID, the
    /// namespace policy can reuse or reject the oldest staging/ready generation.
    /// Existing results retain their original upload contract and attribution.
    pub async fn create_or_get(
        pool: &PgPool,
        input: &CreateCacheGenerationInput,
    ) -> Result<CreateCacheGenerationResult> {
        Self::create_or_get_with_policy(pool, input, &CacheAdmissionConfig::default()).await
    }

    pub async fn create_or_get_with_policy(
        pool: &PgPool,
        input: &CreateCacheGenerationInput,
        admission: &CacheAdmissionConfig,
    ) -> Result<CreateCacheGenerationResult> {
        let mut tx = pool.begin().await?;
        let result = Self::create_or_get_with_policy_conn(&mut tx, input, admission).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn create_or_get_with_policy_conn(
        connection: &mut sqlx::PgConnection,
        input: &CreateCacheGenerationInput,
        admission: &CacheAdmissionConfig,
    ) -> Result<CreateCacheGenerationResult> {
        Self::begin_with_source_conn(connection, input, None, admission).await
    }

    /// Copy the observed active snapshot entirely inside PostgreSQL. Matching
    /// retries do not copy again, including after the source has been reclaimed.
    pub async fn clone_or_get_with_policy_conn(
        connection: &mut sqlx::PgConnection,
        input: &CreateCacheGenerationInput,
        source_generation: Id,
        admission: &CacheAdmissionConfig,
    ) -> Result<CreateCacheGenerationResult> {
        if source_generation <= 0 || input.expected_active_generation != Some(source_generation) {
            return Err(Error::validation(
                "clone source must match expected_active_generation_id",
            ));
        }
        Self::begin_with_source_conn(connection, input, Some(source_generation), admission).await
    }

    async fn begin_with_source_conn(
        connection: &mut sqlx::PgConnection,
        input: &CreateCacheGenerationInput,
        source_generation: Option<Id>,
        admission: &CacheAdmissionConfig,
    ) -> Result<CreateCacheGenerationResult> {
        validate_generation_input(input)?;
        CacheEntryRepository::protect_transaction(connection, CacheTransactionMode::Attach).await?;
        let namespace = lock_namespace(connection, input.namespace)
            .await?
            .ok_or_else(|| {
                Error::not_found("cache_namespace", "id", input.namespace.to_string())
            })?;
        ensure_namespace_writable(&namespace)?;

        require_snapshot(&namespace)?;

        let existing_query = format!(
            "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation \
             WHERE namespace = $1 AND client_refresh_id = $2 FOR UPDATE"
        );
        if let Some(existing) = sqlx::query_as::<_, CacheGeneration>(&existing_query)
            .bind(input.namespace)
            .bind(&input.client_refresh_id)
            .fetch_optional(&mut *connection)
            .await?
        {
            if generation_matches_input(&existing, input)
                && existing.source_generation == source_generation
            {
                validate_generation_storage(connection, existing.id).await?;
                return Ok(CreateCacheGenerationResult::Existing(existing));
            }
            return Err(Error::already_exists(
                "cache_generation",
                "client_refresh_id",
                input.client_refresh_id.clone(),
            ));
        }

        if namespace.refresh_concurrency != CacheRefreshConcurrency::Parallel {
            let unpublished_query = format!(
                "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation \
                 WHERE namespace = $1 AND state IN ('staging', 'ready') \
                 ORDER BY created, id LIMIT 1 FOR UPDATE"
            );
            if let Some(existing) = sqlx::query_as::<_, CacheGeneration>(&unpublished_query)
                .bind(input.namespace)
                .fetch_optional(&mut *connection)
                .await?
            {
                validate_generation_storage(connection, existing.id).await?;
                return match namespace.refresh_concurrency {
                    CacheRefreshConcurrency::Reuse => {
                        Ok(CreateCacheGenerationResult::Existing(existing))
                    }
                    CacheRefreshConcurrency::Conflict => Err(Error::CacheRefreshInProgress {
                        generation_id: existing.id,
                        created_by_execution: existing.created_by_execution,
                    }),
                    CacheRefreshConcurrency::Parallel => unreachable!(),
                };
            }
        }

        let source = if let Some(source_id) = source_generation {
            let source = lock_generation(connection, source_id)
                .await?
                .filter(|source| {
                    source.namespace == namespace.id
                        && source.state == CacheGenerationState::Active
                        && namespace.active_generation == Some(source.id)
                })
                .ok_or_else(|| {
                    Error::invalid_state("clone source is not the active namespace generation")
                })?;
            validate_generation_storage(connection, source.id).await?;
            ensure_generation_quota(&namespace, source.record_count, source.size_bytes)?;
            ensure_physical_byte_admission_with_additional(
                connection,
                &namespace,
                source.size_bytes,
                admission,
            )
            .await?;
            Some(source)
        } else {
            None
        };

        let staging_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM cache_generation \
             WHERE namespace = $1 AND state IN ('staging', 'ready')",
        )
        .bind(input.namespace)
        .fetch_one(&mut *connection)
        .await?;
        if staging_count >= i64::from(namespace.max_staging_generations) {
            return Err(Error::validation(
                "cache namespace staging generation quota exceeded",
            ));
        }
        ensure_generation_admission(connection, &namespace, input.expected_bytes, admission)
            .await?;

        let partitions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_inherits WHERE inhparent = 'cache_entry'::regclass",
        )
        .fetch_one(&mut *connection)
        .await?;
        if partitions >= admission.max_entry_partitions {
            return Err(Error::cache_quota_exceeded(
                "cache_entry_partition_limit_exceeded",
                "deployment cache entry partition limit exceeded",
            ));
        }

        let insert = format!(
            "INSERT INTO cache_generation \
             (namespace, client_refresh_id, expected_active_generation, expected_chunk_count, \
              expected_count, expected_bytes, checksum_algorithm, checksum, source_revision, \
                created_by, created_by_execution, source_generation) \
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             RETURNING {CACHE_GENERATION_SELECT_COLUMNS}"
        );
        let mut generation = sqlx::query_as::<_, CacheGeneration>(&insert)
            .bind(input.namespace)
            .bind(&input.client_refresh_id)
            .bind(input.expected_active_generation)
            .bind(input.expected_chunk_count)
            .bind(input.expected_count)
            .bind(input.expected_bytes)
            .bind(&input.checksum_algorithm)
            .bind(&input.checksum)
            .bind(&input.source_revision)
            .bind(input.created_by)
            .bind(input.created_by_execution)
            .bind(source_generation)
            .fetch_one(&mut *connection)
            .await?;
        let ddl_started = std::time::Instant::now();
        let creation = sqlx::query("SELECT create_cache_generation_partition($1)")
            .bind(generation.id)
            .execute(&mut *connection)
            .await;
        tracing::info!(
            component = "cache_storage",
            operation = "create_partition",
            status = if creation.is_ok() {
                "transaction_pending"
            } else {
                "failed"
            },
            ddl_duration_ms = u64::try_from(ddl_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "Cache partition creation statement completed"
        );
        creation?;
        if let Some(source) = source {
            // Partition pruning restricts the source scan to one snapshot. No
            // record values are materialized in the caller or returned over SQL.
            sqlx::query(
                "INSERT INTO cache_entry (generation, external_id, value, source_updated_at, source_checksum, created)
                 SELECT $1, external_id, value, source_updated_at, source_checksum, created
                 FROM cache_entry WHERE generation = $2",
            )
            .bind(generation.id)
            .bind(source.id)
            .execute(&mut *connection)
            .await?;
            let (records, bytes) = generation_entry_usage(connection, generation.id).await?;
            ensure_generation_quota(&namespace, records, bytes)?;
            let retained_bytes: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(size_bytes), 0)::BIGINT FROM cache_generation WHERE namespace = $1",
            )
            .bind(namespace.id)
            .fetch_one(&mut *connection)
            .await?;
            ensure_namespace_storage_quota(
                &namespace,
                retained_bytes
                    .checked_add(bytes)
                    .ok_or_else(|| Error::validation("cache namespace byte size overflow"))?,
            )?;
            ensure_physical_byte_admission(connection, &namespace, admission).await?;
            sqlx::query("INSERT INTO cache_generation_clone(generation, record_count, size_bytes) VALUES ($1, $2, $3)")
                .bind(generation.id).bind(records).bind(bytes).execute(&mut *connection).await?;
            let query = format!(
                "UPDATE cache_generation SET record_count = $2, size_bytes = $3 WHERE id = $1 RETURNING {CACHE_GENERATION_SELECT_COLUMNS}"
            );
            generation = sqlx::query_as(&query)
                .bind(generation.id)
                .bind(records)
                .bind(bytes)
                .fetch_one(&mut *connection)
                .await?;
        }
        Ok(CreateCacheGenerationResult::Created(generation))
    }

    pub async fn list_for_namespace(
        pool: &PgPool,
        namespace_id: Id,
        limit: i64,
    ) -> Result<Vec<CacheGeneration>> {
        Ok(
            Self::list_for_namespace_page(pool, namespace_id, None, limit)
                .await?
                .items,
        )
    }

    /// Reverse-chronological keyset page. `before` is the final `(created,id)`
    /// pair from the preceding page.
    pub async fn list_for_namespace_page<'e, E>(
        executor: E,
        namespace_id: Id,
        before: Option<(DateTime<Utc>, Id)>,
        limit: i64,
    ) -> Result<CacheGenerationPage>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let limit = bounded_limit(limit, MAX_CLEANUP_SELECTION, "generation list")?;
        let fetch_limit = limit + 1;
        let (before_created, before_id) = before.unzip();
        let query = format!(
            "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation \
             WHERE namespace = $1 \
               AND ($2::TIMESTAMPTZ IS NULL \
                    OR (created, id) < ($2::TIMESTAMPTZ, $3::BIGINT)) \
             ORDER BY created DESC, id DESC LIMIT $4"
        );
        let mut items = sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(namespace_id)
            .bind(before_created)
            .bind(before_id)
            .bind(fetch_limit)
            .fetch_all(executor)
            .await?;
        let has_more = items.len() > limit as usize;
        if has_more {
            items.pop();
        }
        let next_before = has_more
            .then(|| items.last().map(|item| (item.created, item.id)))
            .flatten();
        Ok(CacheGenerationPage { items, next_before })
    }

    /// Selects a bounded oldest-first batch of abandoned unpublished
    /// generations without letting generations in other states consume the
    /// selection window.
    pub async fn select_expired_unpublished(
        pool: &PgPool,
        namespace_id: Id,
        created_before: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<CacheGeneration>> {
        let limit = bounded_limit(
            limit,
            MAX_CLEANUP_SELECTION,
            "expired unpublished selection",
        )?;
        let query = format!(
            "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation \
             WHERE namespace = $1 AND state IN ('staging', 'ready') AND created < $2 \
             ORDER BY created, id LIMIT $3"
        );
        sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(namespace_id)
            .bind(created_before)
            .bind(limit)
            .fetch_all(pool)
            .await
            .map_err(Into::into)
    }

    /// Validates a complete staging generation and makes it ready for
    /// publication. Once ready, entry writes are rejected by both repository
    /// locking and the database trigger.
    pub async fn seal(pool: &PgPool, generation_id: Id) -> Result<CacheGeneration> {
        Self::seal_with_expectations(pool, generation_id, None).await
    }

    /// Seals a staging generation while validating caller-supplied completion
    /// expectations in the same transaction as the `staging -> ready`
    /// transition. This prevents a concurrent promoter from observing a ready
    /// generation before seal-time count/byte validation completes.
    pub async fn seal_with_expectations(
        pool: &PgPool,
        generation_id: Id,
        requested: Option<SealCacheGenerationInput>,
    ) -> Result<CacheGeneration> {
        let mut tx = pool.begin().await?;
        let sealed = Self::seal_with_expectations_conn(&mut tx, generation_id, requested).await?;
        tx.commit().await?;
        Ok(sealed)
    }

    pub async fn seal_with_expectations_conn(
        connection: &mut sqlx::PgConnection,
        generation_id: Id,
        requested: Option<SealCacheGenerationInput>,
    ) -> Result<CacheGeneration> {
        // Resolve the (immutable) owning namespace first so locks are always
        // acquired namespace-before-generation, matching create/promote/
        // tombstone and avoiding tombstone-vs-seal AB/BA deadlocks.
        let namespace_id = generation_namespace(connection, generation_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_generation", "id", generation_id.to_string()))?;
        let namespace = lock_namespace(connection, namespace_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_namespace", "id", namespace_id.to_string()))?;
        let generation = lock_generation(connection, generation_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_generation", "id", generation_id.to_string()))?;
        ensure_namespace_writable(&namespace)?;

        require_snapshot(&namespace)?;
        let expectations = requested.unwrap_or(SealCacheGenerationInput {
            expected_chunk_count: generation.expected_chunk_count,
            expected_count: generation.expected_count,
            expected_bytes: generation.expected_bytes,
        });
        if expectations.expected_chunk_count != generation.expected_chunk_count {
            return Err(Error::invalid_state(
                "expected_chunk_count does not match the staging generation",
            ));
        }
        if let (Some(created), Some(sealed)) =
            (generation.expected_count, expectations.expected_count)
        {
            if created != sealed {
                return Err(Error::invalid_state(
                    "expected_record_count does not match the staging generation",
                ));
            }
        }
        if generation.state == CacheGenerationState::Ready {
            if expectations
                .expected_count
                .is_some_and(|count| count != generation.record_count)
                || expectations
                    .expected_bytes
                    .is_some_and(|bytes| bytes != generation.size_bytes)
            {
                return Err(Error::invalid_state(
                    "seal replay expectations do not match the ready generation",
                ));
            }
            return Ok(generation);
        }
        if generation.state != CacheGenerationState::Staging {
            return Err(Error::invalid_state(
                "only staging or matching ready cache generations may be sealed",
            ));
        }
        if let (Some(created), Some(sealed)) =
            (generation.expected_bytes, expectations.expected_bytes)
        {
            if created != sealed {
                return Err(Error::invalid_state(
                    "expected_size_bytes does not match the staging generation",
                ));
            }
        }

        let (chunk_count, min_chunk, max_chunk, chunk_record_count, chunk_size_bytes): (
            i64,
            Option<i32>,
            Option<i32>,
            i64,
            i64,
        ) = sqlx::query_as(
            "SELECT COUNT(*), MIN(chunk_index), MAX(chunk_index), \
                    COALESCE(SUM(record_count), 0)::BIGINT, COALESCE(SUM(size_bytes), 0)::BIGINT \
             FROM cache_ingest_chunk WHERE generation = $1",
        )
        .bind(generation_id)
        .fetch_one(&mut *connection)
        .await?;
        let chunks_are_contiguous = if generation.expected_chunk_count == 0 {
            chunk_count == 0
        } else {
            chunk_count == i64::from(generation.expected_chunk_count)
                && min_chunk == Some(0)
                && max_chunk == Some(generation.expected_chunk_count - 1)
        };
        if !chunks_are_contiguous {
            return Err(Error::validation(
                "cache generation ingest chunks must be contiguous from zero through expected_chunk_count - 1",
            ));
        }

        let (record_count, size_bytes): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0)::BIGINT FROM cache_entry WHERE generation = $1",
        )
        .bind(generation_id)
        .fetch_one(&mut *connection)
        .await?;
        let (base_records, base_bytes): (i64, i64) = if generation.source_generation.is_some() {
            sqlx::query_as(
                "SELECT record_count, size_bytes FROM cache_generation_clone WHERE generation = $1",
            )
            .bind(generation_id)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or_else(|| Error::invalid_state("cache clone baseline is missing"))?
        } else {
            (0, 0)
        };
        if base_records.checked_add(chunk_record_count) != Some(record_count)
            || base_bytes.checked_add(chunk_size_bytes) != Some(size_bytes)
        {
            return Err(Error::validation(
                "cache generation entries do not match accepted ingest chunk metadata",
            ));
        }
        if generation
            .expected_count
            .is_some_and(|count| count != record_count)
        {
            return Err(Error::validation(
                "cache generation record count does not match expected_count",
            ));
        }
        if generation
            .expected_bytes
            .is_some_and(|bytes| bytes != size_bytes)
        {
            return Err(Error::validation(
                "cache generation byte count does not match expected_bytes",
            ));
        }
        if expectations
            .expected_count
            .is_some_and(|count| count != record_count)
        {
            return Err(Error::invalid_state(
                "sealed record count did not match expected_record_count",
            ));
        }
        if expectations
            .expected_bytes
            .is_some_and(|bytes| bytes != size_bytes)
        {
            return Err(Error::invalid_state(
                "sealed size did not match expected_size_bytes",
            ));
        }
        ensure_generation_quota(&namespace, record_count, size_bytes)?;

        let query = format!(
            "UPDATE cache_generation SET state = 'ready', record_count = $2, size_bytes = $3, \
             sealed = NOW() WHERE id = $1 AND state = 'staging' \
             RETURNING {CACHE_GENERATION_SELECT_COLUMNS}"
        );
        let sealed = sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(generation_id)
            .bind(record_count)
            .bind(size_bytes)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or_else(|| Error::invalid_state("cache generation changed while sealing"))?;
        Ok(sealed)
    }

    /// Promotes a ready generation using the observed active-generation value
    /// as an optimistic concurrency guard. `None` explicitly means first
    /// publication.
    pub async fn promote(
        pool: &PgPool,
        namespace_id: Id,
        generation_id: Id,
        expected_active_generation: Option<Id>,
        prior_readable_until: DateTime<Utc>,
    ) -> Result<CachePromotionResult> {
        let mut tx = pool.begin().await?;
        let result = Self::promote_conn(
            &mut tx,
            namespace_id,
            generation_id,
            expected_active_generation,
            prior_readable_until,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn promote_conn(
        connection: &mut sqlx::PgConnection,
        namespace_id: Id,
        generation_id: Id,
        expected_active_generation: Option<Id>,
        prior_readable_until: DateTime<Utc>,
    ) -> Result<CachePromotionResult> {
        let namespace = lock_namespace(connection, namespace_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_namespace", "id", namespace_id.to_string()))?;
        ensure_namespace_writable(&namespace)?;

        require_snapshot(&namespace)?;
        if namespace.active_generation == Some(generation_id) {
            let generation = lock_generation(connection, generation_id)
                .await?
                .ok_or_else(|| {
                    Error::not_found("cache_generation", "id", generation_id.to_string())
                })?;
            if generation.namespace == namespace_id
                && generation.state == CacheGenerationState::Active
                && generation.expected_active_generation == expected_active_generation
            {
                return Ok(CachePromotionResult {
                    namespace,
                    activated_generation: generation,
                    retired_generation: expected_active_generation,
                    replayed: true,
                });
            }
        }

        if namespace.active_generation != expected_active_generation {
            return Err(Error::invalid_state(
                "cache namespace active generation changed before promotion",
            ));
        }

        let generation = lock_generation(connection, generation_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_generation", "id", generation_id.to_string()))?;
        if generation.namespace != namespace_id || generation.state != CacheGenerationState::Ready {
            return Err(Error::invalid_state(
                "only a ready generation belonging to the namespace may be promoted",
            ));
        }
        if generation.expected_active_generation != expected_active_generation {
            return Err(Error::invalid_state(
                "promotion expected_active_generation_id does not match the staging generation",
            ));
        }

        let (retained_count, aggregate_bytes): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*) FILTER (WHERE state IN ('active', 'retired')), \
                    COALESCE(SUM(size_bytes), 0)::BIGINT \
             FROM cache_generation WHERE namespace = $1",
        )
        .bind(namespace_id)
        .fetch_one(&mut *connection)
        .await?;
        if retained_count + 1 > i64::from(namespace.max_retained_generations)
            || aggregate_bytes > namespace.max_retained_bytes
        {
            return Err(Error::validation(
                "cache namespace retained generation quota would be exceeded",
            ));
        }

        let retired_generation = namespace.active_generation;
        if let Some(previous_id) = retired_generation {
            let retired = sqlx::query(
                "UPDATE cache_generation SET state = 'retired', retired = NOW(), \
                 readable_until = GREATEST(COALESCE(readable_until, $2), $2) \
                 WHERE id = $1 AND state = 'active'",
            )
            .bind(previous_id)
            .bind(prior_readable_until)
            .execute(&mut *connection)
            .await?;
            if retired.rows_affected() != 1 {
                return Err(Error::invalid_state(
                    "namespace active generation pointer and generation state disagree",
                ));
            }
        }

        let activate = format!(
            "UPDATE cache_generation SET state = 'active', activated = NOW() \
             WHERE id = $1 AND state = 'ready' RETURNING {CACHE_GENERATION_SELECT_COLUMNS}"
        );
        let activated_generation = sqlx::query_as::<_, CacheGeneration>(&activate)
            .bind(generation_id)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or_else(|| Error::invalid_state("cache generation changed while promoting"))?;

        let namespace_query = format!(
            "UPDATE cache_namespace SET active_generation = $2, \
             consecutive_refresh_failures = 0, last_refresh_failure_at = NULL WHERE id = $1 \
             RETURNING {CACHE_NAMESPACE_SELECT_COLUMNS}"
        );
        let namespace = sqlx::query_as::<_, CacheNamespace>(&namespace_query)
            .bind(namespace_id)
            .bind(generation_id)
            .fetch_one(&mut *connection)
            .await?;

        Ok(CachePromotionResult {
            namespace,
            activated_generation,
            retired_generation,
            replayed: false,
        })
    }

    pub async fn fail(pool: &PgPool, generation_id: Id, reason: &str) -> Result<CacheGeneration> {
        let mut tx = pool.begin().await?;
        let failed = Self::fail_conn(&mut tx, generation_id, reason).await?;
        tx.commit().await?;
        Ok(failed)
    }

    pub async fn fail_conn(
        connection: &mut sqlx::PgConnection,
        generation_id: Id,
        reason: &str,
    ) -> Result<CacheGeneration> {
        validate_required_text(
            reason,
            MAX_CACHE_REASON_BYTES,
            "cache generation failure reason",
        )?;
        let namespace_id = generation_namespace(connection, generation_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_generation", "id", generation_id.to_string()))?;
        lock_namespace(connection, namespace_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_namespace", "id", namespace_id.to_string()))?;
        let existing = lock_generation(connection, generation_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_generation", "id", generation_id.to_string()))?;
        if existing.state == CacheGenerationState::Failed {
            if existing.failure_reason.as_deref() == Some(reason) {
                return Ok(existing);
            }
            return Err(Error::invalid_state(
                "cache generation is already failed with a different reason",
            ));
        }

        let query = format!(
            "UPDATE cache_generation SET state = 'failed', failed = NOW(), failure_reason = $2 \
             WHERE id = $1 AND state IN ('staging', 'ready') \
             RETURNING {CACHE_GENERATION_SELECT_COLUMNS}"
        );
        let failed = sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(generation_id)
            .bind(reason)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or_else(|| Error::invalid_state("only staging or ready generations may fail"))?;
        sqlx::query(
            "UPDATE cache_namespace \
             SET consecutive_refresh_failures = LEAST(consecutive_refresh_failures::BIGINT + 1, 2147483647)::INTEGER, \
                 last_refresh_failure_at = NOW() WHERE id = $1",
        )
        .bind(namespace_id)
        .execute(&mut *connection)
        .await?;
        Ok(failed)
    }

    /// Returns a generation only when it is a readable active snapshot or an
    /// unexpired retired snapshot belonging to this namespace.
    pub async fn find_readable_pinned<'e, E>(
        executor: E,
        namespace_id: Id,
        generation_id: Id,
    ) -> Result<Option<CacheGeneration>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM cache_generation g \
             JOIN cache_namespace n ON n.id = g.namespace \
             WHERE n.id = $1 AND g.id = $2 AND n.tombstoned_at IS NULL AND n.retired_at IS NULL \
             AND (g.state = 'active' OR (g.state = 'retired' AND g.readable_until > NOW()))",
            qualified_columns("g", CACHE_GENERATION_SELECT_COLUMNS),
        );
        sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(namespace_id)
            .bind(generation_id)
            .fetch_optional(executor)
            .await
            .map_err(Into::into)
    }

    /// Selects expired, non-active generations for bounded cleanup work.
    pub async fn select_cleanup_candidates(
        pool: &PgPool,
        limit: i64,
    ) -> Result<Vec<CacheGeneration>> {
        Self::select_cleanup_candidates_after(pool, None, limit).await
    }

    pub async fn select_cleanup_candidates_after(
        pool: &PgPool,
        after_id: Option<Id>,
        limit: i64,
    ) -> Result<Vec<CacheGeneration>> {
        let limit = bounded_limit(limit, MAX_CLEANUP_SELECTION, "cleanup selection")?;
        let query = format!(
            "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation g \
             WHERE (state = 'failed' \
                OR (state = 'retired' AND readable_until IS NOT NULL AND readable_until <= NOW())) \
                AND NOT file_evidence_cache_generation_pinned(g.id) \
                AND NOT workflow_recovery_cache_generation_pinned(g.id) \
               AND NOT EXISTS (SELECT 1 FROM workflow_cache_iteration i \
                               JOIN workflow_execution w ON w.id = i.workflow_execution \
                               WHERE i.generation = g.id AND i.state = 'scanning' \
                                 AND w.status NOT IN ('completed', 'failed', 'cancelled', 'timeout', 'abandoned')) \
               AND ($2::BIGINT IS NULL OR g.id > $2) \
             ORDER BY id LIMIT $1"
        );
        sqlx::query_as::<_, CacheGeneration>(&query)
            .bind(limit)
            .bind(after_id)
            .fetch_all(pool)
            .await
            .map_err(Into::into)
    }

    /// Atomically reclaims eligible storage and exact usage with bounded DDL.
    pub async fn drop_if_cleanup_eligible(
        pool: &PgPool,
        generation_id: Id,
        config: &CacheRetentionConfig,
    ) -> Result<CacheGenerationCleanupOutcome> {
        config
            .validate_storage_maintenance()
            .map_err(Error::validation)?;
        let traversal_seconds = i64::try_from(config.min_traversal_window_seconds)
            .map_err(|_| Error::validation("cache traversal window exceeds BIGINT"))?;
        if generation_id <= 0
            || config.ddl_lock_timeout_milliseconds == 0
            || config.ddl_statement_timeout_milliseconds == 0
        {
            return Err(Error::validation("invalid cache generation cleanup limits"));
        }
        let deadline = tokio::time::Instant::now()
            .checked_add(std::time::Duration::from_millis(
                config.max_cleanup_cycle_milliseconds,
            ))
            .ok_or_else(|| {
                Error::validation("cache cleanup budget exceeds monotonic clock range")
            })?;
        // Business work keeps the full original deadline. Only protocol drain
        // and rollback may use the explicitly bounded acknowledgement grace.
        let acknowledgement_deadline = deadline
            .checked_add(std::time::Duration::from_millis(500))
            .ok_or_else(|| {
                Error::validation("cache cleanup acknowledgement exceeds monotonic clock range")
            })?;
        let remaining_ms = || {
            u64::try_from(
                deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .as_millis(),
            )
            .unwrap_or(u64::MAX)
        };
        let connection = match tokio::time::timeout_at(deadline, pool.acquire()).await {
            Ok(acquired) => acquired?,
            Err(_) => {
                tracing::info!(
                    component = "cache_storage",
                    operation = "cleanup",
                    phase = "pool",
                    status = "deferred_deadline",
                    "Cache cleanup cycle budget exhausted"
                );
                return Ok(CacheGenerationCleanupOutcome::DeferredDeadline);
            }
        };
        // Cancellation must not hand a still-running statement/queued rollback
        // to SQLx's asynchronous pool-return path. Server phase timers bound SQL;
        // this guard discards the socket on cancellation or protocol failure.
        struct CleanupConnection(Option<sqlx::pool::PoolConnection<Postgres>>);
        impl Drop for CleanupConnection {
            fn drop(&mut self) {
                if let Some(connection) = self.0.take() {
                    drop(connection.detach());
                }
            }
        }
        let mut lease = CleanupConnection(Some(connection));
        let mut phase = "begin";
        let result = tokio::time::timeout_at(deadline, async {
            let connection = lease.0.as_mut().expect("owned cleanup connection");
            let mut tx = sqlx::Connection::begin(&mut **connection).await?;
            phase = "admission";
            let remaining = remaining_ms();
            if remaining == 0 {
                tx.rollback().await?;
                return Ok(CacheGenerationCleanupOutcome::DeferredDeadline);
            }
            // Admission is coordination, not a parent DDL wait. Both server
            // timers remain bounded by the actual remaining whole-cycle budget.
            sqlx::query("SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $1, true)")
                .bind(format!("{remaining}ms")).execute(&mut *tx).await?;
            let admission_started = std::time::Instant::now();
            // Reuse graph/cache preflight, but leave parent protection to the
            // short DDL phase below rather than acquiring it during admission.
            let admission = CacheEntryRepository::acquire_reclamation_gates(&mut tx, deadline, false).await;
            tracing::info!(component="cache_storage", operation="cleanup_admission",
                status=match &admission { Ok(true) => "admitted", Ok(false) => "deferred_deadline", Err(_) => "failed" },
                duration_ms=u64::try_from(admission_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                remaining_cycle_ms=remaining_ms(), "Cache cleanup admission completed");
            let admitted = match admission {
                Ok(admitted) => admitted,
                Err(error) => {
                    let code = match &error {
                        Error::Database(database) => database.as_database_error().and_then(|e| e.code()).map(|c| c.into_owned()),
                        _ => None,
                    };
                    tx.rollback().await?;
                    // Either timer expiring here exhausts the cycle, not the short
                    // DDL lock budget. SQLSTATE 55P03 can win the two-timer race.
                    return match code.as_deref() {
                        Some("55P03" | "57014") => Ok(CacheGenerationCleanupOutcome::DeferredDeadline),
                        _ => Err(error),
                    };
                }
            };
            if !admitted {
                tx.rollback().await?;
                return Ok(CacheGenerationCleanupOutcome::DeferredDeadline);
            }
            phase = "ddl";
            let remaining = remaining_ms();
            if remaining == 0 {
                tx.rollback().await?;
                return Ok(CacheGenerationCleanupOutcome::DeferredDeadline);
            }
            let lock_ms = config.ddl_lock_timeout_milliseconds.min(remaining);
            let statement_ms = config.ddl_statement_timeout_milliseconds.min(remaining);
            sqlx::query("SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)")
                .bind(format!("{lock_ms}ms")).bind(format!("{statement_ms}ms"))
                .execute(&mut *tx).await?;
            // The SQL function's admission call is reentrant in this transaction;
            // its parent/leaf DDL now sees only the unchanged short DDL limits.
            let result = sqlx::query_as::<_, (String, i64, i64)>(
                "SELECT outcome, records_reclaimed, bytes_reclaimed FROM drop_cleanup_cache_generation($1, $2)",
            ).bind(generation_id).bind(traversal_seconds).fetch_one(&mut *tx).await;
            let (outcome, records, bytes) = match result {
                Ok(row) => row,
                Err(error) => {
                    let code = error.as_database_error().and_then(|e| e.code()).map(|c| c.into_owned());
                    tx.rollback().await?;
                    return match code.as_deref() {
                        Some("55P03") if lock_ms < remaining => Ok(CacheGenerationCleanupOutcome::DeferredBusy),
                        Some("55P03" | "57014") => Ok(CacheGenerationCleanupOutcome::DeferredDeadline),
                        _ => Err(error.into()),
                    };
                }
            };
            let outcome = match outcome.as_str() {
                "dropped" => CacheGenerationCleanupOutcome::Dropped {
                    records: u64::try_from(records).map_err(|_| Error::invalid_state("negative cache entry usage"))?,
                    bytes: u64::try_from(bytes).map_err(|_| Error::invalid_state("negative cache byte usage"))?,
                },
                "absent" => CacheGenerationCleanupOutcome::Absent,
                "ineligible" => CacheGenerationCleanupOutcome::Ineligible,
                _ => return Err(Error::invalid_state("unknown cache generation cleanup outcome")),
            };
            let remaining = remaining_ms();
            if remaining == 0 {
                tx.rollback().await?;
                return Ok(CacheGenerationCleanupOutcome::DeferredDeadline);
            }
            sqlx::query("SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $1, true)")
                .bind(format!("{}ms", config.ddl_statement_timeout_milliseconds.min(remaining)))
                .execute(&mut *tx).await?;
            phase = "commit";
            tx.commit().await?;
            Ok(outcome)
        }).await;
        match result {
            Ok(Ok(outcome)) => {
                // Only acknowledged commit/rollback connections return to the pool.
                drop(lease.0.take());
                tracing::info!(component="cache_storage", operation="cleanup", phase,
                    status=?outcome, "Cache cleanup completed");
                Ok(outcome)
            }
            Ok(Err(error)) => {
                // Never return a transaction with queued rollback or uncertain
                // protocol state to the pool. Server timers bound pending work.
                drop(lease);
                Err(error)
            }
            Err(_) => {
                // timeout_at has dropped the business future and its managed
                // transactions. Retain this exact connection until their queued
                // responses/rollbacks and an explicit root rollback are drained.
                // No admission, DDL, commit or other business SQL runs here.
                let acknowledgement = acknowledge_cleanup_rollback(
                    lease.0.as_mut().expect("owned cleanup connection"),
                    acknowledgement_deadline,
                )
                .await;
                // Even acknowledged recovery never returns an uncertain driver
                // transaction/session state to the pool. Drop also remains the
                // socket-discard fallback if the caller cancels this recovery.
                drop(lease);
                if phase == "commit" {
                    tracing::error!(
                        component = "cache_storage",
                        operation = "cleanup",
                        phase,
                        status = "commit_unconfirmed",
                        "Cleanup commit acknowledgement exceeded cycle budget"
                    );
                    Err(Error::invalid_state(
                        "cache cleanup commit outcome is unconfirmed after cycle deadline",
                    ))
                } else if let Err(error) = acknowledgement {
                    tracing::error!(
                        component = "cache_storage",
                        operation = "cleanup",
                        phase,
                        status = "rollback_unacknowledged",
                        "Cache cleanup rollback was not acknowledged within its completion bound"
                    );
                    Err(error)
                } else {
                    tracing::info!(
                        component = "cache_storage",
                        operation = "cleanup",
                        phase,
                        status = "deferred_deadline",
                        "Cache cleanup cycle budget exhausted"
                    );
                    Ok(CacheGenerationCleanupOutcome::DeferredDeadline)
                }
            }
        }
    }
}

/// Recover only after the business future and its managed transactions dropped.
/// The pinned SQLx flush consumes pending responses but may first return the
/// interrupted statement's timeout error. A successful explicit ROLLBACK execute
/// then consumes its CommandComplete and ReadyForQuery on this same connection.
/// Driver transaction depth, a socket close, or cancellation-channel EOF cannot
/// substitute for this acknowledgement. The caller always discards the lease.
async fn acknowledge_cleanup_rollback(
    connection: &mut sqlx::PgConnection,
    deadline: tokio::time::Instant,
) -> Result<()> {
    match tokio::time::timeout_at(deadline, async {
        loop {
            match sqlx::Connection::flush(&mut *connection).await {
                Ok(()) => break,
                Err(error)
                    if error
                        .as_database_error()
                        .and_then(|error| error.code())
                        .is_some_and(|code| matches!(code.as_ref(), "55P03" | "57014")) => {}
                Err(error) => return Err(Error::from(error)),
            }
        }
        // Do not infer server idleness from SQLx's depth after queued Drop
        // rollbacks, including a BEGIN whose acknowledgement was interrupted.
        sqlx::query("ROLLBACK").execute(&mut *connection).await?;
        Ok(())
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(Error::invalid_state(
            "cache cleanup rollback acknowledgement exceeded its completion deadline",
        )),
    }
}

async fn validate_generation_storage(
    connection: &mut sqlx::PgConnection,
    generation_id: Id,
) -> Result<()> {
    sqlx::query("SELECT validate_cache_generation_partition($1)")
        .bind(generation_id)
        .execute(connection)
        .await?;
    Ok(())
}

pub struct CacheIngestRepository;

async fn generation_entry_usage(
    connection: &mut sqlx::PgConnection,
    generation_id: Id,
) -> Result<(i64, i64)> {
    sqlx::query_as("SELECT record_count, physical_bytes FROM cache_generation_entry_usage WHERE generation = $1")
        .bind(generation_id).fetch_optional(connection).await?
        .ok_or_else(|| Error::invalid_state("cache generation entry usage is missing"))
}

impl CacheIngestRepository {
    /// Atomically accepts an ingest chunk. The same accepted checksum is a
    /// no-op replay; a distinct checksum for that chunk index is a conflict.
    pub async fn insert_chunk(
        pool: &PgPool,
        generation_id: Id,
        chunk_index: i32,
        request_checksum: &str,
        entries: &[CacheEntryInput],
    ) -> Result<InsertCacheChunkResult> {
        Self::insert_chunk_with_policy(
            pool,
            generation_id,
            chunk_index,
            request_checksum,
            entries,
            &CacheAdmissionConfig::default(),
        )
        .await
    }

    pub async fn insert_chunk_with_policy(
        pool: &PgPool,
        generation_id: Id,
        chunk_index: i32,
        request_checksum: &str,
        entries: &[CacheEntryInput],
        admission: &CacheAdmissionConfig,
    ) -> Result<InsertCacheChunkResult> {
        let mut tx = pool.begin().await?;
        let result = Self::insert_chunk_with_policy_conn(
            &mut tx,
            generation_id,
            chunk_index,
            request_checksum,
            entries,
            admission,
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }

    pub async fn insert_chunk_with_policy_conn(
        connection: &mut sqlx::PgConnection,
        generation_id: Id,
        chunk_index: i32,
        request_checksum: &str,
        entries: &[CacheEntryInput],
        admission: &CacheAdmissionConfig,
    ) -> Result<InsertCacheChunkResult> {
        Self::apply_chunk_with_policy_conn(
            connection,
            generation_id,
            chunk_index,
            request_checksum,
            entries,
            &[],
            admission,
        )
        .await
    }

    /// Clones accept ordered upsert/delete chunks; ordinary snapshots retain
    /// append-only ingestion. Request digests make identical retries no-ops.
    pub async fn apply_chunk_with_policy_conn(
        connection: &mut sqlx::PgConnection,
        generation_id: Id,
        chunk_index: i32,
        request_checksum: &str,
        entries: &[CacheEntryInput],
        deleted_external_ids: &[String],
        admission: &CacheAdmissionConfig,
    ) -> Result<InsertCacheChunkResult> {
        let ids =
            validate_mutation_input(chunk_index, request_checksum, entries, deleted_external_ids)?;
        CacheEntryRepository::protect_transaction(connection, CacheTransactionMode::Ingest).await?;
        // Lock namespace-before-generation (the generation's namespace is
        // immutable) so tombstone, upload, and seal share one lock order and
        // cannot deadlock against each other.
        let namespace_id = generation_namespace(connection, generation_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_generation", "id", generation_id.to_string()))?;
        let namespace = lock_namespace(connection, namespace_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_namespace", "id", namespace_id.to_string()))?;
        let generation = lock_generation(connection, generation_id)
            .await?
            .ok_or_else(|| Error::not_found("cache_generation", "id", generation_id.to_string()))?;
        ensure_namespace_writable(&namespace)?;
        require_snapshot(&namespace)?;
        if chunk_index >= generation.expected_chunk_count {
            return Err(Error::validation(
                "cache ingest chunk index exceeds expected_chunk_count",
            ));
        }

        let existing_query = format!(
            "SELECT {CACHE_INGEST_CHUNK_SELECT_COLUMNS} FROM cache_ingest_chunk \
             WHERE generation = $1 AND chunk_index = $2"
        );
        if let Some(existing) = sqlx::query_as::<_, CacheIngestChunk>(&existing_query)
            .bind(generation_id)
            .bind(chunk_index)
            .fetch_optional(&mut *connection)
            .await?
        {
            if existing.request_checksum == request_checksum {
                return Ok(InsertCacheChunkResult::Replayed(existing));
            }
            return Err(Error::already_exists(
                "cache_ingest_chunk",
                "generation/chunk_index",
                format!("{generation_id}/{chunk_index}"),
            ));
        }

        if generation.state != CacheGenerationState::Staging {
            return Err(Error::invalid_state(
                "cache entries may only be written to staging generations",
            ));
        }

        let is_delta = generation.source_generation.is_some();
        if !is_delta && !deleted_external_ids.is_empty() {
            return Err(Error::validation(
                "deletions require a cloned cache generation",
            ));
        }
        if is_delta {
            // Delta order matters when the same record changes more than once.
            let accepted: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM cache_ingest_chunk WHERE generation = $1")
                    .bind(generation_id)
                    .fetch_one(&mut *connection)
                    .await?;
            if accepted != i64::from(chunk_index) {
                return Err(Error::invalid_state(
                    "cache delta chunks must be applied in order from zero",
                ));
            }
        }

        let entry_count = i64::try_from(entries.len())
            .map_err(|_| Error::validation("cache ingest chunk is too large"))?;
        if !is_delta
            && generation.record_count.saturating_add(entry_count)
                > namespace.max_records_per_generation
        {
            return Err(Error::validation(
                "cache generation record quota would be exceeded",
            ));
        }

        if is_delta {
            replace_entries_conn(connection, generation_id, entries, &ids).await?;
        }

        let mut inserted_bytes = 0_i64;
        let append_entries = if is_delta { &[][..] } else { entries };
        for batch in append_entries.chunks(INGEST_INSERT_BATCH_SIZE) {
            let mut query = QueryBuilder::<Postgres>::new(
                "INSERT INTO cache_entry \
                 (generation, external_id, value, source_updated_at, source_checksum) ",
            );
            query.push_values(batch, |mut row, entry| {
                row.push_bind(generation_id)
                    .push_bind(&entry.external_id)
                    .push_bind(&entry.value)
                    .push_bind(entry.source_updated_at)
                    .push_bind(entry.source_checksum.as_deref());
            });
            query.push(" RETURNING size_bytes");
            let inserted = query.build_query_scalar().fetch_all(&mut *connection).await;
            let inserted: Vec<i64> = match inserted {
                Ok(rows) => rows,
                // The only unique constraint reachable by a cache_entry insert
                // is the (generation, external_id) index, so a 23505 here means
                // the chunk (or a prior chunk in this generation) repeats an
                // external identifier. Surface a typed, ID-free ingestion error.
                Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => {
                    return Err(Error::cache_duplicate_external_id());
                }
                Err(err) => return Err(err.into()),
            };
            inserted_bytes = inserted_bytes
                .checked_add(inserted.into_iter().sum::<i64>())
                .ok_or_else(|| Error::validation("cache generation byte size overflow"))?;
        }

        let (next_count, next_size) = if is_delta {
            generation_entry_usage(connection, generation_id).await?
        } else {
            (
                generation
                    .record_count
                    .checked_add(entry_count)
                    .ok_or_else(|| Error::validation("cache generation record count overflow"))?,
                generation
                    .size_bytes
                    .checked_add(inserted_bytes)
                    .ok_or_else(|| Error::validation("cache generation byte size overflow"))?,
            )
        };
        ensure_generation_quota(&namespace, next_count, next_size)?;
        let other_generation_bytes: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(size_bytes), 0)::BIGINT FROM cache_generation \
             WHERE namespace = $1 AND id <> $2",
        )
        .bind(namespace_id)
        .bind(generation_id)
        .fetch_one(&mut *connection)
        .await?;
        ensure_namespace_storage_quota(
            &namespace,
            other_generation_bytes.saturating_add(next_size),
        )?;
        ensure_physical_byte_admission(connection, &namespace, admission).await?;

        let chunk_query = format!(
            "INSERT INTO cache_ingest_chunk (generation, chunk_index, request_checksum, record_count, size_bytes) \
             VALUES ($1, $2, $3, $4, $5) RETURNING {CACHE_INGEST_CHUNK_SELECT_COLUMNS}"
        );
        let chunk = sqlx::query_as::<_, CacheIngestChunk>(&chunk_query)
            .bind(generation_id)
            .bind(chunk_index)
            .bind(request_checksum)
            .bind(if is_delta {
                next_count - generation.record_count
            } else {
                entry_count
            })
            .bind(if is_delta {
                next_size - generation.size_bytes
            } else {
                inserted_bytes
            })
            .fetch_one(&mut *connection)
            .await?;

        sqlx::query(
            "UPDATE cache_generation SET record_count = $2, size_bytes = $3 \
             WHERE id = $1 AND state = 'staging'",
        )
        .bind(generation_id)
        .bind(next_count)
        .bind(next_size)
        .execute(&mut *connection)
        .await?;

        Ok(InsertCacheChunkResult::Inserted(chunk))
    }

    pub async fn list_chunks(pool: &PgPool, generation_id: Id) -> Result<Vec<CacheIngestChunk>> {
        let query = format!(
            "SELECT {CACHE_INGEST_CHUNK_SELECT_COLUMNS} FROM cache_ingest_chunk \
             WHERE generation = $1 ORDER BY chunk_index"
        );
        sqlx::query_as::<_, CacheIngestChunk>(&query)
            .bind(generation_id)
            .fetch_all(pool)
            .await
            .map_err(Into::into)
    }
}

pub struct CacheEntryRepository;

/// Fresh owned transaction only; no caller locks can survive a failed attempt.
#[derive(Debug)]
pub enum CacheReclamationAdmission {
    Unavailable,
    Acquired(super::reclamation_cancellation::ReclamationTransaction),
    DeadlineExceeded,
}

impl CacheEntryRepository {
    /// Hold graph, cache admission and parent locks through recovery's pin handoff.
    /// The outer transaction has not locked source rows. Release graph before
    /// waiting for a cache operation that may still need shared graph admission.
    pub async fn protect_recovery_pin(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
    ) -> Result<()> {
        loop {
            let mut attempt = transaction.begin().await?;
            super::schema_type::SchemaTypeRepository::lock_selection(&mut attempt).await?;
            let cache_available: bool =
                sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1, $2)")
                    .bind(CACHE_ADMISSION_ADVISORY_LOCK_CLASS)
                    .bind(CACHE_ADMISSION_ADVISORY_LOCK_KEY)
                    .fetch_one(&mut *attempt)
                    .await?;
            if cache_available {
                Self::protect_transaction(&mut attempt, CacheTransactionMode::PinMutation).await?;
                return attempt.commit().await.map_err(Into::into);
            }
            attempt.rollback().await?;
            let mut preflight = transaction.begin().await?;
            lock_cache_admission(&mut preflight).await?;
            preflight.rollback().await?;
        }
    }

    /// Acquire graph, cache admission and parent protection without retaining
    /// graph while waiting for cache admission. The caller supplies one absolute
    /// deadline, including time already spent authorizing its request.
    pub async fn begin_reclamation_transaction(
        pool: &PgPool,
        cancellation: &std::sync::Arc<super::reclamation_cancellation::CancellationOwner>,
        deadline: tokio::time::Instant,
    ) -> Result<CacheReclamationAdmission> {
        use super::reclamation_cancellation::{BindingError, ReclamationTransaction};
        let acquisition = async {
            if tokio::time::Instant::now() >= deadline {
                return Ok(CacheReclamationAdmission::DeadlineExceeded);
            }
            // Reserve the separately bounded control slot BEFORE primary pool
            // acquisition, including both waits in the caller's absolute budget.
            let reservation = match cancellation.reserve(deadline).await {
                Ok(reservation) => reservation,
                Err(_) => return Ok(CacheReclamationAdmission::Unavailable),
            };
            let mut connection = pool.acquire().await?;
            connection.close_on_drop();
            // Snapshot the actual connection's driver capability synchronously,
            // before any new SQL/BEGIN or graph/cache/source wait.
            let guard = match reservation.bind(&connection) {
                Ok(guard) => guard,
                Err(BindingError::Unavailable) => {
                    return Ok(CacheReclamationAdmission::Unavailable)
                }
            };
            let transaction = sqlx::Transaction::begin(connection, None).await?;
            let mut transaction = ReclamationTransaction::new(transaction, guard);
            let admitted =
                Self::acquire_reclamation_gates(transaction.transaction_mut(), deadline, true)
                    .await;
            match admitted {
                Ok(true) => Ok(CacheReclamationAdmission::Acquired(transaction)),
                Ok(false) => {
                    if transaction.rollback().await.is_err() {
                        return Ok(CacheReclamationAdmission::Unavailable);
                    }
                    Ok(CacheReclamationAdmission::DeadlineExceeded)
                }
                Err(error) => {
                    if transaction.rollback().await.is_err() {
                        return Ok(CacheReclamationAdmission::Unavailable);
                    }
                    Err(error)
                }
            }
        };
        tokio::select! {
            biased;
            _ = cancellation.closed() => Ok(CacheReclamationAdmission::Unavailable),
            result = tokio::time::timeout_at(deadline, acquisition) => match result {
                Ok(Err(Error::Database(error)))
                    if tokio::time::Instant::now() >= deadline
                        && error.as_database_error().and_then(|error| error.code())
                            .is_some_and(|code| matches!(code.as_ref(), "55P03" | "57014")) =>
                {
                    Ok(CacheReclamationAdmission::DeadlineExceeded)
                }
                Ok(result) => result,
                // Dropping the armed guard wakes its registered monitor. It
                // owns the control slot through cancel transport completion.
                // Transport EOF does not acknowledge exact backend disposal.
                Err(_) => Ok(CacheReclamationAdmission::DeadlineExceeded),
            },
        }
    }

    // Cleanup defers its exclusive parent lock to its separately timed DDL phase.
    // Fresh pack-deletion entry also retains read protection before source locks.
    async fn acquire_reclamation_gates(
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        deadline: tokio::time::Instant,
        protect_parent: bool,
    ) -> Result<bool> {
        let original_timeouts: (String, String, i64, i64) = sqlx::query_as(
            "SELECT current_setting('lock_timeout'), current_setting('statement_timeout'), \
             (SELECT setting::BIGINT FROM pg_settings WHERE name='lock_timeout'), \
             (SELECT setting::BIGINT FROM pg_settings WHERE name='statement_timeout')",
        )
        .fetch_one(&mut **transaction)
        .await?;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Ok(false);
            }
            // Preflight BEFORE requesting exclusive graph: a queued graph writer
            // could otherwise block later readers through lock-queue fairness.
            // The cache lock is only a wake-up hint and must be rolled back.
            let mut preflight = transaction.begin().await?;
            let ready: Result<bool> = async {
                if !set_reclamation_acquisition_budget(
                    &mut preflight,
                    deadline,
                    (original_timeouts.2, original_timeouts.3),
                )
                .await?
                {
                    return Ok(false);
                }
                lock_cache_admission(&mut preflight).await?;
                Ok(true)
            }
            .await;
            preflight.rollback().await?;
            if !ready? {
                return Ok(false);
            }

            let mut attempt = transaction.begin().await?;
            let selected: Result<bool> = async {
                if !set_reclamation_acquisition_budget(
                    &mut attempt, deadline, (original_timeouts.2, original_timeouts.3),
                ).await? {
                    return Ok(false);
                }
                // Preserve the shared-to-exclusive upgrade rejection, not just
                // the raw graph advisory lock. No source/capture locks precede it.
                super::file_evidence_retention::FileEvidenceRetentionRepository::lock_reclamation(
                    &mut attempt,
                )
                .await?;
                let cache_available: bool = sqlx::query_scalar(
                    "SELECT pg_try_advisory_xact_lock($1, $2)",
                )
                .bind(CACHE_ADMISSION_ADVISORY_LOCK_CLASS)
                .bind(CACHE_ADMISSION_ADVISORY_LOCK_KEY)
                .fetch_one(&mut *attempt)
                .await?;
                if !cache_available {
                    return Ok(false);
                }
                if !set_reclamation_acquisition_budget(
                    &mut attempt, deadline, (original_timeouts.2, original_timeouts.3),
                ).await? {
                    return Ok(false);
                }
                if protect_parent {
                    // Cache acquisition here is reentrant and cannot wait. Parent
                    // protection still follows admission and precedes all source rows.
                    Self::protect_transaction(&mut attempt, CacheTransactionMode::PinMutation).await?;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok(false);
                }
                // Acquisition policy must not leak into later mutation/commit.
                sqlx::query("SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)")
                    .bind(&original_timeouts.0)
                    .bind(&original_timeouts.1)
                    .execute(&mut *attempt)
                    .await?;
                Ok(true)
            }
            .await;
            match selected {
                Ok(true) => {
                    attempt.commit().await?;
                    return Ok(tokio::time::Instant::now() < deadline);
                }
                Ok(false) => {
                    // Release graph BEFORE the next blocking cache preflight.
                    attempt.rollback().await?;
                }
                Err(error) => {
                    attempt.rollback().await?;
                    return Err(error);
                }
            }
        }
    }

    pub async fn protect_transaction(
        connection: &mut sqlx::PgConnection,
        mode: CacheTransactionMode,
    ) -> Result<()> {
        // Admission coordination is not a DDL lock wait. Let the winning
        // refresh commit before applying the short partition-lock deadlines,
        // so concurrent reuse/conflict callers can inspect its generation.
        if !matches!(mode, CacheTransactionMode::Read) {
            lock_cache_admission(connection).await?;
        }
        if matches!(mode, CacheTransactionMode::Attach) {
            let stored: Option<JsonValue> = sqlx::query_scalar(
                "SELECT cache_retention FROM runtime_retention_config WHERE id = TRUE",
            )
            .fetch_optional(&mut *connection)
            .await?;
            let config = stored
                .map(serde_json::from_value::<CacheRetentionConfig>)
                .transpose()?
                .unwrap_or_default();
            config
                .validate_storage_maintenance()
                .map_err(Error::validation)?;
            sqlx::query("SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)")
                .bind(format!("{}ms", config.ddl_lock_timeout_milliseconds))
                .bind(format!("{}ms", config.ddl_creation_statement_timeout_milliseconds))
                .execute(&mut *connection).await?;
        }
        let sql = match mode {
            CacheTransactionMode::Read | CacheTransactionMode::PinMutation => {
                "LOCK TABLE ONLY cache_entry IN ACCESS SHARE MODE"
            }
            CacheTransactionMode::Write => "LOCK TABLE ONLY cache_entry IN ACCESS SHARE MODE",
            CacheTransactionMode::Attach => {
                "LOCK TABLE ONLY cache_entry IN SHARE UPDATE EXCLUSIVE MODE"
            }
            CacheTransactionMode::Ingest => "LOCK TABLE ONLY cache_entry IN ROW EXCLUSIVE MODE",
        };
        sqlx::query(sql).execute(&mut *connection).await?;
        Ok(())
    }

    pub async fn find_active(
        pool: &PgPool,
        namespace_id: Id,
        external_id: &str,
    ) -> Result<Option<CacheEntry>> {
        validate_external_id(external_id)?;
        let query = format!(
            "SELECT {} FROM cache_entry e \
             JOIN cache_namespace n ON n.active_generation = e.generation \
             JOIN cache_generation g ON g.id = e.generation \
             WHERE n.id = $1 AND n.tombstoned_at IS NULL AND n.retired_at IS NULL AND g.state = 'active' \
             AND e.external_id = $2",
            qualified_columns("e", CACHE_ENTRY_SELECT_COLUMNS),
        );
        sqlx::query_as::<_, CacheEntry>(&query)
            .bind(namespace_id)
            .bind(external_id)
            .fetch_optional(pool)
            .await
            .map_err(Into::into)
    }

    /// Returns found records in the supplied ID order. Missing IDs are omitted
    /// so callers can identify them from their bounded request set.
    pub async fn find_active_many(
        pool: &PgPool,
        namespace_id: Id,
        external_ids: &[String],
    ) -> Result<Vec<CacheEntry>> {
        let external_ids = deduplicate_lookup_ids(external_ids)?;
        if external_ids.is_empty() {
            return Ok(Vec::new());
        }

        let mut tx = pool.begin().await?;
        Self::protect_transaction(&mut tx, CacheTransactionMode::Read).await?;
        let active_generation: Option<Id> = sqlx::query_scalar(
            "SELECT active_generation FROM cache_namespace \
             WHERE id = $1 AND tombstoned_at IS NULL AND retired_at IS NULL FOR SHARE",
        )
        .bind(namespace_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        let Some(active_generation) = active_generation else {
            tx.commit().await?;
            return Ok(Vec::new());
        };
        let response_bytes: i64 = sqlx::query_scalar(
            "WITH requested AS ( \
                 SELECT external_id, MIN(ordinal) AS ordinal \
                 FROM unnest($2::TEXT[]) WITH ORDINALITY AS input(external_id, ordinal) \
                 GROUP BY external_id \
             ) \
             SELECT COALESCE(SUM(octet_length(e.value::TEXT) \
                 + octet_length(e.external_id) \
                 + COALESCE(octet_length(e.source_checksum), 0) + 256), 0)::BIGINT \
             FROM requested \
             JOIN cache_entry e ON e.generation = $1 \
                AND e.external_id = requested.external_id",
        )
        .bind(active_generation)
        .bind(&external_ids)
        .fetch_one(&mut *tx)
        .await?;
        ensure_read_budget(
            response_bytes,
            MAX_MULTI_LOOKUP_BYTES,
            "cache multi-ID lookup",
        )?;

        let query = format!(
            "WITH requested AS ( \
                 SELECT external_id, MIN(ordinal) AS ordinal \
                 FROM unnest($2::TEXT[]) WITH ORDINALITY AS input(external_id, ordinal) \
                 GROUP BY external_id \
             ) \
             SELECT {} FROM requested \
             JOIN cache_entry e ON e.generation = $1 \
                AND e.external_id = requested.external_id \
             ORDER BY requested.ordinal",
            qualified_columns("e", CACHE_ENTRY_SELECT_COLUMNS),
        );
        let entries = sqlx::query_as::<_, CacheEntry>(&query)
            .bind(active_generation)
            .bind(&external_ids)
            .fetch_all(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(entries)
    }

    /// Finds one entry in a readable active or unexpired retired generation.
    /// The generation is share-locked through the lookup so cleanup or
    /// retirement cannot invalidate the snapshot between validation and read.
    pub async fn find_pinned(
        pool: &PgPool,
        namespace_id: Id,
        generation_id: Id,
        external_id: &str,
    ) -> Result<Option<CacheEntry>> {
        let mut tx = pool.begin().await?;
        let entry =
            Self::find_pinned_conn(&mut tx, namespace_id, generation_id, external_id).await?;
        tx.commit().await?;
        Ok(entry)
    }

    pub async fn find_pinned_conn(
        connection: &mut sqlx::PgConnection,
        namespace_id: Id,
        generation_id: Id,
        external_id: &str,
    ) -> Result<Option<CacheEntry>> {
        validate_external_id(external_id)?;
        load_readable_pinned_conn(connection, namespace_id, generation_id).await?;
        let query = format!(
            "SELECT {CACHE_ENTRY_SELECT_COLUMNS} FROM cache_entry \
             WHERE generation = $1 AND external_id = $2"
        );
        let entry = sqlx::query_as::<_, CacheEntry>(&query)
            .bind(generation_id)
            .bind(external_id)
            .fetch_optional(&mut *connection)
            .await?;
        Ok(entry)
    }

    /// Finds a bounded set of entries in one readable pinned generation,
    /// preserving the caller's requested order.
    pub async fn find_pinned_many(
        pool: &PgPool,
        namespace_id: Id,
        generation_id: Id,
        external_ids: &[String],
    ) -> Result<Vec<CacheEntry>> {
        let mut tx = pool.begin().await?;
        let entries =
            Self::find_pinned_many_conn(&mut tx, namespace_id, generation_id, external_ids).await?;
        tx.commit().await?;
        Ok(entries)
    }

    pub async fn find_pinned_many_conn(
        connection: &mut sqlx::PgConnection,
        namespace_id: Id,
        generation_id: Id,
        external_ids: &[String],
    ) -> Result<Vec<CacheEntry>> {
        let external_ids = deduplicate_lookup_ids(external_ids)?;
        if external_ids.is_empty() {
            return Ok(Vec::new());
        }

        load_readable_pinned_conn(connection, namespace_id, generation_id).await?;
        Self::find_generation_many_conn(connection, generation_id, &external_ids).await
    }

    async fn find_generation_many_conn(
        connection: &mut sqlx::PgConnection,
        generation_id: Id,
        external_ids: &[String],
    ) -> Result<Vec<CacheEntry>> {
        let response_bytes: i64 = sqlx::query_scalar(
            "WITH requested AS ( \
                 SELECT external_id, MIN(ordinal) AS ordinal \
                 FROM unnest($2::TEXT[]) WITH ORDINALITY AS input(external_id, ordinal) \
                 GROUP BY external_id \
             ) \
             SELECT COALESCE(SUM(octet_length(e.value::TEXT) \
                 + octet_length(e.external_id) \
                 + COALESCE(octet_length(e.source_checksum), 0) + 256), 0)::BIGINT \
             FROM requested \
             JOIN cache_entry e ON e.generation = $1 \
                AND e.external_id = requested.external_id",
        )
        .bind(generation_id)
        .bind(external_ids)
        .fetch_one(&mut *connection)
        .await?;
        ensure_read_budget(
            response_bytes,
            MAX_MULTI_LOOKUP_BYTES,
            "cache multi-ID lookup",
        )?;
        let query = format!(
            "WITH requested AS ( \
                 SELECT external_id, MIN(ordinal) AS ordinal \
                 FROM unnest($2::TEXT[]) WITH ORDINALITY AS input(external_id, ordinal) \
                 GROUP BY external_id \
             ) \
             SELECT {} FROM requested \
             JOIN cache_entry e ON e.generation = $1 \
                AND e.external_id = requested.external_id \
             ORDER BY requested.ordinal",
            qualified_columns("e", CACHE_ENTRY_SELECT_COLUMNS),
        );
        let entries = sqlx::query_as::<_, CacheEntry>(&query)
            .bind(generation_id)
            .bind(external_ids)
            .fetch_all(&mut *connection)
            .await?;
        Ok(entries)
    }

    /// Keyset scan of a generation-pinned snapshot. `after_external_id` is
    /// compared using the same C collation as the unique entry index.
    ///
    /// The readability check and the scan run in one transaction with the
    /// generation row share-locked, so the snapshot cannot be retired,
    /// expired, or removed between the two statements. A generation that is
    /// expired, removed, tombstoned, or in another namespace yields a distinct
    /// [`Error::CacheSnapshotExpired`]; an empty `Vec` is returned only for a
    /// genuine end-of-generation page.
    pub async fn scan_pinned(
        pool: &PgPool,
        namespace_id: Id,
        generation_id: Id,
        after_external_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<CacheEntry>> {
        Self::scan_pinned_with_generation(
            pool,
            namespace_id,
            generation_id,
            after_external_id,
            limit,
        )
        .await
        .map(|(_, entries)| entries)
    }

    /// Returns generation metadata from the same share-locked transaction as
    /// the page rows so cursor expiration/count metadata cannot race cleanup.
    pub async fn scan_pinned_with_generation(
        pool: &PgPool,
        namespace_id: Id,
        generation_id: Id,
        after_external_id: Option<&str>,
        limit: i64,
    ) -> Result<(CacheGeneration, Vec<CacheEntry>)> {
        let limit = bounded_limit(limit, MAX_SCAN_PAGE_SIZE, "cache scan")?;
        if let Some(external_id) = after_external_id {
            validate_external_id(external_id)?;
        }

        let page =
            Self::scan_pinned_page(pool, namespace_id, generation_id, after_external_id, limit)
                .await?;
        Ok((page.generation, page.entries))
    }

    /// Byte-bounded keyset page with an explicit continuation signal.
    pub async fn scan_pinned_page(
        pool: &PgPool,
        namespace_id: Id,
        generation_id: Id,
        after_external_id: Option<&str>,
        limit: i64,
    ) -> Result<CacheEntryPage> {
        Self::scan_pinned_page_with_budget(
            pool,
            namespace_id,
            generation_id,
            after_external_id,
            limit,
            MAX_SCAN_MATERIALIZATION_BYTES,
        )
        .await
    }

    /// Byte-bounded keyset page using a caller-selected response budget that
    /// cannot exceed the repository materialization ceiling.
    pub async fn scan_pinned_page_with_budget(
        pool: &PgPool,
        namespace_id: Id,
        generation_id: Id,
        after_external_id: Option<&str>,
        limit: i64,
        max_materialization_bytes: i64,
    ) -> Result<CacheEntryPage> {
        let limit = bounded_limit(limit, MAX_SCAN_PAGE_SIZE, "cache scan")?;
        let max_materialization_bytes = bounded_limit(
            max_materialization_bytes,
            MAX_SCAN_MATERIALIZATION_BYTES,
            "cache scan byte budget",
        )?;
        if let Some(external_id) = after_external_id {
            validate_external_id(external_id)?;
        }

        let mut tx = pool.begin().await?;
        let generation = load_readable_pinned(&mut tx, namespace_id, generation_id).await?;
        let query = format!(
            "WITH candidates AS MATERIALIZED ( \
                 SELECT id, external_id, \
                        (octet_length(value::TEXT) + octet_length(external_id) \
                         + COALESCE(octet_length(source_checksum), 0) + 256)::BIGINT \
                            AS response_bytes \
                 FROM cache_entry \
                 WHERE generation = $1 \
                   AND ($2::TEXT IS NULL \
                        OR external_id COLLATE \"C\" > $2::TEXT COLLATE \"C\") \
                 ORDER BY external_id COLLATE \"C\" ASC LIMIT $3 \
             ), bounded AS ( \
                 SELECT id, external_id, \
                        SUM(response_bytes) OVER ( \
                            ORDER BY external_id COLLATE \"C\", id) AS running_bytes, \
                        ROW_NUMBER() OVER ( \
                            ORDER BY external_id COLLATE \"C\", id) AS row_number \
                 FROM candidates \
             ) \
             SELECT {} FROM bounded b \
              JOIN cache_entry e ON e.generation = $1 AND e.id = b.id \
             WHERE b.running_bytes <= $4 OR b.row_number = 1 \
             ORDER BY b.external_id COLLATE \"C\", b.id",
            qualified_columns("e", CACHE_ENTRY_SELECT_COLUMNS),
        );
        let entries = sqlx::query_as::<_, CacheEntry>(&query)
            .bind(generation_id)
            .bind(after_external_id)
            .bind(limit)
            .bind(max_materialization_bytes)
            .fetch_all(&mut *tx)
            .await?;
        let has_more = if let Some(last) = entries.last() {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS( \
                    SELECT 1 FROM cache_entry \
                    WHERE generation = $1 \
                      AND external_id COLLATE \"C\" > $2::TEXT COLLATE \"C\")",
            )
            .bind(generation_id)
            .bind(&last.external_id)
            .fetch_one(&mut *tx)
            .await?
        } else {
            false
        };
        tx.commit().await?;
        Ok(CacheEntryPage {
            generation,
            entries,
            has_more,
        })
    }

    /// Transaction-scoped variant used by orchestration code that must persist
    /// its durable cursor atomically with the materialized page.
    pub async fn scan_pinned_page_with_conn(
        conn: &mut sqlx::PgConnection,
        namespace_id: Id,
        generation_id: Id,
        after_external_id: Option<&str>,
        limit: i64,
    ) -> Result<CacheEntryPage> {
        Self::scan_pinned_page_with_budget_conn(
            conn,
            namespace_id,
            generation_id,
            after_external_id,
            limit,
            MAX_SCAN_MATERIALIZATION_BYTES,
        )
        .await
    }

    /// Transaction-scoped scan with a caller-selected remaining materialization budget.
    pub async fn scan_pinned_page_with_budget_conn(
        conn: &mut sqlx::PgConnection,
        namespace_id: Id,
        generation_id: Id,
        after_external_id: Option<&str>,
        limit: i64,
        max_materialization_bytes: i64,
    ) -> Result<CacheEntryPage> {
        let limit = bounded_limit(limit, MAX_SCAN_PAGE_SIZE, "cache scan")?;
        let max_materialization_bytes = bounded_limit(
            max_materialization_bytes,
            MAX_SCAN_MATERIALIZATION_BYTES,
            "cache scan byte budget",
        )?;
        if let Some(external_id) = after_external_id {
            validate_external_id(external_id)?;
        }

        let namespace = CacheNamespaceRepository::find_by_id(&mut *conn, namespace_id)
            .await?
            .ok_or_else(|| {
                Error::cache_snapshot_expired("cache namespace is no longer readable")
            })?;
        require_snapshot(&namespace)?;
        let generation = load_readable_pinned_conn(conn, namespace_id, generation_id).await?;
        let query = format!(
            "WITH candidates AS MATERIALIZED ( \
                 SELECT id, external_id, \
                        (octet_length(value::TEXT) + octet_length(external_id) \
                         + COALESCE(octet_length(source_checksum), 0) + 256)::BIGINT \
                            AS response_bytes \
                 FROM cache_entry \
                 WHERE generation = $1 \
                   AND ($2::TEXT IS NULL OR external_id COLLATE \"C\" > $2::TEXT COLLATE \"C\") \
                 ORDER BY external_id COLLATE \"C\" ASC LIMIT $3 \
             ), bounded AS ( \
                 SELECT id, external_id, \
                        SUM(response_bytes) OVER (ORDER BY external_id COLLATE \"C\", id) AS running_bytes, \
                        ROW_NUMBER() OVER (ORDER BY external_id COLLATE \"C\", id) AS row_number \
                 FROM candidates \
             ) \
             SELECT {} FROM bounded b \
              JOIN cache_entry e ON e.generation = $1 AND e.id = b.id \
             WHERE b.running_bytes <= $4 OR b.row_number = 1 \
             ORDER BY b.external_id COLLATE \"C\", b.id",
            qualified_columns("e", CACHE_ENTRY_SELECT_COLUMNS),
        );
        let entries = sqlx::query_as::<_, CacheEntry>(&query)
            .bind(generation_id)
            .bind(after_external_id)
            .bind(limit)
            .bind(max_materialization_bytes)
            .fetch_all(&mut *conn)
            .await?;
        let has_more = if let Some(last) = entries.last() {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM cache_entry \
                 WHERE generation = $1 AND external_id COLLATE \"C\" > $2 COLLATE \"C\")",
            )
            .bind(generation_id)
            .bind(&last.external_id)
            .fetch_one(&mut *conn)
            .await?
        } else {
            false
        };

        Ok(CacheEntryPage {
            generation,
            entries,
            has_more,
        })
    }
}

async fn load_readable_pinned(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    namespace_id: Id,
    generation_id: Id,
) -> Result<CacheGeneration> {
    load_readable_pinned_conn(tx, namespace_id, generation_id).await
}

async fn load_readable_pinned_conn(
    conn: &mut sqlx::PgConnection,
    namespace_id: Id,
    generation_id: Id,
) -> Result<CacheGeneration> {
    CacheEntryRepository::protect_transaction(conn, CacheTransactionMode::Read).await?;
    let namespace = CacheNamespaceRepository::find_by_id(&mut *conn, namespace_id)
        .await?
        .ok_or_else(|| Error::cache_snapshot_expired("cache namespace is no longer readable"))?;
    require_snapshot(&namespace)?;
    let query = format!(
        "SELECT {} FROM cache_generation g \
         JOIN cache_namespace n ON n.id = g.namespace \
         WHERE n.id = $1 AND g.id = $2 AND n.tombstoned_at IS NULL \
           AND (g.state = 'active' \
                OR (g.state = 'retired' AND (g.readable_until > NOW() \
                     OR EXISTS (SELECT 1 FROM workflow_cache_iteration i \
                                JOIN workflow_execution w ON w.id = i.workflow_execution \
                                WHERE i.generation = g.id AND i.state = 'scanning' \
                                   AND w.status NOT IN ('completed', 'failed', 'cancelled', 'timeout', 'abandoned'))))) \
         FOR SHARE OF g",
        qualified_columns("g", CACHE_GENERATION_SELECT_COLUMNS),
    );
    sqlx::query_as::<_, CacheGeneration>(&query)
        .bind(namespace_id)
        .bind(generation_id)
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| {
            Error::cache_snapshot_expired(format!(
                "pinned cache generation {generation_id} is no longer readable in namespace {namespace_id}"
            ))
        })
}

async fn insert_namespace<'e, E>(
    executor: E,
    input: &CreateCacheNamespaceInput,
    definition_ref: Option<&str>,
    managing_pack: Option<Id>,
    managing_pack_ref: Option<&str>,
) -> Result<CacheNamespace>
where
    E: Executor<'e, Database = Postgres> + 'e,
{
    let query = format!(
        "INSERT INTO cache_namespace \
         (owner_type, owner_identity, owner_pack, owner_pack_ref, owner_action, owner_action_ref, \
          owner_sensor, owner_sensor_ref, definition_ref, managing_pack, managing_pack_ref, \
          namespace, freshness_target_seconds, max_records_per_generation, max_generation_bytes, \
           max_retained_bytes, max_retained_generations, max_staging_generations, refresh_concurrency, mode) \
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20) \
         RETURNING {CACHE_NAMESPACE_SELECT_COLUMNS}"
    );
    sqlx::query_as::<_, CacheNamespace>(&query)
        .bind(input.owner.owner_type)
        .bind(input.owner.owner_identity)
        .bind(input.owner.owner_pack)
        .bind(input.owner.owner_pack_ref.as_deref())
        .bind(input.owner.owner_action)
        .bind(input.owner.owner_action_ref.as_deref())
        .bind(input.owner.owner_sensor)
        .bind(input.owner.owner_sensor_ref.as_deref())
        .bind(definition_ref)
        .bind(managing_pack)
        .bind(managing_pack_ref)
        .bind(&input.namespace)
        .bind(input.policy.freshness_target_seconds)
        .bind(input.policy.max_records_per_generation)
        .bind(input.policy.max_generation_bytes)
        .bind(input.policy.max_retained_bytes)
        .bind(input.policy.max_retained_generations)
        .bind(input.policy.max_staging_generations)
        .bind(input.policy.refresh_concurrency)
        .bind(input.mode)
        .fetch_one(executor)
        .await
        .map_err(Into::into)
}

async fn tombstone_namespace_in_transaction(
    connection: &mut sqlx::PgConnection,
    namespace_id: Id,
    reason: &str,
) -> Result<bool> {
    validate_tombstone_reason(reason)?;
    let namespace = lock_namespace(connection, namespace_id).await?;
    let Some(namespace) = namespace else {
        return Ok(false);
    };
    if namespace.tombstoned_at.is_some() {
        return Ok(true);
    }

    sqlx::query(
        "UPDATE cache_namespace SET tombstoned_at = NOW(), active_generation = NULL, \
         tombstone_reason = $2 WHERE id = $1",
    )
    .bind(namespace_id)
    .bind(reason)
    .execute(&mut *connection)
    .await?;

    sqlx::query(
        "UPDATE cache_generation SET state = 'failed', failed = NOW(), failure_reason = $2 \
         WHERE namespace = $1 AND state IN ('staging', 'ready')",
    )
    .bind(namespace_id)
    .bind(reason)
    .execute(&mut *connection)
    .await?;

    if let Some(active_generation) = namespace.active_generation {
        sqlx::query(
            "UPDATE cache_generation SET state = 'retired', retired = NOW(), \
             readable_until = NOW() WHERE id = $1 AND state = 'active'",
        )
        .bind(active_generation)
        .execute(&mut *connection)
        .await?;
    }

    Ok(true)
}

fn validate_managed_definition(definition: &ManagedCacheNamespaceDefinition) -> Result<()> {
    validate_required_text(
        &definition.definition_ref,
        MAX_CACHE_TEXT_BYTES,
        "managed cache definition ref",
    )?;
    if matches!(
        definition.owner.owner_type,
        OwnerType::System | OwnerType::Identity
    ) {
        return Err(Error::validation(
            "pack cache definitions support only pack, action, or sensor owners",
        ));
    }
    validate_namespace_name(&definition.namespace)?;
    definition.policy.validate()?;
    definition.owner.canonical_owner()?;
    Ok(())
}

fn validate_tombstone_reason(reason: &str) -> Result<()> {
    validate_required_text(
        reason,
        MAX_CACHE_REASON_BYTES,
        "cache namespace tombstone reason",
    )
}

fn namespace_policy(namespace: &CacheNamespace) -> CacheNamespacePolicy {
    CacheNamespacePolicy {
        freshness_target_seconds: namespace.freshness_target_seconds,
        max_records_per_generation: namespace.max_records_per_generation,
        max_generation_bytes: namespace.max_generation_bytes,
        max_retained_bytes: namespace.max_retained_bytes,
        max_retained_generations: namespace.max_retained_generations,
        max_staging_generations: namespace.max_staging_generations,
        refresh_concurrency: namespace.refresh_concurrency,
    }
}

fn require_snapshot(namespace: &CacheNamespace) -> Result<()> {
    if namespace.mode != CacheMode::Snapshot {
        return Err(Error::CacheModeMismatch(
            "live caches do not support snapshots, scans, or iteration".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_namespace_name(namespace: &str) -> Result<()> {
    let mut chars = namespace.chars();
    let Some(first) = chars.next() else {
        return Err(Error::validation("cache namespace cannot be empty"));
    };
    if namespace.len() > 128
        || !first.is_ascii_lowercase() && !first.is_ascii_digit()
        || !namespace.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-')
        })
    {
        return Err(Error::validation(
            "cache namespace must be lowercase ASCII [a-z0-9][a-z0-9._-]{0,127}",
        ));
    }
    Ok(())
}

fn validate_external_id(external_id: &str) -> Result<()> {
    if external_id.is_empty() || external_id.len() > 1024 {
        return Err(Error::validation(
            "cache external_id must be nonempty and no more than 1024 bytes",
        ));
    }
    Ok(())
}

fn validate_mutation_input<'a>(
    chunk_index: i32,
    checksum: &str,
    entries: &'a [CacheEntryInput],
    deleted: &'a [String],
) -> Result<Vec<&'a str>> {
    let mut bytes = validate_chunk_input(chunk_index, checksum, entries)?;
    if entries.len().saturating_add(deleted.len()) > MAX_INGEST_CHUNK_RECORDS {
        return Err(Error::validation("cache mutation record limit exceeded"));
    }
    let mut ids = HashSet::new();
    for entry in entries {
        if !ids.insert(entry.external_id.as_str()) {
            return Err(Error::cache_duplicate_external_id());
        }
    }
    for id in deleted {
        validate_external_id(id)?;
        if !ids.insert(id.as_str()) {
            return Err(Error::cache_duplicate_external_id());
        }
        bytes = bytes
            .checked_add(id.len())
            .ok_or_else(|| Error::validation("cache mutation is too large"))?;
    }
    if bytes > MAX_INGEST_CHUNK_BYTES {
        return Err(Error::validation("cache mutation byte limit exceeded"));
    }
    Ok(ids.into_iter().collect())
}

async fn replace_entries_conn(
    conn: &mut sqlx::PgConnection,
    generation: Id,
    entries: &[CacheEntryInput],
    affected_ids: &[&str],
) -> Result<()> {
    sqlx::query("DELETE FROM cache_entry WHERE generation = $1 AND external_id = ANY($2)")
        .bind(generation)
        .bind(affected_ids)
        .execute(&mut *conn)
        .await?;
    for batch in entries.chunks(INGEST_INSERT_BATCH_SIZE) {
        let mut query = QueryBuilder::<Postgres>::new(
            "INSERT INTO cache_entry (generation, external_id, value, source_updated_at, source_checksum) ",
        );
        query.push_values(batch, |mut row, entry| {
            row.push_bind(generation)
                .push_bind(&entry.external_id)
                .push_bind(&entry.value)
                .push_bind(entry.source_updated_at)
                .push_bind(entry.source_checksum.as_deref());
        });
        query.build().execute(&mut *conn).await?;
    }
    Ok(())
}

fn deduplicate_lookup_ids(external_ids: &[String]) -> Result<Vec<String>> {
    let mut seen = HashSet::with_capacity(external_ids.len().min(MAX_MULTI_LOOKUP_IDS));
    let mut deduplicated = Vec::with_capacity(external_ids.len().min(MAX_MULTI_LOOKUP_IDS));
    for external_id in external_ids {
        validate_external_id(external_id)?;
        if seen.insert(external_id.as_str()) {
            if deduplicated.len() == MAX_MULTI_LOOKUP_IDS {
                return Err(Error::validation(
                    "cache multi-ID lookup exceeds its maximum unique ID count",
                ));
            }
            deduplicated.push(external_id.clone());
        }
    }
    Ok(deduplicated)
}

fn validate_generation_input(input: &CreateCacheGenerationInput) -> Result<()> {
    if input.created_by_execution.is_some_and(|id| id <= 0) {
        return Err(Error::validation(
            "cache generation producer execution ID must be positive",
        ));
    }
    if !(0..=MAX_INGEST_CHUNKS_PER_GENERATION).contains(&input.expected_chunk_count) {
        return Err(Error::validation(format!(
            "cache generation expected_chunk_count must be between 0 and {MAX_INGEST_CHUNKS_PER_GENERATION}"
        )));
    }
    if input.client_refresh_id.trim().is_empty()
        || input.expected_count.is_some_and(|value| value < 0)
        || input.expected_bytes.is_some_and(|value| value < 0)
    {
        return Err(Error::validation(
            "cache generation client refresh and expected values are invalid",
        ));
    }
    validate_required_text(
        &input.client_refresh_id,
        MAX_CACHE_TEXT_BYTES,
        "cache generation client_refresh_id",
    )?;
    validate_optional_text(
        input.source_revision.as_deref(),
        MAX_CACHE_TEXT_BYTES,
        "cache generation source_revision",
    )?;
    if input.checksum_algorithm.is_some() || input.checksum.is_some() {
        return Err(Error::validation(
            "whole-generation checksums are unsupported until canonical encoding is defined",
        ));
    }
    Ok(())
}

fn generation_matches_input(
    existing: &CacheGeneration,
    input: &CreateCacheGenerationInput,
) -> bool {
    existing.expected_active_generation == input.expected_active_generation
        && existing.expected_chunk_count == input.expected_chunk_count
        && existing.expected_count == input.expected_count
        && existing.expected_bytes == input.expected_bytes
        && existing.checksum_algorithm == input.checksum_algorithm
        && existing.checksum == input.checksum
        && existing.source_revision == input.source_revision
}

fn validate_chunk_input(
    chunk_index: i32,
    request_checksum: &str,
    entries: &[CacheEntryInput],
) -> Result<usize> {
    if !(0..MAX_INGEST_CHUNKS_PER_GENERATION).contains(&chunk_index) {
        return Err(Error::validation(
            "cache ingest chunk_index must be between 0 and 9999",
        ));
    }
    validate_required_text(
        request_checksum,
        MAX_CACHE_TEXT_BYTES,
        "cache ingest request checksum",
    )?;
    if entries.len() > MAX_INGEST_CHUNK_RECORDS {
        return Err(Error::validation(
            "cache ingest chunk record limit exceeded",
        ));
    }

    let mut encoded_bytes = 0_usize;
    for entry in entries {
        validate_external_id(&entry.external_id)?;
        validate_optional_text(
            entry.source_checksum.as_deref(),
            MAX_CACHE_TEXT_BYTES,
            "cache entry source_checksum",
        )?;
        let value = serde_json::to_vec(&entry.value)
            .map_err(|_| Error::validation("cache entry value is not serializable"))?;
        if value.len() > MAX_CACHE_ENTRY_VALUE_BYTES {
            return Err(Error::validation("cache entry value byte limit exceeded"));
        }
        encoded_bytes = encoded_bytes
            .checked_add(entry.external_id.len())
            .and_then(|size| size.checked_add(value.len()))
            .and_then(|size| {
                size.checked_add(
                    entry
                        .source_checksum
                        .as_ref()
                        .map_or(0, |checksum| checksum.len()),
                )
            })
            .ok_or_else(|| Error::validation("cache ingest chunk is too large"))?;
        if encoded_bytes > MAX_INGEST_CHUNK_BYTES {
            return Err(Error::validation("cache ingest chunk byte limit exceeded"));
        }
    }
    Ok(encoded_bytes)
}

fn ensure_namespace_writable(namespace: &CacheNamespace) -> Result<()> {
    if namespace.tombstoned_at.is_some() {
        return Err(Error::invalid_state("cache namespace is tombstoned"));
    }
    Ok(())
}

fn ensure_generation_quota(
    namespace: &CacheNamespace,
    record_count: i64,
    size_bytes: i64,
) -> Result<()> {
    if record_count > namespace.max_records_per_generation {
        return Err(Error::validation(
            "cache generation record quota would be exceeded",
        ));
    }
    if size_bytes > namespace.max_generation_bytes {
        return Err(Error::validation(
            "cache generation byte quota would be exceeded",
        ));
    }
    Ok(())
}

fn ensure_namespace_storage_quota(
    namespace: &CacheNamespace,
    aggregate_size_bytes: i64,
) -> Result<()> {
    if aggregate_size_bytes > namespace.max_retained_bytes {
        return Err(Error::validation(
            "cache namespace aggregate byte quota would be exceeded",
        ));
    }
    Ok(())
}

async fn set_reclamation_acquisition_budget(
    connection: &mut sqlx::PgConnection,
    deadline: tokio::time::Instant,
    original_limits_ms: (i64, i64),
) -> Result<bool> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Ok(false);
    }
    // Round UP: zero disables PostgreSQL timeouts. The client absolute deadline
    // remains the bound even for a final fraction of a millisecond. PostgreSQL
    // accepts at most i32::MAX milliseconds for each of these settings.
    let milliseconds =
        remaining.as_millis() + u128::from(!remaining.subsec_nanos().is_multiple_of(1_000_000));
    let milliseconds = milliseconds.min(i32::MAX as u128);
    // Respect tighter operator session limits. Zero means unlimited, not zero
    // acquisition budget. Preserve each original per-statement/per-lock limit;
    // the caller's monotonic deadline independently bounds the whole loop.
    let bounded = |original: i64| {
        if original > 0 {
            milliseconds.min(original as u128)
        } else {
            milliseconds
        }
    };
    sqlx::query(
        "SELECT set_config('lock_timeout', $1, true), set_config('statement_timeout', $2, true)",
    )
    .bind(format!("{}ms", bounded(original_limits_ms.0)))
    .bind(format!("{}ms", bounded(original_limits_ms.1)))
    .execute(connection)
    .await?;
    Ok(true)
}

async fn lock_cache_admission(connection: &mut sqlx::PgConnection) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(CACHE_ADMISSION_ADVISORY_LOCK_CLASS)
        .bind(CACHE_ADMISSION_ADVISORY_LOCK_KEY)
        .execute(&mut *connection)
        .await?;
    Ok(())
}

async fn ensure_namespace_admission(
    connection: &mut sqlx::PgConnection,
    owner_type: OwnerType,
    owner: &str,
    policy: &CacheAdmissionConfig,
) -> Result<()> {
    let (global_count, owner_count): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE owner_type = $1 AND owner = $2) \
         FROM cache_namespace WHERE tombstoned_at IS NULL AND retired_at IS NULL",
    )
    .bind(owner_type)
    .bind(owner)
    .fetch_one(&mut *connection)
    .await?;
    if global_count >= policy.max_live_namespaces {
        return Err(Error::cache_quota_exceeded(
            "cache_global_namespace_limit_exceeded",
            "deployment live cache namespace limit exceeded",
        ));
    }
    if owner_count >= policy.max_live_namespaces_per_owner {
        return Err(Error::cache_quota_exceeded(
            "cache_owner_namespace_limit_exceeded",
            "cache owner live namespace limit exceeded",
        ));
    }
    Ok(())
}

async fn ensure_generation_admission(
    connection: &mut sqlx::PgConnection,
    namespace: &CacheNamespace,
    expected_bytes: Option<i64>,
    policy: &CacheAdmissionConfig,
) -> Result<()> {
    let unpublished: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM cache_generation g \
         JOIN cache_namespace n ON n.id = g.namespace \
         WHERE n.owner_type = $1 AND n.owner = $2 AND g.state IN ('staging', 'ready')",
    )
    .bind(namespace.owner_type)
    .bind(&namespace.owner)
    .fetch_one(&mut *connection)
    .await?;
    if unpublished >= policy.max_unpublished_generations_per_owner {
        return Err(Error::cache_quota_exceeded(
            "cache_owner_unpublished_generations_limit_exceeded",
            "cache owner unpublished generation limit exceeded",
        ));
    }
    ensure_physical_byte_admission_with_additional(
        connection,
        namespace,
        expected_bytes.unwrap_or(0),
        policy,
    )
    .await
}

async fn ensure_physical_byte_admission(
    connection: &mut sqlx::PgConnection,
    namespace: &CacheNamespace,
    policy: &CacheAdmissionConfig,
) -> Result<()> {
    ensure_physical_byte_admission_with_additional(connection, namespace, 0, policy).await
}

async fn ensure_physical_byte_admission_with_additional(
    connection: &mut sqlx::PgConnection,
    namespace: &CacheNamespace,
    additional_bytes: i64,
    policy: &CacheAdmissionConfig,
) -> Result<()> {
    let (global_bytes, owner_bytes): (i64, i64) = sqlx::query_as(
        "SELECT deployment.physical_bytes, COALESCE(owner.physical_bytes, 0) \
         FROM cache_deployment_physical_byte_usage deployment \
         LEFT JOIN cache_owner_physical_byte_usage owner \
           ON owner.owner_type = $1 AND owner.owner = $2 \
         WHERE deployment.id = 1",
    )
    .bind(namespace.owner_type)
    .bind(&namespace.owner)
    .fetch_one(&mut *connection)
    .await?;
    let projected_global = global_bytes.checked_add(additional_bytes).ok_or_else(|| {
        Error::cache_quota_exceeded(
            "cache_global_physical_bytes_limit_exceeded",
            "deployment physical cache byte limit exceeded",
        )
    })?;
    if projected_global > policy.max_physical_bytes {
        return Err(Error::cache_quota_exceeded(
            "cache_global_physical_bytes_limit_exceeded",
            "deployment physical cache byte limit exceeded",
        ));
    }
    let projected_owner = owner_bytes.checked_add(additional_bytes).ok_or_else(|| {
        Error::cache_quota_exceeded(
            "cache_owner_physical_bytes_limit_exceeded",
            "cache owner physical byte limit exceeded",
        )
    })?;
    if projected_owner > policy.max_physical_bytes_per_owner {
        return Err(Error::cache_quota_exceeded(
            "cache_owner_physical_bytes_limit_exceeded",
            "cache owner physical byte limit exceeded",
        ));
    }
    Ok(())
}

fn ensure_read_budget(bytes: i64, maximum: i64, operation: &str) -> Result<()> {
    if bytes > maximum {
        return Err(Error::validation(format!(
            "{operation} response byte limit exceeded"
        )));
    }
    Ok(())
}

fn validate_required_text(value: &str, maximum: usize, field: &str) -> Result<()> {
    if value.trim().is_empty() || value.len() > maximum {
        return Err(Error::validation(format!(
            "{field} must be nonempty and no more than {maximum} bytes"
        )));
    }
    Ok(())
}

fn validate_optional_text(value: Option<&str>, maximum: usize, field: &str) -> Result<()> {
    if value.is_some_and(|value| value.len() > maximum) {
        return Err(Error::validation(format!(
            "{field} must be no more than {maximum} bytes"
        )));
    }
    Ok(())
}

fn push_cache_namespace_visibility_clause(
    query: &mut QueryBuilder<'_, Postgres>,
    visibility: &CacheNamespaceReadVisibility,
) {
    if visibility.grants.is_empty() {
        query.push("FALSE");
        return;
    }

    query.push("(");
    for (index, grant) in visibility.grants.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        push_cache_namespace_grant_clause(query, visibility.identity_id, grant);
    }
    query.push(")");
    match &visibility.owner_filter {
        None => {}
        Some(CacheNamespaceOwnerFilter::System) => {
            query.push(" AND n.owner_type = 'system'");
        }
        Some(CacheNamespaceOwnerFilter::Identity(identity)) => {
            query
                .push(" AND n.owner_type = 'identity' AND n.owner_identity = ")
                .push_bind(*identity);
        }
        Some(CacheNamespaceOwnerFilter::Pack(reference)) => {
            query
                .push(" AND n.owner_type = 'pack' AND n.owner_pack_ref = ")
                .push_bind(reference.clone());
        }
        Some(CacheNamespaceOwnerFilter::Action(reference)) => {
            query
                .push(" AND n.owner_type = 'action' AND n.owner_action_ref = ")
                .push_bind(reference.clone());
        }
        Some(CacheNamespaceOwnerFilter::Sensor(reference)) => {
            query
                .push(" AND n.owner_type = 'sensor' AND n.owner_sensor_ref = ")
                .push_bind(reference.clone());
        }
    }
}

fn push_cache_namespace_grant_clause(
    query: &mut QueryBuilder<'_, Postgres>,
    identity_id: Id,
    grant: &CacheNamespaceGrantFilter,
) {
    let runtime_pack = format!("(CASE WHEN n.management_origin <> 'pack' OR n.managing_pack IS NOT DISTINCT FROM {CACHE_DATA_PACK_ID_SQL} THEN {CACHE_DATA_PACK_ID_SQL} ELSE NULL END)");
    query.push("(");
    let mut first = true;

    macro_rules! and_sep {
        () => {
            if first {
                first = false;
            } else {
                query.push(" AND ");
            }
        };
    }

    match grant.ownership {
        CacheOwnershipScope::Any => {}
        CacheOwnershipScope::ManagedPack(pack) => {
            and_sep!();
            query
                .push(CACHE_DATA_PACK_ID_SQL)
                .push(" = ")
                .push_bind(pack)
                .push(" AND (n.management_origin <> 'pack' OR n.managing_pack = ")
                .push_bind(pack)
                .push(")");
        }
        CacheOwnershipScope::Pack(pack) => {
            and_sep!();
            query
                .push("(n.owner_type = 'pack' AND n.owner_pack = ")
                .push_bind(pack)
                .push(")");
        }
        CacheOwnershipScope::Action(action) => {
            and_sep!();
            query
                .push("(n.owner_type = 'action' AND n.owner_action = ")
                .push_bind(action)
                .push(")");
        }
    }
    if let Some(ids) = &grant.ids {
        and_sep!();
        query.push("n.id = ANY(").push_bind(ids.clone()).push(")");
    }
    if let Some(owners) = &grant.pinned_owners {
        and_sep!();
        super::runtime_target_binding::push_owner_clause(query, "n", &runtime_pack, owners);
    }
    if let Some(targets) = &grant.pinned_targets {
        and_sep!();
        super::runtime_target_binding::push_target_clause(query, "n", &runtime_pack, targets);
    }
    if let Some(packs) = &grant.pinned_packs {
        and_sep!();
        query
            .push(&runtime_pack)
            .push(" = ANY(")
            .push_bind(packs.clone())
            .push(")");
    }
    if let Some(refs) = &grant.pack_refs {
        and_sep!();
        query.push("EXISTS (SELECT 1 FROM pack scoped_pack WHERE scoped_pack.id = ").push(CACHE_DATA_PACK_ID_SQL)
            .push(" AND (n.management_origin <> 'pack' OR n.managing_pack = scoped_pack.id) AND scoped_pack.ref = ANY(")
            .push_bind(refs.clone()).push("))");
    }

    if let Some(owner) = grant.owner {
        and_sep!();
        match owner {
            OwnerConstraint::SelfOnly => {
                query.push("n.owner_identity = ");
                query.push_bind(identity_id);
            }
            OwnerConstraint::Any => {
                query.push("TRUE");
            }
            OwnerConstraint::None => {
                query.push("n.owner_identity IS NULL");
            }
        }
    }

    if let Some(owner_types) = &grant.owner_types {
        and_sep!();
        if owner_types.is_empty() {
            query.push("FALSE");
        } else {
            query.push("n.owner_type IN (");
            {
                let mut separated = query.separated(", ");
                for owner_type in owner_types {
                    separated.push_bind(*owner_type);
                }
            }
            query.push(")");
        }
    }

    if let Some(owner_refs) = &grant.owner_refs {
        and_sep!();
        if owner_refs.is_empty() {
            query.push("FALSE");
        } else {
            query.push("(CASE n.owner_type WHEN ");
            query.push_bind(OwnerType::Pack);
            query.push(" THEN n.owner_pack_ref WHEN ");
            query.push_bind(OwnerType::Action);
            query.push(" THEN n.owner_action_ref WHEN ");
            query.push_bind(OwnerType::Sensor);
            query.push(" THEN n.owner_sensor_ref ");
            if matches!(grant.context, CacheGrantContext::Recorded) {
                query.push("WHEN 'identity' THEN n.owner_identity::TEXT ");
            }
            query.push("ELSE NULL END) IN (");
            {
                let mut separated = query.separated(", ");
                for owner_ref in owner_refs {
                    separated.push_bind(owner_ref.clone());
                }
            }
            query.push(")");
        }
    }

    if let Some(namespace_refs) = &grant.namespace_refs {
        and_sep!();
        if namespace_refs.is_empty() {
            query.push("FALSE");
        } else {
            query.push("COALESCE(n.definition_ref, n.namespace) IN (");
            {
                let mut separated = query.separated(", ");
                for namespace_ref in namespace_refs {
                    separated.push_bind(namespace_ref.clone());
                }
            }
            query.push(")");
        }
    }

    if first {
        query.push("TRUE");
    }
    query.push(")");
}

const CACHE_DATA_PACK_ID_SQL: &str = "(CASE n.owner_type \
    WHEN 'pack' THEN (SELECT p.id FROM pack p WHERE p.id = n.owner_pack) \
    WHEN 'action' THEN (SELECT a.pack FROM action a WHERE a.id = n.owner_action AND a.management_origin = 'pack') \
    WHEN 'sensor' THEN (SELECT s.pack FROM sensor s WHERE s.id = n.owner_sensor AND s.management_origin = 'pack') \
    ELSE NULL END)";

fn push_cache_namespace_freshness_clause(
    query: &mut QueryBuilder<'_, Postgres>,
    freshness: Option<CacheNamespaceFreshnessFilter>,
) {
    match freshness {
        None => {}
        Some(CacheNamespaceFreshnessFilter::Unpopulated) => {
            query.push(" AND n.active_generation IS NULL");
        }
        Some(CacheNamespaceFreshnessFilter::Fresh) => {
            query.push(
                " AND n.active_generation IS NOT NULL AND active.id IS NOT NULL \
                 AND (n.freshness_target_seconds <= 0 OR COALESCE(n.live_updated_at, active.activated) IS NULL \
                      OR COALESCE(n.live_updated_at, active.activated) >= NOW() \
                         - n.freshness_target_seconds * INTERVAL '1 second')",
            );
        }
        Some(CacheNamespaceFreshnessFilter::Stale) => {
            query.push(
                " AND n.active_generation IS NOT NULL AND active.id IS NOT NULL \
                 AND n.freshness_target_seconds > 0 AND COALESCE(n.live_updated_at, active.activated) IS NOT NULL \
                 AND COALESCE(n.live_updated_at, active.activated) < NOW() \
                     - n.freshness_target_seconds * INTERVAL '1 second'",
            );
        }
    }
}

fn namespace_page(mut items: Vec<CacheNamespace>, limit: i64) -> CacheNamespacePage {
    let has_more = items.len() > limit as usize;
    if has_more {
        items.pop();
    }
    let next_after_id = has_more.then(|| items.last().map(|item| item.id)).flatten();
    CacheNamespacePage {
        items,
        next_after_id,
    }
}

fn contains_like_pattern(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

fn bounded_limit(limit: i64, maximum: i64, operation: &str) -> Result<i64> {
    if !(1..=maximum).contains(&limit) {
        return Err(Error::validation(format!(
            "{operation} limit must be between 1 and {maximum}"
        )));
    }
    Ok(limit)
}

fn qualified_columns(alias: &str, columns: &str) -> String {
    columns
        .split(',')
        .map(|column| format!("{alias}.{}", column.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reads the immutable owning namespace id for a generation without locking,
/// so callers can acquire the namespace lock before the generation lock.
async fn generation_namespace(
    connection: &mut sqlx::PgConnection,
    generation_id: Id,
) -> Result<Option<Id>> {
    sqlx::query_scalar::<_, Id>("SELECT namespace FROM cache_generation WHERE id = $1")
        .bind(generation_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(Into::into)
}

async fn lock_namespace(
    connection: &mut sqlx::PgConnection,
    namespace_id: Id,
) -> Result<Option<CacheNamespace>> {
    CacheEntryRepository::protect_transaction(connection, CacheTransactionMode::Read).await?;
    let query = format!(
        "SELECT {CACHE_NAMESPACE_SELECT_COLUMNS} FROM cache_namespace WHERE id = $1 FOR UPDATE"
    );
    sqlx::query_as::<_, CacheNamespace>(&query)
        .bind(namespace_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(Into::into)
}

async fn lock_generation(
    connection: &mut sqlx::PgConnection,
    generation_id: Id,
) -> Result<Option<CacheGeneration>> {
    CacheEntryRepository::protect_transaction(connection, CacheTransactionMode::Read).await?;
    let query = format!(
        "SELECT {CACHE_GENERATION_SELECT_COLUMNS} FROM cache_generation WHERE id = $1 FOR UPDATE"
    );
    sqlx::query_as::<_, CacheGeneration>(&query)
        .bind(generation_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_namespace_filters_preserve_structural_ownership_and_target_constraints() {
        let grant = serde_json::from_value(serde_json::json!({"resource":"caches", "actions":["read"],
            "constraints":{"pack_refs":["local"], "owner_refs":["local"], "refs":["local.data"], "ids":[7]}})).unwrap();
        let filter = CacheNamespaceGrantFilter::from_recorded_grant(
            &grant,
            CacheOwnershipScope::ManagedPack(42),
        )
        .unwrap();
        assert!(matches!(
            filter.ownership,
            CacheOwnershipScope::ManagedPack(42)
        ));
        let visibility = CacheNamespaceReadVisibility {
            identity_id: 17,
            grants: vec![filter],
            owner_filter: Some(CacheNamespaceOwnerFilter::Pack("local".into())),
        };
        let mut query = QueryBuilder::<Postgres>::new("SELECT n.id FROM cache_namespace n WHERE ");
        push_cache_namespace_visibility_clause(&mut query, &visibility);
        let sql = query.sql();
        assert!(sql.contains("a.management_origin = 'pack'"));
        assert!(sql.contains("s.management_origin = 'pack'"));
        assert!(sql.contains("n.management_origin <> 'pack' OR n.managing_pack ="));
        assert!(sql.contains("COALESCE(n.definition_ref, n.namespace) IN ("));
        assert!(sql.contains("n.id = ANY("));
        assert!(sql.contains("n.owner_pack_ref ="));
        assert!(!sql.contains("LIKE"));
    }

    #[test]
    fn recorded_namespace_filters_fail_closed_for_inapplicable_grants() {
        for constraints in [
            serde_json::json!({"encrypted":false}),
            serde_json::json!({"visibility":["public"]}),
            serde_json::json!({"execution_scope":"self"}),
            serde_json::json!({"attributes":{"team":"ops"}}),
        ] {
            let grant = serde_json::from_value(serde_json::json!({"resource":"caches", "actions":["read"], "constraints":constraints})).unwrap();
            assert!(CacheNamespaceGrantFilter::from_recorded_grant(
                &grant,
                CacheOwnershipScope::Any
            )
            .is_none());
        }
        for grant in [
            serde_json::json!({"resource":"caches", "actions":["update"]}),
            serde_json::json!({"resource":"keys", "actions":["read"]}),
        ] {
            assert!(CacheNamespaceGrantFilter::from_recorded_grant(
                &serde_json::from_value(grant).unwrap(),
                CacheOwnershipScope::Any
            )
            .is_none());
        }
    }

    #[test]
    fn owner_scope_requires_matching_canonical_owner() {
        assert_eq!(
            CacheOwnerScope::system().canonical_owner().unwrap(),
            "system"
        );
        assert_eq!(
            CacheOwnerScope::identity(42).canonical_owner().unwrap(),
            "42"
        );

        let mut invalid = CacheOwnerScope::pack(7, Some("example".to_string()));
        invalid.owner_action = Some(8);
        assert!(invalid.canonical_owner().is_err());
    }

    #[test]
    fn validates_namespace_and_external_identifier_bounds() {
        assert!(validate_namespace_name("salesforce.users").is_ok());
        assert!(validate_namespace_name("Salesforce").is_err());
        assert!(validate_namespace_name("bad/name").is_err());
        assert!(validate_external_id("Case-Sensitive").is_ok());
        assert!(validate_external_id("").is_err());
    }

    #[test]
    fn bounded_operations_reject_unbounded_requests() {
        assert!(bounded_limit(0, MAX_SCAN_PAGE_SIZE, "scan").is_err());
        assert!(bounded_limit(MAX_SCAN_PAGE_SIZE + 1, MAX_SCAN_PAGE_SIZE, "scan").is_err());
        assert_eq!(
            bounded_limit(MAX_SCAN_PAGE_SIZE, MAX_SCAN_PAGE_SIZE, "scan").unwrap(),
            MAX_SCAN_PAGE_SIZE
        );
    }

    #[test]
    fn generation_and_chunk_metadata_admission_share_the_same_bound() {
        let mut input = CreateCacheGenerationInput {
            namespace: 1,
            client_refresh_id: "bounded-refresh".to_string(),
            expected_active_generation: None,
            expected_chunk_count: MAX_INGEST_CHUNKS_PER_GENERATION,
            expected_count: None,
            expected_bytes: None,
            checksum_algorithm: None,
            checksum: None,
            source_revision: None,
            created_by: None,
            created_by_execution: None,
        };
        assert!(validate_generation_input(&input).is_ok());
        for count in [-1, MAX_INGEST_CHUNKS_PER_GENERATION + 1] {
            input.expected_chunk_count = count;
            let error = validate_generation_input(&input).unwrap_err();
            assert!(error.to_string().contains("expected_chunk_count"));
        }
        assert!(validate_chunk_input(0, "checksum", &[]).is_ok());
        assert!(
            validate_chunk_input(MAX_INGEST_CHUNKS_PER_GENERATION - 1, "checksum", &[]).is_ok()
        );
        for index in [-1, MAX_INGEST_CHUNKS_PER_GENERATION] {
            let error = validate_chunk_input(index, "checksum", &[]).unwrap_err();
            assert!(error.to_string().contains("chunk_index"));
        }
    }

    #[test]
    fn namespace_policy_requires_active_and_prior_generation_capacity() {
        let policy = CacheNamespacePolicy {
            max_retained_generations: 1,
            ..CacheNamespacePolicy::default()
        };
        assert!(policy.validate().is_err());
    }

    #[test]
    fn refresh_concurrency_defaults_to_parallel_and_has_canonical_names() {
        assert_eq!(
            CacheNamespacePolicy::default().refresh_concurrency,
            CacheRefreshConcurrency::Parallel
        );
        for (mode, name) in [
            (CacheRefreshConcurrency::Reuse, "reuse"),
            (CacheRefreshConcurrency::Conflict, "conflict"),
            (CacheRefreshConcurrency::Parallel, "parallel"),
        ] {
            let value = serde_json::Value::String(name.to_owned());
            assert_eq!(serde_json::to_value(mode).unwrap(), value);
            assert_eq!(
                serde_json::from_value::<CacheRefreshConcurrency>(value).unwrap(),
                mode
            );
        }
        assert!(
            serde_json::from_value::<CacheRefreshConcurrency>(serde_json::json!("invalid"))
                .is_err()
        );
    }

    #[test]
    fn namespace_contains_filter_escapes_like_wildcards() {
        assert_eq!(
            contains_like_pattern(r"team_100%\cache"),
            r"%team\_100\%\\cache%"
        );
    }
}
