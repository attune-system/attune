//! Pack Environment Manager
//!
//! Manages isolated runtime environments for each pack to ensure dependency isolation.
//! Each pack gets its own environment per runtime (e.g., /opt/attune/packenvs/mypack/python/).
//!
//! This prevents dependency conflicts when multiple packs use the same runtime but require
//! different versions of libraries.

use crate::config::Config;
use crate::error::{Error, Result};
use crate::models::{Runtime, RuntimeVersion};
use crate::repositories::action::ActionRepository;
use crate::repositories::{pack::PackRepository, runtime::RuntimeRepository};
use crate::repositories::{FindById as _, FindByRef as _};
use crate::runtime_detection::normalize_runtime_name;
use crate::runtime_paths::{
    checked_path_exists, lock_legacy_install, remove_environment_directory,
    try_write_runtime_environment, validate_environment_path, RuntimeEnvironmentLock,
    RuntimeEnvironmentWriter,
};
use crate::runtime_setup_process::{SetupProcessExit, SetupProcessTree};
use regex::Regex;
use serde_json::Value as JsonValue;
use sqlx::{postgres::PgRow, PgPool, Postgres, Row, Transaction, Type};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;
use tracing::{debug, error, info, warn};

const LEGACY_INSTALL_LEASE_SECS: i64 = 120;
const LEGACY_INSTALL_RENEW_INTERVAL: Duration = Duration::from_secs(30);
const LEGACY_INSTALLER_TIMEOUT: Duration = Duration::from_secs(300);

/// Status of a pack environment
#[derive(Debug, Clone, Copy, PartialEq, Eq, Type)]
#[sqlx(type_name = "pack_environment_status_enum", rename_all = "lowercase")]
pub enum PackEnvironmentStatus {
    Pending,
    Installing,
    Ready,
    Failed,
    Outdated,
}

impl PackEnvironmentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Installing => "installing",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Outdated => "outdated",
        }
    }

    pub fn parse_status(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "installing" => Some(Self::Installing),
            "ready" => Some(Self::Ready),
            "failed" => Some(Self::Failed),
            "outdated" => Some(Self::Outdated),
            _ => None,
        }
    }
}

/// Pack environment record
#[derive(Debug, Clone)]
pub struct PackEnvironment {
    pub id: i64,
    pub pack: i64,
    pub pack_ref: String,
    pub runtime: i64,
    pub runtime_ref: String,
    pub env_path: String,
    pub status: PackEnvironmentStatus,
    pub installed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_verified: Option<chrono::DateTime<chrono::Utc>>,
    pub install_log: Option<String>,
    pub install_error: Option<String>,
    pub metadata: JsonValue,
}

/// Version-aware coordination record for a shared pack runtime environment.
#[derive(Debug, Clone)]
pub struct CoordinatedPackEnvironment {
    pub id: i64,
    pub pack: i64,
    pub pack_ref: String,
    pub runtime: i64,
    pub runtime_ref: String,
    pub runtime_version: Option<i64>,
    pub runtime_version_text: Option<String>,
    pub env_key: String,
    pub env_path: String,
    pub status: PackEnvironmentStatus,
    pub manifest_checksum: Option<String>,
    pub claimed_by_worker: Option<i64>,
    pub claim_expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub installed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_verified: Option<chrono::DateTime<chrono::Utc>>,
    pub install_log: Option<String>,
    pub install_error: Option<String>,
    pub metadata: JsonValue,
    pub updated: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub struct UpsertCoordinatedEnvironmentInput<'a> {
    pub pack_id: i64,
    pub pack_ref: &'a str,
    pub runtime_id: i64,
    pub runtime_ref: &'a str,
    pub runtime_version: Option<&'a RuntimeVersion>,
    pub env_path: &'a Path,
    pub manifest_checksum: Option<&'a str>,
}

/// Installer action definition
#[derive(Debug, Clone)]
pub struct InstallerAction {
    pub name: String,
    pub description: Option<String>,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub order: i32,
    pub optional: bool,
    pub condition: Option<JsonValue>,
}

/// Pack environment manager
#[derive(Clone)]
pub struct PackEnvironmentManager {
    pool: PgPool,
    base_path: PathBuf,
}

impl PackEnvironmentManager {
    /// Create a new pack environment manager
    pub fn new(pool: PgPool, config: &Config) -> Self {
        let base_path = PathBuf::from(&config.runtime_envs_dir);

        Self { pool, base_path }
    }

    /// Create a new pack environment manager with custom base path
    pub fn with_base_path(pool: PgPool, base_path: PathBuf) -> Self {
        Self { pool, base_path }
    }

    fn pack_environment_from_row(row: &PgRow) -> Result<PackEnvironment> {
        Ok(PackEnvironment {
            id: row.try_get("id")?,
            pack: row.try_get("pack")?,
            pack_ref: row.try_get("pack_ref")?,
            runtime: row.try_get("runtime")?,
            runtime_ref: row.try_get("runtime_ref")?,
            env_path: row.try_get("env_path")?,
            status: row.try_get("status")?,
            installed_at: row.try_get("installed_at")?,
            last_verified: row.try_get("last_verified")?,
            install_log: row.try_get("install_log")?,
            install_error: row.try_get("install_error")?,
            metadata: row.try_get("metadata")?,
        })
    }

    fn coordinated_environment_from_row(row: &PgRow) -> Result<CoordinatedPackEnvironment> {
        Ok(CoordinatedPackEnvironment {
            id: row.try_get("id")?,
            pack: row.try_get("pack")?,
            pack_ref: row.try_get("pack_ref")?,
            runtime: row.try_get("runtime")?,
            runtime_ref: row.try_get("runtime_ref")?,
            runtime_version: row.try_get("runtime_version")?,
            runtime_version_text: row.try_get("runtime_version_text")?,
            env_key: row.try_get("env_key")?,
            env_path: row.try_get("env_path")?,
            status: row.try_get("status")?,
            manifest_checksum: row.try_get("manifest_checksum")?,
            claimed_by_worker: row.try_get("claimed_by_worker")?,
            claim_expires_at: row.try_get("claim_expires_at")?,
            installed_at: row.try_get("installed_at")?,
            last_verified: row.try_get("last_verified")?,
            install_log: row.try_get("install_log")?,
            install_error: row.try_get("install_error")?,
            metadata: row.try_get("metadata")?,
            updated: row.try_get("updated")?,
        })
    }

    /// Create or update a pack environment
    pub async fn ensure_environment(
        &self,
        pack_id: i64,
        pack_ref: &str,
        runtime_id: i64,
        runtime_ref: &str,
        pack_path: &Path,
    ) -> Result<PackEnvironment> {
        info!(
            "Ensuring environment for pack '{}' with runtime '{}'",
            pack_ref, runtime_ref
        );

        let mut tx = self.pool.begin().await?;
        PackRepository::acquire_mutation_lock(&mut tx, pack_ref).await?;
        let pack = PackRepository::find_by_id(&mut *tx, pack_id)
            .await?
            .ok_or_else(|| Error::not_found("pack", "id", pack_id.to_string()))?;
        if pack.r#ref != pack_ref {
            return Err(Error::validation(
                "Legacy environment pack does not match its reference",
            ));
        }
        if let Some((env, active_claim)) =
            Self::lock_legacy_environment(&mut tx, pack_id, runtime_id).await?
        {
            let admitted_path = env.env_path.is_empty()
                || self
                    .validate_legacy_destination(pack_ref, Path::new(&env.env_path))
                    .is_ok();
            if active_claim {
                return if admitted_path {
                    Ok(env)
                } else {
                    Err(Error::validation(
                        "An installer still owns the previous environment",
                    ))
                };
            }
            if admitted_path && env.status == PackEnvironmentStatus::Ready {
                return Ok(env);
            }
            if !admitted_path {
                info!(
                    pack_ref,
                    runtime_ref, "Replacing an out-of-scope legacy environment record"
                );
            }
        }

