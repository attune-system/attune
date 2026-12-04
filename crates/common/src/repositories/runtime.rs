//! Runtime and Worker repository for database operations
//!
//! This module provides CRUD operations and queries for Runtime and Worker entities.

use crate::models::{
    enums::{WorkerStatus, WorkerType},
    runtime::*,
    Id, JsonDict,
};
use crate::{Error, Result};
use sqlx::{Executor, Postgres, QueryBuilder};

use super::{
    text_search_patterns, Create, Delete, FindById, FindByRef, List, Patch, Repository, Update,
};

/// Repository for Runtime operations
pub struct RuntimeRepository;

impl Repository for RuntimeRepository {
    type Entity = Runtime;

    fn table_name() -> &'static str {
        "runtime"
    }
}

/// Columns selected for all Runtime queries. Centralised here so that
/// schema changes only need one update.
pub const SELECT_COLUMNS: &str = "id, ref, pack, pack_ref, description, name, aliases, \
     distributions, installation, installers, execution_config, \
     auto_detected, detection_config, retired_at, created, updated";

/// Input for creating a new runtime
#[derive(Debug, Clone)]
pub struct CreateRuntimeInput {
    pub r#ref: String,
    pub pack: Option<Id>,
    pub pack_ref: Option<String>,
    pub description: Option<String>,
    pub name: String,
    pub aliases: Vec<String>,
    pub distributions: JsonDict,
    pub installation: Option<JsonDict>,
    pub execution_config: JsonDict,
    pub auto_detected: bool,
    pub detection_config: JsonDict,
}

/// Input for updating a runtime
#[derive(Debug, Clone, Default)]
pub struct UpdateRuntimeInput {
    pub description: Option<Patch<String>>,
    pub name: Option<String>,
    pub aliases: Option<Vec<String>>,
    pub distributions: Option<JsonDict>,
    pub installation: Option<Patch<JsonDict>>,
    pub execution_config: Option<JsonDict>,
    pub auto_detected: Option<bool>,
    pub detection_config: Option<JsonDict>,
}

/// Filters for [`RuntimeRepository::list_search`].
#[derive(Debug, Clone, Default)]
pub struct RuntimeSearchFilters {
    pub visibility: Option<super::event::VisibilityReadScope>,
    pub pack: Option<Id>,
    /// Text search across ref, name, description, and pack_ref.
    pub query: Option<String>,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug)]
pub struct RuntimeSearchResult {
    pub rows: Vec<Runtime>,
    pub total: u64,
}

#[async_trait::async_trait]
impl FindById for RuntimeRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM runtime WHERE id = $1 AND retired_at IS NULL",
            SELECT_COLUMNS
        );
        let runtime = sqlx::query_as::<_, Runtime>(&query)
            .bind(id)
            .fetch_optional(executor)
            .await?;

        Ok(runtime)
    }
}

#[async_trait::async_trait]
impl FindByRef for RuntimeRepository {
    async fn find_by_ref<'e, E>(executor: E, ref_str: &str) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM runtime WHERE ref = $1 AND retired_at IS NULL",
            SELECT_COLUMNS
        );
        let runtime = sqlx::query_as::<_, Runtime>(&query)
            .bind(ref_str)
            .fetch_optional(executor)
            .await?;

        Ok(runtime)
    }
}

#[async_trait::async_trait]
impl List for RuntimeRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM runtime WHERE retired_at IS NULL ORDER BY ref ASC",
            SELECT_COLUMNS
        );
        let runtimes = sqlx::query_as::<_, Runtime>(&query)
            .fetch_all(executor)
            .await?;

        Ok(runtimes)
    }
}

