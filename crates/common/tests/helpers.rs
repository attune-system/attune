//! Test helpers and utilities for integration tests
//!
//! This module provides common test fixtures, database setup/teardown,
//! and utility functions for testing repositories and database operations.

#![allow(dead_code)]

use attune_common::{
    config::{Config, DatabaseConfig},
    db::Database,
    models::*,
    repositories::{
        action::{self, ActionRepository},
        identity::{self, IdentityRepository},
        key::{self, KeyRepository},
        pack::{self, PackRepository},
        runtime::{self, RuntimeRepository},
        trigger::{self, SensorRepository, TriggerRepository},
        Create,
    },
    test_database::TestDatabase,
    Result,
};
use futures::{future::BoxFuture, stream::BoxStream};
use serde_json::json;
use sqlx::{Describe, Either, Execute, Executor, PgConnection, PgPool, Postgres, Transaction};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;

static INIT: Once = Once::new();
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

pub async fn pack_registration_authority(
    pool: &PgPool,
) -> attune_common::delegation::DelegationAuthority {
    use attune_common::repositories::identity::{
        CreateIdentityInput, CreatePermissionAssignmentInput, CreatePermissionSetInput,
        PermissionAssignmentRepository, PermissionSetRepository,
    };
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let identity = IdentityRepository::create(
        pool,
        CreateIdentityInput {
            login: format!("pack-registrar-{unique}"),
            display_name: None,
            password_hash: None,
            attributes: json!({}),
        },
    )
    .await
    .unwrap();
    let definition: serde_json::Value = serde_yaml_ng::from_str(include_str!(
        "../src/platform_catalog/permission_sets/admin.yaml"
    ))
    .unwrap();
    let set = PermissionSetRepository::create(
        pool,
        CreatePermissionSetInput {
            r#ref: format!("fixture.registrar_{unique}"),
            pack: None,
            pack_ref: None,
            label: None,
            description: None,
            grants: definition["grants"].clone(),
        },
    )
    .await
    .unwrap();
    PermissionAssignmentRepository::create(
        pool,
        CreatePermissionAssignmentInput {
            identity: identity.id,
            permset: set.id,
        },
    )
    .await
    .unwrap();
    attune_common::delegation::DelegationAuthority::load(pool, identity.id)
        .await
        .unwrap()
}

/// Generate a unique test identifier for fixtures
///
/// This uses a combination of timestamp (last 6 digits) and atomic counter to ensure
/// unique identifiers across parallel test execution and multiple test runs.
/// Returns only alphanumeric characters and underscores to match pack ref validation.
pub fn unique_test_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    // Use last 6 digits of microsecond timestamp for compact uniqueness
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros()
        % 1_000_000;
    let counter = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{}{}", timestamp, counter)
}