        let runtime = Self::get_runtime(&mut *tx, runtime_id).await?;
        if !self.runtime_requires_environment(&runtime)? {
            let _filesystem_lock = lock_legacy_install(&self.base_path, pack_ref, false)?;
            let env =
                Self::create_no_op_environment(&mut tx, pack_id, pack_ref, runtime_id, runtime_ref)
                    .await?;
            tx.commit().await?;
            return Ok(env);
        }

        let env_path = self.calculate_env_path(pack_ref, &runtime)?;
        let filesystem_lock = lock_legacy_install(&self.base_path, pack_ref, true)?
            .ok_or_else(|| Error::Internal("Missing legacy filesystem installation lock".into()))?;
        let destination_lock = try_write_runtime_environment(&self.base_path, &env_path)?
            .ok_or_else(|| {
                Error::InvalidState("Runtime environment is busy or awaiting setup cleanup".into())
            })?;
        let attempt = uuid::Uuid::new_v4().to_string();
        let pack_env = Self::claim_legacy_environment(
            &mut tx,
            pack_id,
            pack_ref,
            runtime_id,
            runtime_ref,
            &env_path,
            &attempt,
        )
        .await?;
        tx.commit().await?;

        // This owner keeps both the lease and filesystem lock until installation
        // finishes, even if the original request stops waiting.
        let manager = self.clone();
        let pack_path = pack_path.to_owned();
        tokio::spawn(async move {
            manager
                .run_legacy_install(
                    pack_env,
                    runtime,
                    pack_path,
                    attempt,
                    (filesystem_lock, destination_lock),
                )
                .await
        })
        .await
        .map_err(|error| Error::Internal(format!("Legacy installer task failed: {error}")))?
    }

    async fn run_legacy_install(
        self,
        pack_env: PackEnvironment,
        runtime: Runtime,
        pack_path: PathBuf,
        attempt: String,
        locks: (RuntimeEnvironmentLock, RuntimeEnvironmentWriter),
    ) -> Result<PackEnvironment> {
        let id = pack_env.id;
        let installer = self.clone();
        let runtime_handle = tokio::runtime::Handle::current();
        let mut task = tokio::task::spawn_blocking(move || {
            let mut log = String::new();
            let env_path = Path::new(&pack_env.env_path);
            let result = locks.1.mark_pending().and_then(|()| {
                let mut progress = LegacyInstallProgress {
                    destination_touched: false,
                    process_exit: None,
                };
                let installed = runtime_handle.block_on(installer.install_environment(
                    &pack_env, &runtime, &pack_path, &mut log, &mut progress,
                ));
                if progress.process_exit == Some(SetupProcessExit::Unconfirmed) {
                    warn!(path = %env_path.display(), "Retained legacy environment pending confirmed installer shutdown");
                    return installed;
                }
                let cleanup = if installed.is_err() && progress.destination_touched {
                    remove_environment_directory(&installer.base_path, env_path)
                } else {
                    Ok(())
                };
                let cleared = cleanup.and_then(|()| locks.1.clear_pending());
                if let Err(error) = &cleared {
                    warn!(path = %env_path.display(), %error, "Could not clean up legacy installation");
                }
                installed.and(cleared)
            });
            (result, log, locks)
        });
        let mut renew = tokio::time::interval_at(
            tokio::time::Instant::now() + LEGACY_INSTALL_RENEW_INTERVAL,
            LEGACY_INSTALL_RENEW_INTERVAL,
        );
        renew.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let (result, log, _locks) = loop {
            tokio::select! {
                completed = &mut task => {
                    break completed.map_err(|error| Error::Internal(format!("Legacy installer worker failed: {error}")))?;
                }
                _ = renew.tick() => {
                    let renewed = tokio::time::timeout(Duration::from_secs(10), self.renew_legacy_claim(id, &attempt)).await;
                    match renewed {
                        Ok(Ok(true)) => {}
                        outcome => warn!(id, ?outcome, "Could not renew legacy installation claim"),
                    }
                }
            }
        };
        // Record only this attempt's result. The original error is still the
        // caller's result when the status write also fails.
        let stored = self
            .finish_legacy_claim(id, &attempt, &log, result.as_ref().err())
            .await;
        if let Err(error) = result {
            if let Err(status_error) = stored {
                warn!(id, %status_error, "Failed to record environment installation error");
            }
            return Err(error);
        }
        stored
    }

    async fn renew_legacy_claim(&self, id: i64, attempt: &str) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE pack_environment
             SET claim_expires_at = clock_timestamp() + ($3 * INTERVAL '1 second')
             WHERE id = $1 AND status = 'installing' AND claimed_by_worker IS NULL
               AND metadata->>'legacy_install_attempt' = $2 AND claim_expires_at > clock_timestamp()",
        )
        .bind(id)
        .bind(attempt)
        .bind(LEGACY_INSTALL_LEASE_SECS)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() != 0)
    }

    async fn finish_legacy_claim(
        &self,
        id: i64,
        attempt: &str,
        install_log: &str,
        install_error: Option<&Error>,
    ) -> Result<PackEnvironment> {
        let row = sqlx::query(
            "UPDATE pack_environment
             SET status = CASE WHEN $4::text IS NULL THEN 'ready'::pack_environment_status_enum
                               ELSE 'failed'::pack_environment_status_enum END,
                 installed_at = CASE WHEN $4 IS NULL THEN NOW() ELSE installed_at END,
                 last_verified = CASE WHEN $4 IS NULL THEN NOW() ELSE last_verified END,
                 install_log = $3, install_error = $4,
                 claim_expires_at = NULL, metadata = metadata - 'legacy_install_attempt'
             WHERE id = $1 AND status = 'installing' AND claimed_by_worker IS NULL
               AND metadata->>'legacy_install_attempt' = $2 AND claim_expires_at > clock_timestamp()
             RETURNING id, pack, pack_ref, runtime, runtime_ref, env_path, status,
                       installed_at, last_verified, install_log, install_error, metadata",
        )
        .bind(id)
        .bind(attempt)
        .bind(install_log)
        .bind(install_error.map(ToString::to_string))
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| {
            Error::validation("Legacy installation no longer owns the environment record")
        })?;
        Self::pack_environment_from_row(&row)
    }

    async fn lock_legacy_environment(
        tx: &mut Transaction<'_, Postgres>,
        pack_id: i64,
        runtime_id: i64,
    ) -> Result<Option<(PackEnvironment, bool)>> {
        let row = sqlx::query(
            "SELECT id, pack, pack_ref, runtime, runtime_ref, env_path, status, installed_at,
                    last_verified, install_log, install_error, metadata,
                    COALESCE(status = 'installing' AND claim_expires_at > clock_timestamp(), FALSE) AS active_claim
             FROM pack_environment
             WHERE pack = $1 AND runtime = $2 AND runtime_version IS NULL
             FOR UPDATE",
        )
        .bind(pack_id)
        .bind(runtime_id)
        .fetch_optional(&mut **tx)
        .await?;
        row.map(|row| {
            Ok((
                Self::pack_environment_from_row(&row)?,
                row.try_get("active_claim")?,
            ))
        })
        .transpose()
    }

    /// Get an existing pack environment
    pub async fn get_environment(
        &self,
        pack_id: i64,
        runtime_id: i64,
    ) -> Result<Option<PackEnvironment>> {
        let row = sqlx::query(
            r#"
            SELECT id, pack, pack_ref, runtime, runtime_ref, env_path, status,
                   installed_at, last_verified, install_log, install_error, metadata
            FROM pack_environment
            WHERE pack = $1 AND runtime = $2 AND runtime_version IS NULL
            "#,
        )
        .bind(pack_id)
        .bind(runtime_id)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(row) = row {
            Ok(Some(Self::pack_environment_from_row(&row)?))
        } else {
            Ok(None)
        }
    }

    /// Get the executable path for a pack environment
    pub async fn get_executable_path(
        &self,
        pack_id: i64,
        runtime_id: i64,
        executable_name: &str,
    ) -> Result<Option<String>> {
        let env = match self.get_environment(pack_id, runtime_id).await? {
            Some(e) => e,
            None => return Ok(None),
        };

        if env.status != PackEnvironmentStatus::Ready {
            return Ok(None);
        }

        // Get runtime to check executable templates
        let runtime = Self::get_runtime(&self.pool, runtime_id).await?;

        let executable_path =
            if let Some(templates) = runtime.installers.get("executable_templates") {
                if let Some(template) = templates.get(executable_name) {
                    if let Some(template_str) = template.as_str() {
                        self.resolve_template(
                            template_str,
                            &env.pack_ref,
                            &env.runtime_ref,
                            &env.env_path,
                            "",
                        )?
                    } else {
                        return Ok(None);
                    }
                } else {
                    return Ok(None);
                }
            } else {
                return Ok(None);
            };

        Ok(Some(executable_path))
    }

    /// Delete a pack environment
    pub async fn delete_environment(&self, pack_id: i64, runtime_id: i64) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let Some(pack) = PackRepository::find_by_id(&mut *tx, pack_id).await? else {
            return Ok(());
        };
        PackRepository::acquire_mutation_lock(&mut tx, &pack.r#ref).await?;
        let Some((env, active_claim)) =
            Self::lock_legacy_environment(&mut tx, pack_id, runtime_id).await?
        else {
            return Ok(());
        };
        if active_claim {
            return Err(Error::validation("An installer still owns the environment"));
        }
        let _filesystem_lock = lock_legacy_install(&self.base_path, &pack.r#ref, false)?;
        if !env.env_path.is_empty() {
            let path = Path::new(&env.env_path);
            match self.validate_legacy_destination(&pack.r#ref, path) {
                Ok(()) => {
                    let _destination_lock = try_write_runtime_environment(&self.base_path, path)?
                        .ok_or_else(|| {
                        Error::InvalidState(
                            "Runtime environment is busy or awaiting setup cleanup".into(),
                        )
                    })?;
                    remove_environment_directory(&self.base_path, path)?;
                }
                Err(error) => {
                    warn!(pack_id, runtime_id, %error, "Removing only the out-of-scope legacy environment record");
                }
            }
        }

        sqlx::query("DELETE FROM pack_environment WHERE id = $1")
            .bind(env.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Verify an environment is still functional
    pub async fn verify_environment(&self, pack_id: i64, runtime_id: i64) -> Result<bool> {
        let env = match self.get_environment(pack_id, runtime_id).await? {
            Some(e) => e,
            None => return Ok(false),
        };

        if env.status != PackEnvironmentStatus::Ready {
            return Ok(false);
        }

        // Check if directory exists
        let env_path = PathBuf::from(&env.env_path);
        if !env.env_path.is_empty() {
            if !absolute_installer_path(&env_path)?
                .starts_with(absolute_installer_path(&self.base_path)?)
            {
                return Ok(false);
            }
            self.validate_legacy_destination(&env.pack_ref, &env_path)?;
        }
        if !env_path.exists() {
            warn!("Environment path does not exist: {}", env.env_path);
            self.mark_environment_outdated(&env).await?;
            return Ok(false);
        }

        // Update last_verified timestamp
        let result = sqlx::query(
            "UPDATE pack_environment SET last_verified = NOW() \
             WHERE id = $1 AND status = 'ready' AND env_path = $2 \
               AND installed_at IS NOT DISTINCT FROM $3",
        )
        .bind(env.id)
        .bind(&env.env_path)
        .bind(env.installed_at)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// List all environments for a pack
    pub async fn list_pack_environments(&self, pack_id: i64) -> Result<Vec<PackEnvironment>> {
        let rows = sqlx::query(
            r#"
            SELECT id, pack, pack_ref, runtime, runtime_ref, env_path, status,
                   installed_at, last_verified, install_log, install_error, metadata
            FROM pack_environment
            WHERE pack = $1
            AND runtime_version IS NULL
            ORDER BY runtime_ref
            "#,
        )
        .bind(pack_id)
        .fetch_all(&self.pool)
        .await?;

        let mut environments = Vec::new();
        for row in rows {
            environments.push(Self::pack_environment_from_row(&row)?);
        }

        Ok(environments)
    }

    pub async fn list_pack_environment_paths_in_transaction(
        tx: &mut Transaction<'_, Postgres>,
        pack_id: i64,
    ) -> Result<Vec<PathBuf>> {
        let paths = sqlx::query_scalar::<_, String>(
            r#"
            SELECT DISTINCT owned.env_path
            FROM pack_environment owned
            WHERE owned.pack = $1
              AND NOT EXISTS (
                  SELECT 1
                  FROM pack_environment shared
                  WHERE shared.pack != $1
                    AND shared.env_path = owned.env_path
              )
            ORDER BY owned.env_path
            "#,
        )
        .bind(pack_id)
        .fetch_all(&mut **tx)
        .await?;

        Ok(paths.into_iter().map(PathBuf::from).collect())
    }

    // ========================================================================
    // Private helper methods
    // ========================================================================

    async fn get_runtime<'a>(
        executor: impl sqlx::Executor<'a, Database = Postgres> + 'a,
        runtime_id: i64,
    ) -> Result<Runtime> {
        RuntimeRepository::find_by_id_including_retired(executor, runtime_id)
            .await?
            .ok_or_else(|| Error::not_found("runtime", "id", runtime_id.to_string()))
    }

    fn runtime_requires_environment(&self, runtime: &Runtime) -> Result<bool> {
        if let Some(requires) = runtime.installers.get("requires_environment") {
            Ok(requires.as_bool().unwrap_or(true))
        } else {
            // Default: if there are installers, environment is required
            if let Some(installers) = runtime.installers.get("installers") {
                if let Some(arr) = installers.as_array() {
                    Ok(!arr.is_empty())
                } else {
                    Ok(false)
                }
            } else {
                Ok(false)
            }
        }
    }

    fn calculate_env_path(&self, pack_ref: &str, runtime: &Runtime) -> Result<PathBuf> {
        const PACK_RELATIVE_TEMPLATE: &str = "{pack_ref}/{runtime_name_lower}";
        let runtime_name_lower = runtime.name.to_lowercase();
        let template = runtime
            .installers
            .get("base_path_template")
            .and_then(|v| v.as_str())
            .unwrap_or(PACK_RELATIVE_TEMPLATE);
        // The migration-seeded platform defaults predate the configurable root.
        let template = if matches!(
            runtime.r#ref.as_str(),
            "core.python" | "core.nodejs" | "core.shell" | "core.native"
        ) && template == "/opt/attune/packenvs/{pack_ref}/{runtime_name_lower}"
        {
            PACK_RELATIVE_TEMPLATE
        } else {
            template
        };

        let path_str = template
            .replace("{pack_ref}", pack_ref)
            .replace("{runtime_ref}", &runtime.r#ref)
            .replace("{runtime_name_lower}", &runtime_name_lower);

        let path = resolve_env_path(&self.base_path, &path_str)?;
        self.validate_legacy_destination(pack_ref, &path)?;
        Ok(path)
    }

    fn validate_legacy_destination(&self, pack_ref: &str, path: &Path) -> Result<()> {
        crate::runtime_paths::validate_legacy_pack_namespace(pack_ref)?;
        validate_environment_path(&self.base_path, path)?;
        let base = absolute_installer_path(&self.base_path)?.join(pack_ref);
        let normalized = absolute_installer_path(path)?;
        if !normalized.starts_with(&base) || normalized == base {
            return Err(Error::validation(
                "Legacy installer destination must remain under its pack namespace",
            ));
        }
        Ok(())
    }

    async fn claim_legacy_environment(
        tx: &mut Transaction<'_, Postgres>,
        pack_id: i64,
        pack_ref: &str,
        runtime_id: i64,
        runtime_ref: &str,
        env_path: &Path,
        attempt: &str,
    ) -> Result<PackEnvironment> {
        let env_path_str = env_path.to_string_lossy().to_string();

        let row = sqlx::query(
            r#"
            INSERT INTO pack_environment (
                pack, pack_ref, runtime, runtime_ref, runtime_version, runtime_version_text,
                env_path, status, claim_expires_at, metadata
            )
            VALUES ($1, $2, $3, $4, NULL, NULL, $5, 'installing',
                    clock_timestamp() + ($7 * INTERVAL '1 second'),
                    jsonb_build_object('legacy_install_attempt', $6::text))
            ON CONFLICT (env_key)
            DO UPDATE SET
                env_path = EXCLUDED.env_path,
                status = 'installing',
                manifest_checksum = NULL,
                claimed_by_worker = NULL,
                claim_expires_at = EXCLUDED.claim_expires_at,
                metadata = COALESCE(pack_environment.metadata, '{}'::jsonb) || EXCLUDED.metadata,
                install_log = NULL,
                install_error = NULL,
                updated = NOW()
            WHERE NOT COALESCE(pack_environment.status = 'installing'
                AND pack_environment.claim_expires_at > clock_timestamp(), FALSE)
            RETURNING id, pack, pack_ref, runtime, runtime_ref, env_path, status,
                      installed_at, last_verified, install_log, install_error, metadata
            "#,
        )
        .bind(pack_id)
        .bind(pack_ref)
        .bind(runtime_id)
        .bind(runtime_ref)
        .bind(&env_path_str)
        .bind(attempt)
        .bind(LEGACY_INSTALL_LEASE_SECS)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| Error::validation("An installer still owns the environment"))?;

        Self::pack_environment_from_row(&row)
    }

    async fn create_no_op_environment(
        tx: &mut Transaction<'_, Postgres>,
        pack_id: i64,
        pack_ref: &str,
        runtime_id: i64,
        runtime_ref: &str,
    ) -> Result<PackEnvironment> {
        let row = sqlx::query(
            r#"
            INSERT INTO pack_environment (
                pack, pack_ref, runtime, runtime_ref, runtime_version, runtime_version_text,
                env_path, status, installed_at
            )
            VALUES ($1, $2, $3, $4, NULL, NULL, '', 'ready', NOW())
            ON CONFLICT (env_key)
            DO UPDATE SET env_path = '', status = 'ready', claimed_by_worker = NULL,
                manifest_checksum = NULL,
                claim_expires_at = NULL, install_error = NULL, install_log = NULL,
                metadata = metadata - 'legacy_install_attempt',
                installed_at = NOW(), updated = NOW()
            WHERE NOT COALESCE(pack_environment.status = 'installing'
                AND pack_environment.claim_expires_at > clock_timestamp(), FALSE)
            RETURNING id, pack, pack_ref, runtime, runtime_ref, env_path, status,
                      installed_at, last_verified, install_log, install_error, metadata
            "#,
        )
        .bind(pack_id)
        .bind(pack_ref)
        .bind(runtime_id)
        .bind(runtime_ref)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| Error::validation("An installer still owns the environment"))?;

        Self::pack_environment_from_row(&row)
    }

    async fn install_environment(
        &self,
        pack_env: &PackEnvironment,
        runtime: &Runtime,
        pack_path: &Path,
        install_log: &mut String,
        progress: &mut LegacyInstallProgress,
    ) -> Result<()> {
        info!("Installing environment: {}", pack_env.env_path);
        let env_path = Path::new(&pack_env.env_path);
        self.validate_legacy_destination(&pack_env.pack_ref, env_path)?;

        let installer_actions = self.parse_installer_actions(
            runtime,
            &pack_env.pack_ref,
            &pack_env.runtime_ref,
            &pack_env.env_path,
            pack_path,
        )?;
        progress.destination_touched = true;
        if env_path.exists() {
            warn!(
                "Environment directory already exists, removing: {}",
                pack_env.env_path
            );
            remove_environment_directory(&self.base_path, env_path)?;
        }

        std::fs::create_dir_all(env_path).map_err(|e| {
            Error::Internal(format!("Failed to create environment directory: {}", e))
        })?;

        install_log.push_str(&format!("Created directory: {}\n", pack_env.env_path));

        // Execute each installer action in order
        for action in installer_actions {
            info!(
                "Executing installer: {} - {}",
                action.name,
                action.description.as_deref().unwrap_or("")
            );

            // Check condition if present
            if let Some(condition) = &action.condition {
                if !Self::evaluate_condition(condition, pack_path, env_path)? {
                    info!("Skipping installer '{}': condition not met", action.name);
                    install_log
                        .push_str(&format!("Skipped: {} (condition not met)\n", action.name));
                    continue;
                }
            }

            match self
                .execute_installer_action(&action, pack_path, env_path, &mut progress.process_exit)
                .await
            {
                Ok(output) => {
                    install_log.push_str(&format!("\n=== {} ===\n", action.name));
                    install_log.push_str(&output);
                    install_log.push('\n');
                }
                Err(e) => {
                    let error_msg = format!("Installer '{}' failed: {}", action.name, e);
                    error!("{}", error_msg);
                    install_log.push_str(&format!("\nERROR: {}\n", error_msg));

                    if !action.optional
                        || progress
                            .process_exit
                            .is_some_and(|exit| exit != SetupProcessExit::Natural)
                    {
                        return Err(Error::Internal(error_msg));
                    } else {
                        warn!("Optional installer '{}' failed, continuing", action.name);
                    }
                }
            }
        }

        self.validate_legacy_destination(&pack_env.pack_ref, env_path)?;

        Ok(())
    }

    fn parse_installer_actions(
        &self,
        runtime: &Runtime,
        pack_ref: &str,
        runtime_ref: &str,
        env_path: &str,
        pack_path: &Path,
    ) -> Result<Vec<InstallerAction>> {
        let installers = runtime
            .installers
            .get("installers")
            .and_then(|v| v.as_array())
            .ok_or_else(|| Error::Internal("No installers found for runtime".to_string()))?;

        let pack_path_str = pack_path.to_string_lossy().to_string();
        let mut actions = Vec::new();

        for installer in installers {
            let name = installer
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| Error::Internal("Installer missing 'name' field".to_string()))?
                .to_string();

            let description = installer
                .get("description")
                .and_then(|v| v.as_str())
                .map(String::from);

            let command_template = installer
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    Error::Internal(format!("Installer '{}' missing 'command' field", name))
                })?;

            let command = self.resolve_template(
                command_template,
                pack_ref,
                runtime_ref,
                env_path,
                &pack_path_str,
            )?;
            // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- The candidate command path is validated and confined before any execution is attempted.
            let command = validate_installer_command(&command, pack_path, Path::new(env_path))?;

            let args_template = installer
                .get("args")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .map(String::from)
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();

            let args = args_template
                .iter()
                .map(|arg| {
                    self.resolve_template(arg, pack_ref, runtime_ref, env_path, &pack_path_str)
                })
                .collect::<Result<Vec<String>>>()?;

            let cwd_template = installer.get("cwd").and_then(|v| v.as_str());
            let cwd = if let Some(cwd_t) = cwd_template {
                // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- Installer cwd values are validated to stay under the pack root or environment directory.
                Some(validate_installer_path(
                    &self.resolve_template(
                        cwd_t,
                        pack_ref,
                        runtime_ref,
                        env_path,
                        &pack_path_str,
                    )?,
                    pack_path,
                    Path::new(env_path), // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- validate_installer_path normalizes and confines this path to the pack or runtime environment root.
                )?)
            } else {
                None
            };

            let env_map = installer
                .get("env")
                .and_then(|v| v.as_object())
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| {
                            v.as_str().and_then(|s| {
                                let resolved = self
                                    .resolve_template(
                                        s,
                                        pack_ref,
                                        runtime_ref,
                                        env_path,
                                        &pack_path_str,
                                    )
                                    .ok()?;
                                Some((k.clone(), resolved))
                            })
                        })
                        .collect::<HashMap<String, String>>()
                })
                .unwrap_or_default();

            let order = installer
                .get("order")
                .and_then(|v| v.as_i64())
                .unwrap_or(999) as i32;
            let optional = installer
                .get("optional")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let condition = installer.get("condition").cloned();

            actions.push(InstallerAction {
                name,
                description,
                command,
                args,
                cwd,
                env: env_map,
                order,
                optional,
                condition,
            });
        }

        // Sort by order
        actions.sort_by_key(|a| a.order);

        Ok(actions)
    }

    fn resolve_template(
        &self,
        template: &str,
        pack_ref: &str,
        runtime_ref: &str,
        env_path: &str,
        pack_path: &str,
    ) -> Result<String> {
        let result = template
            .replace("{env_path}", env_path)
            .replace("{pack_path}", pack_path)
            .replace("{pack_ref}", pack_ref)
            .replace("{runtime_ref}", runtime_ref);

        Ok(result)
    }

    async fn execute_installer_action(
        &self,
        action: &InstallerAction,
        pack_path: &Path,
        env_path: &Path,
        process_exit: &mut Option<SetupProcessExit>,
    ) -> Result<String> {
        *process_exit = None;
        log_installer_execution(action);

        let environment = crate::child_process_environment::ChildProcessEnvironment::default();
        let (program, executable) = if Path::new(&action.command).is_absolute() {
            let (root, path) = installer_path(&action.command, pack_path, env_path)?;
            (path.clone(), Some((root, path)))
        } else if let Some(path) = action.env.get("PATH") {
            let program = crate::runtime_lifecycle::resolve_executable_in_path(
                &action.command,
                std::ffi::OsStr::new(path),
            )
            .map_err(|error| Error::validation(error.to_string()))?;
            let operator_path = environment.get("PATH").unwrap_or_default();
            let executable = if std::env::split_paths(operator_path)
                .any(|directory| program.parent() == Some(directory.as_path()))
            {
                None
            } else {
                Some(installer_path(
                    &program.to_string_lossy(),
                    pack_path,
                    env_path,
                )?)
            };
            (program, executable)
        } else {
            let program =
                crate::runtime_lifecycle::resolve_executable(&action.command, &environment)
                    .map_err(|error| Error::validation(error.to_string()))?;
            (program, None)
        };
        if let Some((root, path)) = &executable {
            if !checked_path_exists(root, path)? || !path.is_file() {
                return Err(Error::validation("Installer executable is missing"));
            }
        }
        let cwd = action
            .cwd
            .as_ref()
            .map(|path| installer_path(path, pack_path, env_path))
            .transpose()?;
        if let Some((root, path)) = cwd.as_ref() {
            if !checked_path_exists(root, path)? || !path.is_dir() {
                return Err(Error::validation("Installer working directory is missing"));
            }
        }

        let mut cmd = Command::new(program);
        #[cfg(target_os = "linux")]
        {
            use std::os::{fd::AsRawFd, unix::process::CommandExt};
            let pack = absolute_installer_path(pack_path)?;
            let approved_root = |root: &Path| {
                if root == pack {
                    (pack.as_path(), true)
                } else {
                    (self.base_path.as_path(), false)
                }
            };

            let executable = if let Some((root, path)) = &executable {
                let (anchor, follow_root) = approved_root(root);
                let file = crate::runtime_paths::open_runtime_file(anchor, path, follow_root)?;
                cmd = Command::new(format!("/proc/self/fd/{}", file.as_raw_fd()));
                cmd.arg0(&action.command);
                Some(file)
            } else {
                None
            };
            let directory = if let Some((root, path)) = &cwd {
                let (anchor, follow_root) = approved_root(root);
                Some(crate::runtime_paths::open_runtime_working_directory(
                    anchor,
                    path,
                    follow_root,
                )?)
            } else {
                None
            };
            // Keep the selected handles alive through exec. A script's
            // interpreter needs its executable descriptor to read the script.
            unsafe {
                cmd.pre_exec(move || {
                    if let Some(directory) = &directory {
                        rustix::process::fchdir(directory)?;
                    }
                    if let Some(executable) = &executable {
                        rustix::io::fcntl_setfd(executable, rustix::io::FdFlags::empty())?;
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(target_os = "linux"))]
        if let Some((_, path)) = cwd {
            cmd.current_dir(path);
        }
        environment.apply(&mut cmd);
        cmd.args(&action.args);

        for (key, value) in &action.env {
            cmd.env(key, value);
        }

        if let Some(directory) = executable.as_ref().and_then(|(_, path)| path.parent()) {
            cmd.env("ATTUNE_INSTALLER_DIR", directory);
        }

        let output = collect_installer_output(cmd, process_exit, LEGACY_INSTALLER_TIMEOUT)
            .await
            .map_err(|e| {
                Error::Internal(format!(
                    "Failed to execute command '{}': {}",
                    action.command, e
                ))
            })?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let combined = format!("STDOUT:\n{}\nSTDERR:\n{}\n", stdout, stderr);

        if !output.status.success() {
            return Err(Error::Internal(format!(
                "Command failed with exit code {:?}\n{}",
                output.status.code(),
                combined
            )));
        }

        Ok(combined)
    }

    fn evaluate_condition(
        condition: &JsonValue,
        pack_path: &Path,
        env_path: &Path,
    ) -> Result<bool> {
        // Check file_exists condition
        if let Some(file_path_template) = condition.get("file_exists").and_then(|v| v.as_str()) {
            let file_path = file_path_template
                .replace("{pack_path}", &pack_path.to_string_lossy())
                .replace("{env_path}", &env_path.to_string_lossy());
            let (root, path) = installer_path(&file_path, pack_path, env_path)?;
            return Ok(checked_path_exists(&root, &path)? && path.is_file());
        }

        // Default: condition is true
        Ok(true)
    }

    async fn mark_environment_outdated(&self, env: &PackEnvironment) -> Result<()> {
        sqlx::query(
            "UPDATE pack_environment SET status = 'outdated' \
             WHERE id = $1 AND status = 'ready' AND env_path = $2 \
               AND installed_at IS NOT DISTINCT FROM $3",
        )
        .bind(env.id)
        .bind(&env.env_path)
        .bind(env.installed_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn upsert_coordinated_environment(
        &self,
        input: UpsertCoordinatedEnvironmentInput<'_>,
    ) -> Result<CoordinatedPackEnvironment> {
        validate_environment_path(&self.base_path, input.env_path)?;
        let env_path_str = input.env_path.to_string_lossy().to_string();
        let runtime_version_id = input.runtime_version.map(|version| version.id);
        let runtime_version_text = input
            .runtime_version
            .map(|version| version.version.as_str());

        let row = sqlx::query(
            r#"
            INSERT INTO pack_environment (
                pack, pack_ref, runtime, runtime_ref, runtime_version, runtime_version_text,
                env_path, status, manifest_checksum
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8)
            ON CONFLICT (env_key)
            DO UPDATE SET
                pack_ref = EXCLUDED.pack_ref,
                runtime_ref = EXCLUDED.runtime_ref,
                runtime_version = EXCLUDED.runtime_version,
                runtime_version_text = EXCLUDED.runtime_version_text,
                env_path = CASE
                    WHEN pack_environment.status = 'installing' AND pack_environment.claim_expires_at > statement_timestamp()
                    THEN pack_environment.env_path ELSE EXCLUDED.env_path
                END,
                manifest_checksum = CASE
                    WHEN pack_environment.status = 'installing' AND pack_environment.claim_expires_at > statement_timestamp()
                    THEN pack_environment.manifest_checksum ELSE EXCLUDED.manifest_checksum
                END,
                status = CASE
                    WHEN (pack_environment.status = 'installing' AND pack_environment.claim_expires_at > statement_timestamp())
                        OR (pack_environment.env_path IS NOT DISTINCT FROM EXCLUDED.env_path
                        AND pack_environment.manifest_checksum IS NOT DISTINCT FROM EXCLUDED.manifest_checksum)
                    THEN pack_environment.status ELSE 'outdated'::pack_environment_status_enum
                END,
                install_error = CASE
                    WHEN (pack_environment.status = 'installing' AND pack_environment.claim_expires_at > statement_timestamp())
                        OR (pack_environment.env_path IS NOT DISTINCT FROM EXCLUDED.env_path
                        AND pack_environment.manifest_checksum IS NOT DISTINCT FROM EXCLUDED.manifest_checksum)
                    THEN pack_environment.install_error ELSE NULL
                END,
                claimed_by_worker = CASE
                    WHEN (pack_environment.status = 'installing' AND pack_environment.claim_expires_at > statement_timestamp())
                        OR (pack_environment.env_path IS NOT DISTINCT FROM EXCLUDED.env_path
                        AND pack_environment.manifest_checksum IS NOT DISTINCT FROM EXCLUDED.manifest_checksum)
                    THEN pack_environment.claimed_by_worker ELSE NULL
                END,
                claim_expires_at = CASE
                    WHEN (pack_environment.status = 'installing' AND pack_environment.claim_expires_at > statement_timestamp())
                        OR (pack_environment.env_path IS NOT DISTINCT FROM EXCLUDED.env_path
                        AND pack_environment.manifest_checksum IS NOT DISTINCT FROM EXCLUDED.manifest_checksum)
                    THEN pack_environment.claim_expires_at ELSE NULL
                END,
                updated = NOW()
            RETURNING id, pack, pack_ref, runtime, runtime_ref, runtime_version, runtime_version_text,
                      env_key, env_path, status, manifest_checksum, claimed_by_worker,
                      claim_expires_at, installed_at, last_verified, install_log, install_error,
                      metadata, updated
            "#,
        )
        .bind(input.pack_id)
        .bind(input.pack_ref)
        .bind(input.runtime_id)
        .bind(input.runtime_ref)
        .bind(runtime_version_id)
        .bind(runtime_version_text)
        .bind(&env_path_str)
        .bind(input.manifest_checksum)
        .fetch_one(&self.pool)
        .await?;

        Self::coordinated_environment_from_row(&row)
    }

    /// Check readiness of the unversioned destination used by Python pack tests.
    pub async fn coordinated_environment_ready_for(
        &self,
        pack_id: i64,
        runtime_id: i64,
        env_path: &Path,
        manifest_checksum: Option<&str>,
    ) -> Result<bool> {
        validate_environment_path(&self.base_path, env_path)?;
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM pack_environment
                 WHERE pack = $1 AND runtime = $2 AND runtime_version IS NULL
                   AND env_path = $3 AND manifest_checksum IS NOT DISTINCT FROM $4
                   AND status = 'ready'
             )",
        )
        .bind(pack_id)
        .bind(runtime_id)
        .bind(env_path.to_string_lossy())
        .bind(manifest_checksum)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn get_coordinated_environment(
        &self,
        env_key: &str,
    ) -> Result<Option<CoordinatedPackEnvironment>> {
        let row = sqlx::query(
            r#"
            SELECT id, pack, pack_ref, runtime, runtime_ref, runtime_version, runtime_version_text,
                   env_key, env_path, status, manifest_checksum, claimed_by_worker,
                   claim_expires_at, installed_at, last_verified, install_log, install_error,
                   metadata, updated
            FROM pack_environment
            WHERE env_key = $1
            "#,
        )
        .bind(env_key)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| Self::coordinated_environment_from_row(&row))
            .transpose()
    }

    pub async fn claim_coordinated_environment(
        &self,
        env_key: &str,
        worker_id: i64,
        lease_seconds: i64,
        env_path: &Path,
        manifest_checksum: Option<&str>,
    ) -> Result<Option<CoordinatedPackEnvironment>> {
        let row = sqlx::query(
            r#"
            UPDATE pack_environment
            SET status = 'installing',
                claimed_by_worker = $2,
                claim_expires_at = NOW() + ($3 * INTERVAL '1 second'),
                install_error = NULL,
                metadata = (COALESCE(metadata, '{}'::jsonb) - 'legacy_install_attempt')
                    || jsonb_build_object('coordinated_install_attempt', $6::text),
                updated = NOW()
            WHERE env_key = $1 AND env_path = $4
              AND manifest_checksum IS NOT DISTINCT FROM $5
              AND (
                  status IN ('pending', 'failed', 'outdated')
                  OR (status = 'installing' AND (claim_expires_at IS NULL OR claim_expires_at <= NOW()))
              )
            RETURNING id, pack, pack_ref, runtime, runtime_ref, runtime_version, runtime_version_text,
                      env_key, env_path, status, manifest_checksum, claimed_by_worker,
                      claim_expires_at, installed_at, last_verified, install_log, install_error,
                      metadata, updated
            "#,
        )
        .bind(env_key)
        .bind(worker_id)
        .bind(lease_seconds)
        .bind(env_path.to_string_lossy())
        .bind(manifest_checksum)
        .bind(uuid::Uuid::new_v4().to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| Self::coordinated_environment_from_row(&row))
            .transpose()
    }

    pub async fn renew_coordinated_environment_claim(
        &self,
        claim: &CoordinatedPackEnvironment,
        lease_seconds: i64,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE pack_environment
             SET claim_expires_at = statement_timestamp() + ($6 * INTERVAL '1 second'),
                 updated = statement_timestamp()
             WHERE env_key = $1 AND claimed_by_worker = $2 AND env_path = $3
               AND manifest_checksum IS NOT DISTINCT FROM $4
               AND metadata->>'coordinated_install_attempt' = $5
               AND status = 'installing' AND claim_expires_at > statement_timestamp()",
        )
        .bind(&claim.env_key)
        .bind(claim.claimed_by_worker)
        .bind(&claim.env_path)
        .bind(claim.manifest_checksum.as_deref())
        .bind(claim.metadata["coordinated_install_attempt"].as_str())
        .bind(lease_seconds)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn mark_coordinated_environment_ready(
        &self,
        claim: &CoordinatedPackEnvironment,
    ) -> Result<bool> {
        self.finish_coordinated_environment(claim, None).await
    }

    pub async fn mark_coordinated_environment_failed(
        &self,
        claim: &CoordinatedPackEnvironment,
        error_message: &str,
    ) -> Result<bool> {
        self.finish_coordinated_environment(claim, Some(error_message))
            .await
    }

    async fn finish_coordinated_environment(
        &self,
        claim: &CoordinatedPackEnvironment,
        install_error: Option<&str>,
    ) -> Result<bool> {
        let updated = sqlx::query(
            "UPDATE pack_environment
             SET status = CASE WHEN $6::text IS NULL THEN 'ready'::pack_environment_status_enum
                               ELSE 'failed'::pack_environment_status_enum END,
                 installed_at = CASE WHEN $6 IS NULL THEN NOW() ELSE installed_at END,
                 last_verified = CASE WHEN $6 IS NULL THEN NOW() ELSE last_verified END,
                 claimed_by_worker = NULL, claim_expires_at = NULL, install_error = $6,
                 metadata = metadata - 'coordinated_install_attempt', updated = NOW()
             WHERE env_key = $1 AND claimed_by_worker = $2 AND env_path = $3
               AND manifest_checksum IS NOT DISTINCT FROM $4
               AND metadata->>'coordinated_install_attempt' = $5
               AND status = 'installing' AND claim_expires_at > statement_timestamp()",
        )
        .bind(&claim.env_key)
        .bind(claim.claimed_by_worker)
        .bind(&claim.env_path)
        .bind(claim.manifest_checksum.as_deref())
        .bind(claim.metadata["coordinated_install_attempt"].as_str())
        .bind(install_error)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() > 0)
    }

    pub async fn mark_coordinated_environment_outdated(
        &self,
        observed: &CoordinatedPackEnvironment,
    ) -> Result<bool> {
        let updated = sqlx::query(
            r#"
            UPDATE pack_environment
            SET status = 'outdated',
                claimed_by_worker = NULL,
                claim_expires_at = NULL,
                updated = NOW()
            WHERE env_key = $1 AND status = 'ready' AND env_path = $2
              AND manifest_checksum IS NOT DISTINCT FROM $3 AND updated = $4
            "#,
        )
        .bind(&observed.env_key)
        .bind(&observed.env_path)
        .bind(observed.manifest_checksum.as_deref())
        .bind(observed.updated)
        .execute(&self.pool)
        .await?;

        Ok(updated.rows_affected() > 0)
    }
}

struct LegacyInstallProgress {
    destination_touched: bool,
    process_exit: Option<SetupProcessExit>,
}

async fn collect_installer_output(
    command: Command,
    process_exit: &mut Option<SetupProcessExit>,
    budget: Duration,
) -> std::io::Result<Output> {
    let tree = SetupProcessTree::spawn(command.into())?;
    *process_exit = Some(SetupProcessExit::Unconfirmed);
    let cancellation = tokio_util::sync::CancellationToken::new();
    let collect = tree.collect(&cancellation);
    tokio::pin!(collect);
    let (result, exit) = tokio::select! {
        biased;
        result = &mut collect => result,
        () = tokio::time::sleep(budget) => {
            cancellation.cancel();
            let (_, exit) = collect.await;
            let error = std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("Installer exceeded its {budget:?} execution budget"),
            );
            (Err(error), exit)
        }
    };
    *process_exit = Some(exit);
    result
}