#[async_trait::async_trait]
impl Create for RuntimeRepository {
    type CreateInput = CreateRuntimeInput;

    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        crate::execution_env::validate_runtime_environment(&input.execution_config)?;
        let query = format!(
            "INSERT INTO runtime (ref, pack, pack_ref, description, name, aliases, \
             distributions, installation, installers, execution_config, \
             auto_detected, detection_config) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             RETURNING {}",
            SELECT_COLUMNS
        );
        let runtime = sqlx::query_as::<_, Runtime>(&query)
            .bind(&input.r#ref)
            .bind(input.pack)
            .bind(&input.pack_ref)
            .bind(&input.description)
            .bind(&input.name)
            .bind(&input.aliases)
            .bind(&input.distributions)
            .bind(&input.installation)
            .bind(serde_json::json!({}))
            .bind(&input.execution_config)
            .bind(input.auto_detected)
            .bind(&input.detection_config)
            .fetch_one(executor)
            .await?;

        Ok(runtime)
    }
}

#[async_trait::async_trait]
impl Update for RuntimeRepository {
    type UpdateInput = UpdateRuntimeInput;

    async fn update<'e, E>(executor: E, id: i64, input: Self::UpdateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if let Some(config) = &input.execution_config {
            crate::execution_env::validate_runtime_environment(config)?;
        }
        // Build update query

        let mut query = QueryBuilder::new("UPDATE runtime SET ");
        let mut has_updates = false;

        if let Some(description) = &input.description {
            query.push("description = ");
            match description {
                Patch::Set(description) => query.push_bind(description),
                Patch::Clear => query.push_bind(Option::<String>::None),
            };
            has_updates = true;
        }

        if let Some(name) = &input.name {
            if has_updates {
                query.push(", ");
            }
            query.push("name = ");
            query.push_bind(name);
            has_updates = true;
        }

        if let Some(aliases) = &input.aliases {
            if has_updates {
                query.push(", ");
            }
            query.push("aliases = ");
            query.push_bind(aliases.as_slice());
            has_updates = true;
        }

        if let Some(distributions) = &input.distributions {
            if has_updates {
                query.push(", ");
            }
            query.push("distributions = ");
            query.push_bind(distributions);
            has_updates = true;
        }

        if let Some(installation) = &input.installation {
            if has_updates {
                query.push(", ");
            }
            query.push("installation = ");
            match installation {
                Patch::Set(installation) => query.push_bind(installation),
                Patch::Clear => query.push_bind(Option::<JsonDict>::None),
            };
            has_updates = true;
        }

        if let Some(execution_config) = &input.execution_config {
            if has_updates {
                query.push(", ");
            }
            query.push("execution_config = ");
            query.push_bind(execution_config);
            has_updates = true;
        }

        if let Some(auto_detected) = input.auto_detected {
            if has_updates {
                query.push(", ");
            }
            query.push("auto_detected = ");
            query.push_bind(auto_detected);
            has_updates = true;
        }

        if let Some(detection_config) = &input.detection_config {
            if has_updates {
                query.push(", ");
            }
            query.push("detection_config = ");
            query.push_bind(detection_config);
            has_updates = true;
        }

        if !has_updates {
            // No updates requested, fetch and return existing entity
            return Self::get_by_id(executor, id).await;
        }

        query.push(", updated = NOW() WHERE id = ");
        query.push_bind(id);
        query.push(format!(" RETURNING {}", SELECT_COLUMNS));

        let runtime = query
            .build_query_as::<Runtime>()
            .fetch_one(executor)
            .await?;

        Ok(runtime)
    }
}

#[async_trait::async_trait]
impl Delete for RuntimeRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let result = sqlx::query("DELETE FROM runtime WHERE id = $1")
            .bind(id)
            .execute(executor)
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