/// Generate a unique pack ref for testing
///
/// Creates a valid pack ref that's unique across parallel test runs.
pub fn unique_pack_ref(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique action name for testing
pub fn unique_action_name(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique trigger name for testing
pub fn unique_trigger_name(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique rule name for testing
pub fn unique_rule_name(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique execution action ref for testing
pub fn unique_execution_ref(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique event trigger ref for testing
pub fn unique_event_ref(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique enforcement ref for testing
pub fn unique_enforcement_ref(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique runtime name for testing
pub fn unique_runtime_name(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique sensor name for testing
pub fn unique_sensor_name(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique key name for testing
pub fn unique_key_name(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Generate a unique identity username for testing
pub fn unique_identity_username(base: &str) -> String {
    format!("{}_{}", base, unique_test_id())
}

/// Initialize test environment (run once)
pub fn init_test_env() {
    INIT.call_once(|| {
        // Initialize tracing for tests
        tracing_subscriber::fmt()
            .with_test_writer()
            .with_env_filter(
                tracing_subscriber::EnvFilter::from_default_env()
                    .add_directive(tracing::Level::WARN.into()),
            )
            .try_init()
            .ok();
    });
}

/// Read the database clock when testing database-generated timestamps.
pub async fn database_clock(pool: &PgPool) -> chrono::DateTime<chrono::Utc> {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(pool)
        .await
        .expect("Failed to read database clock")
}

/// Create an owned test database from the run's migrated template.
///
/// The template is migrated once per run and each test receives a unique
/// physical database clone. This preserves full PostgreSQL
/// isolation while avoiding a complete migration replay per test.
pub async fn create_test_pool() -> Result<TestDatabase> {
    init_test_env();
    let config = load_test_database_config()?;
    Ok(TestDatabase::create(&config).await?.with_cleanup_on_drop())
}

fn load_test_database_config() -> Result<DatabaseConfig> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let config_path = format!("{}/../../config.test.yaml", manifest_dir);
    Ok(Config::load_from_file(&config_path)?.database)
}

/// A runtime-local pool connected to a runner-owned migrated database.
///
/// Direct Cargo runs retain physical per-test isolation because they do not
/// provide `ATTUNE_TEST_DATABASE_URL`.
#[derive(Debug)]
pub struct ReadOnlyTestPool {
    pool: PgPool,
    _database: Option<TestDatabase>,
}

impl ReadOnlyTestPool {
    /// Close this pool and remove its clone only when the fixture owns one.
    pub async fn cleanup(self) -> Result<()> {
        self.pool.close().await;
        if let Some(database) = self._database {
            database.cleanup().await?;
        }
        Ok(())
    }
}

impl Deref for ReadOnlyTestPool {
    type Target = PgPool;

    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

macro_rules! impl_pool_executor {
    ($fixture:ty) => {
        impl<'p> sqlx::Acquire<'p> for &'p $fixture {
            type Database = Postgres;
            type Connection = sqlx::pool::PoolConnection<Postgres>;

            fn acquire(self) -> BoxFuture<'p, std::result::Result<Self::Connection, sqlx::Error>> {
                sqlx::Acquire::acquire(&self.pool)
            }

            fn begin(
                self,
            ) -> BoxFuture<'p, std::result::Result<Transaction<'p, Postgres>, sqlx::Error>> {
                sqlx::Acquire::begin(&self.pool)
            }
        }

        impl<'p> Executor<'p> for &'p $fixture {
            type Database = Postgres;

            fn fetch_many<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxStream<
                'e,
                std::result::Result<
                    Either<
                        <Postgres as sqlx::Database>::QueryResult,
                        <Postgres as sqlx::Database>::Row,
                    >,
                    sqlx::Error,
                >,
            >
            where
                E: 'q + Execute<'q, Self::Database>,
            {
                self.pool.fetch_many(query)
            }

            fn fetch_optional<'e, 'q: 'e, E>(
                self,
                query: E,
            ) -> BoxFuture<
                'e,
                std::result::Result<Option<<Postgres as sqlx::Database>::Row>, sqlx::Error>,
            >
            where
                E: 'q + Execute<'q, Self::Database>,
            {
                self.pool.fetch_optional(query)
            }

            fn prepare_with<'e, 'q: 'e>(
                self,
                sql: &'q str,
                parameters: &'e [<Postgres as sqlx::Database>::TypeInfo],
            ) -> BoxFuture<
                'e,
                std::result::Result<<Postgres as sqlx::Database>::Statement<'q>, sqlx::Error>,
            > {
                self.pool.prepare_with(sql, parameters)
            }

            fn describe<'e, 'q: 'e>(
                self,
                sql: &'q str,
            ) -> BoxFuture<'e, std::result::Result<Describe<Self::Database>, sqlx::Error>> {
                self.pool.describe(sql)
            }
        }
    };
}

impl_pool_executor!(ReadOnlyTestPool);

pub async fn create_read_only_test_pool() -> Result<ReadOnlyTestPool> {
    init_test_env();
    let mut config = load_test_database_config()?;

    if let Ok(database_url) = std::env::var("ATTUNE_TEST_DATABASE_URL") {
        config.url = database_url;
        config.schema = Some("attune".to_string());
        let database = Database::new(&config).await?;
        return Ok(ReadOnlyTestPool {
            pool: database.pool().clone(),
            _database: None,
        });
    }

    let database = TestDatabase::create(&config).await?.with_cleanup_on_drop();
    let pool = database.pool().clone();
    Ok(ReadOnlyTestPool {
        pool,
        _database: Some(database),
    })
}

/// A one-connection pool whose work is rolled back when the fixture drops.
///
/// A pool-shaped fixture keeps existing repository and migration test calls
/// intact while ensuring every checkout uses the same open transaction.
#[derive(Debug)]
pub struct RollbackTestPool {
    pool: PgPool,
    _database: Option<TestDatabase>,
}

impl RollbackTestPool {
    pub fn schema(&self) -> &'static str {
        "attune"
    }

    /// Await rollback and pool close before cleaning any fixture-owned clone.
    pub async fn cleanup(self) -> Result<()> {
        let mut connection = self.pool.acquire().await?;
        let rollback = <<Postgres as sqlx::Database>::TransactionManager as sqlx::TransactionManager>::rollback(&mut *connection).await;
        drop(connection);
        self.pool.close().await;
        if let Some(database) = self._database {
            database.cleanup().await?;
        }
        rollback?;
        Ok(())
    }
}

impl Deref for RollbackTestPool {
    type Target = PgPool;

    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

impl_pool_executor!(RollbackTestPool);

pub async fn create_rollback_test_pool() -> Result<RollbackTestPool> {
    init_test_env();
    let mut config = load_test_database_config()?;
    let database = if let Ok(database_url) = std::env::var("ATTUNE_TEST_DATABASE_URL") {
        config.url = database_url;
        None
    } else {
        let database = TestDatabase::create(&config).await?.with_cleanup_on_drop();
        config.url = database.database_url().to_string();
        Some(database)
    };

    config.schema = Some("attune".to_string());
    config.min_connections = 0;
    config.max_connections = 1;
    let runtime_database = Database::new(&config).await?;
    let pool = runtime_database.pool().clone();
    let mut connection = pool.acquire().await?;
    // Keep SQLx's transaction depth in sync so transactional repositories use
    // savepoints rather than committing this fixture's outer rollback scope.
    <<Postgres as sqlx::Database>::TransactionManager as sqlx::TransactionManager>::begin(
        &mut *connection,
        None,
    )
    .await?;
    drop(connection);

    Ok(RollbackTestPool {
        pool,
        _database: database,
    })
}

/// A runtime-local transaction, optionally backed by an owned physical clone.
pub struct TestTransaction {
    transaction: Transaction<'static, Postgres>,
    _database: Option<TestDatabase>,
}

impl TestTransaction {
    pub async fn rollback(self) -> Result<()> {
        self.transaction.rollback().await?;
        if let Some(database) = self._database {
            database.cleanup().await?;
        }
        Ok(())
    }
}

impl Deref for TestTransaction {
    type Target = PgConnection;

    fn deref(&self) -> &Self::Target {
        &self.transaction
    }
}

impl DerefMut for TestTransaction {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.transaction
    }
}

/// Begin a rollback-isolated test transaction.
///
/// The Docker runner supplies one migrated database per compatible test
/// executable. Direct Cargo runs retain physical per-test database isolation.
pub async fn create_test_transaction() -> Result<TestTransaction> {
    init_test_env();
    let mut config = load_test_database_config()?;

    if let Ok(database_url) = std::env::var("ATTUNE_TEST_DATABASE_URL") {
        config.url = database_url;
        config.schema = Some("attune".to_string());
        let database = Database::new(&config).await?;
        let transaction = database.pool().begin().await?;
        return Ok(TestTransaction {
            transaction,
            _database: None,
        });
    }

    let database = TestDatabase::create(&config).await?.with_cleanup_on_drop();
    let transaction = database.pool().begin().await?;
    Ok(TestTransaction {
        transaction,
        _database: Some(database),
    })
}

fn updated_trigger(table: &str) -> &'static str {
    match table {
        "action" => "update_action_updated",
        "artifact" => "update_artifact_updated",
        "execution" => "update_execution_updated",
        "identity" => "update_identity_updated",
        "inquiry" => "update_inquiry_updated",
        "key" => "update_key_updated",
        "notification" => "update_notification_updated",
        "permission_set" => "update_permission_set_updated",
        "rule" => "update_rule_updated",
        "runtime" => "update_runtime_updated",
        "sensor" => "update_sensor_updated",
        "trigger" => "update_trigger_updated",
        "worker" => "update_worker_updated",
        _ => panic!("unsupported timestamp test table: {table}"),
    }
}

/// Set `updated` without waiting for wall-clock time. Raw SQL is intentionally
/// confined to test setup because production database access uses repositories.
pub async fn set_updated_for_test(
    pool: &PgPool,
    table: &str,
    id: i64,
    updated: chrono::DateTime<chrono::Utc>,
) {
    let trigger = updated_trigger(table);
    let mut tx = pool.begin().await.expect("begin timestamp setup");
    sqlx::query(&format!("ALTER TABLE {table} DISABLE TRIGGER {trigger}"))
        .execute(&mut *tx)
        .await
        .expect("disable updated trigger");
    sqlx::query(&format!("UPDATE {table} SET updated = $1 WHERE id = $2"))
        .bind(updated)
        .bind(id)
        .execute(&mut *tx)
        .await
        .expect("set deterministic updated timestamp");
    sqlx::query(&format!("ALTER TABLE {table} ENABLE TRIGGER {trigger}"))
        .execute(&mut *tx)
        .await
        .expect("enable updated trigger");
    tx.commit().await.expect("commit timestamp setup");
}

/// Give rows an identical creation time so ordering tests exercise the ID tie-breaker.
pub async fn set_created_for_test(
    pool: &PgPool,
    table: &str,
    ids: &[i64],
    created: chrono::DateTime<chrono::Utc>,
) {
    let trigger = match table {
        "artifact" | "execution" | "notification" => Some(updated_trigger(table)),
        "permission_assignment" => None,
        _ => panic!("unsupported creation timestamp test table: {table}"),
    };
    let mut tx = pool.begin().await.expect("begin timestamp setup");
    if let Some(trigger) = trigger {
        sqlx::query(&format!("ALTER TABLE {table} DISABLE TRIGGER {trigger}"))
            .execute(&mut *tx)
            .await
            .expect("disable updated trigger");
    }
    sqlx::query(&format!(
        "UPDATE {table} SET created = $1 WHERE id = ANY($2)"
    ))
    .bind(created)
    .bind(ids)
    .execute(&mut *tx)
    .await
    .expect("set deterministic created timestamp");
    if let Some(trigger) = trigger {
        sqlx::query(&format!("ALTER TABLE {table} ENABLE TRIGGER {trigger}"))
            .execute(&mut *tx)
            .await
            .expect("enable updated trigger");
    }
    tx.commit().await.expect("commit timestamp setup");
}

pub async fn set_worker_heartbeat_for_test(
    pool: &PgPool,
    id: i64,
    timestamp: chrono::DateTime<chrono::Utc>,
) {
    let trigger = updated_trigger("worker");
    let mut tx = pool.begin().await.expect("begin heartbeat setup");
    sqlx::query(&format!("ALTER TABLE worker DISABLE TRIGGER {trigger}"))
        .execute(&mut *tx)
        .await
        .expect("disable worker updated trigger");
    sqlx::query("UPDATE worker SET last_heartbeat = $1, updated = $1 WHERE id = $2")
        .bind(timestamp)
        .bind(id)
        .execute(&mut *tx)
        .await
        .expect("set deterministic heartbeat timestamp");
    sqlx::query(&format!("ALTER TABLE worker ENABLE TRIGGER {trigger}"))
        .execute(&mut *tx)
        .await
        .expect("enable worker updated trigger");
    tx.commit().await.expect("commit heartbeat setup");
}

/// Create a base database pool without schema-specific configuration
async fn create_base_pool() -> Result<PgPool> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let config_path = format!("{}/../../config.test.yaml", manifest_dir);
    let config = Config::load_from_file(&config_path)?;

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&config.database.url)
        .await?;

    Ok(pool)
}