fn resolve_env_path(base_path: &Path, path_str: &str) -> Result<PathBuf> {
    // join follows an absolute template as written; the caller validates that
    // the result still belongs to this pack below the configured root.
    normalize_relative_or_absolute_path(&base_path.join(path_str))
}

fn normalize_relative_or_absolute_path(path: &Path) -> Result<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            std::path::Component::RootDir => normalized.push(std::path::MAIN_SEPARATOR.to_string()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(Error::validation(format!(
                    "Parent-directory traversal is not allowed in installer paths: {}",
                    path.display()
                )));
            }
            std::path::Component::Normal(part) => normalized.push(part),
        }
    }

    Ok(normalized)
}

fn validate_installer_command(command: &str, pack_path: &Path, env_path: &Path) -> Result<String> {
    // nosemgrep: rust.actix.path-traversal.tainted-path.tainted-path -- Command validation inspects the path form before enforcing allowed executable rules.
    let command_path = Path::new(command);
    if command_path.is_absolute() {
        return validate_installer_path(command, pack_path, env_path);
    }

    if command.contains(std::path::MAIN_SEPARATOR) {
        return Err(Error::validation(format!(
            "Installer command must be a bare executable name or an allowed absolute path: {}",
            command
        )));
    }

    let command_name_re = Regex::new(r"^[A-Za-z0-9._+-]+$").expect("valid installer regex");
    if !command_name_re.is_match(command) {
        return Err(Error::validation(format!(
            "Installer command contains invalid characters: {}",
            command
        )));
    }

    Ok(command.to_string())
}