impl RuntimeRepository {
    pub async fn find_by_id_including_retired<'e, E>(executor: E, id: Id) -> Result<Option<Runtime>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_as::<_, Runtime>(&format!(
            "SELECT {SELECT_COLUMNS} FROM runtime WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(executor)
        .await
        .map_err(Into::into)
    }

    pub async fn find_by_ref_including_retired<'e, E>(
        executor: E,
        ref_str: &str,
    ) -> Result<Option<Runtime>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query_as::<_, Runtime>(&format!(
            "SELECT {SELECT_COLUMNS} FROM runtime WHERE ref = $1"
        ))
        .bind(ref_str)
        .fetch_optional(executor)
        .await
        .map_err(Into::into)
    }

    /// Lists runtimes with search, pagination, and totals evaluated in SQL.
    pub async fn list_search<'e, E>(
        db: E,
        filters: &RuntimeSearchFilters,
    ) -> Result<RuntimeSearchResult>
    where
        E: Executor<'e, Database = Postgres> + Copy + 'e,
    {
        let mut query = QueryBuilder::new(format!(
            "SELECT {SELECT_COLUMNS} FROM runtime WHERE retired_at IS NULL"
        ));
        let mut count_query =
            QueryBuilder::new("SELECT COUNT(*) FROM runtime WHERE retired_at IS NULL");

        if let Some(pack) = filters.pack {
            query.push(" AND pack = ");
            query.push_bind(pack);
            count_query.push(" AND pack = ");
            count_query.push_bind(pack);
        }

        for pattern in text_search_patterns(filters.query.as_deref()) {
            query.push(" AND ");
            count_query.push(" AND ");
            for search_query in [&mut query, &mut count_query] {
                search_query.push("(LOWER(ref) LIKE ");
                search_query.push_bind(pattern.clone());
                search_query.push(" ESCAPE '\\' OR LOWER(name) LIKE ");
                search_query.push_bind(pattern.clone());
                search_query.push(" ESCAPE '\\' OR LOWER(COALESCE(description, '')) LIKE ");
                search_query.push_bind(pattern.clone());
                search_query.push(" ESCAPE '\\' OR LOWER(COALESCE(pack_ref, '')) LIKE ");
                search_query.push_bind(pattern.clone());
                search_query.push(" ESCAPE '\\')");
            }
        }

        if let Some(scope) = &filters.visibility {
            for query in [&mut query, &mut count_query] {
                query.push(" AND ");
                super::event::push_visibility_scope_predicate(
                    query,
                    scope,
                    "runtime.id",
                    "runtime.ref",
                    "runtime.pack_ref",
                    &super::iam_ownership::component_pack("runtime"),
                    None,
                );
            }
        }
        let total: i64 = count_query.build_query_scalar().fetch_one(db).await?;
        query.push(" ORDER BY ref ASC LIMIT ");
        query.push_bind(filters.limit as i64);
        query.push(" OFFSET ");
        query.push_bind(filters.offset as i64);
        let rows = query.build_query_as().fetch_all(db).await?;

        Ok(RuntimeSearchResult {
            rows,
            total: total.max(0) as u64,
        })
    }

    /// Find runtimes by pack
    pub async fn find_by_pack<'e, E>(executor: E, pack_id: Id) -> Result<Vec<Runtime>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM runtime WHERE pack = $1 AND retired_at IS NULL ORDER BY ref ASC",
            SELECT_COLUMNS
        );
        let runtimes = sqlx::query_as::<_, Runtime>(&query)
            .bind(pack_id)
            .fetch_all(executor)
            .await?;

        Ok(runtimes)
    }

    /// Bulk-fetch runtime refs for the given IDs. Returns a map from ID to ref.
    pub async fn find_refs_by_ids<'e, E>(
        executor: E,
        ids: &[Id],
    ) -> Result<std::collections::HashMap<Id, String>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows: Vec<(Id, String)> =
            sqlx::query_as("SELECT id, ref FROM runtime WHERE id = ANY($1) AND retired_at IS NULL")
                .bind(ids)
                .fetch_all(executor)
                .await?;
        Ok(rows.into_iter().collect())
    }

    /// Find a runtime by name (case-insensitive)
    pub async fn find_by_name<'e, E>(executor: E, name: &str) -> Result<Option<Runtime>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM runtime WHERE LOWER(name) = LOWER($1) AND retired_at IS NULL LIMIT 1",
            SELECT_COLUMNS
        );
        let runtime = sqlx::query_as::<_, Runtime>(&query)
            .bind(name)
            .fetch_optional(executor)
            .await?;

        Ok(runtime)
    }

    /// Find a runtime where the given alias appears in its `aliases` array.
    /// Uses PostgreSQL's `@>` (array contains) operator with a GIN index.
    pub async fn find_by_alias<'e, E>(executor: E, alias: &str) -> Result<Option<Runtime>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let query = format!(
            "SELECT {} FROM runtime WHERE aliases @> ARRAY[$1]::text[] AND retired_at IS NULL LIMIT 1",
            SELECT_COLUMNS
        );
        let runtime = sqlx::query_as::<_, Runtime>(&query)
            .bind(alias)
            .fetch_optional(executor)
            .await?;
        Ok(runtime)
    }

    /// Delete runtimes belonging to a pack whose refs are NOT in the given set.
    ///
    /// Used during pack reinstallation to clean up runtimes that were removed
    /// from the pack's YAML files. Associated runtime_version rows are
    /// cascade-deleted by the FK constraint.
    pub async fn delete_by_pack_excluding<'e, E>(
        executor: E,
        pack_id: Id,
        keep_refs: &[String],
    ) -> Result<u64>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let result = if keep_refs.is_empty() {
            sqlx::query("DELETE FROM runtime WHERE pack = $1 AND management_origin = 'pack'")
                .bind(pack_id)
                .execute(executor)
                .await?
        } else {
            sqlx::query("DELETE FROM runtime WHERE pack = $1 AND management_origin = 'pack' AND ref != ALL($2)")
                .bind(pack_id)
                .bind(keep_refs)
                .execute(executor)
                .await?
        };

        Ok(result.rows_affected())
    }
}