/// Cleanup a test schema by dropping it
pub async fn cleanup_test_schema(_pool: &PgPool, schema_name: &str) -> Result<()> {
    // Get a connection to the base database
    let base_pool = create_base_pool().await?;

    // Drop the schema and all its contents
    let drop_schema_sql = format!("DROP SCHEMA IF EXISTS {} CASCADE", schema_name);
    sqlx::query(&drop_schema_sql).execute(&base_pool).await?;

    Ok(())
}

/// Clean all tables in the test database
pub async fn clean_database(pool: &PgPool) -> Result<()> {
    // Use TRUNCATE with CASCADE to clear all tables efficiently
    // This respects foreign key constraints and resets sequences
    // With schema-per-test, tables are in the current schema (set via search_path)
    sqlx::query(
        r#"
        TRUNCATE TABLE
            execution,
            inquiry,
            enforcement,
            event,
            rule,
            sensor,
            trigger,
            notification,
            key,
            identity,
            worker,
            runtime,
            action,
            pack,
            artifact,
            permission_assignment,
            permission_set,
            policy
        RESTART IDENTITY CASCADE
        "#,
    )
    .execute(pool)
    .await?;

    Ok(())
}

/// Fixture builder for Pack
pub struct PackFixture {
    pub r#ref: String,
    pub label: String,
    pub version: String,
    pub description: Option<String>,
    pub conf_schema: serde_json::Value,
    pub config: serde_json::Value,
    pub meta: serde_json::Value,
    pub tags: Vec<String>,
    pub runtime_deps: Vec<String>,
    pub dependencies: Vec<String>,
    pub is_standard: bool,
}