fn validate_installer_path(path_str: &str, pack_path: &Path, env_path: &Path) -> Result<String> {
    let (_, path) = installer_path(path_str, pack_path, env_path)?;
    Ok(path.to_string_lossy().into_owned())
}

fn absolute_installer_path(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path).map_err(|error| Error::io(error.to_string()))?;
    normalize_relative_or_absolute_path(&path)
}

fn installer_path(path: &str, pack_path: &Path, env_path: &Path) -> Result<(PathBuf, PathBuf)> {
    let path = absolute_installer_path(Path::new(path))?;
    let pack = absolute_installer_path(pack_path)?;
    if path.starts_with(&pack) {
        return Ok((pack, path));
    }
    let env = absolute_installer_path(env_path)?;
    if !path.starts_with(&env) {
        return Err(Error::validation(
            "Installer path must remain under the pack or environment directory",
        ));
    }
    if env
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return Err(Error::validation("Installer environment is symlinked"));
    }
    Ok((env, path))
}

fn log_installer_execution(action: &InstallerAction) {
    debug!(
        "Executing installer command '{}' with {} arguments",
        action.command,
        action.args.len()
    );
}

/// Collect the lowercase runtime names that require environment setup for a pack.
///
/// This queries the pack's actions, resolves their runtimes, and returns the names
/// of any runtimes that have environment or dependency configuration. It is used by
/// the API when publishing `PackRegistered` MQ events so that workers know which
/// runtimes to set up without re-querying the database.
pub async fn collect_runtime_names_for_pack(
    db_pool: &PgPool,
    pack_id: i64,
    pack_path: &Path,
) -> Vec<String> {
    let actions = match ActionRepository::find_by_pack(db_pool, pack_id).await {
        Ok(a) => a,
        Err(e) => {
            warn!("Failed to load actions for pack ID {}: {}", pack_id, e);
            return Vec::new();
        }
    };

    let mut seen_runtime_ids = HashSet::new();
    for action in &actions {
        if let Some(runtime_id) = action.runtime {
            seen_runtime_ids.insert(runtime_id);
        }
    }

    let mut runtime_names = Vec::new();
    for runtime_id in seen_runtime_ids {
        match RuntimeRepository::find_by_id(db_pool, runtime_id).await {
            Ok(Some(rt)) => {
                let exec_config = rt.parsed_execution_config();
                if exec_config.environment.is_some() || exec_config.has_dependencies(pack_path) {
                    runtime_names.push(rt.name.to_lowercase());
                }
            }
            Ok(None) => {
                debug!("Runtime ID {} not found, skipping", runtime_id);
            }
            Err(e) => {
                warn!("Failed to load runtime {}: {}", runtime_id, e);
            }
        }
    }

    for action in &actions {
        for requirement in action.required_worker_runtime_constraints().into_keys() {
            let normalized_requirement = normalize_runtime_name(&requirement);
            let runtime = match RuntimeRepository::find_by_alias(db_pool, &normalized_requirement)
                .await
            {
                Ok(Some(runtime)) => Some(runtime),
                Ok(None) => {
                    match RuntimeRepository::find_by_name(db_pool, &normalized_requirement).await {
                        Ok(Some(runtime)) => Some(runtime),
                        Ok(None) => RuntimeRepository::find_by_ref(db_pool, &requirement)
                            .await
                            .ok()
                            .flatten(),
                        Err(e) => {
                            warn!(
                                "Failed to resolve runtime requirement '{}' by name: {}",
                                requirement, e
                            );
                            None
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        "Failed to resolve runtime requirement '{}' by alias: {}",
                        requirement, e
                    );
                    None
                }
            };

            if let Some(rt) = runtime {
                let exec_config = rt.parsed_execution_config();
                let runtime_name = rt.name.to_lowercase();
                if (exec_config.environment.is_some() || exec_config.has_dependencies(pack_path))
                    && !runtime_names.contains(&runtime_name)
                {
                    runtime_names.push(runtime_name);
                }
            }
        }
    }

    runtime_names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_installer_deadline_collects_confirmed_process_shutdown() {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let mut exit = None;
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            collect_installer_output(command, &mut exit, Duration::from_millis(20)),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(exit, Some(SetupProcessExit::Forced));
    }

    #[cfg(windows)]
    #[test]
    fn windows_legacy_installer_resolves_bare_exe_within_approved_path() {
        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        let outside = root.path().join("outside");
        std::fs::create_dir(&pack).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let tool = pack.join("fixture.exe");
        std::fs::write(&tool, b"fixture").unwrap();
        let found =
            crate::runtime_lifecycle::resolve_executable_in_path("fixture", pack.as_os_str())
                .unwrap();
        assert_eq!(found, tool);
        assert!(
            installer_path(found.to_str().unwrap(), &pack, &outside.join("environment")).is_ok()
        );

        std::fs::write(outside.join("fixture.exe"), b"fixture").unwrap();
        let found =
            crate::runtime_lifecycle::resolve_executable_in_path("fixture", outside.as_os_str())
                .unwrap();
        assert!(installer_path(found.to_str().unwrap(), &pack, &pack.join("environment")).is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn legacy_installer_launches_a_confined_script_in_its_checked_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        let runtime_root = root.path().join("runtimes");
        let environment = runtime_root.join("pack/python");
        std::fs::create_dir(&pack).unwrap();
        std::fs::create_dir_all(&environment).unwrap();
        std::fs::write(environment.join("label"), "checked workspace").unwrap();
        std::fs::write(pack.join("sibling"), "script input").unwrap();
        let script = pack.join("installer");
        std::fs::write(
            &script,
            r#"#!/bin/sh
IFS= read -r sibling < "$ATTUNE_INSTALLER_DIR/sibling" || [ -n "$sibling" ]
test "$sibling" = "script input" || exit 1
IFS= read -r name < label || [ -n "$name" ]
printf '%s' "$name"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgresql://unused@localhost/unused")
            .unwrap();
        let manager = PackEnvironmentManager::with_base_path(pool, runtime_root);
        let mut action = InstallerAction {
            name: "fixture".into(),
            description: None,
            command: script.to_str().unwrap().into(),
            args: vec![],
            cwd: Some(environment.to_str().unwrap().into()),
            env: HashMap::new(),
            order: 0,
            optional: false,
            condition: None,
        };
        let mut process_exit = None;
        let output = manager
            .execute_installer_action(&action, &pack, &environment, &mut process_exit)
            .await
            .unwrap();
        assert!(output.contains("checked workspace"));

        action.command = "installer".into();
        action.env.insert("PATH".into(), pack.display().to_string());
        let output = manager
            .execute_installer_action(&action, &pack, &environment, &mut process_exit)
            .await
            .unwrap();
        assert!(output.contains("checked workspace"));

        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::copy(&script, outside.join("installer")).unwrap();
        action
            .env
            .insert("PATH".into(), outside.display().to_string());
        assert!(manager
            .execute_installer_action(&action, &pack, &environment, &mut process_exit)
            .await
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn legacy_installer_conditions_are_confined_to_pack_and_selected_environment() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let pack = root.path().join("pack");
        let environment = root.path().join("runtime");
        let sibling = root.path().join("sibling");
        for dir in [&pack, &environment, &sibling] {
            std::fs::create_dir(dir).unwrap();
        }
        std::fs::write(pack.join("manifest"), "fixture").unwrap();
        std::fs::write(sibling.join("manifest"), "fixture").unwrap();
        let exists = |path: &str| {
            PackEnvironmentManager::evaluate_condition(
                &serde_json::json!({"file_exists": path}),
                &pack,
                &environment,
            )
        };
        assert!(exists("{pack_path}/manifest").unwrap());
        assert!(!exists("{env_path}/manifest").unwrap());
        assert!(exists(sibling.join("manifest").to_str().unwrap()).is_err());
        symlink(&sibling, environment.join("other")).unwrap();
        assert!(exists("{env_path}/other/manifest").is_err());
    }

    #[derive(Clone, Default)]
    struct TestLogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for TestLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn capture_debug_log(log: impl FnOnce()) -> String {
        let writer = TestLogWriter::default();
        let buffer = writer.0.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(writer)
            .finish();

        tracing::subscriber::with_default(subscriber, log);

        let bytes = buffer.lock().expect("log buffer lock").clone();
        String::from_utf8(bytes).expect("debug log should be UTF-8")
    }

    #[test]
    fn installer_execution_log_excludes_argument_values() {
        let action = InstallerAction {
            name: "install".to_string(),
            description: None,
            command: "uv".to_string(),
            args: vec!["--token".to_string(), "credential-value".to_string()],
            cwd: None,
            env: HashMap::new(),
            order: 1,
            optional: false,
            condition: None,
        };

        let log = capture_debug_log(|| log_installer_execution(&action));

        assert!(log.contains("installer command 'uv'"));
        assert!(log.contains("2 arguments"));
        assert!(!log.contains("--token"));
        assert!(!log.contains("credential-value"));
    }

    #[test]
    fn test_environment_status_conversion() {
        assert_eq!(PackEnvironmentStatus::Ready.as_str(), "ready");
        assert_eq!(
            PackEnvironmentStatus::parse_status("ready"),
            Some(PackEnvironmentStatus::Ready)
        );
        assert_eq!(PackEnvironmentStatus::parse_status("invalid"), None);
    }
}