// ============================================================================
// Worker Repository
// ============================================================================

/// Repository for Worker operations
pub struct WorkerRepository;

impl Repository for WorkerRepository {
    type Entity = Worker;

    fn table_name() -> &'static str {
        "worker"
    }
}

/// Input for creating a new worker
#[derive(Debug, Clone)]
pub struct CreateWorkerInput {
    pub name: String,
    pub worker_type: WorkerType,
    pub runtime: Option<Id>,
    pub host: Option<String>,
    pub port: Option<i32>,
    pub status: Option<WorkerStatus>,
    pub capabilities: Option<JsonDict>,
    pub meta: Option<JsonDict>,
}

/// Input for updating a worker
#[derive(Debug, Clone, Default)]
pub struct UpdateWorkerInput {
    pub name: Option<String>,
    pub status: Option<WorkerStatus>,
    pub capabilities: Option<JsonDict>,
    pub meta: Option<JsonDict>,
    pub host: Option<String>,
    pub port: Option<i32>,
}

pub(crate) const WORKER_SELECT_COLUMNS: &str =
    "id, name, worker_type, worker_role, runtime, host, port, status, \
     capabilities, meta, last_heartbeat, cordoned, cordon_reason, cordoned_by, cordoned_at, \
     created, updated";

/// Filters for [`WorkerRepository::list_search`].
#[derive(Debug, Clone, Default)]
pub struct WorkerSearchFilters {
    /// Text search across name, host, status, worker type, and role.
    pub query: Option<String>,
    /// Host metadata is only searchable by callers permitted to view it.
    pub include_host: bool,
}

#[async_trait::async_trait]
impl FindById for WorkerRepository {
    async fn find_by_id<'e, E>(executor: E, id: i64) -> Result<Option<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let worker = sqlx::query_as::<_, Worker>(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(executor)
        .await?;

        Ok(worker)
    }
}

#[async_trait::async_trait]
impl List for WorkerRepository {
    async fn list<'e, E>(executor: E) -> Result<Vec<Self::Entity>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let workers = sqlx::query_as::<_, Worker>(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker ORDER BY name ASC"
        ))
        .fetch_all(executor)
        .await?;

        Ok(workers)
    }
}

#[async_trait::async_trait]
impl Create for WorkerRepository {
    type CreateInput = CreateWorkerInput;