impl PackFixture {
    /// Create a new pack fixture with the given ref name
    pub fn new(ref_name: &str) -> Self {
        Self {
            r#ref: ref_name.to_string(),
            label: format!("{} Pack", ref_name),
            version: "1.0.0".to_string(),
            description: Some(format!("Test pack for {}", ref_name)),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: vec!["test".to_string()],
            runtime_deps: vec![],
            dependencies: vec![],
            is_standard: false,
        }
    }

    /// Create a new pack fixture with a unique ref to avoid test collisions
    ///
    /// This is the recommended constructor for parallel test execution.
    pub fn new_unique(base_name: &str) -> Self {
        let unique_ref = unique_pack_ref(base_name);
        Self {
            r#ref: unique_ref.clone(),
            label: format!("{} Pack", base_name),
            version: "1.0.0".to_string(),
            description: Some(format!("Test pack for {}", base_name)),
            conf_schema: json!({}),
            config: json!({}),
            meta: json!({}),
            tags: vec!["test".to_string()],
            runtime_deps: vec![],
            dependencies: vec![],
            is_standard: false,
        }
    }

    pub fn with_version(mut self, version: &str) -> Self {
        self.version = version.to_string();
        self
    }

    pub fn with_label(mut self, label: &str) -> Self {
        self.label = label.to_string();
        self
    }

    pub fn with_description(mut self, description: &str) -> Self {
        self.description = Some(description.to_string());
        self
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    pub fn with_standard(mut self, is_standard: bool) -> Self {
        self.is_standard = is_standard;
        self
    }

    pub async fn create<'e, E>(self, executor: E) -> Result<Pack>
    where
        E: sqlx::Acquire<'e, Database = Postgres> + Send + 'e,
    {
        let input = pack::CreatePackInput {
            r#ref: self.r#ref,
            label: self.label,
            description: self.description,
            version: self.version,
            conf_schema: self.conf_schema,
            config: self.config,
            meta: self.meta,
            tags: self.tags,
            runtime_deps: self.runtime_deps,
            dependencies: self.dependencies,
            is_standard: self.is_standard,
            installers: serde_json::json!({}),
        };

        PackRepository::create(executor, input).await
    }
}

/// Fixture builder for Action
pub struct ActionFixture {
    pub pack_id: i64,
    pub pack_ref: String,
    pub r#ref: String,
    pub label: String,
    pub description: String,
    pub entrypoint: String,
    pub runtime: Option<i64>,
    pub param_schema: Option<serde_json::Value>,
    pub out_schema: Option<serde_json::Value>,
}

impl ActionFixture {
    /// Create a new action fixture with the given pack and action name
    pub fn new(pack_id: i64, pack_ref: &str, ref_name: &str) -> Self {
        Self {
            pack_id,
            pack_ref: pack_ref.to_string(),
            r#ref: format!("{}.{}", pack_ref, ref_name),
            label: ref_name.replace('_', " ").to_string(),
            description: format!("Test action: {}", ref_name),
            entrypoint: "main.py".to_string(),
            runtime: None,
            param_schema: None,
            out_schema: None,
        }
    }

    /// Create a new action fixture with a unique name to avoid test collisions
    ///
    /// This is the recommended constructor for parallel test execution.
    pub fn new_unique(pack_id: i64, pack_ref: &str, base_name: &str) -> Self {
        let unique_name = unique_action_name(base_name);
        Self {
            pack_id,
            pack_ref: pack_ref.to_string(),
            r#ref: format!("{}.{}", pack_ref, unique_name),
            label: base_name.replace('_', " ").to_string(),
            description: format!("Test action: {}", base_name),
            entrypoint: "main.py".to_string(),
            runtime: None,
            param_schema: None,
            out_schema: None,
        }
    }

    pub fn with_label(mut self, label: &str) -> Self {
        self.label = label.to_string();
        self
    }

    pub fn with_description(mut self, description: &str) -> Self {
        self.description = description.to_string();
        self
    }

    pub fn with_entrypoint(mut self, entrypoint: &str) -> Self {
        self.entrypoint = entrypoint.to_string();
        self
    }

    pub fn with_runtime(mut self, runtime_id: i64) -> Self {
        self.runtime = Some(runtime_id);
        self
    }

    pub fn with_param_schema(mut self, schema: serde_json::Value) -> Self {
        self.param_schema = Some(schema);
        self
    }

    pub fn with_out_schema(mut self, schema: serde_json::Value) -> Self {
        self.out_schema = Some(schema);
        self
    }

    pub async fn create<'e, E>(self, executor: E) -> Result<Action>
    where
        E: sqlx::Acquire<'e, Database = Postgres> + Send + 'e,
    {
        let input = action::CreateActionInput {
            launch: None,
            parameter_delivery: None,
            parameter_format: None,
            output_policy: Default::default(),
            output_format: Default::default(),
            pack: self.pack_id,
            pack_ref: self.pack_ref,
            r#ref: self.r#ref,
            label: self.label,
            description: Some(self.description),
            entrypoint: Some(self.entrypoint),
            runtime: self.runtime,
            enabled: true,
            runtime_version_constraint: None,
            required_worker_runtimes: serde_json::json!({}),
            worker_selector: serde_json::json!({}),
            worker_tolerations: serde_json::json!([]),
            worker_affinity: serde_json::json!({}),
            param_schema: self.param_schema,
            out_schema: self.out_schema,
            is_adhoc: false,
            accesses_mcp: false,
            default_execution_permission_set_refs: Vec::new(),
            reference_visibility: Default::default(),
            reference_allowed_pack_refs: Vec::new(),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            log_retention_policy: None,
            log_retention_limit: None,
            stdout_log_inline_max_bytes: None,
            timeout_seconds: None,
        };

        ActionRepository::create(executor, input).await
    }
}

/// Fixture builder for Trigger
pub struct TriggerFixture {
    pub pack_id: Option<i64>,
    pub pack_ref: Option<String>,
    pub r#ref: String,
    pub label: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub param_schema: Option<serde_json::Value>,
    pub out_schema: Option<serde_json::Value>,
}

impl TriggerFixture {
    /// Create a new trigger fixture with the given pack and trigger name
    pub fn new(pack_id: Option<i64>, pack_ref: Option<String>, ref_name: &str) -> Self {
        let full_ref = if let Some(p_ref) = &pack_ref {
            format!("{}.{}", p_ref, ref_name)
        } else {
            format!("core.{}", ref_name)
        };

        Self {
            pack_id,
            pack_ref,
            r#ref: full_ref,
            label: ref_name.replace('_', " ").to_string(),
            description: Some(format!("Test trigger: {}", ref_name)),
            enabled: true,
            param_schema: None,
            out_schema: None,
        }
    }

    /// Create a new trigger fixture with a unique name to avoid test collisions
    ///
    /// This is the recommended constructor for parallel test execution.
    pub fn new_unique(pack_id: Option<i64>, pack_ref: Option<String>, base_name: &str) -> Self {
        let unique_name = unique_trigger_name(base_name);
        let full_ref = if let Some(p_ref) = &pack_ref {
            format!("{}.{}", p_ref, unique_name)
        } else {
            format!("core.{}", unique_name)
        };

        Self {
            pack_id,
            pack_ref,
            r#ref: full_ref,
            label: base_name.replace('_', " ").to_string(),
            description: Some(format!("Test trigger: {}", base_name)),
            enabled: true,
            param_schema: None,
            out_schema: None,
        }
    }

    pub fn with_label(mut self, label: &str) -> Self {
        self.label = label.to_string();
        self
    }

    pub fn with_description(mut self, description: &str) -> Self {
        self.description = Some(description.to_string());
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_param_schema(mut self, schema: serde_json::Value) -> Self {
        self.param_schema = Some(schema);
        self
    }

    pub fn with_out_schema(mut self, schema: serde_json::Value) -> Self {
        self.out_schema = Some(schema);
        self
    }

    pub async fn create(self, pool: &PgPool) -> Result<Trigger> {
        let input = trigger::CreateTriggerInput {
            r#ref: self.r#ref,
            pack: self.pack_id,
            pack_ref: self.pack_ref,
            label: self.label,
            description: self.description,
            enabled: self.enabled,
            param_schema: self.param_schema,
            event_config_schema: None,
            out_schema: self.out_schema,
            sensor: None,
            sensor_ref: None,
            is_adhoc: false,
            reference_visibility: Default::default(),
            reference_allowed_pack_refs: Vec::new(),
        };

        TriggerRepository::create(pool, input).await
    }
}

/// Fixture builder for Event
pub struct EventFixture {
    pub trigger_id: Option<i64>,
    pub trigger_ref: String,
    pub config: Option<serde_json::Value>,
    pub payload: Option<serde_json::Value>,
    pub source: Option<i64>,
    pub source_ref: Option<String>,
    pub rule: Option<i64>,
    pub rule_ref: Option<String>,
}

impl EventFixture {
    /// Create a new event fixture with the given trigger
    pub fn new(trigger_id: Option<i64>, trigger_ref: &str) -> Self {
        Self {
            trigger_id,
            trigger_ref: trigger_ref.to_string(),
            config: None,
            payload: None,
            source: None,
            source_ref: None,
            rule: None,
            rule_ref: None,
        }
    }

    /// Create a new event fixture with a unique trigger ref
    pub fn new_unique(trigger_id: Option<i64>, base_ref: &str) -> Self {
        let unique_ref = unique_event_ref(base_ref);
        Self {
            trigger_id,
            trigger_ref: unique_ref,
            config: None,
            payload: None,
            source: None,
            source_ref: None,
            rule: None,
            rule_ref: None,
        }
    }

    pub fn with_config(mut self, config: serde_json::Value) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = Some(payload);
        self
    }

    pub fn with_source(mut self, source_id: i64, source_ref: &str) -> Self {
        self.source = Some(source_id);
        self.source_ref = Some(source_ref.to_string());
        self
    }

    pub async fn create(self, pool: &PgPool) -> Result<event::Event> {
        use attune_common::repositories::event::{CreateEventInput, EventRepository};

        let input = CreateEventInput {
            trigger: self.trigger_id,
            trigger_ref: self.trigger_ref,
            config: self.config,
            payload: self.payload,
            trace_tag: None,
            source: self.source,
            source_ref: self.source_ref,
            rule: self.rule,
            rule_ref: self.rule_ref,
        };

        EventRepository::create(pool, input).await
    }
}

/// Fixture builder for Enforcement
pub struct EnforcementFixture {
    pub rule_id: Option<i64>,
    pub rule_ref: String,
    pub trigger_ref: String,
    pub config: Option<serde_json::Value>,
    pub event_id: Option<i64>,
    pub status: enums::EnforcementStatus,
    pub payload: serde_json::Value,
    pub condition: enums::EnforcementCondition,
    pub conditions: serde_json::Value,
}

impl EnforcementFixture {
    /// Create a new enforcement fixture
    pub fn new(rule_id: Option<i64>, rule_ref: &str, trigger_ref: &str) -> Self {
        Self {
            rule_id,
            rule_ref: rule_ref.to_string(),
            trigger_ref: trigger_ref.to_string(),
            config: None,
            event_id: None,
            status: enums::EnforcementStatus::Created,
            payload: json!({}),
            condition: enums::EnforcementCondition::All,
            conditions: json!([]),
        }
    }