    async fn create<'e, E>(executor: E, input: Self::CreateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let worker = sqlx::query_as::<_, Worker>(&format!(
            "INSERT INTO worker (name, worker_type, worker_role, runtime, host, port, status, \
                 capabilities, meta, cordoned, cordon_reason, cordoned_by, cordoned_at) \
                 VALUES ($1, $2, 'action', $3, $4, $5, $6, $7, $8, FALSE, NULL, NULL, NULL) \
                 RETURNING {WORKER_SELECT_COLUMNS}"
        ))
        .bind(&input.name)
        .bind(input.worker_type)
        .bind(input.runtime)
        .bind(&input.host)
        .bind(input.port)
        .bind(input.status)
        .bind(&input.capabilities)
        .bind(&input.meta)
        .fetch_one(executor)
        .await?;

        Ok(worker)
    }
}

#[async_trait::async_trait]
impl Update for WorkerRepository {
    type UpdateInput = UpdateWorkerInput;

    async fn update<'e, E>(executor: E, id: i64, input: Self::UpdateInput) -> Result<Self::Entity>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        // Build update query

        let mut query = QueryBuilder::new("UPDATE worker SET ");
        let mut has_updates = false;

        if let Some(name) = &input.name {
            query.push("name = ");
            query.push_bind(name);
            has_updates = true;
        }

        if let Some(status) = input.status {
            if has_updates {
                query.push(", ");
            }
            query.push("status = ");
            query.push_bind(status);
            has_updates = true;
        }

        if let Some(capabilities) = &input.capabilities {
            if has_updates {
                query.push(", ");
            }
            query.push("capabilities = ");
            query.push_bind(capabilities);
            has_updates = true;
        }

        if let Some(meta) = &input.meta {
            if has_updates {
                query.push(", ");
            }
            query.push("meta = ");
            query.push_bind(meta);
            has_updates = true;
        }

        if let Some(host) = &input.host {
            if has_updates {
                query.push(", ");
            }
            query.push("host = ");
            query.push_bind(host);
            has_updates = true;
        }

        if let Some(port) = input.port {
            if has_updates {
                query.push(", ");
            }
            query.push("port = ");
            query.push_bind(port);
            has_updates = true;
        }

        if !has_updates {
            // No updates requested, fetch and return existing entity
            return Self::get_by_id(executor, id).await;
        }

        query.push(", updated = NOW() WHERE id = ");
        query.push_bind(id);
        query.push(" RETURNING ");
        query.push(WORKER_SELECT_COLUMNS);

        let worker = query.build_query_as::<Worker>().fetch_one(executor).await?;

        Ok(worker)
    }
}

#[async_trait::async_trait]
impl Delete for WorkerRepository {
    async fn delete<'e, E>(executor: E, id: i64) -> Result<bool>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let result = sqlx::query("DELETE FROM worker WHERE id = $1")
            .bind(id)
            .execute(executor)
            .await?;

        Ok(result.rows_affected() > 0)
    }
}

impl WorkerRepository {
    pub(crate) fn matches_registration_incarnation(worker: &Worker, instance: uuid::Uuid) -> bool {
        worker
            .meta
            .as_ref()
            .and_then(|meta| meta.get("registration_incarnation"))
            .and_then(serde_json::Value::as_str)
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            == Some(instance)
    }

    /// Hold a registration through the assigned execution claim. Replacement
    /// and cordoning cannot cross that transition with a stale worker boot.
    pub async fn find_registration_for_share(
        connection: &mut sqlx::PgConnection,
        id: Id,
    ) -> Result<Option<Worker>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker WHERE id=$1 FOR SHARE"
        ))
        .bind(id)
        .fetch_optional(connection)
        .await?)
    }

    /// Lists workers whose persisted discovery metadata matches every query
    /// token. Dynamic health filters remain in the API because they depend on
    /// current execution load.
    pub async fn list_search<'e, E>(
        executor: E,
        filters: &WorkerSearchFilters,
    ) -> Result<Vec<Worker>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let mut query = QueryBuilder::new(format!("SELECT {WORKER_SELECT_COLUMNS} FROM worker"));
        let mut has_where = false;

        for pattern in text_search_patterns(filters.query.as_deref()) {
            if has_where {
                query.push(" AND ");
            } else {
                query.push(" WHERE ");
                has_where = true;
            }
            query.push("(LOWER(name) LIKE ");
            query.push_bind(pattern.clone());
            query.push(" ESCAPE '\\'");
            if filters.include_host {
                query.push(" OR LOWER(COALESCE(host, '')) LIKE ");
                query.push_bind(pattern.clone());
                query.push(" ESCAPE '\\'");
            }
            query.push(" OR LOWER(COALESCE(status::text, '')) LIKE ");
            query.push_bind(pattern.clone());
            query.push(" ESCAPE '\\' OR LOWER(worker_type::text) LIKE ");
            query.push_bind(pattern.clone());
            query.push(" ESCAPE '\\' OR LOWER(worker_role::text) LIKE ");
            query.push_bind(pattern);
            query.push(" ESCAPE '\\')");
        }
        query.push(" ORDER BY name ASC");

        Ok(query.build_query_as().fetch_all(executor).await?)
    }

    /// Atomically replace registration ownership while preserving operator metadata
    /// and cordons. This marker fences worker-row maintenance, not delivery grants.
    pub async fn register_incarnation<'e>(
        executor: impl sqlx::Executor<'e, Database = Postgres>,
        input: CreateWorkerInput,
        role: crate::models::WorkerRole,
        incarnation: uuid::Uuid,
    ) -> Result<Worker> {
        sqlx::query_as::<_, Worker>(&format!(
            "INSERT INTO worker (name, worker_type, worker_role, runtime, host, port, status, capabilities, meta, last_heartbeat) \
             VALUES ($1, $2, $3, $4, $5, $6, 'active', $7, jsonb_build_object('registration_incarnation', $8::text), NOW()) \
             ON CONFLICT (name) DO UPDATE SET status = 'active', last_heartbeat = NOW(), \
             host = EXCLUDED.host, port = EXCLUDED.port, capabilities = EXCLUDED.capabilities, \
             meta = COALESCE(worker.meta, '{{}}'::jsonb) || EXCLUDED.meta, updated = NOW() \
             WHERE worker.worker_role = EXCLUDED.worker_role \
             RETURNING {WORKER_SELECT_COLUMNS}"
        ))
        .bind(input.name).bind(input.worker_type).bind(role).bind(input.runtime)
        .bind(input.host).bind(input.port).bind(input.capabilities).bind(incarnation.to_string())
        .fetch_optional(executor).await?
        .ok_or_else(|| Error::PermissionDenied("Worker name belongs to another role".into()))
    }

    pub async fn deregister_incarnation(
        pool: &sqlx::PgPool,
        id: Id,
        incarnation: uuid::Uuid,
    ) -> Result<()> {
        sqlx::query("UPDATE worker SET status = 'inactive', updated = NOW() WHERE id = $1 AND meta->>'registration_incarnation' = $2")
            .bind(id).bind(incarnation.to_string()).execute(pool).await?;
        Ok(())
    }

    /// Co-ordinate a registration transaction with cleanup after an uncertain
    /// commit, including the first registration when the worker row is invisible.
    pub async fn lock_registration(conn: &mut sqlx::PgConnection, name: &str) -> Result<()> {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended(current_schema() || ':worker-registration:' || $1, 0))")
            .bind(name)
            .execute(conn)
            .await?;
        Ok(())
    }

    pub async fn deregister_unacknowledged_incarnation(
        pool: &sqlx::PgPool,
        name: &str,
        role: crate::models::WorkerRole,
        incarnation: uuid::Uuid,
    ) -> Result<()> {
        let mut tx = pool.begin().await?;
        Self::lock_registration(&mut tx, name).await?;
        sqlx::query("UPDATE worker SET status = 'inactive', updated = NOW() WHERE name = $1 AND worker_role = $2 AND meta->>'registration_incarnation' = $3")
            .bind(name)
            .bind(role)
            .bind(incarnation.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn heartbeat_incarnation<'e>(
        executor: impl Executor<'e, Database = Postgres>,
        id: Id,
        incarnation: uuid::Uuid,
    ) -> Result<()> {
        sqlx::query("UPDATE worker SET status = 'active', last_heartbeat = NOW(), updated = NOW() WHERE id = $1 AND meta->>'registration_incarnation' = $2")
            .bind(id).bind(incarnation.to_string()).execute(executor).await?;
        Ok(())
    }

    pub async fn update_incarnation_capabilities<'e>(
        executor: impl Executor<'e, Database = Postgres>,
        id: Id,
        incarnation: uuid::Uuid,
        capabilities: serde_json::Value,
    ) -> Result<()> {
        sqlx::query("UPDATE worker SET capabilities = $3, updated = NOW() WHERE id = $1 AND meta->>'registration_incarnation' = $2")
            .bind(id).bind(incarnation.to_string()).bind(capabilities).execute(executor).await?;
        Ok(())
    }

    /// Stop scheduler placement during graceful shutdown without changing
    /// runtime authority. Existing operator cordons remain untouched.
    pub async fn cordon_for_shutdown(
        pool: &sqlx::PgPool,
        id: Id,
        incarnation: uuid::Uuid,
        reason: &str,
    ) -> Result<bool> {
        Ok(sqlx::query("UPDATE worker SET cordoned = true, cordon_reason = $2, cordoned_by = NULL, cordoned_at = NOW(), updated = NOW() WHERE id = $1 AND NOT cordoned AND meta->>'registration_incarnation' = $3")
            .bind(id).bind(reason).bind(incarnation.to_string()).execute(pool).await?.rows_affected() == 1)
    }

    /// Only undo this shutdown's cordon after deregistration. Never remove an
    /// operator's replacement cordon, or make an active worker schedulable.
    pub async fn clear_shutdown_cordon(
        pool: &sqlx::PgPool,
        id: Id,
        incarnation: uuid::Uuid,
        reason: &str,
    ) -> Result<()> {
        sqlx::query("UPDATE worker SET cordoned = false, cordon_reason = NULL, cordoned_by = NULL, cordoned_at = NULL, updated = NOW() WHERE id = $1 AND status = 'inactive' AND cordoned AND cordon_reason = $2 AND cordoned_by IS NULL AND meta->>'registration_incarnation' = $3")
            .bind(id).bind(reason).bind(incarnation.to_string()).execute(pool).await?;
        Ok(())
    }

    pub async fn set_cordoned(
        pool: &sqlx::PgPool,
        id: Id,
        cordoned: bool,
        reason: Option<String>,
        cordoned_by: Option<Id>,
    ) -> Result<Worker> {
        let worker = sqlx::query_as::<_, Worker>(&format!(
            "UPDATE worker \
             SET cordoned = $1, \
                 cordon_reason = $2, \
                 cordoned_by = $3, \
                 cordoned_at = CASE WHEN $1 THEN NOW() ELSE NULL END, \
                 updated = NOW() \
             WHERE id = $4 \
             RETURNING {WORKER_SELECT_COLUMNS}"
        ))
        .bind(cordoned)
        .bind(reason)
        .bind(cordoned_by)
        .bind(id)
        .fetch_one(pool)
        .await?;

        Ok(worker)
    }

    /// Find workers by status
    pub async fn find_by_status<'e, E>(executor: E, status: WorkerStatus) -> Result<Vec<Worker>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let workers = sqlx::query_as::<_, Worker>(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker WHERE status = $1 ORDER BY name ASC"
        ))
        .bind(status)
        .fetch_all(executor)
        .await?;

        Ok(workers)
    }

    /// Find workers by type
    pub async fn find_by_type<'e, E>(executor: E, worker_type: WorkerType) -> Result<Vec<Worker>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let workers = sqlx::query_as::<_, Worker>(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker WHERE worker_type = $1 ORDER BY name ASC"
        ))
        .bind(worker_type)
        .fetch_all(executor)
        .await?;

        Ok(workers)
    }

    /// Update worker heartbeat
    pub async fn update_heartbeat<'e, E>(executor: E, id: i64) -> Result<()>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        sqlx::query(
            "UPDATE worker SET last_heartbeat = NOW(), status = $1, updated = NOW() WHERE id = $2",
        )
        .bind(WorkerStatus::Active)
        .bind(id)
        .execute(executor)
        .await?;

        Ok(())
    }

    /// Find workers by name
    pub async fn find_by_name<'e, E>(executor: E, name: &str) -> Result<Option<Worker>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let worker = sqlx::query_as::<_, Worker>(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker WHERE name = $1"
        ))
        .bind(name)
        .fetch_optional(executor)
        .await?;

        Ok(worker)
    }

    /// Find workers that can execute actions (role = 'action')
    pub async fn find_action_workers<'e, E>(executor: E) -> Result<Vec<Worker>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let workers = sqlx::query_as::<_, Worker>(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker WHERE worker_role = 'action'
                 AND manager_runtime_is_current(id) ORDER BY name ASC"
        ))
        .fetch_all(executor)
        .await?;

        Ok(workers)
    }

    /// Existing worker placement owns eligibility and compatibility. Filtering
    /// out stale manager transports here avoids picking a draining registration.
    pub async fn find_execution_workers(pool: &sqlx::PgPool) -> Result<Vec<Worker>> {
        Self::find_pack_or_execution_workers(pool, false, false).await
    }

    pub async fn find_pack_workers<'e>(
        executor: impl Executor<'e, Database = Postgres>,
        manager_only: bool,
    ) -> Result<Vec<Worker>> {
        Self::find_pack_or_execution_workers(executor, true, manager_only).await
    }

    async fn find_pack_or_execution_workers<'e>(
        executor: impl Executor<'e, Database = Postgres>,
        pack_jobs: bool,
        manager_only: bool,
    ) -> Result<Vec<Worker>> {
        Ok(sqlx::query_as(&format!(
            "SELECT {WORKER_SELECT_COLUMNS} FROM worker w WHERE worker_role = 'action'
             AND manager_runtime_is_current(w.id)
             AND ($1 OR w.capabilities->'pack_jobs_only' IS DISTINCT FROM 'true'::jsonb)
             AND (NOT $2 OR EXISTS (SELECT 1 FROM manager_action_worker m WHERE m.worker=w.id))
             AND NOT EXISTS (
                 SELECT 1 FROM manager_action_worker m JOIN manager_session s ON s.id = m.manager_session
                 WHERE m.worker = w.id AND (m.draining OR s.closed_at IS NOT NULL
                   OR s.expires_at <= clock_timestamp()
                   OR w.meta->>'registration_incarnation' IS DISTINCT FROM s.instance::text)
             ) ORDER BY name ASC"
        )).bind(pack_jobs).bind(manager_only).fetch_all(executor).await?)
    }

    /// Find workers that can run managed sensors (role = 'sensor').
    pub async fn find_sensor_workers<'e, E>(executor: E) -> Result<Vec<Worker>>
    where
        E: Executor<'e, Database = Postgres> + 'e,
    {
        let workers = sqlx::query_as::<_, Worker>(&format!(
                "SELECT {WORKER_SELECT_COLUMNS} FROM worker w
                 WHERE worker_role = 'sensor' AND manager_runtime_is_current(w.id)
                 AND NOT EXISTS (SELECT 1 FROM manager_runtime_report r JOIN manager_session s ON s.id=r.manager_session
                    WHERE r.worker=w.id AND w.meta->>'registration_incarnation' IS DISTINCT FROM s.instance::text)
                 ORDER BY name ASC"
        ))
        .fetch_all(executor)
        .await?;

        Ok(workers)
    }
}