    /// Create a new enforcement fixture with unique refs
    pub fn new_unique(rule_id: Option<i64>, base_rule_ref: &str, base_trigger_ref: &str) -> Self {
        let unique_rule_ref = unique_enforcement_ref(base_rule_ref);
        let unique_trigger_ref = unique_event_ref(base_trigger_ref);
        Self {
            rule_id,
            rule_ref: unique_rule_ref,
            trigger_ref: unique_trigger_ref,
            config: None,
            event_id: None,
            status: enums::EnforcementStatus::Created,
            payload: json!({}),
            condition: enums::EnforcementCondition::All,
            conditions: json!([]),
        }
    }

    pub fn with_config(mut self, config: serde_json::Value) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_event(mut self, event_id: i64) -> Self {
        self.event_id = Some(event_id);
        self
    }

    pub fn with_status(mut self, status: enums::EnforcementStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = payload;
        self
    }

    pub fn with_condition(mut self, condition: enums::EnforcementCondition) -> Self {
        self.condition = condition;
        self
    }

    pub fn with_conditions(mut self, conditions: serde_json::Value) -> Self {
        self.conditions = conditions;
        self
    }

    pub async fn create(self, pool: &PgPool) -> Result<event::Enforcement> {
        use attune_common::repositories::event::{CreateEnforcementInput, EnforcementRepository};

        let input = CreateEnforcementInput {
            rule: self.rule_id,
            rule_ref: self.rule_ref,
            trigger_ref: self.trigger_ref,
            config: self.config,
            event: self.event_id,
            status: self.status,
            payload: self.payload,
            condition: self.condition,
            conditions: self.conditions,
        };

        EnforcementRepository::create(pool, input).await
    }
}

/// Fixture builder for Inquiry
pub struct InquiryFixture {
    pub created_by_execution_id: i64,
    pub prompt: String,
    pub response_schema: Option<serde_json::Value>,
    pub response_options: Vec<inquiry::InquiryResponseOption>,
    pub assigned_to: Option<i64>,
    pub status: enums::InquiryStatus,
    pub response: Option<serde_json::Value>,
    pub timeout_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl InquiryFixture {
    /// Create a new inquiry fixture for the given execution
    pub fn new(created_by_execution_id: i64, prompt: &str) -> Self {
        Self {
            created_by_execution_id,
            prompt: prompt.to_string(),
            response_schema: None,
            response_options: vec![inquiry::InquiryResponseOption {
                r#ref: "continue".to_string(),
                label: "Continue".to_string(),
                style: inquiry::InquiryResponseOptionStyle::Default,
                response: json!({}),
            }],
            assigned_to: None,
            status: enums::InquiryStatus::Pending,
            response: None,
            timeout_at: None,
        }
    }

    /// Create a new inquiry fixture with a unique prompt
    pub fn new_unique(created_by_execution_id: i64, base_prompt: &str) -> Self {
        let unique_prompt = format!("{}_{}", base_prompt, unique_test_id());
        Self {
            created_by_execution_id,
            prompt: unique_prompt,
            response_schema: None,
            response_options: vec![inquiry::InquiryResponseOption {
                r#ref: "continue".to_string(),
                label: "Continue".to_string(),
                style: inquiry::InquiryResponseOptionStyle::Default,
                response: json!({}),
            }],
            assigned_to: None,
            status: enums::InquiryStatus::Pending,
            response: None,
            timeout_at: None,
        }
    }

    pub fn with_response_schema(mut self, schema: serde_json::Value) -> Self {
        self.response_schema = Some(schema);
        self
    }

    pub fn with_response_options(
        mut self,
        response_options: Vec<inquiry::InquiryResponseOption>,
    ) -> Self {
        self.response_options = response_options;
        self
    }

    pub fn with_assigned_to(mut self, identity_id: i64) -> Self {
        self.assigned_to = Some(identity_id);
        self
    }

    pub fn with_status(mut self, status: enums::InquiryStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_response(mut self, response: serde_json::Value) -> Self {
        self.response = Some(response);
        self
    }

    pub fn with_timeout_at(mut self, timeout_at: chrono::DateTime<chrono::Utc>) -> Self {
        self.timeout_at = Some(timeout_at);
        self
    }

    pub async fn create(self, pool: &PgPool) -> Result<inquiry::Inquiry> {
        use attune_common::repositories::inquiry::{CreateInquiryInput, InquiryRepository};

        let input = CreateInquiryInput {
            created_by_execution: self.created_by_execution_id,
            prompt: self.prompt,
            response_schema: self.response_schema,
            response_options: self.response_options,
            assigned_to: self.assigned_to,
            status: self.status,
            response: self.response,
            timeout_at: self.timeout_at,
        };

        InquiryRepository::create(pool, input).await
    }
}

/// Fixture builder for Identity
pub struct IdentityFixture {
    pub login: String,
    pub display_name: Option<String>,
    pub attributes: serde_json::Value,
}

impl IdentityFixture {
    /// Create a new identity fixture with the given login
    pub fn new(login: &str) -> Self {
        Self {
            login: login.to_string(),
            display_name: Some(login.to_string()),
            attributes: json!({}),
        }
    }

    /// Create a new identity fixture with a unique login to avoid test collisions
    pub fn new_unique(base_login: &str) -> Self {
        let unique_login = unique_identity_username(base_login);
        Self {
            login: unique_login,
            display_name: Some(base_login.to_string()),
            attributes: json!({}),
        }
    }

    pub fn with_display_name(mut self, display_name: &str) -> Self {
        self.display_name = Some(display_name.to_string());
        self
    }

    pub fn with_attributes(mut self, attributes: serde_json::Value) -> Self {
        self.attributes = attributes;
        self
    }

    pub async fn create(self, pool: &PgPool) -> Result<Identity> {
        let input = identity::CreateIdentityInput {
            login: self.login,
            display_name: self.display_name,
            password_hash: None,
            attributes: self.attributes,
        };

        IdentityRepository::create(pool, input).await
    }
}

/// Fixture builder for Runtime
pub struct RuntimeFixture {
    pub pack_id: Option<i64>,
    pub pack_ref: Option<String>,
    pub r#ref: String,
    pub description: Option<String>,
    pub name: String,
    pub distributions: serde_json::Value,
    pub installation: Option<serde_json::Value>,
    pub execution_config: serde_json::Value,
}

impl RuntimeFixture {
    /// Create a new runtime fixture with the given pack and name
    pub fn new(pack_id: Option<i64>, pack_ref: Option<String>, name: &str) -> Self {
        let full_ref = if let Some(p_ref) = &pack_ref {
            format!("{}.{}", p_ref, name)
        } else {
            format!("core.{}", name)
        };

        Self {
            pack_id,
            pack_ref,
            r#ref: full_ref,
            description: Some(format!("Test runtime: {}", name)),
            name: name.to_string(),
            distributions: json!({
                "linux": { "supported": true },
                "darwin": { "supported": true }
            }),
            installation: None,
            execution_config: json!({
                "interpreter": {
                    "binary": "/bin/bash",
                    "args": [],
                    "file_extension": ".sh"
                }
            }),
        }
    }

    /// Create a new runtime fixture with a unique name to avoid test collisions
    pub fn new_unique(pack_id: Option<i64>, pack_ref: Option<String>, base_name: &str) -> Self {
        let unique_name = unique_runtime_name(base_name);

        let full_ref = if let Some(p_ref) = &pack_ref {
            format!("{}.{}", p_ref, unique_name)
        } else {
            format!("core.{}", unique_name)
        };

        Self {
            pack_id,
            pack_ref,
            r#ref: full_ref,
            description: Some(format!("Test runtime: {}", base_name)),
            name: unique_name,
            distributions: json!({
                "linux": { "supported": true },
                "darwin": { "supported": true }
            }),
            installation: None,
            execution_config: json!({
                "interpreter": {
                    "binary": "/bin/bash",
                    "args": [],
                    "file_extension": ".sh"
                }
            }),
        }
    }

    pub fn with_description(mut self, description: &str) -> Self {
        self.description = Some(description.to_string());
        self
    }

    pub fn with_distributions(mut self, distributions: serde_json::Value) -> Self {
        self.distributions = distributions;
        self
    }

    pub fn with_installation(mut self, installation: serde_json::Value) -> Self {
        self.installation = Some(installation);
        self
    }

    pub async fn create(self, pool: &PgPool) -> Result<Runtime> {
        let input = runtime::CreateRuntimeInput {
            r#ref: self.r#ref,
            pack: self.pack_id,
            pack_ref: self.pack_ref,
            description: self.description,
            name: self.name,
            aliases: vec![],
            distributions: self.distributions,
            installation: self.installation,
            execution_config: self.execution_config,
            auto_detected: false,
            detection_config: serde_json::json!({}),
        };

        RuntimeRepository::create(pool, input).await
    }
}

/// Fixture builder for Sensor
pub struct SensorFixture {
    pub pack_id: Option<i64>,
    pub pack_ref: Option<String>,
    pub r#ref: String,
    pub label: String,
    pub description: String,
    pub entrypoint: String,
    pub runtime_id: i64,
    pub runtime_ref: String,
    pub enabled: bool,
    pub param_schema: Option<serde_json::Value>,
}

impl SensorFixture {
    /// Create a new sensor fixture with the given pack, runtime and sensor name
    pub fn new(
        pack_id: Option<i64>,
        pack_ref: Option<String>,
        runtime_id: i64,
        runtime_ref: String,
        sensor_name: &str,
    ) -> Self {
        let full_ref = if let Some(p_ref) = &pack_ref {
            format!("{}.{}", p_ref, sensor_name)
        } else {
            format!("core.{}", sensor_name)
        };

        Self {
            pack_id,
            pack_ref,
            r#ref: full_ref,
            label: sensor_name.replace('_', " ").to_string(),
            description: format!("Test sensor: {}", sensor_name),
            entrypoint: format!("sensors/{}.py", sensor_name),
            runtime_id,
            runtime_ref,
            enabled: true,
            param_schema: None,
        }
    }

    /// Create a new sensor fixture with a unique name to avoid test collisions
    pub fn new_unique(
        pack_id: Option<i64>,
        pack_ref: Option<String>,
        runtime_id: i64,
        runtime_ref: String,
        base_name: &str,
    ) -> Self {
        let unique_name = unique_sensor_name(base_name);
        let full_ref = if let Some(p_ref) = &pack_ref {
            format!("{}.{}", p_ref, unique_name)
        } else {
            format!("core.{}", unique_name)
        };

        Self {
            pack_id,
            pack_ref,
            r#ref: full_ref,
            label: base_name.replace('_', " ").to_string(),
            description: format!("Test sensor: {}", base_name),
            entrypoint: format!("sensors/{}.py", base_name),
            runtime_id,
            runtime_ref,
            enabled: true,
            param_schema: None,
        }
    }

    pub fn with_label(mut self, label: &str) -> Self {
        self.label = label.to_string();
        self
    }

    pub fn with_description(mut self, description: &str) -> Self {
        self.description = description.to_string();
        self
    }

    pub fn with_entrypoint(mut self, entrypoint: &str) -> Self {
        self.entrypoint = entrypoint.to_string();
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_param_schema(mut self, schema: serde_json::Value) -> Self {
        self.param_schema = Some(schema);
        self
    }

    pub async fn create(self, pool: &PgPool) -> Result<Sensor> {
        use attune_common::repositories::trigger::CreateSensorInput;

        let input = CreateSensorInput {
            r#ref: self.r#ref,
            pack: self.pack_id,
            pack_ref: self.pack_ref,
            label: self.label,
            description: Some(self.description),
            entrypoint: self.entrypoint,
            runtime: self.runtime_id,
            runtime_ref: self.runtime_ref,
            runtime_version_constraint: None,
            enabled: self.enabled,
            param_schema: self.param_schema,
            config: None,
            worker_selector: serde_json::json!({}),
            worker_tolerations: serde_json::json!([]),
            worker_affinity: serde_json::json!({}),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            log_retention_policy: None,
            log_retention_limit: None,
        };

        SensorRepository::create(pool, input).await
    }
}

/// Fixture builder for Key
pub struct KeyFixture {
    pub local_ref: String,
    pub owner_type: enums::OwnerType,
    pub owner_identity: Option<i64>,
    pub owner_pack: Option<i64>,
    pub owner_pack_ref: Option<String>,
    pub owner_action: Option<i64>,
    pub owner_action_ref: Option<String>,
    pub owner_sensor: Option<i64>,
    pub owner_sensor_ref: Option<String>,
    pub name: String,
    pub encrypted: bool,
    pub encryption_key_hash: Option<String>,
    pub value: serde_json::Value,
}

impl KeyFixture {
    /// Create a new key fixture for system owner
    pub fn new_system(name: &str, value: &str) -> Self {
        Self {
            local_ref: name.to_string(),
            owner_type: enums::OwnerType::System,
            owner_identity: None,
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: name.to_string(),
            encrypted: false,
            encryption_key_hash: None,
            value: serde_json::json!(value),
        }
    }

    /// Create a new key fixture with unique name for system owner
    pub fn new_system_unique(base_name: &str, value: &str) -> Self {
        let unique_name = unique_key_name(base_name);
        Self {
            local_ref: unique_name.clone(),
            owner_type: enums::OwnerType::System,
            owner_identity: None,
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: unique_name,
            encrypted: false,
            encryption_key_hash: None,
            value: serde_json::json!(value),
        }
    }

    /// Create a new key fixture for identity owner
    pub fn new_identity(identity_id: i64, name: &str, value: &str) -> Self {
        Self {
            local_ref: name.to_string(),
            owner_type: enums::OwnerType::Identity,
            owner_identity: Some(identity_id),
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: name.to_string(),
            encrypted: false,
            encryption_key_hash: None,
            value: serde_json::json!(value),
        }
    }

    /// Create a new key fixture with unique name for identity owner
    pub fn new_identity_unique(identity_id: i64, base_name: &str, value: &str) -> Self {
        let unique_name = unique_key_name(base_name);
        Self {
            local_ref: unique_name.clone(),
            owner_type: enums::OwnerType::Identity,
            owner_identity: Some(identity_id),
            owner_pack: None,
            owner_pack_ref: None,
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: unique_name,
            encrypted: false,
            encryption_key_hash: None,
            value: serde_json::json!(value),
        }
    }

    /// Create a new key fixture for pack owner
    pub fn new_pack(pack_id: i64, pack_ref: &str, name: &str, value: &str) -> Self {
        Self {
            local_ref: name.to_string(),
            owner_type: enums::OwnerType::Pack,
            owner_identity: None,
            owner_pack: Some(pack_id),
            owner_pack_ref: Some(pack_ref.to_string()),
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: name.to_string(),
            encrypted: false,
            encryption_key_hash: None,
            value: serde_json::json!(value),
        }
    }

    /// Create a new key fixture with unique name for pack owner
    pub fn new_pack_unique(pack_id: i64, pack_ref: &str, base_name: &str, value: &str) -> Self {
        let unique_name = unique_key_name(base_name);
        Self {
            local_ref: unique_name.clone(),
            owner_type: enums::OwnerType::Pack,
            owner_identity: None,
            owner_pack: Some(pack_id),
            owner_pack_ref: Some(pack_ref.to_string()),
            owner_action: None,
            owner_action_ref: None,
            owner_sensor: None,
            owner_sensor_ref: None,
            name: unique_name,
            encrypted: false,
            encryption_key_hash: None,
            value: serde_json::json!(value),
        }
    }

    pub fn with_encrypted(mut self, encrypted: bool) -> Self {
        self.encrypted = encrypted;
        self
    }

    pub fn with_encryption_key_hash(mut self, hash: &str) -> Self {
        self.encryption_key_hash = Some(hash.to_string());
        self
    }

    pub fn with_value(mut self, value: &str) -> Self {
        self.value = serde_json::json!(value);
        self
    }

    fn into_input(self) -> key::CreateKeyInput {
        key::CreateKeyInput {
            local_ref: self.local_ref,
            owner_type: self.owner_type,
            owner_identity: self.owner_identity,
            owner_pack: self.owner_pack,
            owner_pack_ref: self.owner_pack_ref,
            owner_action: self.owner_action,
            owner_action_ref: self.owner_action_ref,
            owner_sensor: self.owner_sensor,
            owner_sensor_ref: self.owner_sensor_ref,
            name: self.name,
            encrypted: self.encrypted,
            encryption_key_hash: self.encryption_key_hash,
            value: self.value,
        }
    }

    pub async fn create(self, pool: &PgPool) -> Result<Key> {
        KeyRepository::create(pool, self.into_input()).await
    }

    /// The fixture value is plaintext; identity is reserved before encryption.
    pub async fn create_encrypted(self, pool: &PgPool, master: &str) -> Result<Key> {
        let mut input = self.into_input();
        input.encrypted = true;
        input.encryption_key_hash = None;
        KeyRepository::create_encrypted_in_pool(pool, input, master).await
    }
}
