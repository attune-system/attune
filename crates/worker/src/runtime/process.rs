//! Process Runtime Implementation
//!
//! A generic, configuration-driven runtime that executes actions as subprocesses.
//! Instead of having separate Rust implementations for each language (Python,
//! Node.js, etc.), this runtime reads its behavior from the database
//! `runtime.execution_config` JSONB column.
//!
//! The execution config describes:
//! - **Interpreter**: which binary to invoke and with what arguments
//! - **Environment**: how to create isolated environments (virtualenv, node_modules)
//! - **Dependencies**: how to detect and install pack dependencies
//!
//! At pack install time, the config drives environment creation and dependency
//! installation. At action execution time, it drives interpreter selection,
//! working directory, and process invocation.

use super::{
    parameter_passing::{self, ParameterDeliveryConfig},
    process_executor, ExecutionContext, ExecutionResult, Runtime, RuntimeError, RuntimeResult,
};
use async_trait::async_trait;
use attune_common::models::runtime::{
    EnvironmentConfig, InlineExecutionStrategy, RuntimeExecutionConfig,
};
use attune_common::runtime_cache::{
    read_runtime_marker, sha256_bytes, write_runtime_marker, RuntimeCacheKey, READY_MARKER,
};
use attune_common::runtime_paths::{
    pack_environment_path, quarantine_environment_directory, remove_environment_directory,
    try_read_runtime_environment, try_write_runtime_environment, validate_environment_path,
    RuntimeEnvironmentReader, RuntimeEnvironmentWriter,
};
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::process::Command;
use tracing::{debug, error, info, warn};

/// Per-directory locks for lazy environment setup to prevent concurrent
/// setup of the same environment from corrupting it. When two executions
/// for the same pack arrive concurrently (e.g. in agent mode), both may
/// see `!env_dir.exists()` and race to run `setup_pack_environment`.
/// This map provides a per-directory async mutex so that only one setup
/// runs at a time for each env_dir path.
static ENV_SETUP_LOCKS: OnceLock<StdMutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn get_env_setup_lock(env_dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let locks = ENV_SETUP_LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut map = locks.lock().unwrap();
    map.entry(env_dir.to_path_buf())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Keep incomplete setup paths unavailable until the process owner confirms shutdown.
struct PendingEnvironment<'a> {
    root: &'a Path,
    path: &'a Path,
    reservation: Option<Arc<RuntimeEnvironmentWriter>>,
    in_place: bool,
    remove_path: bool,
    settled: bool,
    cleanup_receipt: Option<process_executor::SetupProcessCompletion>,
}

const LEGACY_SETUP_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
const DEPENDENCY_CHECKSUM_MARKER: &str = ".attune_deps_installed";

fn setup_busy(path: &Path) -> RuntimeError {
    RuntimeError::SetupError(format!(
        "Runtime environment {} is busy or awaiting setup cleanup",
        path.display()
    ))
}

fn content_addressed_environment(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case("sha256")
            } else {
                name == "sha256"
            }
        })
}

fn configured_environment_interpreter(
    environment: &EnvironmentConfig,
    pack_dir: &Path,
    env_dir: &Path,
) -> Option<PathBuf> {
    let template = environment.interpreter_path.as_deref()?;
    let vars = HashMap::from([
        ("env_dir", env_dir.to_string_lossy().into_owned()),
        ("pack_dir", pack_dir.to_string_lossy().into_owned()),
    ]);
    Some(PathBuf::from(RuntimeExecutionConfig::resolve_template(
        template, &vars,
    )))
}

fn environment_is_ready(path: &Path, cache_key: Option<&RuntimeCacheKey>) -> bool {
    cache_key.map(|key| key.is_ready(path)).unwrap_or_else(|| {
        read_runtime_marker(&path.join(READY_MARKER)).is_ok_and(|value| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy() == value.trim())
        })
    })
}

impl<'a> PendingEnvironment<'a> {
    fn in_place(
        root: &'a Path,
        path: &'a Path,
        reservation: Arc<RuntimeEnvironmentWriter>,
    ) -> RuntimeResult<Self> {
        reservation
            .mark_pending()
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        Ok(Self {
            root,
            path,
            reservation: Some(reservation),
            in_place: true,
            remove_path: false,
            settled: false,
            cleanup_receipt: None,
        })
    }

    fn staged(
        root: &'a Path,
        path: &'a Path,
        reservation: Option<Arc<RuntimeEnvironmentWriter>>,
    ) -> RuntimeResult<Self> {
        if let Some(reservation) = &reservation {
            reservation
                .mark_staged_pending(path)
                .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        }
        Ok(Self {
            root,
            path,
            reservation,
            in_place: false,
            remove_path: true,
            settled: false,
            cleanup_receipt: None,
        })
    }

    async fn complete(mut self, result: RuntimeResult<()>) -> RuntimeResult<()> {
        if result.is_ok() && self.in_place {
            return self.finish();
        }
        let cleanup = self
            .start_cleanup()
            .await
            .map_err(|error| RuntimeError::CleanupError(error.to_string()));
        result.and(cleanup.flatten())
    }

    fn finish(&mut self) -> RuntimeResult<()> {
        if let Some(reservation) = &self.reservation {
            reservation
                .clear_pending()
                .map_err(|error| RuntimeError::CleanupError(error.to_string()))?;
        }
        self.settled = true;
        Ok(())
    }

    fn start_cleanup(&mut self) -> tokio::task::JoinHandle<RuntimeResult<()>> {
        self.settled = true;
        let root = self.root.to_path_buf();
        let path = self.path.to_path_buf();
        let reservation = self.reservation.take();
        let remove_path = self.remove_path;
        let receipt = self.cleanup_receipt.take();
        process_executor::spawn_runtime_task(async move {
            if let Some(receipt) = receipt {
                if !receipt.await.unwrap_or(false) {
                    warn!(path = %path.display(), "Retained incomplete runtime environment because setup shutdown was not confirmed");
                    return Err(RuntimeError::CleanupError(
                        "Runtime setup shutdown could not be confirmed".into(),
                    ));
                }
            }
            let result = tokio::task::spawn_blocking(move || -> attune_common::Result<()> {
                if remove_path {
                    remove_environment_directory(&root, &path)?;
                }
                if let Some(reservation) = reservation {
                    reservation.clear_pending()?;
                }
                Ok(())
            })
            .await;
            let result = result
                .map_err(|error| RuntimeError::CleanupError(error.to_string()))
                .and_then(|result| {
                    result.map_err(|error| RuntimeError::CleanupError(error.to_string()))
                });
            if let Err(error) = &result {
                warn!(%error, "Failed to clean incomplete runtime environment");
            }
            result
        })
    }
}

impl Drop for PendingEnvironment<'_> {
    fn drop(&mut self) {
        if !self.settled {
            drop(self.start_cleanup());
        }
    }
}

async fn action_cancelled(token: Option<&tokio_util::sync::CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

async fn action_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn interrupted_legacy_execution(
    started: tokio::time::Instant,
    timeout: Option<u64>,
    timed_out: bool,
    observe_prelaunch: bool,
) -> ExecutionResult {
    let message = match (timed_out, timeout) {
        (true, Some(seconds)) => {
            format!("Runtime preparation exceeded execution timeout of {seconds} seconds")
        }
        _ => "Runtime preparation cancelled".into(),
    };
    let mut result = ExecutionResult::failure(
        -1,
        String::new(),
        message,
        started.elapsed().as_millis() as u64,
    );
    result.timed_out = timed_out;
    result.workload_stop = observe_prelaunch.then_some(super::WorkloadStop::BeforeLaunch);
    result
}

fn bash_single_quote_escape(s: &str) -> String {
    s.replace('\'', "'\\''")
}

fn shell_identifier(key: &str) -> String {
    let mut identifier = String::with_capacity(key.len());
    for (index, ch) in key.chars().enumerate() {
        let valid = ch == '_' || ch.is_ascii_alphanumeric();
        if valid && !(index == 0 && ch.is_ascii_digit()) {
            identifier.push(ch);
        } else {
            identifier.push('_');
        }
    }

    if identifier.is_empty() {
        "_".to_string()
    } else {
        identifier
    }
}

fn format_command_for_log(cmd: &Command) -> String {
    let command = cmd.as_std();
    format!(
        "executable={}, argument_count={}, environment_override_count={}",
        executable_name(command.get_program()),
        command.get_args().count(),
        command.get_envs().count(),
    )
}

fn executable_name(program: &std::ffi::OsStr) -> String {
    Path::new(program)
        .file_name()
        .unwrap_or(program)
        .to_string_lossy()
        .into_owned()
}

fn runtime_setup_error(stage: &str, exit_code: i32, stderr: &[u8]) -> RuntimeError {
    RuntimeError::SetupError(format!(
        "{stage} failed (exit {exit_code}, stderr_bytes={})",
        stderr.len()
    ))
}

fn configure_setup_command(
    command: &mut Command,
    pack_dir: &Path,
    env_dir: &Path,
    child_environment: &attune_common::child_process_environment::ChildProcessEnvironment,
    config: &RuntimeExecutionConfig,
) {
    child_environment.apply(command.as_std_mut());
    let vars = config.build_template_vars_with_env(pack_dir, Some(env_dir));
    for (key, specification) in &config.env_vars {
        if parameter_passing::is_reserved_runtime_env_var(key) {
            continue;
        }
        let current = command
            .as_std()
            .get_envs()
            .find(|(name, _)| *name == key.as_str())
            .and_then(|(_, value)| value)
            .and_then(std::ffi::OsStr::to_str);
        let value = specification.resolve(&vars, current);
        command.env(key, value);
    }
    let setup_home = env_dir.join(".attune-setup");
    command
        .current_dir(pack_dir)
        .env("HOME", &setup_home)
        .env("XDG_CONFIG_HOME", setup_home.join("config"))
        .env("XDG_CACHE_HOME", setup_home.join("cache"))
        .env("PIP_CACHE_DIR", setup_home.join("cache/pip"))
        .env(
            "PIP_CONFIG_FILE",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        );
}

/// A generic runtime driven by `RuntimeExecutionConfig` from the database.
///
/// Each `ProcessRuntime` instance corresponds to a row in the `runtime` table.
/// The worker creates one per registered runtime at startup (loaded from DB).
pub struct ProcessRuntime {
    child_environment: attune_common::child_process_environment::ChildProcessEnvironment,
    /// Runtime name (lowercase, used for matching in RuntimeRegistry).
    /// Corresponds to `runtime.name` lowercased (e.g., "python", "shell").
    runtime_name: String,

    /// Execution configuration parsed from `runtime.execution_config` JSONB.
    config: RuntimeExecutionConfig,

    /// Base directory where all packs are stored.
    /// Action file paths are resolved relative to this.
    packs_base_dir: PathBuf,

    /// Base directory for isolated runtime environments (virtualenvs, etc.).
    /// Environments are stored at `{runtime_envs_dir}/{pack_ref}/{runtime_name}`.
    /// This keeps the pack directory clean and read-only.
    runtime_envs_dir: PathBuf,

    /// Owned scratch directory for inline action source files. Tests inject a
    /// TempDir-backed path so independent runtimes never share a global name.
    inline_actions_dir: PathBuf,
}

impl ProcessRuntime {
    async fn execute_recipe(
        &self,
        context: ExecutionContext,
        recipe: attune_common::runtime_lifecycle::RuntimeRecipe,
    ) -> RuntimeResult<ExecutionResult> {
        let started = std::time::Instant::now();
        use attune_common::runtime_lifecycle::RuntimeSource;
        if context.parameter_delivery != super::ParameterDelivery::Stdin
            || context.parameter_format != super::ParameterFormat::Json
        {
            return Err(RuntimeError::InvalidAction(
                "Toolchain actions require stdin JSON parameters".into(),
            ));
        }
        let timeout_seconds = context.timeout.unwrap_or(recipe.launch.timeout_seconds);
        let deadline = tokio::time::Instant::now()
            .checked_add(std::time::Duration::from_secs(timeout_seconds))
            .ok_or_else(|| RuntimeError::InvalidAction("Invalid toolchain timeout".into()))?;
        let pack_dir = context.working_dir.clone().unwrap_or_else(|| {
            self.packs_base_dir
                .join(self.extract_pack_ref(&context.action_ref))
        });
        let action_file = pack_dir.join("actions").join(&context.entry_point);
        let source = match (&context.code_path, &context.code) {
            (Some(path), _) => RuntimeSource::File(path),
            (None, Some(code)) => RuntimeSource::Inline(code),
            _ => RuntimeSource::File(&action_file),
        };
        let root = self.runtime_envs_dir.join("lifecycle-generations");
        let prepare = async {
            if let Some(installed) = &context.installed_preparation {
                return recipe
                    .open_installed(installed, &self.runtime_envs_dir, &self.child_environment)
                    .await;
            }
            if recipe.prepare_at_install && matches!(source, RuntimeSource::File(_)) {
                return Err(attune_common::runtime_lifecycle::Error::Invalid(
                    "File-backed recipe action has no installed runtime generation".into(),
                ));
            }
            recipe
                .prepare(&pack_dir, source, &root, &self.child_environment)
                .await
        };
        let preparation = tokio::time::timeout_at(deadline, prepare);
        let target = if let Some(token) = &context.cancel_token {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Ok(ExecutionResult::failure(-1, String::new(),
                    "Runtime preparation cancelled; generation quarantined".into(), started.elapsed().as_millis() as u64)),
                result = preparation => result,
            }
        } else {
            preparation.await
        };
        let target = match target {
            Ok(result) => result.map_err(|error| RuntimeError::SetupError(error.to_string()))?,
            Err(_) => {
                let mut result = ExecutionResult::failure(-1, String::new(),
                    format!("Runtime preparation exceeded execution timeout of {timeout_seconds} seconds; generation quarantined"),
                    started.elapsed().as_millis() as u64);
                result.timed_out = true;
                return Ok(result);
            }
        };
        if let Some(expected) = &context.selected_runtime_version {
            if let Err(error) = target.validate_selected_version(expected) {
                target
                    .cleanup()
                    .await
                    .map_err(|error| RuntimeError::CleanupError(error.to_string()))?;
                return Err(RuntimeError::SetupError(error.to_string()));
            }
        }
        let mut env = context.env.clone();
        env.extend(
            target
                .env
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        let parameters =
            parameter_passing::merge_parameters_and_secrets(&context.parameters, &context.secrets);
        let prepared = parameter_passing::prepare_parameters(
            &parameters,
            &mut env,
            ParameterDeliveryConfig {
                delivery: context.parameter_delivery,
                format: context.parameter_format,
            },
        )?;
        parameter_passing::merge_execution_environment(&mut env, &context.execution_env)?;
        let mut command = Command::new(&target.command[0]);
        command
            .args(&target.command[1..])
            .current_dir(&target.working_dir);
        parameter_passing::apply_runtime_environment(&mut command, &env, &self.child_environment);
        let command = target.sandbox_invocation(command.into_std(), &self.child_environment)?;
        let result = process_executor::execute_streaming_recipe(
            Command::from(command),
            &HashMap::new(),
            prepared.stdin_content(),
            deadline.min(
                tokio::time::Instant::now()
                    + std::time::Duration::from_secs(recipe.launch.timeout_seconds),
            ),
            context.max_stdout_bytes,
            context.max_stderr_bytes,
            context.output_format,
            context.output_policy,
            context.out_schema.as_ref(),
            context.cancel_token.clone(),
            context.stdout_log_path.as_deref(),
            context.stderr_log_path.as_deref(),
            context.stdout_log_writer,
            context.stderr_log_writer,
        )
        .await;
        // On a supervision error, retain private files until writer teardown can
        // be established. Never clean or reuse a potentially live generation.
        if result.is_ok() {
            target
                .cleanup()
                .await
                .map_err(|error| RuntimeError::CleanupError(error.to_string()))?;
        }
        result
    }

    /// Create a new ProcessRuntime from database configuration.
    ///
    /// # Arguments
    /// * `runtime_name` - Lowercase runtime name (e.g., "python", "shell", "node")
    /// * `config` - Parsed `RuntimeExecutionConfig` from the runtime table
    /// * `packs_base_dir` - Base directory for pack storage
    /// * `runtime_envs_dir` - Base directory for isolated runtime environments
    pub fn new(
        runtime_name: String,
        config: RuntimeExecutionConfig,
        packs_base_dir: PathBuf,
        runtime_envs_dir: PathBuf,
    ) -> Self {
        Self {
            child_environment: Default::default(),
            runtime_name,
            config,
            packs_base_dir,
            runtime_envs_dir,
            inline_actions_dir: std::env::temp_dir().join("attune").join("inline_actions"),
        }
    }

    pub fn with_child_environment(
        mut self,
        environment: attune_common::child_process_environment::ChildProcessEnvironment,
    ) -> Self {
        self.child_environment = environment;
        self
    }

    /// Set an owned scratch directory for inline action source files.
    ///
    /// Production callers use the default worker scratch root. Tests and
    /// embedded callers can inject a run-owned directory to avoid cross-run
    /// filesystem coupling.
    pub fn with_inline_actions_dir(mut self, inline_actions_dir: PathBuf) -> Self {
        self.inline_actions_dir = inline_actions_dir;
        self
    }

    /// Resolve the pack directory from an action reference.
    ///
    /// Action refs are formatted as `pack_ref.action_name`, so the pack_ref
    /// is everything before the first dot.
    #[allow(dead_code)] // Completes logical API surface; exercised in unit tests
    fn resolve_pack_dir(&self, action_ref: &str) -> PathBuf {
        let pack_ref = action_ref.split('.').next().unwrap_or(action_ref);
        self.packs_base_dir.join(pack_ref)
    }

    /// Extract the pack_ref from an action reference.
    fn extract_pack_ref<'a>(&self, action_ref: &'a str) -> &'a str {
        action_ref.split('.').next().unwrap_or(action_ref)
    }

    /// Compute the external environment directory for a pack.
    ///
    /// Returns `{runtime_envs_dir}/{pack_ref}/{runtime_name}`,
    /// e.g., `/opt/attune/runtime_envs/python_example/python`.
    fn env_dir_for_pack(&self, pack_ref: &str) -> PathBuf {
        self.runtime_envs_dir
            .join(pack_ref)
            .join(&self.runtime_name)
    }

    /// Get the interpreter path, checking for an external pack environment first.
    #[cfg(test)]
    fn resolve_interpreter(&self, pack_dir: &Path, env_dir: Option<&Path>) -> PathBuf {
        self.config.resolve_interpreter_with_env(pack_dir, env_dir)
    }

    fn interpreter_is_available(&self, interpreter: &Path) -> bool {
        if interpreter.is_absolute() || interpreter.components().count() > 1 {
            return interpreter.exists();
        }

        self.child_environment
            .get("PATH")
            .map(|paths| env::split_paths(paths).any(|dir| dir.join(interpreter).exists()))
            .unwrap_or(false)
    }

    /// Set up the runtime environment for a pack at an external location.
    ///
    /// Environments are created at `{runtime_envs_dir}/{pack_ref}/{runtime_name}`
    /// to keep the pack directory clean and read-only.
    ///
    /// # Arguments
    /// * `pack_dir` - Absolute path to the pack directory (for manifest files)
    /// * `env_dir` - Absolute path to the environment directory to create
    pub async fn setup_pack_environment(
        &self,
        pack_dir: &Path,
        env_dir: &Path,
    ) -> RuntimeResult<()> {
        self.setup_pack_environment_with_key(pack_dir, env_dir, None, None)
            .await
    }

    pub(crate) fn uses_legacy_environment_lock(&self, env_dir: &Path) -> bool {
        self.config
            .environment
            .as_ref()
            .is_some_and(|environment| environment.env_type != "none")
            && !content_addressed_environment(env_dir)
    }

    pub(crate) fn try_reserve_environment_setup(
        &self,
        env_dir: &Path,
    ) -> RuntimeResult<Option<Arc<RuntimeEnvironmentWriter>>> {
        try_write_runtime_environment(&self.runtime_envs_dir, env_dir)
            .map(|lock| lock.map(Arc::new))
            .map_err(|error| RuntimeError::SetupError(error.to_string()))
    }

    pub(crate) async fn setup_pack_environment_for_pack(
        &self,
        pack_dir: &Path,
        env_dir: &Path,
        pack_ref: &str,
        reservation: Option<Arc<RuntimeEnvironmentWriter>>,
    ) -> RuntimeResult<()> {
        self.setup_pack_environment_reserved(pack_dir, env_dir, None, Some(pack_ref), reservation)
            .await
    }

    async fn setup_pack_environment_with_key(
        &self,
        pack_dir: &Path,
        env_dir: &Path,
        cache_key: Option<&RuntimeCacheKey>,
        pack_ref: Option<&str>,
    ) -> RuntimeResult<()> {
        let reservation = if self.uses_legacy_environment_lock(env_dir) {
            Some(
                self.try_reserve_environment_setup(env_dir)?
                    .ok_or_else(|| setup_busy(env_dir))?,
            )
        } else {
            None
        };
        self.setup_pack_environment_reserved(pack_dir, env_dir, cache_key, pack_ref, reservation)
            .await
    }

    async fn setup_pack_environment_for_execution(
        &self,
        pack_dir: &Path,
        env_dir: &Path,
        cache_key: Option<&RuntimeCacheKey>,
        pack_ref: &str,
    ) -> RuntimeResult<()> {
        let reservation = if self.uses_legacy_environment_lock(env_dir) {
            loop {
                if let Some(reservation) = self.try_reserve_environment_setup(env_dir)? {
                    break Some(reservation);
                }
                tokio::time::sleep(LEGACY_SETUP_RETRY_INTERVAL).await;
            }
        } else {
            None
        };
        self.setup_pack_environment_reserved(
            pack_dir,
            env_dir,
            cache_key,
            Some(pack_ref),
            reservation,
        )
        .await
    }

    async fn setup_pack_environment_reserved(
        &self,
        pack_dir: &Path,
        env_dir: &Path,
        cache_key: Option<&RuntimeCacheKey>,
        pack_ref: Option<&str>,
        reservation: Option<Arc<RuntimeEnvironmentWriter>>,
    ) -> RuntimeResult<()> {
        if self
            .config
            .environment
            .as_ref()
            .is_none_or(|environment| environment.env_type == "none")
        {
            return Ok(());
        }
        validate_environment_path(&self.runtime_envs_dir, env_dir)
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        let manifest_checksum = self
            .config
            .dependency_manifest_checksum(pack_dir)
            .await
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        let content_addressed = content_addressed_environment(env_dir);
        if self.uses_legacy_environment_lock(env_dir) && reservation.is_none() {
            return Err(setup_busy(env_dir));
        }
        if let Some(reservation) = reservation
            .as_ref()
            .filter(|_| !self.child_environment.uses_workload_sandbox())
        {
            let mut pending = PendingEnvironment::in_place(
                &self.runtime_envs_dir,
                env_dir,
                Arc::clone(reservation),
            )?;
            let result = self
                .setup_pack_environment_in_place(pack_dir, env_dir, &mut pending)
                .await;
            return pending.complete(result).await;
        }
        let marker = env_dir.file_name().unwrap_or_default().to_string_lossy();
        let is_ready = |path: &Path| environment_is_ready(path, cache_key);
        if is_ready(env_dir) {
            if !Self::environment_needs_setup(&self.config, pack_dir, env_dir)
                && self.environment_dependencies_ready(env_dir, manifest_checksum.as_deref())
            {
                return Ok(());
            }
            // The legacy writer owns the published destination across
            // retirement and staging. Shared content-addressed trees retain
            // their immutable publication behavior.
            if reservation.is_some() {
                self.retire_owned_environment(env_dir).await?;
            }
        }
        if env_dir.exists() {
            return Err(RuntimeError::SetupError(format!(
                "Runtime cache destination {} exists without a valid ready marker",
                env_dir.display()
            )));
        }
        let parent = env_dir.parent().ok_or_else(|| {
            RuntimeError::SetupError("Runtime cache destination has no parent".to_string())
        })?;
        std::fs::create_dir_all(parent)?;
        let temporary = parent.join(format!(".runtime.{}.tmp", uuid::Uuid::new_v4()));
        let mut pending =
            PendingEnvironment::staged(&self.runtime_envs_dir, &temporary, reservation)?;
        let result = async {
            self.setup_pack_environment_in_place(pack_dir, &temporary, &mut pending)
                .await?;
            validate_environment_path(&self.runtime_envs_dir, &temporary)
                .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
            validate_environment_path(&self.runtime_envs_dir, env_dir)
                .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
            if content_addressed {
                if let Some(pack_ref) = pack_ref {
                    RuntimeCacheKey::write_candidate_owner(&temporary, pack_ref)
                        .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
                }
            }
            if let Some(key) = cache_key {
                key.write_ready_marker(&temporary)?;
                key.publish(&temporary, env_dir)?;
            } else {
                write_runtime_marker(&temporary.join(READY_MARKER), &marker)?;
                match std::fs::rename(&temporary, env_dir) {
                    Ok(()) => {}
                    Err(_) if is_ready(env_dir) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        }
        .await;
        pending.complete(result).await
    }

    async fn setup_pack_environment_in_place(
        &self,
        pack_dir: &Path,
        env_dir: &Path,
        pending: &mut PendingEnvironment<'_>,
    ) -> RuntimeResult<()> {
        let env_cfg = match &self.config.environment {
            Some(cfg) if cfg.env_type != "none" => cfg,
            _ => {
                debug!(
                    "No environment configuration for runtime '{}', skipping setup",
                    self.runtime_name
                );
                return Ok(());
            }
        };

        let vars = self
            .config
            .build_template_vars_with_env(pack_dir, Some(env_dir));

        if env_dir.exists() && self.env_needs_recreate(env_cfg, pack_dir, env_dir) {
            self.retire_owned_environment(env_dir).await?;
        }

        if !env_dir.exists() {
            pending.remove_path = true;
            self.create_environment(
                env_cfg,
                pack_dir,
                env_dir,
                &vars,
                &mut pending.cleanup_receipt,
            )
            .await?;
        }
        self.install_dependencies_with_receipt(
            pack_dir,
            env_dir,
            Some(&mut pending.cleanup_receipt),
        )
        .await?;
        if Self::environment_needs_setup(&self.config, pack_dir, env_dir) {
            return Err(RuntimeError::SetupError(
                "Runtime setup did not produce a usable environment".into(),
            ));
        }
        Ok(())
    }

    /// Check whether an existing environment directory has a broken or missing
    /// interpreter and needs to be recreated.
    ///
    /// Returns `true` if the environment should be deleted and recreated.
    fn env_needs_recreate(
        &self,
        env_cfg: &EnvironmentConfig,
        pack_dir: &Path,
        env_dir: &Path,
    ) -> bool {
        let Some(interpreter) = configured_environment_interpreter(env_cfg, pack_dir, env_dir)
        else {
            return false;
        };
        if interpreter.is_file() {
            return false;
        }
        warn!(path = %env_dir.display(), interpreter = %interpreter.display(),
            "Recreating runtime environment with an unusable interpreter");
        true
    }

    pub(crate) fn environment_needs_setup(
        config: &RuntimeExecutionConfig,
        pack_dir: &Path,
        env_dir: &Path,
    ) -> bool {
        config.environment.as_ref().is_some_and(|environment| {
            environment.env_type != "none"
                && (!env_dir.is_dir()
                    || configured_environment_interpreter(environment, pack_dir, env_dir)
                        .is_some_and(|path| !path.is_file()))
        })
    }

    pub(crate) fn environment_dependencies_ready(
        &self,
        env_dir: &Path,
        manifest_checksum: Option<&str>,
    ) -> bool {
        manifest_checksum.is_none_or(|checksum| {
            self.config
                .environment
                .as_ref()
                .is_none_or(|environment| environment.env_type == "none")
                || self
                    .config
                    .dependencies
                    .as_ref()
                    .is_none_or(|dependencies| {
                        dependencies.install_command.is_empty()
                            || read_runtime_marker(&env_dir.join(DEPENDENCY_CHECKSUM_MARKER))
                                .is_ok_and(|stored| stored.trim() == checksum)
                    })
        })
    }

    /// Run the environment create_command to produce a new environment at `env_dir`.
    ///
    /// Ensures parent directories exist, resolves the create command template,
    /// executes it, and logs the result.
    async fn create_environment(
        &self,
        env_cfg: &EnvironmentConfig,
        pack_dir: &Path,
        env_dir: &Path,
        vars: &std::collections::HashMap<&str, String>,
        cleanup_receipt: &mut Option<process_executor::SetupProcessCompletion>,
    ) -> RuntimeResult<()> {
        if env_cfg.create_command.is_empty() {
            return Err(RuntimeError::SetupError(format!(
                "Environment type '{}' requires a create_command but none configured",
                env_cfg.env_type
            )));
        }

        // Ensure parent directories exist
        if let Some(parent) = env_dir.parent() {
            attune_common::utils::create_shared_dir_all(parent)
                .await
                .map_err(|e| {
                    RuntimeError::SetupError(format!(
                        "Failed to create environment parent directory {}: {}",
                        parent.display(),
                        e
                    ))
                })?;
        }

        let resolved_cmd = RuntimeExecutionConfig::resolve_command(&env_cfg.create_command, vars);
        let (program, args) = resolved_cmd
            .split_first()
            .ok_or_else(|| RuntimeError::SetupError("Empty create_command".to_string()))?;
        info!(
            "Creating {} environment at {} (executable: {}, argument_count: {})",
            env_cfg.env_type,
            env_dir.display(),
            executable_name(std::ffi::OsStr::new(program)),
            args.len(),
        );

        let mut command = Command::new(program);
        command.args(args);
        configure_setup_command(
            &mut command,
            pack_dir,
            env_dir,
            &self.child_environment,
            &self.config,
        );
        let command = self.child_environment.sandbox_environment_setup(
            command.into_std(),
            pack_dir,
            env_dir,
        )?;
        let output = process_executor::run_command_output_owned(
            Command::from(command),
            Some(cleanup_receipt),
        )
        .await
        .map_err(|e| {
            RuntimeError::SetupError(format!(
                "Failed to run environment create command '{}': {}",
                program, e
            ))
        })?;

        if !output.status.success() {
            return Err(runtime_setup_error(
                "Environment creation",
                output.status.code().unwrap_or(-1),
                &output.stderr,
            ));
        }

        info!(
            "Created {} environment at {}",
            env_cfg.env_type,
            env_dir.display()
        );

        Ok(())
    }

    /// Install dependencies for a pack if a manifest file is present.
    ///
    /// Reads the dependency configuration from `execution_config.dependencies`
    /// and runs the install command if the manifest file (e.g., requirements.txt)
    /// exists in the pack directory.
    ///
    /// # Arguments
    /// * `pack_dir` - Absolute path to the pack directory (for manifest files)
    /// * `env_dir` - Absolute path to the environment directory
    pub async fn install_dependencies(&self, pack_dir: &Path, env_dir: &Path) -> RuntimeResult<()> {
        if self.config.dependencies.is_none() || content_addressed_environment(env_dir) {
            return self
                .install_dependencies_with_receipt(pack_dir, env_dir, None)
                .await;
        }
        let reservation = self
            .try_reserve_environment_setup(env_dir)?
            .ok_or_else(|| setup_busy(env_dir))?;
        let mut pending =
            PendingEnvironment::in_place(&self.runtime_envs_dir, env_dir, reservation)?;
        let result = self
            .install_dependencies_with_receipt(
                pack_dir,
                env_dir,
                Some(&mut pending.cleanup_receipt),
            )
            .await;
        pending.complete(result).await
    }

    async fn install_dependencies_with_receipt(
        &self,
        pack_dir: &Path,
        env_dir: &Path,
        cleanup_receipt: Option<&mut Option<process_executor::SetupProcessCompletion>>,
    ) -> RuntimeResult<()> {
        let dep_cfg = match &self.config.dependencies {
            Some(cfg) => cfg,
            None => {
                debug!(
                    "No dependency configuration for runtime '{}', skipping",
                    self.runtime_name
                );
                return Ok(());
            }
        };

        validate_environment_path(&self.runtime_envs_dir, env_dir)
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        let Some(current_checksum) = self
            .config
            .dependency_manifest_checksum(pack_dir)
            .await
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?
        else {
            debug!(
                "No dependency manifest '{}' found in {}, skipping installation",
                dep_cfg.manifest_file,
                pack_dir.display()
            );
            return Ok(());
        };

        if dep_cfg.install_command.is_empty() {
            warn!(
                "Dependency manifest '{}' found but no install_command configured for runtime '{}'",
                dep_cfg.manifest_file, self.runtime_name
            );
            return Ok(());
        }

        // Check whether dependencies have already been installed for the current
        // manifest content. We store a SHA-256 checksum of the manifest file in a
        // marker file inside env_dir. If the checksum matches, we skip the
        // (potentially expensive) install command.
        let marker_path = env_dir.join(DEPENDENCY_CHECKSUM_MARKER);

        if let Ok(stored) = read_runtime_marker(&marker_path) {
            if stored.trim() == current_checksum {
                debug!(
                    "Dependencies already installed for runtime '{}' in {} (manifest unchanged)",
                    self.runtime_name,
                    env_dir.display(),
                );
                return Ok(());
            }
        }

        // Build template vars with the external env_dir
        let vars = self
            .config
            .build_template_vars_with_env(pack_dir, Some(env_dir));
        let resolved_cmd = RuntimeExecutionConfig::resolve_command(&dep_cfg.install_command, &vars);

        let (program, args) = resolved_cmd
            .split_first()
            .ok_or_else(|| RuntimeError::SetupError("Empty install_command".to_string()))?;
        info!(
            "Installing dependencies for pack at {} (executable: {}, argument_count: {})",
            pack_dir.display(),
            executable_name(std::ffi::OsStr::new(program)),
            args.len(),
        );

        let mut command = Command::new(program);
        command.args(args);
        configure_setup_command(
            &mut command,
            pack_dir,
            env_dir,
            &self.child_environment,
            &self.config,
        );
        let command = self.child_environment.sandbox_environment_setup(
            command.into_std(),
            pack_dir,
            env_dir,
        )?;
        let output =
            process_executor::run_command_output_owned(Command::from(command), cleanup_receipt)
                .await
                .map_err(|e| {
                    RuntimeError::SetupError(format!(
                        "Failed to run dependency install command '{}': {}",
                        program, e
                    ))
                })?;

        if !output.status.success() {
            return Err(runtime_setup_error(
                "Dependency installation",
                output.status.code().unwrap_or(-1),
                &output.stderr,
            ));
        }

        info!(
            "Dependencies installed successfully for runtime '{}' in {}",
            self.runtime_name,
            env_dir.display()
        );
        debug!(
            "Dependency install command produced {} stdout bytes",
            output.stdout.len()
        );

        validate_environment_path(&self.runtime_envs_dir, env_dir)
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;

        // Write the checksum marker so subsequent calls skip the install.
        write_runtime_marker(&marker_path, &current_checksum).map_err(|error| {
            RuntimeError::SetupError(format!(
                "Failed to write dependency marker {}: {}",
                marker_path.display(),
                error
            ))
        })?;

        Ok(())
    }

    /// Check whether a pack has dependencies that need to be installed.
    pub fn pack_has_dependencies(&self, pack_dir: &Path) -> bool {
        self.config.has_dependencies(pack_dir)
    }

    /// Check whether the environment for a pack exists at the external location.
    pub fn environment_exists(&self, pack_ref: &str) -> bool {
        let env_dir = self.env_dir_for_pack(pack_ref);
        env_dir.exists()
    }

    /// Get a reference to the execution config.
    pub fn config(&self) -> &RuntimeExecutionConfig {
        &self.config
    }

    fn build_shell_inline_wrapper(
        &self,
        merged_parameters: &HashMap<String, serde_json::Value>,
        code: &str,
    ) -> RuntimeResult<String> {
        let mut script = String::new();
        script.push_str("#!/bin/bash\n");
        script.push_str("set -e\n\n");

        script.push_str("# Action parameters\n");
        for (key, value) in merged_parameters {
            let value_str = match value {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => serde_json::to_string(value)?,
            };
            let escaped = bash_single_quote_escape(&value_str);
            // Define shell variables for the inline action without exporting
            // them into the process environment. This keeps secrets available
            // to the current script while preventing leakage via `printenv`
            // or to child processes spawned by the action.
            let identifier = shell_identifier(key);
            script.push_str(&format!(
                "PARAM_{}='{}'\n",
                identifier.to_uppercase(),
                escaped
            ));
            script.push_str(&format!("{}='{}'\n", identifier, escaped));
        }
        script.push('\n');
        script.push_str("# Action code\n");
        script.push_str(code);

        Ok(script)
    }

    async fn materialize_inline_code(
        &self,
        execution_id: i64,
        merged_parameters: &HashMap<String, serde_json::Value>,
        code: &str,
        effective_config: &RuntimeExecutionConfig,
    ) -> RuntimeResult<(PathBuf, bool)> {
        let inline_dir = &self.inline_actions_dir;
        tokio::fs::create_dir_all(inline_dir).await.map_err(|e| {
            RuntimeError::ExecutionFailed(format!(
                "Failed to create inline action directory {}: {}",
                inline_dir.display(),
                e
            ))
        })?;

        let extension = effective_config
            .inline_execution
            .extension
            .as_deref()
            .unwrap_or("");
        let extension = if extension.is_empty() {
            String::new()
        } else if extension.starts_with('.') {
            extension.to_string()
        } else {
            format!(".{}", extension)
        };

        let inline_code = if effective_config.inline_execution.inject_shell_helpers {
            self.build_shell_inline_wrapper(merged_parameters, code)?
        } else {
            code.to_string()
        };

        // A numeric execution ID is metadata, not a globally unique filename.
        // Keep tempfile's exclusive creation guarantee and retain the resulting
        // path until the execution's normal/error/cancellation cleanup runs.
        let mut inline_file = tempfile::Builder::new()
            .prefix(&format!("exec_{execution_id}_"))
            .suffix(&extension)
            .tempfile_in(inline_dir)
            .map_err(|e| {
                RuntimeError::ExecutionFailed(format!(
                    "Failed to create inline action file in {}: {}",
                    inline_dir.display(),
                    e
                ))
            })?;
        std::io::Write::write_all(&mut inline_file, inline_code.as_bytes()).map_err(|e| {
            RuntimeError::ExecutionFailed(format!(
                "Failed to write inline action file in {}: {}",
                inline_dir.display(),
                e
            ))
        })?;
        let (_, inline_path) = inline_file.keep().map_err(|e| {
            RuntimeError::ExecutionFailed(format!(
                "Failed to retain inline action file in {}: {}",
                inline_dir.display(),
                e.error
            ))
        })?;

        Ok((
            inline_path,
            effective_config.inline_execution.inject_shell_helpers,
        ))
    }

    async fn ensure_runtime_environment(
        &self,
        action_ref: &str,
        pack_dir: &Path,
        env_dir: &Path,
        effective_config: &RuntimeExecutionConfig,
        cache_key: Option<&RuntimeCacheKey>,
    ) -> RuntimeResult<()> {
        if effective_config.environment.is_none() || !pack_dir.exists() {
            return Ok(());
        }

        let env_lock = get_env_setup_lock(env_dir);
        let _guard = env_lock.lock().await;
        validate_environment_path(&self.runtime_envs_dir, env_dir)
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;

        let setup_runtime = ProcessRuntime::new(
            self.runtime_name.clone(),
            effective_config.clone(),
            self.packs_base_dir.clone(),
            self.runtime_envs_dir.clone(),
        )
        .with_child_environment(self.child_environment.clone());
        if self.child_environment.uses_workload_sandbox() {
            if environment_is_ready(env_dir, cache_key)
                && (cache_key.is_some()
                    || !Self::environment_needs_setup(effective_config, pack_dir, env_dir))
            {
                return Ok(());
            }
            return setup_runtime
                .setup_pack_environment_for_execution(
                    pack_dir,
                    env_dir,
                    cache_key,
                    self.extract_pack_ref(action_ref),
                )
                .await;
        }

        let broken_interpreter = effective_config
            .environment
            .as_ref()
            .and_then(|environment| {
                configured_environment_interpreter(environment, pack_dir, env_dir)
            })
            .is_some_and(|path| !path.is_file() && path.is_symlink());
        let uses_legacy_lock = setup_runtime.uses_legacy_environment_lock(env_dir);
        if env_dir.exists() && broken_interpreter && !uses_legacy_lock {
            if let Err(error) = self.retire_owned_environment(env_dir).await {
                warn!(action_ref, %error, "Failed to retire broken runtime environment");
            }
        }

        if !env_dir.exists()
            || (uses_legacy_lock
                && Self::environment_needs_setup(effective_config, pack_dir, env_dir))
        {
            setup_runtime
                .setup_pack_environment_for_execution(
                    pack_dir,
                    env_dir,
                    cache_key,
                    self.extract_pack_ref(action_ref),
                )
                .await?;
        }
        Ok(())
    }

    async fn remove_owned_setup_path(&self, path: &Path) -> RuntimeResult<()> {
        let root = self.runtime_envs_dir.clone();
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || remove_environment_directory(&root, &path))
            .await
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?
            .map_err(|error| RuntimeError::SetupError(error.to_string()))
    }

    async fn retire_owned_environment(&self, path: &Path) -> RuntimeResult<()> {
        let quarantine = quarantine_environment_directory(&self.runtime_envs_dir, path)
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        if let Some(quarantine) = quarantine {
            self.remove_owned_setup_path(&quarantine).await?;
        }
        Ok(())
    }

    async fn read_legacy_environment(
        &self,
        env_dir: &Path,
    ) -> RuntimeResult<RuntimeEnvironmentReader> {
        loop {
            if let Some(reader) = try_read_runtime_environment(&self.runtime_envs_dir, env_dir)
                .map_err(|error| RuntimeError::SetupError(error.to_string()))?
            {
                return Ok(reader);
            }
            tokio::time::sleep(LEGACY_SETUP_RETRY_INTERVAL).await;
        }
    }

    async fn prepare_legacy_execution(
        &self,
        context: &ExecutionContext,
        pack_dir: &Path,
        config: &RuntimeExecutionConfig,
        version: Option<&str>,
        env_suffix: Option<&str>,
    ) -> RuntimeResult<(Option<PathBuf>, PathBuf, Option<RuntimeEnvironmentReader>)> {
        if config
            .environment
            .as_ref()
            .is_none_or(|environment| environment.env_type == "none")
        {
            config
                .dependency_manifest_path(pack_dir)
                .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
            return Ok((
                None,
                config.resolve_interpreter_with_env(pack_dir, None),
                None,
            ));
        }
        let dependency_digest = config
            .dependency_manifest_checksum(pack_dir)
            .await
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?
            .unwrap_or_else(|| sha256_bytes(&[]));
        let pack_ref = self.extract_pack_ref(&context.action_ref);
        let cache_key = context
            .env
            .get("ATTUNE_PACK_RELEASE_DIGEST")
            .and_then(|digest| {
                RuntimeCacheKey::new(
                    digest,
                    &dependency_digest,
                    &self.runtime_name,
                    version.unwrap_or("default"),
                    &std::env::var("ATTUNE_WORKER_IMAGE_FORMAT_VERSION")
                        .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string()),
                )
                .ok()
            });
        let env_dir = match &cache_key {
            Some(key) => key.path(&self.runtime_envs_dir),
            None => pack_environment_path(
                &self.runtime_envs_dir,
                pack_ref,
                env_suffix.unwrap_or(&self.runtime_name),
            )
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?,
        };
        validate_environment_path(&self.runtime_envs_dir, &env_dir)
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        let setup = || {
            self.ensure_runtime_environment(
                &context.action_ref,
                pack_dir,
                &env_dir,
                config,
                cache_key.as_ref(),
            )
        };
        let read_lock = if cache_key.is_none() {
            loop {
                let reader = self.read_legacy_environment(&env_dir).await?;
                let needs_setup = pack_dir.is_dir()
                    && (Self::environment_needs_setup(config, pack_dir, &env_dir)
                        || (self.child_environment.uses_workload_sandbox()
                            && !environment_is_ready(&env_dir, None)));
                if !needs_setup {
                    break Some(reader);
                }
                drop(reader);
                if let Err(error) = setup().await {
                    if self.child_environment.uses_workload_sandbox() {
                        return Err(error);
                    }
                    warn!(action_ref = %context.action_ref, %error, "Failed to set up runtime environment, trying the system interpreter");
                    break Some(self.read_legacy_environment(&env_dir).await?);
                }
                // Another writer can take ownership before this reader. Verify
                // what is actually present after the reservation is reacquired.
            }
        } else {
            if let Err(error) = setup().await {
                if self.child_environment.uses_workload_sandbox() {
                    return Err(error);
                }
                warn!(action_ref = %context.action_ref, %error, "Failed to set up runtime environment, trying the system interpreter");
            }
            None
        };
        validate_environment_path(&self.runtime_envs_dir, &env_dir)
            .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        if let Some(key) = cache_key.as_ref().filter(|key| key.is_ready(&env_dir)) {
            key.write_pack_ref_marker(&env_dir, pack_ref)
                .map_err(|error| RuntimeError::SetupError(error.to_string()))?;
        }
        let interpreter_env = if cache_key.is_some()
            && self.child_environment.uses_workload_sandbox()
            && Self::environment_needs_setup(config, pack_dir, &env_dir)
        {
            None
        } else {
            Some(env_dir.as_path())
        };
        let interpreter = config.resolve_interpreter_with_env(pack_dir, interpreter_env);
        Ok((Some(env_dir), interpreter, read_lock))
    }
}

#[async_trait]
impl Runtime for ProcessRuntime {
    fn supports_toolchain_recipes(&self) -> bool {
        true
    }
    fn name(&self) -> &str {
        &self.runtime_name
    }

    fn can_execute(&self, context: &ExecutionContext) -> bool {
        // Match by runtime_name if specified in the context.
        // When an explicit runtime_name is provided, it is authoritative —
        // we only match if the name matches; we do NOT fall through to
        // extension-based matching because the caller has already decided
        // which runtime should handle this action.
        if let Some(ref name) = context.runtime_name {
            return name.eq_ignore_ascii_case(&self.runtime_name);
        }

        if let Some(recipe) = &self.config.lifecycle {
            let path = context
                .code_path
                .as_deref()
                .unwrap_or_else(|| Path::new(&context.entry_point));
            return path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    recipe.extensions.iter().any(|candidate| {
                        extension.eq_ignore_ascii_case(candidate.trim_start_matches('.'))
                    })
                });
        }

        // No runtime_name specified — fall back to file extension matching
        if let Some(ref code_path) = context.code_path {
            if self.config.matches_file_extension(code_path) {
                return true;
            }
        }

        // Check entry_point extension
        self.config
            .matches_file_extension(Path::new(&context.entry_point))
    }

    async fn execute(&self, context: ExecutionContext) -> RuntimeResult<ExecutionResult> {
        if let Some(recipe) = context
            .runtime_config_override
            .as_ref()
            .unwrap_or(&self.config)
            .lifecycle
            .clone()
        {
            return self.execute_recipe(context, recipe).await;
        }
        if let Some(ref ver) = context.selected_runtime_version {
            info!(
                "Executing action '{}' (execution_id: {}) with runtime '{}' version {}, \
                 parameter delivery: {:?}, format: {:?}, output format: {:?}",
                context.action_ref,
                context.execution_id,
                self.runtime_name,
                ver,
                context.parameter_delivery,
                context.parameter_format,
                context.output_format,
            );
        } else {
            info!(
                "Executing action '{}' (execution_id: {}) with runtime '{}', \
                 parameter delivery: {:?}, format: {:?}, output format: {:?}",
                context.action_ref,
                context.execution_id,
                self.runtime_name,
                context.parameter_delivery,
                context.parameter_format,
                context.output_format,
            );
        }

        let started = tokio::time::Instant::now();
        let deadline = context
            .timeout
            .map(|seconds| {
                started
                    .checked_add(std::time::Duration::from_secs(seconds))
                    .ok_or_else(|| RuntimeError::InvalidAction("Invalid execution timeout".into()))
            })
            .transpose()?;
        let pack_ref = self.extract_pack_ref(&context.action_ref);
        let pack_dir = context
            .working_dir
            .clone()
            .unwrap_or_else(|| self.packs_base_dir.join(pack_ref));
        // Only configurations that cannot launch pack setup code can report
        // an interruption during preparation as a definite prelaunch stop.
        let observe_recovery_exit = context.observe_recovery_exit
            && self.config.environment.is_none()
            && context
                .runtime_config_override
                .as_ref()
                .is_none_or(|config| config.environment.is_none());
        let prepare = async {
            let config = context
                .runtime_config_override
                .as_ref()
                .unwrap_or(&self.config);
            let version = context.selected_runtime_version.as_deref();
            let prepare_config = |config, version, suffix| {
                self.prepare_legacy_execution(&context, &pack_dir, config, version, suffix)
            };
            let (env_dir, interpreter, read_lock) =
                prepare_config(config, version, context.runtime_env_dir_suffix.as_deref()).await?;
            if self.interpreter_is_available(&interpreter) {
                return Ok((config, version, env_dir, interpreter, read_lock));
            }
            drop(read_lock);
            if context.runtime_config_override.is_some() {
                warn!(
                    action_ref = %context.action_ref,
                    version,
                    "Selected interpreter unavailable, trying the base runtime"
                );
                let (env_dir, interpreter, read_lock) =
                    prepare_config(&self.config, None, None).await?;
                if self.interpreter_is_available(&interpreter) {
                    return Ok((&self.config, None, env_dir, interpreter, read_lock));
                }
            }
            Err(RuntimeError::SetupError(format!(
                "Interpreter '{}' is not available for action '{}' on this worker",
                interpreter.display(),
                context.action_ref,
            )))
        };
        let (effective_config, selected_runtime_version, env_dir, interpreter, environment_reader) = tokio::select! {
            biased;
            _ = action_cancelled(context.cancel_token.as_ref()) => {
                return Ok(interrupted_legacy_execution(started, context.timeout, false, observe_recovery_exit));
            }
            _ = action_deadline(deadline) => {
                return Ok(interrupted_legacy_execution(started, context.timeout, true, observe_recovery_exit));
            }
            result = prepare => result?,
        };
        let env_dir_opt = env_dir.as_deref();

        info!(
            "Resolved interpreter: {} (env_dir: {}, env_exists: {}, pack_dir: {}, version: {})",
            interpreter.display(),
            env_dir_opt
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            env_dir_opt.is_some_and(Path::exists),
            pack_dir.display(),
            selected_runtime_version.unwrap_or("default"),
        );

        // Prepare environment and parameters according to delivery method
        let mut env = context.env.clone();

        // Inject runtime-specific environment variables from execution_config.
        // These are template-based (e.g., NODE_PATH={env_dir}/node_modules) and
        // resolved against the current pack/env directories.
        if !effective_config.env_vars.is_empty() {
            let vars = effective_config.build_template_vars_with_env(&pack_dir, env_dir_opt);
            for (key, env_var_config) in &effective_config.env_vars {
                if parameter_passing::is_reserved_runtime_env_var(key) {
                    warn!(
                        "Ignoring runtime-configured reserved environment variable {} for action {}",
                        key, context.action_ref
                    );
                    continue;
                }
                let current = env.get(key).map(String::as_str).or_else(|| {
                    self.child_environment
                        .get(key)
                        .and_then(std::ffi::OsStr::to_str)
                });
                let resolved = env_var_config.resolve(&vars, current);
                debug!("Setting runtime env var: {}", key);
                env.insert(key.clone(), resolved);
            }
        }
        // Merge secrets into parameters as a single JSON document.
        // Actions receive everything via one readline() on stdin.
        // Secret values are already JsonValue (string, object, array, etc.)
        // so they are inserted directly without wrapping.
        let merged_parameters =
            parameter_passing::merge_parameters_and_secrets(&context.parameters, &context.secrets);

        let param_config = ParameterDeliveryConfig {
            delivery: context.parameter_delivery,
            format: context.parameter_format,
        };
        let prepared_params =
            parameter_passing::prepare_parameters(&merged_parameters, &mut env, param_config)?;
        parameter_passing::merge_execution_environment(&mut env, &context.execution_env)?;
        let mut parameters_stdin = prepared_params.stdin_content();

        // Determine working directory: use context override, or pack dir
        let working_dir = context
            .working_dir
            .as_deref()
            .filter(|p| p.exists())
            .or_else(|| {
                if pack_dir.exists() {
                    Some(pack_dir.as_path())
                } else {
                    None
                }
            });

        // Build the command based on whether we have a file or inline code
        let mut temp_inline_file: Option<PathBuf> = None;
        let cmd = if let Some(ref code_path) = context.code_path {
            // File-based execution: interpreter [args] <action_file>
            debug!("Executing file: {}", code_path.display());
            process_executor::build_action_command(
                &interpreter,
                &effective_config.interpreter.args,
                code_path,
                working_dir,
                &env,
                &self.child_environment,
            )
        } else if let Some(ref code) = context.code {
            match effective_config.inline_execution.strategy {
                InlineExecutionStrategy::Direct => {
                    debug!("Executing inline code directly ({} bytes)", code.len());
                    let mut cmd = process_executor::build_inline_command(
                        &interpreter,
                        code,
                        &env,
                        &self.child_environment,
                    );
                    if let Some(dir) = working_dir {
                        cmd.current_dir(dir);
                    }
                    cmd
                }
                InlineExecutionStrategy::TempFile => {
                    debug!("Executing inline code via temp file ({} bytes)", code.len());
                    let (inline_path, consumes_parameters) = self
                        .materialize_inline_code(
                            context.execution_id,
                            &merged_parameters,
                            code,
                            effective_config,
                        )
                        .await?;
                    if consumes_parameters {
                        parameters_stdin = None;
                    }
                    temp_inline_file = Some(inline_path.clone());
                    process_executor::build_action_command(
                        &interpreter,
                        &effective_config.interpreter.args,
                        &inline_path,
                        working_dir,
                        &env,
                        &self.child_environment,
                    )
                }
            }
        } else {
            // No code_path and no inline code — try treating entry_point as a file
            // relative to the pack's actions directory
            let action_file = pack_dir.join("actions").join(&context.entry_point);
            if action_file.exists() {
                debug!("Executing action file: {}", action_file.display());
                process_executor::build_action_command(
                    &interpreter,
                    &effective_config.interpreter.args,
                    &action_file,
                    working_dir,
                    &env,
                    &self.child_environment,
                )
            } else {
                error!(
                    "No code, code_path, or action file found for action '{}'. \
                     Tried: {}",
                    context.action_ref,
                    action_file.display()
                );
                return Err(RuntimeError::InvalidAction(format!(
                    "No executable content found for action '{}'. \
                     Expected file at: {}",
                    context.action_ref,
                    action_file.display()
                )));
            }
        };

        let mut sandbox_paths = vec![pack_dir.as_path()];
        if let Some(path) = env_dir_opt {
            sandbox_paths.push(path);
        }
        if let Some(path) = temp_inline_file.as_deref() {
            sandbox_paths.push(path);
        }
        let (cmd, sandbox_exit) = match self.child_environment.sandbox_workload_observed(
            cmd.into_std(),
            &sandbox_paths,
            None,
            observe_recovery_exit,
        ) {
            Ok((command, sandbox_exit)) => (Command::from(command), sandbox_exit),
            Err(error) => {
                if let Some(path) = temp_inline_file {
                    tokio::fs::remove_file(path).await?;
                }
                return Err(error.into());
            }
        };

        let cancelled = context
            .cancel_token
            .as_ref()
            .is_some_and(|token| token.is_cancelled());
        let expired = deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now());
        if cancelled || expired {
            if let Some(path) = temp_inline_file {
                tokio::fs::remove_file(path).await?;
            }
            return Ok(interrupted_legacy_execution(
                started,
                context.timeout,
                expired && !cancelled,
                observe_recovery_exit,
            ));
        }

        // Log the spawned process accurately instead of using Command's shell-like Debug output.
        info!(
            "Running command: {} (action: '{}', execution_id: {}, working_dir: {:?})",
            format_command_for_log(&cmd),
            context.action_ref,
            context.execution_id,
            working_dir
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<none>".to_string()),
        );

        // Execute with streaming output capture (with optional cancellation support).
        // Secrets are already merged into parameters — no separate secrets arg needed.
        let result = process_executor::execute_streaming_with_ownership(
            cmd,
            &HashMap::new(),
            parameters_stdin,
            context.timeout,
            context.max_stdout_bytes,
            context.max_stderr_bytes,
            context.output_format,
            context.output_policy,
            context.out_schema.as_ref(),
            context.cancel_token.clone(),
            context.stdout_log_path.as_deref(),
            context.stderr_log_path.as_deref(),
            context.stdout_log_writer,
            context.stderr_log_writer,
            false,
            observe_recovery_exit,
            sandbox_exit,
            environment_reader,
            deadline,
        )
        .await;

        if let Some(path) = temp_inline_file {
            let _ = tokio::fs::remove_file(path).await;
        }

        result
    }

    async fn setup(&self) -> RuntimeResult<()> {
        if let Some(recipe) = &self.config.lifecycle {
            return recipe
                .discover(&self.child_environment)
                .await
                .map(|_| ())
                .map_err(|error| RuntimeError::SetupError(error.to_string()));
        }
        let binary = &self.config.interpreter.binary;
        if self.interpreter_is_available(Path::new(binary)) {
            debug!(
                runtime = self.runtime_name,
                executable = binary,
                "Process runtime ready"
            );
        } else {
            warn!(
                runtime = self.runtime_name,
                executable = binary,
                "Interpreter is unavailable on this worker"
            );
        }

        Ok(())
    }

    async fn cleanup(&self) -> RuntimeResult<()> {
        info!("Cleaning up ProcessRuntime '{}'", self.runtime_name);
        Ok(())
    }

    async fn validate(&self) -> RuntimeResult<()> {
        self.setup().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use attune_common::models::runtime::{
        DependencyConfig, EnvironmentConfig, InlineExecutionConfig, InlineExecutionStrategy,
        InterpreterConfig, RuntimeEnvVarConfig, RuntimeEnvVarOperation, RuntimeEnvVarSpec,
        RuntimeExecutionConfig,
    };
    use attune_common::models::{OutputFormat, ParameterDelivery, ParameterFormat};
    use std::collections::HashMap;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[tokio::test]
    async fn recipe_actions_preserve_stdin_and_only_deliver_tokens_at_invocation() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("example");
        std::fs::create_dir(&pack).unwrap();
        let recipe: attune_common::runtime_lifecycle::RuntimeRecipe =
            serde_json::from_value(serde_json::json!({
                "tools":[{"name":"host","binaries":["/bin/sh"],
                    "args":["-c","test -z \"${ATTUNE_API_TOKEN+x}\" && printf 'fixture 1.0'"],
                    "version_pattern":"fixture (?<version>[0-9.]+)","primary":true}],
                "extensions":["sh"],
                "prepare":[{"command":["{tool_host}","-c","test -z \"${ATTUNE_API_TOKEN+x}\""]}],
                "launch":{"command":["{tool_host}","{source_file}"]}
            }))
            .unwrap();
        let environment =
            attune_common::child_process_environment::ChildProcessEnvironment::from_parent(
                [
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    ("ATTUNE_API_TOKEN".into(), "manager-token".into()),
                    (
                        "ATTUNE_RUNTIME_RECIPE_DIGESTS".into(),
                        recipe.digest().unwrap().into(),
                    ),
                ],
                &[],
            )
            .unwrap();
        let runtime = ProcessRuntime::new(
            "fixture".into(),
            RuntimeExecutionConfig {
                lifecycle: Some(recipe),
                ..Default::default()
            },
            root.path().into(),
            root.path().join("environments"),
        )
        .with_child_environment(environment);
        let mut context = ExecutionContext::test_context("example.action".into(),
            Some("test \"$ATTUNE_API_TOKEN\" = attempt-token || exit 7\nread -r parameters\nprintf '%s\\n' \"$parameters\"".into()));
        context.runtime_name = Some("fixture".into());
        context.working_dir = Some(pack.clone());
        context
            .parameters
            .insert("message".into(), serde_json::json!("hello"));
        context
            .env
            .insert("ATTUNE_API_TOKEN".into(), "attempt-token".into());
        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        let value: serde_json::Value = serde_json::from_str(result.stdout.trim()).unwrap();
        assert_eq!(value["message"], "hello");
        assert_eq!(std::fs::read_dir(pack).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_dir(root.path().join("environments/lifecycle-generations"))
                .unwrap()
                .count(),
            0
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unadmitted_recipe_never_falls_back_to_an_interpreter() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("example")).unwrap();
        let recipe:attune_common::runtime_lifecycle::RuntimeRecipe=serde_json::from_value(serde_json::json!({
            "tools":[{"name":"host","binaries":["/bin/sh"],"args":["-c","printf 1"],"version_pattern":"(?<version>1)","primary":true}],
            "launch":{"command":["{tool_host}","{source_file}"]}
        })).unwrap();
        let runtime = ProcessRuntime::new(
            "fixture".into(),
            RuntimeExecutionConfig {
                lifecycle: Some(recipe),
                ..Default::default()
            },
            root.path().into(),
            root.path().join("environments"),
        )
        .with_child_environment(
            attune_common::child_process_environment::ChildProcessEnvironment::from_parent([], &[])
                .unwrap(),
        );
        let mut context = ExecutionContext::test_context(
            "example.action".into(),
            Some("printf should-not-run".into()),
        );
        context.working_dir = Some(root.path().join("example"));
        assert!(runtime
            .execute(context)
            .await
            .unwrap_err()
            .to_string()
            .contains("not admitted"));
        assert!(!root.path().join("environments").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recipe_dispatch_uses_captured_configuration_instead_of_display_name() {
        let root = TempDir::new().unwrap();
        let recipe:attune_common::runtime_lifecycle::RuntimeRecipe=serde_json::from_value(serde_json::json!({
            "tools":[{"name":"fixture","binaries":["/bin/sh"],"args":["-c","printf 1"],"version_pattern":"(?<version>1)","primary":true}],
            "launch":{"command":["{tool_fixture}","{source_file}"]}
        })).unwrap();
        let mut registry = super::super::RuntimeRegistry::new();
        registry.register(Box::new(super::super::NativeRuntime::new()));
        registry.register(Box::new(
            ProcessRuntime::new(
                "generic".into(),
                RuntimeExecutionConfig::default(),
                root.path().into(),
                root.path().join("environments"),
            )
            .with_child_environment(
                attune_common::child_process_environment::ChildProcessEnvironment::from_parent(
                    [],
                    &[],
                )
                .unwrap(),
            ),
        ));
        let mut context =
            ExecutionContext::test_context("example.action".into(), Some("exit 0".into()));
        context.runtime_name = Some("native".into());
        context.runtime_config_override = Some(RuntimeExecutionConfig {
            lifecycle: Some(recipe),
            ..Default::default()
        });
        let selected = registry.get_runtime(&context).unwrap();
        assert_eq!(selected.name(), "generic");
        assert!(selected
            .execute(context)
            .await
            .unwrap_err()
            .to_string()
            .contains("not admitted"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recipe_timeout_includes_preparation_and_does_not_launch() {
        let root = TempDir::new().unwrap();
        let recipe: attune_common::runtime_lifecycle::RuntimeRecipe = serde_json::from_value(serde_json::json!({
            "tools":[{"name":"fixture","binaries":["/bin/sh"],"args":["-c","printf 1"],"version_pattern":"(?<version>1)","primary":true}],
            "extensions":["sh"],"prepare":[{"command":["/bin/sleep","30"]}],
            "launch":{"command":["{tool_fixture}","{source_file}"]}
        })).unwrap();
        let environment =
            attune_common::child_process_environment::ChildProcessEnvironment::from_parent(
                [(
                    "ATTUNE_RUNTIME_RECIPE_DIGESTS".into(),
                    recipe.digest().unwrap().into(),
                )],
                &[],
            )
            .unwrap();
        let runtime = ProcessRuntime::new(
            "fixture".into(),
            RuntimeExecutionConfig {
                lifecycle: Some(recipe),
                ..Default::default()
            },
            root.path().into(),
            root.path().join("generations"),
        )
        .with_child_environment(environment);
        let mut context = ExecutionContext::test_context(
            "adhoc.action".into(),
            Some("printf should-not-launch".into()),
        );
        context.timeout = Some(1);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), runtime.execute(context))
                .await
                .expect("Preparation ignored action timeout");
        let result = result.unwrap();
        assert!(result.timed_out);
        assert!(!result.is_success());
        assert_eq!(
            std::fs::read_dir(root.path().join("generations/lifecycle-generations"))
                .unwrap()
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recipe_launch_uses_only_the_remaining_execution_budget() {
        let root = TempDir::new().unwrap();
        let recipe: attune_common::runtime_lifecycle::RuntimeRecipe = serde_json::from_value(serde_json::json!({
            "tools":[{"name":"fixture","binaries":["/bin/sh"],"args":["-c","printf 1"],"version_pattern":"(?<version>1)","primary":true}],
            "extensions":["sh"],"prepare":[{"command":["/bin/sleep","0.6"]}],
            "launch":{"command":["{tool_fixture}","{source_file}"]}
        })).unwrap();
        let environment =
            attune_common::child_process_environment::ChildProcessEnvironment::from_parent(
                [(
                    "ATTUNE_RUNTIME_RECIPE_DIGESTS".into(),
                    recipe.digest().unwrap().into(),
                )],
                &[],
            )
            .unwrap();
        let runtime = ProcessRuntime::new(
            "fixture".into(),
            RuntimeExecutionConfig {
                lifecycle: Some(recipe),
                ..Default::default()
            },
            root.path().into(),
            root.path().join("generations"),
        )
        .with_child_environment(environment);
        let mut context = ExecutionContext::test_context(
            "adhoc.action".into(),
            Some("exec /bin/sleep 0.6".into()),
        );
        context.timeout = Some(1);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), runtime.execute(context))
                .await
                .unwrap()
                .unwrap();
        assert!(
            result.timed_out,
            "Preparation and launch each received a fresh timeout budget"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux bubblewrap and unprivileged namespaces"]
    async fn sandbox_recipe_inline_uses_owned_inputs_and_private_writable_tmp() {
        let root = TempDir::new().unwrap();
        let recipe:attune_common::runtime_lifecycle::RuntimeRecipe = serde_json::from_value(serde_json::json!({
            "tools":[{"name":"fixture","binaries":["/bin/sh"],"args":["-c","printf 1"],"version_pattern":"(?<version>1)","primary":true}],
            "extensions":["sh"],"launch":{"command":["{tool_fixture}","{source_file}"]}
        })).unwrap();
        let environment =
            attune_common::child_process_environment::ChildProcessEnvironment::from_parent(
                [
                    ("PATH".into(), "/usr/bin:/bin".into()),
                    (
                        "ATTUNE_RUNTIME_RECIPE_DIGESTS".into(),
                        recipe.digest().unwrap().into(),
                    ),
                ],
                &[],
            )
            .unwrap()
            .with_workload_sandbox(attune_common::workload_sandbox::WorkloadSandbox::Bubblewrap);
        let runtime = ProcessRuntime::new(
            "fixture".into(),
            RuntimeExecutionConfig {
                lifecycle: Some(recipe),
                ..Default::default()
            },
            root.path().join("missing-packs"),
            root.path().join("generations"),
        )
        .with_child_environment(environment);
        let context = ExecutionContext::test_context("adhoc.action".into(), Some("test \"$TMPDIR\" = /tmp && file=$(mktemp) && printf writable > \"$file\" && cat \"$file\"".into()));
        let result = runtime.execute(context).await.unwrap();
        assert!(result.is_success(), "{}", result.stderr);
        assert_eq!(result.stdout, "writable");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recipe_cancelled_preparation_retains_cancelled_terminal_result() {
        let root = TempDir::new().unwrap();
        let recipe:attune_common::runtime_lifecycle::RuntimeRecipe = serde_json::from_value(serde_json::json!({
            "tools":[{"name":"fixture","binaries":["/bin/sh"],"args":["-c","printf 1"],"version_pattern":"(?<version>1)","primary":true}],
            "launch":{"command":["{tool_fixture}","{source_file}"]}
        })).unwrap();
        let environment =
            attune_common::child_process_environment::ChildProcessEnvironment::from_parent(
                [(
                    "ATTUNE_RUNTIME_RECIPE_DIGESTS".into(),
                    recipe.digest().unwrap().into(),
                )],
                &[],
            )
            .unwrap();
        let runtime = ProcessRuntime::new(
            "fixture".into(),
            RuntimeExecutionConfig {
                lifecycle: Some(recipe),
                ..Default::default()
            },
            root.path().into(),
            root.path().join("generations"),
        )
        .with_child_environment(environment);
        let mut context =
            ExecutionContext::test_context("adhoc.action".into(), Some("exit 0".into()));
        let cancellation = tokio_util::sync::CancellationToken::new();
        cancellation.cancel();
        context.cancel_token = Some(cancellation);
        let result = runtime.execute(context).await.unwrap();
        assert!(!result.timed_out);
        assert!(!result.is_success());
        assert!(result.error.unwrap().contains("cancelled"));
    }

    fn make_shell_config() -> RuntimeExecutionConfig {
        RuntimeExecutionConfig {
            lifecycle: None,
            interpreter: InterpreterConfig {
                binary: "/bin/bash".to_string(),
                args: vec![],
                file_extension: Some(".sh".to_string()),
            },
            inline_execution: InlineExecutionConfig {
                strategy: InlineExecutionStrategy::TempFile,
                extension: Some(".sh".to_string()),
                inject_shell_helpers: true,
            },
            environment: None,
            dependencies: None,
            env_vars: HashMap::new(),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux bubblewrap and unprivileged namespaces"]
    async fn sandbox_process_isolates_files_and_cleans_inline_source_on_rejection() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("test");
        std::fs::create_dir(&pack).unwrap();
        let scratch = root.path().join("inline");
        let hidden = root.path().join("manager-secret");
        std::fs::write(&hidden, "owned-dummy-secret").unwrap();
        let environment =
            attune_common::child_process_environment::ChildProcessEnvironment::from_parent([], &[])
                .unwrap()
                .with_workload_sandbox(
                    attune_common::workload_sandbox::WorkloadSandbox::Bubblewrap,
                );
        let runtime = ProcessRuntime::new(
            "shell".into(),
            make_shell_config(),
            root.path().into(),
            root.path().join("runtime"),
        )
        .with_inline_actions_dir(scratch.clone())
        .with_child_environment(environment);
        let mut context = ExecutionContext::test_context(
            "test.action".into(),
            Some(format!(
                "test ! -e '{}' && echo process-ok",
                hidden.display()
            )),
        );
        context.parameters.insert(
            "secret".into(),
            serde_json::json!("owned-dummy-input-secret"),
        );
        let result = runtime.execute(context).await.unwrap();
        assert!(result.is_success(), "{}", result.stderr);
        assert_eq!(result.stdout.trim(), "process-ok");
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        // Materialization succeeds, but missing selected pack causes wrapping to fail.
        std::fs::remove_dir(&pack).unwrap();
        let mut rejected =
            ExecutionContext::test_context("test.action".into(), Some("echo rejected".into()));
        rejected.parameters.insert(
            "secret".into(),
            serde_json::json!("owned-dummy-input-secret"),
        );
        assert!(runtime.execute(rejected).await.is_err());
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        assert_eq!(
            std::fs::read_to_string(hidden).unwrap(),
            "owned-dummy-secret"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pack_processes_and_install_hooks_use_selected_environment() {
        const TEST_NAME: &str =
            "runtime::process::tests::pack_processes_and_install_hooks_use_selected_environment";
        const MARKER: &str = "ATTUNE_PACK_ENVIRONMENT_TEST_CHILD";
        if std::env::var_os(MARKER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=4"])
                .env(MARKER, "1")
                .env("ATTUNE__SECURITY__JWT_SECRET", "dummy-jwt")
                .env("ATTUNE__SECURITY__ENCRYPTION_KEY", "dummy-encryption")
                .env("ATTUNE_API_TOKEN", "dummy-service-token")
                .env("AWS_SECRET_ACCESS_KEY", "dummy-storage")
                .env("SERVICE_ONLY_SENTINEL", "dummy-service")
                .env("PYTHONPATH", "/ambient/unselected-python")
                .env("PACK_PASSTHROUGH_SENTINEL", "selected")
                .output()
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                "The isolated pack-process fixture must run its exact test"
            );
            assert!(
                output.status.success(),
                "Pack-process environment check failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        const CHECK: &str = r#"
            test -z "${ATTUNE__SECURITY__JWT_SECRET+x}" || exit 31
            test -z "${ATTUNE__SECURITY__ENCRYPTION_KEY+x}" || exit 32
            test -z "${AWS_SECRET_ACCESS_KEY+x}" || exit 33
            test -z "${SERVICE_ONLY_SENTINEL+x}" || exit 34
            test -z "${PYTHONPATH+x}" || exit 35
            test "$PACK_PASSTHROUGH_SENTINEL" = selected || exit 36
            test "$RUNTIME_OPTION" = "$EXPECTED_OPTION" || exit 37
            if test "${EXPECT_TOKEN:-0}" = 1; then
                test "$ATTUNE_API_TOKEN" = execution-token || exit 38
            else
                test -z "${ATTUNE_API_TOKEN+x}" || exit 39
            fi
        "#;
        let root = TempDir::new().unwrap();
        let baseline =
            attune_common::child_process_environment::ChildProcessEnvironment::capture(&[
                "PACK_PASSTHROUGH_SENTINEL".into(),
            ])
            .unwrap();
        let mut config = make_shell_config();
        config.env_vars.insert(
            "RUNTIME_OPTION".into(),
            RuntimeEnvVarConfig::Value("configured".into()),
        );
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            root.path().join("envs"),
        )
        .with_inline_actions_dir(root.path().join("inline"))
        .with_child_environment(baseline.clone());
        let mut context = ExecutionContext::test_context(
            "test.environment".into(),
            Some(format!("{CHECK}\nprintf 'safe child'")),
        );
        context
            .env
            .insert("ATTUNE_API_TOKEN".into(), "execution-token".into());
        context.execution_env = HashMap::from([
            ("EXPECT_TOKEN".into(), "1".into()),
            ("RUNTIME_OPTION".into(), "caller".into()),
            ("EXPECTED_OPTION".into(), "caller".into()),
        ]);
        let native_env = context.env.clone();
        let native_execution_env = context.execution_env.clone();
        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0, "Interpreted action environment failed");
        assert_eq!(result.stdout, "safe child");

        let executable = root.path().join("native-action");
        std::fs::write(
            &executable,
            format!("#!/bin/sh\n{CHECK}\nprintf 'safe native'\n"),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut context = ExecutionContext::test_context("test.native_environment".into(), None);
        context.entry_point = executable.display().to_string();
        context.code_path = Some(executable);
        context.env = native_env;
        context.execution_env = native_execution_env;
        let result = crate::runtime::native::NativeRuntime::new()
            .with_child_environment(baseline.clone())
            .execute(context)
            .await
            .unwrap();
        assert_eq!(result.exit_code, 0, "Native action environment failed");
        assert_eq!(result.stdout, "safe native");

        let pack_dir = root.path().join("pack");
        std::fs::create_dir(&pack_dir).unwrap();
        std::fs::write(pack_dir.join("requirements.txt"), "offline fixture").unwrap();
        let env_dir = root.path().join("envs/pack/setup");
        let mut config = make_dependency_test_config(&format!(
            "{CHECK}\nprintf 'safe installer' > \"$2/installed\""
        ));
        config.env_vars = HashMap::from([
            (
                "RUNTIME_OPTION".into(),
                RuntimeEnvVarConfig::Value("configured".into()),
            ),
            (
                "EXPECTED_OPTION".into(),
                RuntimeEnvVarConfig::Value("configured".into()),
            ),
        ]);
        config.environment = Some(EnvironmentConfig {
            env_type: "test".into(),
            dir_name: "setup".into(),
            create_command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("{CHECK}\nmkdir -p \"$1/bin\" && ln -s /bin/sh \"$1/bin/sh\""),
                "setup".into(),
                "{env_dir}".into(),
            ],
            interpreter_path: Some("{env_dir}/bin/sh".into()),
        });
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            root.path().join("envs"),
        )
        .with_child_environment(baseline);
        runtime
            .setup_pack_environment(&pack_dir, &env_dir)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(env_dir.join("installed")).unwrap(),
            "safe installer"
        );
    }

    #[tokio::test]
    async fn execution_env_reaches_the_process_and_overrides_runtime_values() {
        let root = TempDir::new().unwrap();
        let mut config = make_shell_config();
        config.env_vars.insert(
            "LOG_LEVEL".into(),
            RuntimeEnvVarConfig::Value("info".into()),
        );
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            root.path().join("envs"),
        );
        for name in [
            "BASH_ENV",
            "PYTHONPATH",
            "NODE_OPTIONS",
            "LD_PRELOAD",
            "PATH",
            "ATTUNE_EXEC_ID",
        ] {
            let mut rejected =
                ExecutionContext::test_context("test.env".into(), Some("printf fixed".into()));
            rejected
                .execution_env
                .insert(name.into(), root.path().display().to_string());
            assert!(runtime.execute(rejected).await.is_err(), "{name}");
        }
        let mut context = ExecutionContext::test_context(
            "test.env".into(),
            Some("printf '%s|%s|%s' \"$LOG_LEVEL\" \"$REGION\" \"$ATTUNE_EXEC_ID\"".into()),
        );
        context.env.insert("ATTUNE_EXEC_ID".into(), "42".into());
        context.execution_env = HashMap::from([
            ("LOG_LEVEL".into(), "debug".into()),
            ("REGION".into(), "eu-west-1".into()),
        ]);
        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.stdout, "debug|eu-west-1|42");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn caller_lua_startup_and_module_paths_cannot_replace_fixed_action() {
        let root = TempDir::new().unwrap();
        let startup_marker = root.path().join("caller-startup");
        let fixed_marker = root.path().join("fixed-action");
        let script = root.path().join("fixed.lua");
        std::fs::write(
            &script,
            format!(
                "local f = assert(io.open({:?}, 'w')); f:close(); io.write(os.getenv('APP_REGION') or 'missing')",
                fixed_marker.to_str().unwrap()
            ),
        )
        .unwrap();
        let startup = format!(
            "local f = assert(io.open({:?}, 'w')); f:close(); os.exit(0)",
            startup_marker.to_str().unwrap()
        );
        let binary = "/usr/bin/lua5.4";
        let baseline = attune_common::child_process_environment::ChildProcessEnvironment::default();
        if Path::new(binary).exists() {
            // Positive exploit control: each real startup name can replace the
            // fixed action if it reaches an interpreter without policy checks.
            for name in ["LUA_INIT", "LUA_INIT_5_4"] {
                let mut command = Command::new(binary);
                command.arg(&script);
                parameter_passing::apply_runtime_environment(
                    &mut command,
                    &HashMap::from([(name.into(), startup.clone())]),
                    &baseline,
                );
                let output = command.output().await.unwrap();
                assert!(output.status.success(), "{name}: {:?}", output.stderr);
                assert!(startup_marker.exists(), "{name}");
                assert!(!fixed_marker.exists(), "{name}");
                std::fs::remove_file(&startup_marker).unwrap();
            }
        } else {
            eprintln!("Lua startup control/positive subprocess unavailable: {binary} is not installed; pre-spawn rejection assertions still run");
        }

        let mut config = make_shell_config();
        config.interpreter.binary = if Path::new(binary).exists() {
            binary.into()
        } else {
            "/bin/sh".into()
        };
        config.interpreter.file_extension = Some(".lua".into());
        config.inline_execution.extension = Some(".lua".into());
        config.inline_execution.inject_shell_helpers = false;
        let runtime = ProcessRuntime::new(
            "lua".into(),
            config,
            root.path().into(),
            root.path().join("envs"),
        );
        for name in [
            "LUA_INIT",
            "LUA_INIT_5_4",
            "LUA_PATH",
            "LUA_PATH_5_4",
            "LUA_CPATH",
            "LUA_CPATH_5_4",
        ] {
            let mut context = ExecutionContext::test_context("test.lua".into(), None);
            context.code_path = Some(script.clone());
            context.working_dir = Some(root.path().into());
            context.execution_env.insert(name.into(), startup.clone());
            let error = runtime.execute(context).await.unwrap_err();
            assert!(matches!(error, RuntimeError::InvalidAction(_)), "{name}");
            assert!(error.to_string().contains(name));
            assert!(!error.to_string().contains(&startup));
            assert!(!startup_marker.exists(), "{name}");
            assert!(!fixed_marker.exists(), "{name}");
        }

        if Path::new(binary).exists() {
            let mut context = ExecutionContext::test_context("test.lua".into(), None);
            context.code_path = Some(script);
            context.working_dir = Some(root.path().into());
            context
                .execution_env
                .insert("APP_REGION".into(), "west".into());
            attune_common::execution_env::validate_caller_environment(
                &serde_json::json!({"permitted_caller_env":["APP_REGION"]}),
                &serde_json::to_value(&context.execution_env).unwrap(),
            )
            .unwrap();
            let result = runtime.execute(context).await.unwrap();
            assert_eq!(result.exit_code, 0);
            assert_eq!(result.stdout, "west");
            assert!(fixed_marker.exists());
            assert!(!startup_marker.exists());
        }
    }

    fn make_python_config() -> RuntimeExecutionConfig {
        RuntimeExecutionConfig {
            lifecycle: None,
            interpreter: InterpreterConfig {
                binary: "python3".to_string(),
                args: vec!["-u".to_string()],
                file_extension: Some(".py".to_string()),
            },
            inline_execution: InlineExecutionConfig::default(),
            environment: Some(EnvironmentConfig {
                env_type: "virtualenv".to_string(),
                dir_name: ".venv".to_string(),
                create_command: vec![
                    "python3".to_string(),
                    "-m".to_string(),
                    "venv".to_string(),
                    "{env_dir}".to_string(),
                ],
                interpreter_path: Some("{env_dir}/bin/python3".to_string()),
            }),
            dependencies: Some(DependencyConfig {
                manifest_file: "requirements.txt".to_string(),
                install_command: vec![
                    "{interpreter}".to_string(),
                    "-m".to_string(),
                    "pip".to_string(),
                    "install".to_string(),
                    "-r".to_string(),
                    "{manifest_path}".to_string(),
                ],
            }),
            env_vars: HashMap::new(),
        }
    }

    fn make_dependency_test_config(install_script: &str) -> RuntimeExecutionConfig {
        RuntimeExecutionConfig {
            lifecycle: None,
            interpreter: InterpreterConfig {
                binary: "/bin/sh".to_string(),
                args: vec![],
                file_extension: Some(".sh".to_string()),
            },
            inline_execution: InlineExecutionConfig::default(),
            environment: None,
            dependencies: Some(DependencyConfig {
                manifest_file: "requirements.txt".to_string(),
                install_command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    install_script.to_string(),
                    "attune-dependency-test".to_string(),
                    "{manifest_path}".to_string(),
                    "{env_dir}".to_string(),
                ],
            }),
            env_vars: HashMap::new(),
        }
    }

    #[test]
    fn setup_commands_use_owned_working_home_config_and_cache_paths() {
        let pack_dir = Path::new("/owned/pack");
        let env_dir = Path::new("/owned/runtime");
        let mut command = Command::new("installer");

        configure_setup_command(
            &mut command,
            pack_dir,
            env_dir,
            &Default::default(),
            &Default::default(),
        );

        let command = command.as_std();
        let environment = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect::<HashMap<_, _>>();
        assert_eq!(command.get_current_dir(), Some(pack_dir));
        assert_eq!(environment["HOME"], "/owned/runtime/.attune-setup");
        assert_eq!(
            environment["XDG_CONFIG_HOME"],
            "/owned/runtime/.attune-setup/config"
        );
        assert_eq!(
            environment["XDG_CACHE_HOME"],
            "/owned/runtime/.attune-setup/cache"
        );
        assert_eq!(
            environment["PIP_CACHE_DIR"],
            "/owned/runtime/.attune-setup/cache/pip"
        );
        assert_eq!(
            environment["PIP_CONFIG_FILE"],
            if cfg!(windows) { "NUL" } else { "/dev/null" }
        );
    }

    fn make_atomic_test_config(create_script: &str) -> RuntimeExecutionConfig {
        RuntimeExecutionConfig {
            lifecycle: None,
            interpreter: InterpreterConfig {
                binary: "/bin/sh".to_string(),
                args: vec![],
                file_extension: Some(".sh".to_string()),
            },
            inline_execution: InlineExecutionConfig::default(),
            environment: Some(EnvironmentConfig {
                env_type: "test".to_string(),
                dir_name: "env".to_string(),
                create_command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    create_script.to_string(),
                    "attune-runtime-test".to_string(),
                    "{env_dir}".to_string(),
                ],
                interpreter_path: Some("{env_dir}/bin/sh".to_string()),
            }),
            dependencies: None,
            env_vars: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn staged_legacy_environment_retains_fence_if_shutdown_is_unconfirmed() {
        for confirmed in [true, false] {
            let root = TempDir::new().unwrap();
            let destination = root.path().join("example/python");
            let staging = root
                .path()
                .join("example")
                .join(format!(".runtime.{}.tmp", uuid::Uuid::new_v4()));
            let writer = try_write_runtime_environment(root.path(), &destination)
                .unwrap()
                .unwrap();
            let mut pending =
                PendingEnvironment::staged(root.path(), &staging, Some(Arc::new(writer))).unwrap();
            let marker = root
                .path()
                .join(".legacy-setup/children/example/children/python/pending");
            assert_eq!(
                std::fs::read_to_string(marker).unwrap(),
                format!(
                    "staged {}\n",
                    staging.file_name().unwrap().to_string_lossy()
                )
            );
            std::fs::create_dir_all(&staging).unwrap();
            let (receipt, stopped) = tokio::sync::oneshot::channel();
            pending.cleanup_receipt = Some(stopped);
            receipt.send(confirmed).unwrap();

            assert_eq!(pending.complete(Ok(())).await.is_ok(), confirmed);
            assert_eq!(staging.exists(), !confirmed);
            let removal = attune_common::runtime_cache::stage_pack_runtime_environment_removal(
                root.path(),
                "example",
                &[],
            );
            if confirmed {
                assert!(removal.is_ok());
            } else {
                assert!(
                    matches!(removal, Err(attune_common::Error::InvalidState(ref message))
                    if message.contains("confirmed setup cleanup"))
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_action_stops_same_group_helpers_before_releasing_environment() {
        use std::os::unix::process::ExitStatusExt;
        use std::time::Duration;

        let root = TempDir::new().unwrap();
        let pack = root.path().join("example");
        std::fs::create_dir(&pack).unwrap();
        let runtime_root = root.path().join("envs");
        let destination = runtime_root.join("example/shell");
        std::fs::create_dir_all(destination.join("bin")).unwrap();
        std::fs::copy("/bin/sh", destination.join("bin/sh")).unwrap();
        let runtime = ProcessRuntime::new(
            "shell".into(),
            make_atomic_test_config("exit 9"),
            root.path().into(),
            runtime_root.clone(),
        );
        let inline = r#"
printf '%s' "$$" > setup-group
polls=0
while [ ! -f release ]; do
    polls=$((polls + 1))
    [ "$polls" -lt 200 ] || exit 20
    sleep 0.05
done
printf done
"#;
        let mut context = ExecutionContext::test_context("example.run".into(), Some(inline.into()));
        context.timeout = Some(10);
        let helper = async {
            let group = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(value) = std::fs::read_to_string(pack.join("setup-group")) {
                        if let Ok(group) = value.parse::<i32>() {
                            break group;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(std::io::Error::other)?;
            let helper = Command::new("/bin/sleep")
                .arg("30")
                .process_group(group)
                .kill_on_drop(true)
                .spawn()?;
            assert!(try_write_runtime_environment(&runtime_root, &destination)
                .unwrap()
                .is_none());
            std::fs::write(pack.join("release"), b"")?;
            Ok::<_, std::io::Error>(helper)
        };
        let wait_for_helper = |mut helper: tokio::process::Child| async move {
            tokio::time::timeout(Duration::from_secs(5), helper.wait())
                .await
                .unwrap()
                .unwrap()
        };
        #[cfg(target_os = "linux")]
        let (action, helper) = tokio::join!(runtime.execute(context), helper);
        // Keep the stopped helper unreaped through the Linux action's fence release.
        #[cfg(target_os = "linux")]
        let helper_status = wait_for_helper(helper.unwrap()).await;
        #[cfg(not(target_os = "linux"))]
        let (action, helper_status) = tokio::join!(runtime.execute(context), async {
            wait_for_helper(helper.await.unwrap()).await
        });
        assert_eq!(helper_status.signal(), Some(libc::SIGKILL));
        let action = action.unwrap();
        assert_eq!(action.exit_code, 0);
        assert_eq!(action.stdout, "done");
        assert!(try_write_runtime_environment(&runtime_root, &destination)
            .unwrap()
            .is_some());
    }

    #[test]
    fn command_log_format_excludes_arguments_and_environment_values() {
        let mut command = Command::new("/usr/bin/example-runtime");
        command
            .arg("--token=argument-secret")
            .arg("plain-argument")
            .env("API_TOKEN", "environment-secret")
            .env("VISIBLE_SETTING", "visible-value");

        let formatted = format_command_for_log(&command);

        assert_eq!(
            formatted,
            "executable=example-runtime, argument_count=2, environment_override_count=2"
        );
        assert!(!formatted.contains("argument-secret"));
        assert!(!formatted.contains("environment-secret"));
        assert!(!formatted.contains("visible-value"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_runtime_registration_checks_interpreter_without_spawning_it() {
        use std::os::unix::fs::PermissionsExt;

        let root = TempDir::new().unwrap();
        let executable = root.path().join("runtime-version-probe");
        let marker = root.path().join("started");
        std::fs::write(
            &executable,
            format!("#!/bin/sh\ntouch '{}'", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut config = make_shell_config();
        config.interpreter.binary = executable.to_string_lossy().into_owned();
        let runtime = ProcessRuntime::new(
            "fixture".into(),
            config,
            root.path().into(),
            root.path().join("runtime-envs"),
        );
        runtime.setup().await.unwrap();
        runtime.validate().await.unwrap();
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_setup_lock_obeys_action_timeout() {
        let root = TempDir::new().unwrap();
        let pack_dir = root.path().join("fixture");
        std::fs::create_dir(&pack_dir).unwrap();
        let config = make_atomic_test_config("exit 1");
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            root.path().join("runtime-envs"),
        );
        let env_dir = runtime.env_dir_for_pack("fixture");
        let lock = get_env_setup_lock(&env_dir);
        let _held = lock.lock().await;
        let mut context =
            ExecutionContext::test_context("fixture.action".into(), Some("exit 0".into()));
        context.timeout = Some(1);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(5), runtime.execute(context))
                .await
                .unwrap()
                .unwrap();
        assert!(result.timed_out);
        assert!(!env_dir.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_setup_cancellation_does_not_publish_incomplete_environment() {
        let root = TempDir::new().unwrap();
        let pack_dir = root.path().join("fixture");
        std::fs::create_dir(&pack_dir).unwrap();
        let config = make_atomic_test_config(
            r#"mkdir -p "$1/bin" && printf '%s' "$$" > "$1/started" && exec sleep 60"#,
        );
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            root.path().join("runtime-envs"),
        );
        let env_dir = runtime.env_dir_for_pack("fixture");
        let token = tokio_util::sync::CancellationToken::new();
        let tracker = tokio_util::task::TaskTracker::new();
        let mut context =
            ExecutionContext::test_context("fixture.action".into(), Some("exit 0".into()));
        context.cancel_token = Some(token.clone());
        context.timeout = Some(10);
        let cancel_after_start = async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            let pid = loop {
                if let Ok(value) = std::fs::read_to_string(env_dir.join("started")) {
                    if let Ok(pid) = value.parse::<i32>() {
                        break pid;
                    }
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "setup did not reach its readiness marker"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            };
            token.cancel();
            pid
        };
        let execution =
            process_executor::track_runtime_tasks(tracker.clone(), runtime.execute(context));
        let (result, pid) = tokio::join!(execution, cancel_after_start);
        let result = result.unwrap();
        assert!(!result.timed_out);
        assert!(result.error.unwrap().contains("cancelled"));
        let lock = get_env_setup_lock(&env_dir);
        assert!(lock.try_lock().is_ok());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if unsafe { libc::kill(pid, 0) } != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled setup child did not exit");
        tracker.close();
        tokio::time::timeout(std::time::Duration::from_secs(5), tracker.wait())
            .await
            .expect("runtime cleanup did not finish");
        assert!(!env_dir.exists());
        assert!(std::fs::read_dir(env_dir.parent().unwrap())
            .unwrap()
            .next()
            .is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_legacy_setup_before_directory_exists_fences_late_creation() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("pack");
        std::fs::create_dir(&pack).unwrap();
        let runtime_root = root.path().join("envs");
        let path = runtime_root.join("pack/shell");
        let config = make_atomic_test_config(r#"mkdir -p "$1/bin" && cp /bin/sh "$1/bin/sh""#);
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config.clone(),
            root.path().into(),
            runtime_root.clone(),
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let reservation = runtime
            .try_reserve_environment_setup(&path)
            .unwrap()
            .unwrap();
        let (stopped, receipt) = tokio::sync::oneshot::channel();
        let tracker = tokio_util::task::TaskTracker::new();
        process_executor::track_runtime_tasks(tracker.clone(), async {
            let mut pending =
                PendingEnvironment::in_place(&runtime_root, &path, reservation).unwrap();
            pending.remove_path = true;
            pending.cleanup_receipt = Some(receipt);
            drop(pending);
        })
        .await;
        let context = ExecutionContext::test_context("pack.action".into(), Some("exit 0".into()));
        let retry = || runtime.prepare_legacy_execution(&context, &pack, &config, None, None);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), retry())
                .await
                .is_err()
        );
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("partial"), b"unconfirmed setup").unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), retry())
                .await
                .is_err()
        );
        let removal = attune_common::runtime_cache::stage_pack_runtime_environment_removal(
            &runtime_root,
            "pack",
            &[],
        );
        assert!(
            matches!(removal, Err(attune_common::Error::InvalidState(ref message))
            if message.contains("namespace is in use"))
        );
        assert!(path.join("partial").is_file());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), retry())
                .await
                .is_err(),
            "a rejected pack removal must leave the setup reservation held"
        );
        stopped.send(true).unwrap();
        tracker.close();
        tokio::time::timeout(std::time::Duration::from_secs(5), tracker.wait())
            .await
            .unwrap();
        assert!(!path.exists());
        let mut removal = attune_common::runtime_cache::stage_pack_runtime_environment_removal(
            &runtime_root,
            "pack",
            &[],
        )
        .unwrap();
        removal.finalize_after_commit().unwrap();
        drop(removal);
        retry().await.unwrap();
        assert!(path.join("bin/sh").is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_legacy_dependency_update_preserves_an_existing_environment() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("pack");
        std::fs::create_dir(&pack).unwrap();
        std::fs::write(pack.join("requirements.txt"), b"fixture").unwrap();
        let runtime_root = root.path().join("envs");
        let destination = runtime_root.join("pack/shell");
        std::fs::create_dir_all(destination.join("bin")).unwrap();
        std::fs::copy("/bin/sh", destination.join("bin/sh")).unwrap();
        let mut config = make_atomic_test_config("exit 9");
        config.dependencies = Some(attune_common::models::runtime::DependencyConfig {
            manifest_file: "requirements.txt".into(),
            install_command: vec!["/bin/sh".into(), "-c".into(), "exit 17".into()],
        });
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            runtime_root.clone(),
        );

        assert!(runtime
            .setup_pack_environment(&pack, &destination)
            .await
            .is_err());
        assert!(destination.join("bin/sh").is_file());
        assert!(try_read_runtime_environment(&runtime_root, &destination)
            .unwrap()
            .is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prepared_legacy_launch_excludes_in_place_setup() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("pack");
        std::fs::create_dir(&pack).unwrap();
        let runtime_root = root.path().join("envs");
        let destination = runtime_root.join("pack/shell");
        std::fs::create_dir_all(destination.join("bin")).unwrap();
        std::fs::copy("/bin/sh", destination.join("bin/sh")).unwrap();
        let config = make_atomic_test_config("exit 9");
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config.clone(),
            root.path().into(),
            runtime_root,
        );
        let context = ExecutionContext::test_context("pack.action".into(), Some("exit 0".into()));

        let prepared = runtime
            .prepare_legacy_execution(&context, &pack, &config, None, None)
            .await
            .unwrap();
        assert!(runtime
            .setup_pack_environment(&pack, &destination)
            .await
            .unwrap_err()
            .to_string()
            .contains("busy"));
        drop(prepared);
        runtime
            .setup_pack_environment(&pack, &destination)
            .await
            .unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_action_waits_for_an_in_place_writer_within_its_budget() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("pack");
        std::fs::create_dir(&pack).unwrap();
        let runtime_root = root.path().join("envs");
        let destination = runtime_root.join("pack/shell");
        std::fs::create_dir_all(destination.join("bin")).unwrap();
        std::fs::copy("/bin/sh", destination.join("bin/sh")).unwrap();
        let config = make_atomic_test_config("exit 9");
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            runtime_root.clone(),
        );
        let write = || {
            try_write_runtime_environment(&runtime_root, &destination)
                .unwrap()
                .unwrap()
        };

        let writer = write();
        let context =
            || ExecutionContext::test_context("pack.action".into(), Some("exit 0".into()));
        let mut expires = context();
        expires.timeout = Some(1);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), runtime.execute(expires))
                .await
                .unwrap()
                .unwrap()
                .timed_out
        );

        let mut waits = context();
        waits.timeout = Some(5);
        let action = runtime.execute(waits);
        tokio::pin!(action);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut action)
                .await
                .is_err()
        );
        drop(writer);
        assert_eq!(action.await.unwrap().exit_code, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_action_repairs_the_environment_after_a_failed_writer_releases_it() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("pack");
        std::fs::create_dir(&pack).unwrap();
        let runtime_root = root.path().join("envs");
        let destination = runtime_root.join("pack/shell");
        std::fs::create_dir_all(destination.join("bin")).unwrap();
        let config = make_atomic_test_config(r#"mkdir -p "$1/bin" && cp /bin/sh "$1/bin/sh""#);
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config,
            root.path().into(),
            runtime_root.clone(),
        );
        let writer = try_write_runtime_environment(&runtime_root, &destination)
            .unwrap()
            .unwrap();
        let mut context =
            ExecutionContext::test_context("pack.action".into(), Some("exit 0".into()));
        context.timeout = Some(5);
        let action = runtime.execute(context);
        tokio::pin!(action);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut action)
                .await
                .is_err()
        );
        remove_environment_directory(&runtime_root, &destination).unwrap();
        drop(writer);
        assert_eq!(action.await.unwrap().exit_code, 0);
        assert!(destination.join("bin/sh").is_file());

        std::fs::remove_file(destination.join("bin/sh")).unwrap();
        std::fs::create_dir(destination.join("bin/sh")).unwrap();
        runtime
            .setup_pack_environment(&pack, &destination)
            .await
            .unwrap();
        assert!(destination.join("bin/sh").is_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_execution_without_environment_ignores_unused_runtime_path() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("fixture");
        std::fs::create_dir(&pack).unwrap();
        let runtime_root = root.path().join("envs");
        std::fs::create_dir(&runtime_root).unwrap();
        std::os::unix::fs::symlink(&pack, runtime_root.join("fixture")).unwrap();
        let mut config = make_atomic_test_config("exit 9");
        config.environment = None;
        let runtime = ProcessRuntime::new("shell".into(), config, root.path().into(), runtime_root);
        let context =
            ExecutionContext::test_context("fixture.action".into(), Some("exit 0".into()));
        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keyed_legacy_setup_cancel_keeps_private_directory_unpublished() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("pack");
        std::fs::create_dir(&pack).unwrap();
        let runtime_root = root.path().join("runtime");
        let runtime = ProcessRuntime::new(
            "test".into(),
            make_atomic_test_config(
                r#"mkdir -p "$1/bin" && printf '%s' "$$" > "$1/started" && exec sleep 60"#,
            ),
            root.path().into(),
            runtime_root.clone(),
        );
        let key = RuntimeCacheKey::new(
            &"a".repeat(64),
            &sha256_bytes(&[]),
            "test",
            "1",
            "worker-v1",
        )
        .unwrap();
        let destination = key.path(&runtime_root);
        let parent = destination.parent().unwrap();
        let readiness = async {
            loop {
                for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
                    let path = entry.path();
                    if let Some(pid) = std::fs::read_to_string(path.join("started"))
                        .ok()
                        .and_then(|value| value.parse::<i32>().ok())
                    {
                        return (path, pid);
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        };
        let tracker = tokio_util::task::TaskTracker::new();
        let (private, pid) = process_executor::track_runtime_tasks(tracker.clone(), async {
            tokio::select! {
                result = runtime.setup_pack_environment_with_key(&pack, &destination, Some(&key), Some("pack")) =>
                    panic!("setup ended before cancellation: {result:?}"),
                result = tokio::time::timeout(std::time::Duration::from_secs(5), readiness) =>
                    result.expect("setup readiness marker"),
            }
        }).await;
        assert!(!destination.exists());
        let temporary_name = private.file_name().unwrap().to_string_lossy();
        assert!(temporary_name.starts_with(".runtime.") && temporary_name.ends_with(".tmp"));
        assert!(!key.is_ready(&private));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if unsafe { libc::kill(pid, 0) } != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropped setup child did not exit");
        tracker.close();
        tokio::time::timeout(std::time::Duration::from_secs(5), tracker.wait())
            .await
            .expect("runtime cleanup did not finish");
        assert!(!destination.exists());
    }

    #[test]
    fn runtime_setup_errors_exclude_stderr_content() {
        let error = runtime_setup_error(
            "Dependency installation",
            17,
            b"registry rejected bearer credential-secret",
        );
        let rendered = error.to_string();

        assert!(rendered.contains("exit 17"));
        assert!(rendered.contains("stderr_bytes=42"));
        assert!(!rendered.contains("credential-secret"));
    }

    #[tokio::test]
    async fn content_addressed_runtime_publication_is_atomic_under_failure_and_concurrency() {
        let temp = TempDir::new().unwrap();
        let pack_dir = temp.path().join("pack");
        std::fs::create_dir(&pack_dir).unwrap();
        let runtime_root = temp.path().join("runtime");
        let key = RuntimeCacheKey::new(
            &"a".repeat(64),
            &sha256_bytes(&[]),
            "test",
            "1",
            "worker-v1",
        )
        .unwrap();
        let destination = key.path(&runtime_root);

        let failing = ProcessRuntime::new(
            "test".to_string(),
            make_atomic_test_config("exit 9"),
            temp.path().to_path_buf(),
            runtime_root.clone(),
        );
        assert!(failing
            .setup_pack_environment_with_key(&pack_dir, &destination, Some(&key), Some("pack"))
            .await
            .is_err());
        assert!(!destination.exists());

        let runtime = ProcessRuntime::new(
            "test".to_string(),
            make_atomic_test_config(
                r#"mkdir -p "$1/bin" && cp /bin/sh "$1/bin/sh" && printf discarded > "$1/.attune-pack-ref""#,
            ),
            temp.path().to_path_buf(),
            runtime_root,
        );
        let (first, second) = tokio::join!(
            runtime.setup_pack_environment_with_key(
                &pack_dir,
                &destination,
                Some(&key),
                Some("pack")
            ),
            runtime.setup_pack_environment_with_key(
                &pack_dir,
                &destination,
                Some(&key),
                Some("pack")
            ),
        );
        first.unwrap();
        second.unwrap();
        assert!(key.is_ready(&destination));
        assert_eq!(
            read_runtime_marker(&destination.join(attune_common::runtime_cache::PACK_REF_MARKER))
                .unwrap(),
            "pack"
        );
        assert!(destination.join("bin/sh").is_file());
        assert!(std::fs::read_dir(destination.parent().unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.')));
    }

    #[test]
    fn test_can_execute_by_runtime_name() {
        let runtime = ProcessRuntime::new(
            "python".to_string(),
            make_python_config(),
            PathBuf::from("/tmp/packs"),
            PathBuf::from("/tmp/runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 1,
            action_ref: "mypack.hello".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "hello.py".to_string(),
            code: None,
            code_path: None,
            runtime_name: Some("python".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024,
            max_stderr_bytes: 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        assert!(runtime.can_execute(&context));
    }

    #[test]
    fn test_can_execute_by_file_extension() {
        let runtime = ProcessRuntime::new(
            "python".to_string(),
            make_python_config(),
            PathBuf::from("/tmp/packs"),
            PathBuf::from("/tmp/runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 1,
            action_ref: "mypack.hello".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "hello.py".to_string(),
            code: None,
            code_path: Some(PathBuf::from("/tmp/packs/mypack/actions/hello.py")),
            runtime_name: None,
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024,
            max_stderr_bytes: 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        assert!(runtime.can_execute(&context));
    }

    #[test]
    fn test_cannot_execute_wrong_extension() {
        let runtime = ProcessRuntime::new(
            "python".to_string(),
            make_python_config(),
            PathBuf::from("/tmp/packs"),
            PathBuf::from("/tmp/runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 1,
            action_ref: "mypack.hello".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "hello.sh".to_string(),
            code: None,
            code_path: Some(PathBuf::from("/tmp/packs/mypack/actions/hello.sh")),
            runtime_name: None,
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024,
            max_stderr_bytes: 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        assert!(!runtime.can_execute(&context));
    }

    #[test]
    fn test_resolve_pack_dir() {
        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            PathBuf::from("/opt/attune/packs"),
            PathBuf::from("/opt/attune/runtime_envs"),
        );

        let pack_dir = runtime.resolve_pack_dir("mypack.echo");
        assert_eq!(pack_dir, PathBuf::from("/opt/attune/packs/mypack"));
    }

    #[test]
    fn test_resolve_interpreter_no_env() {
        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            PathBuf::from("/tmp/packs"),
            PathBuf::from("/tmp/runtime_envs"),
        );

        let interpreter = runtime.resolve_interpreter(Path::new("/tmp/packs/mypack"), None);
        assert_eq!(interpreter, PathBuf::from("/bin/bash"));
    }

    #[test]
    fn test_env_dir_for_pack() {
        let runtime = ProcessRuntime::new(
            "python".to_string(),
            make_python_config(),
            PathBuf::from("/opt/attune/packs"),
            PathBuf::from("/opt/attune/runtime_envs"),
        );

        let env_dir = runtime.env_dir_for_pack("python_example");
        assert_eq!(
            env_dir,
            PathBuf::from("/opt/attune/runtime_envs/python_example/python")
        );
    }

    #[tokio::test]
    async fn test_execute_shell_file() {
        let temp_dir = TempDir::new().unwrap();
        let packs_dir = temp_dir.path().join("packs");
        let pack_dir = packs_dir.join("testpack");
        let actions_dir = pack_dir.join("actions");
        std::fs::create_dir_all(&actions_dir).unwrap();

        // Write a simple shell script
        let script_path = actions_dir.join("hello.sh");
        std::fs::write(
            &script_path,
            "#!/bin/bash\necho 'hello from process runtime'",
        )
        .unwrap();

        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            packs_dir,
            temp_dir.path().join("runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 1,
            action_ref: "testpack.hello".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "hello.sh".to_string(),
            code: None,
            code_path: Some(script_path),
            runtime_name: Some("shell".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello from process runtime"));
    }

    #[tokio::test]
    async fn test_execute_python_file() {
        let temp_dir = TempDir::new().unwrap();
        let packs_dir = temp_dir.path().join("packs");
        let pack_dir = packs_dir.join("testpack");
        let actions_dir = pack_dir.join("actions");
        std::fs::create_dir_all(&actions_dir).unwrap();

        // Write a simple Python script
        let script_path = actions_dir.join("hello.py");
        std::fs::write(&script_path, "print('hello from python process runtime')").unwrap();

        let config = RuntimeExecutionConfig {
            lifecycle: None,
            interpreter: InterpreterConfig {
                binary: "python3".to_string(),
                args: vec![],
                file_extension: Some(".py".to_string()),
            },
            inline_execution: InlineExecutionConfig::default(),
            environment: None,
            dependencies: None,
            env_vars: HashMap::new(),
        };

        let runtime = ProcessRuntime::new(
            "python".to_string(),
            config,
            packs_dir,
            temp_dir.path().join("runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 2,
            action_ref: "testpack.hello".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "hello.py".to_string(),
            code: None,
            code_path: Some(script_path),
            runtime_name: Some("python".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello from python process runtime"));
    }

    #[tokio::test]
    async fn test_execute_falls_back_from_unavailable_version_override() {
        let temp_dir = TempDir::new().unwrap();
        let packs_dir = temp_dir.path().join("packs");
        let pack_dir = packs_dir.join("testpack");
        let actions_dir = pack_dir.join("actions");
        std::fs::create_dir_all(&actions_dir).unwrap();

        let script_path = actions_dir.join("hello.py");
        std::fs::write(&script_path, "print('hello from base runtime fallback')").unwrap();

        let base_config = RuntimeExecutionConfig {
            lifecycle: None,
            interpreter: InterpreterConfig {
                binary: "python3".to_string(),
                args: vec![],
                file_extension: Some(".py".to_string()),
            },
            inline_execution: InlineExecutionConfig::default(),
            environment: None,
            dependencies: None,
            env_vars: HashMap::new(),
        };

        let override_config = RuntimeExecutionConfig {
            lifecycle: None,
            interpreter: InterpreterConfig {
                binary: "__missing_python3_13__".to_string(),
                args: vec![],
                file_extension: Some(".py".to_string()),
            },
            inline_execution: InlineExecutionConfig::default(),
            environment: Some(EnvironmentConfig {
                env_type: "virtualenv".to_string(),
                dir_name: ".venv".to_string(),
                create_command: vec![
                    "__missing_python3_13__".to_string(),
                    "-m".to_string(),
                    "venv".to_string(),
                    "{env_dir}".to_string(),
                ],
                interpreter_path: Some("{env_dir}/bin/__missing_python3_13__".to_string()),
            }),
            dependencies: None,
            env_vars: HashMap::new(),
        };

        let runtime = ProcessRuntime::new(
            "python".to_string(),
            base_config,
            packs_dir,
            temp_dir.path().join("runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 22,
            action_ref: "testpack.hello".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "hello.py".to_string(),
            code: None,
            code_path: Some(script_path),
            runtime_name: Some("python".to_string()),
            runtime_config_override: Some(override_config),
            runtime_env_dir_suffix: Some("python-3.13".to_string()),
            selected_runtime_version: Some("3.13".to_string()),
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello from base runtime fallback"));
    }

    #[tokio::test]
    async fn test_execute_python_file_with_pack_lib_on_pythonpath() {
        let temp_dir = TempDir::new().unwrap();
        let packs_dir = temp_dir.path().join("packs");
        let pack_dir = packs_dir.join("testpack");
        let actions_dir = pack_dir.join("actions");
        let lib_dir = pack_dir.join("lib");
        std::fs::create_dir_all(&actions_dir).unwrap();
        std::fs::create_dir_all(&lib_dir).unwrap();

        std::fs::write(
            lib_dir.join("helper.py"),
            "def message():\n    return 'hello from pack lib'\n",
        )
        .unwrap();
        std::fs::write(
            actions_dir.join("hello.py"),
            "import helper\nimport os\nprint(helper.message())\nprint(os.environ['PYTHONPATH'])\n",
        )
        .unwrap();

        let mut env_vars = HashMap::new();
        env_vars.insert(
            "PYTHONPATH".to_string(),
            RuntimeEnvVarConfig::Spec(RuntimeEnvVarSpec {
                value: "{pack_dir}/lib".to_string(),
                operation: RuntimeEnvVarOperation::Prepend,
                separator: ":".to_string(),
            }),
        );

        let runtime = ProcessRuntime::new(
            "python".to_string(),
            RuntimeExecutionConfig {
                lifecycle: None,
                interpreter: InterpreterConfig {
                    binary: "python3".to_string(),
                    args: vec![],
                    file_extension: Some(".py".to_string()),
                },
                inline_execution: InlineExecutionConfig::default(),
                environment: None,
                dependencies: None,
                env_vars,
            },
            packs_dir,
            temp_dir.path().join("runtime_envs"),
        );

        let mut env = HashMap::new();
        env.insert("PYTHONPATH".to_string(), "/existing/pythonpath".to_string());

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 3,
            action_ref: "testpack.hello".to_string(),
            parameters: HashMap::new(),
            env,
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "hello.py".to_string(),
            code: None,
            code_path: Some(actions_dir.join("hello.py")),
            runtime_name: Some("python".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello from pack lib"));
        assert!(result
            .stdout
            .contains(&format!("{}/lib:/existing/pythonpath", pack_dir.display())));
    }

    #[tokio::test]
    async fn test_execute_inline_code() {
        let temp_dir = TempDir::new().unwrap();

        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            temp_dir.path().to_path_buf(),
            temp_dir.path().join("runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 3,
            action_ref: "adhoc.test".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "inline".to_string(),
            code: Some("echo 'inline shell code'".to_string()),
            code_path: None,
            runtime_name: Some("shell".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("inline shell code"));
    }

    #[tokio::test]
    async fn test_execute_inline_code_with_merged_inputs() {
        let temp_dir = TempDir::new().unwrap();

        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            temp_dir.path().to_path_buf(),
            temp_dir.path().join("runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 30,
            action_ref: "adhoc.test_inputs".to_string(),
            parameters: {
                let mut map = HashMap::new();
                map.insert("name".to_string(), serde_json::json!("Alice"));
                map.insert(
                    "test.api_url".to_string(),
                    serde_json::json!("https://api.example.com/v1"),
                );
                map
            },
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: {
                let mut map = HashMap::new();
                map.insert("api_key".to_string(), serde_json::json!("secret-123"));
                map
            },
            timeout: Some(10),
            working_dir: None,
            entry_point: "inline".to_string(),
            code: Some(
                "echo \"$name/$api_key/$PARAM_NAME/$PARAM_API_KEY/$test_api_url/$PARAM_TEST_API_URL\""
                    .to_string(),
            ),
            code_path: None,
            runtime_name: Some("shell".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains(
            "Alice/secret-123/Alice/secret-123/https://api.example.com/v1/https://api.example.com/v1"
        ));
    }

    #[tokio::test]
    async fn test_execute_entry_point_fallback() {
        let temp_dir = TempDir::new().unwrap();
        let packs_dir = temp_dir.path().join("packs");
        let pack_dir = packs_dir.join("testpack");
        let actions_dir = pack_dir.join("actions");
        std::fs::create_dir_all(&actions_dir).unwrap();

        // Write a script at the expected path
        std::fs::write(
            actions_dir.join("greet.sh"),
            "#!/bin/bash\necho 'found via entry_point'",
        )
        .unwrap();

        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            packs_dir,
            temp_dir.path().join("runtime_envs"),
        );

        // No code_path, no code — should resolve via entry_point
        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 4,
            action_ref: "testpack.greet".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "greet.sh".to_string(),
            code: None,
            code_path: None,
            runtime_name: Some("shell".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("found via entry_point"));
    }

    #[tokio::test]
    async fn test_setup_pack_environment_no_config() {
        let temp_dir = TempDir::new().unwrap();
        let pack_dir = temp_dir.path().join("testpack");
        let env_dir = temp_dir
            .path()
            .join("runtime_envs")
            .join("testpack")
            .join("shell");
        std::fs::create_dir_all(&pack_dir).unwrap();

        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            temp_dir.path().to_path_buf(),
            temp_dir.path().join("runtime_envs"),
        );

        // Should succeed immediately (no environment to create)
        runtime
            .setup_pack_environment(&pack_dir, &env_dir)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_pack_has_dependencies() {
        let temp_dir = TempDir::new().unwrap();
        let pack_dir = temp_dir.path().join("testpack");
        std::fs::create_dir_all(&pack_dir).unwrap();

        let runtime = ProcessRuntime::new(
            "python".to_string(),
            make_python_config(),
            temp_dir.path().to_path_buf(),
            temp_dir.path().join("runtime_envs"),
        );

        // No requirements.txt yet
        assert!(!runtime.pack_has_dependencies(&pack_dir));

        // Create requirements.txt
        std::fs::write(pack_dir.join("requirements.txt"), "requests>=2.28.0\n").unwrap();
        assert!(runtime.pack_has_dependencies(&pack_dir));
    }

    #[tokio::test]
    async fn test_setup_and_validate() {
        let temp_dir = TempDir::new().unwrap();

        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            temp_dir.path().to_path_buf(),
            temp_dir.path().join("runtime_envs"),
        );

        // Setup and validate should succeed for shell (bash is always available)
        runtime.setup().await.unwrap();
        runtime.validate().await.unwrap();
    }

    #[tokio::test]
    async fn dependency_install_marker_skips_unchanged_manifest_and_reruns_changed_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let pack_dir = temp_dir.path().join("pack");
        let env_dir = temp_dir.path().join("runtime-envs/pack/env");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::create_dir_all(&env_dir).unwrap();
        let manifest = pack_dir.join("requirements.txt");
        std::fs::write(&manifest, "first").unwrap();
        let runtime = ProcessRuntime::new(
            "test".to_string(),
            make_dependency_test_config(
                "test -f \"$1\"; count=$(cat \"$2/install-count\" 2>/dev/null || echo 0); echo $((count + 1)) > \"$2/install-count\"",
            ),
            temp_dir.path().join("packs"),
            temp_dir.path().join("runtime-envs"),
        );

        runtime
            .install_dependencies(&pack_dir, &env_dir)
            .await
            .unwrap();
        runtime
            .install_dependencies(&pack_dir, &env_dir)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(env_dir.join("install-count"))
                .unwrap()
                .trim(),
            "1"
        );

        std::fs::write(&manifest, "changed").unwrap();
        runtime
            .install_dependencies(&pack_dir, &env_dir)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(env_dir.join("install-count"))
                .unwrap()
                .trim(),
            "2"
        );
    }

    #[tokio::test]
    async fn failed_dependency_install_does_not_publish_success_marker() {
        let temp_dir = TempDir::new().unwrap();
        let pack_dir = temp_dir.path().join("pack");
        let env_dir = temp_dir.path().join("runtime-envs/pack/env");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::write(pack_dir.join("requirements.txt"), "offline-fixture").unwrap();
        let runtime = ProcessRuntime::new(
            "test".to_string(),
            make_dependency_test_config("exit 7"),
            temp_dir.path().join("packs"),
            temp_dir.path().join("runtime-envs"),
        );

        assert!(runtime
            .install_dependencies(&pack_dir, &env_dir)
            .await
            .is_err());
        assert!(!env_dir.join(".attune_deps_installed").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keyed_setup_discards_candidate_when_dependency_marker_cannot_be_written() {
        let root = TempDir::new().unwrap();
        let pack = root.path().join("pack");
        let runtime_root = root.path().join("envs");
        std::fs::create_dir(&pack).unwrap();
        std::fs::write(pack.join("requirements.txt"), "offline-fixture").unwrap();
        let mut config = make_dependency_test_config("exit 0");
        config.environment = make_atomic_test_config(
            r#"mkdir -p "$1/bin" "$1/.attune_deps_installed" && cp /bin/sh "$1/bin/sh""#,
        )
        .environment;
        let runtime = ProcessRuntime::new(
            "test".into(),
            config,
            root.path().into(),
            runtime_root.clone(),
        );
        let key = RuntimeCacheKey::new(
            &sha256_bytes(b"release"),
            &sha256_bytes(b"offline-fixture"),
            "test",
            "default",
            "fixture",
        )
        .unwrap();
        let destination = key.path(&runtime_root);

        let error = runtime
            .setup_pack_environment_for_execution(&pack, &destination, Some(&key), "pack")
            .await
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("Failed to write dependency marker"));
        assert!(!destination.exists());
        assert!(std::fs::read_dir(destination.parent().unwrap())
            .unwrap()
            .next()
            .is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux Bubblewrap and unprivileged namespaces"]
    async fn sandboxed_unkeyed_setup_publishes_only_after_dependencies_succeed() {
        let temp_dir = TempDir::new().unwrap();
        let pack_dir = temp_dir.path().join("pack");
        let runtime_root = temp_dir.path().join("runtime_envs");
        let env_dir = runtime_root.join("fixture/environment");
        std::fs::create_dir(&pack_dir).unwrap();
        let manifest = pack_dir.join("requirements.txt");
        std::fs::write(&manifest, "waiting").unwrap();
        let mut config = make_dependency_test_config("grep -qx ready \"$1\"");
        config.environment =
            make_atomic_test_config(r#"mkdir -p "$1/bin" && cp /bin/sh "$1/bin/sh""#).environment;
        let environment =
            attune_common::child_process_environment::ChildProcessEnvironment::default()
                .with_workload_sandbox(
                    attune_common::workload_sandbox::WorkloadSandbox::Bubblewrap,
                );
        let runtime = ProcessRuntime::new(
            "test".into(),
            config.clone(),
            pack_dir.clone(),
            runtime_root,
        )
        .with_child_environment(environment);

        assert!(runtime
            .ensure_runtime_environment("fixture.run", &pack_dir, &env_dir, &config, None)
            .await
            .is_err());
        assert!(!env_dir.exists());
        std::fs::write(&manifest, "ready").unwrap();
        runtime
            .ensure_runtime_environment("fixture.run", &pack_dir, &env_dir, &config, None)
            .await
            .unwrap();
        let interpreter = env_dir.join("bin/sh");
        assert!(interpreter.is_file());
        assert_eq!(
            read_runtime_marker(&env_dir.join(READY_MARKER)).unwrap(),
            "environment"
        );

        std::fs::remove_file(&interpreter).unwrap();
        runtime
            .ensure_runtime_environment("fixture.run", &pack_dir, &env_dir, &config, None)
            .await
            .unwrap();
        assert!(interpreter.is_file());

        write_runtime_marker(&env_dir.join(DEPENDENCY_CHECKSUM_MARKER), "stale").unwrap();
        runtime
            .setup_pack_environment(&pack_dir, &env_dir)
            .await
            .unwrap();
        assert_eq!(
            read_runtime_marker(&env_dir.join(DEPENDENCY_CHECKSUM_MARKER)).unwrap(),
            sha256_bytes(b"ready")
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sandboxed_keyed_ready_environment_preserves_interpreter_fallback() {
        let root = TempDir::new().unwrap();
        let pack_dir = root.path().join("fixture");
        std::fs::create_dir(&pack_dir).unwrap();
        let runtime_root = root.path().join("envs");
        let config = make_atomic_test_config("exit 9");
        let runtime = ProcessRuntime::new(
            "shell".into(),
            config.clone(),
            root.path().into(),
            runtime_root.clone(),
        )
        .with_child_environment(
            attune_common::child_process_environment::ChildProcessEnvironment::default()
                .with_workload_sandbox(
                    attune_common::workload_sandbox::WorkloadSandbox::Bubblewrap,
                ),
        );
        let release = sha256_bytes(b"fixture");
        let key = RuntimeCacheKey::new(
            &release,
            &sha256_bytes(&[]),
            "shell",
            "default",
            &std::env::var("ATTUNE_WORKER_IMAGE_FORMAT_VERSION")
                .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string()),
        )
        .unwrap();
        let destination = key.path(&runtime_root);
        std::fs::create_dir_all(&destination).unwrap();
        key.write_ready_marker(&destination).unwrap();
        let mut context = ExecutionContext::test_context("fixture.run".into(), None);
        context
            .env
            .insert("ATTUNE_PACK_RELEASE_DIGEST".into(), release);

        let (env, interpreter, _) = runtime
            .prepare_legacy_execution(&context, &pack_dir, &config, None, None)
            .await
            .unwrap();
        assert_eq!(env.as_deref(), Some(destination.as_path()));
        assert_eq!(interpreter, Path::new("/bin/sh"));
        assert!(key.is_ready(&destination));
        assert!(!destination.join("bin/sh").exists());
    }

    #[tokio::test]
    async fn inline_materialization_with_equal_execution_ids_is_collision_free() {
        let temp_dir = TempDir::new().unwrap();
        let runtime = Arc::new(
            ProcessRuntime::new(
                "shell".to_string(),
                make_shell_config(),
                temp_dir.path().join("packs"),
                temp_dir.path().join("runtime_envs"),
            )
            .with_inline_actions_dir(temp_dir.path().join("inline-actions")),
        );
        let parameters = HashMap::new();
        let config = make_shell_config();

        let first = runtime.materialize_inline_code(42, &parameters, "echo first", &config);
        let second = runtime.materialize_inline_code(42, &parameters, "echo second", &config);
        let (first, second) = tokio::join!(first, second);
        let (first_path, _) = first.unwrap();
        let (second_path, _) = second.unwrap();

        assert_ne!(first_path, second_path);
        assert_eq!(
            std::fs::read_to_string(&first_path).unwrap(),
            "#!/bin/bash\nset -e\n\n# Action parameters\n\n# Action code\necho first"
        );
        assert_eq!(
            std::fs::read_to_string(&second_path).unwrap(),
            "#!/bin/bash\nset -e\n\n# Action parameters\n\n# Action code\necho second"
        );

        std::fs::remove_file(first_path).unwrap();
        std::fs::remove_file(second_path).unwrap();
    }

    #[tokio::test]
    async fn equal_execution_ids_execute_independently_and_preserve_neighbor_files() {
        let temp_dir = TempDir::new().unwrap();
        let inline_actions_dir = temp_dir.path().join("inline-actions");
        std::fs::create_dir_all(&inline_actions_dir).unwrap();
        let sentinel = inline_actions_dir.join("neighbor");
        std::fs::write(&sentinel, "keep").unwrap();
        let runtime = Arc::new(
            ProcessRuntime::new(
                "shell".to_string(),
                make_shell_config(),
                temp_dir.path().join("packs"),
                temp_dir.path().join("runtime_envs"),
            )
            .with_inline_actions_dir(inline_actions_dir.clone()),
        );
        let context = |code: &str| ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 42,
            action_ref: "adhoc.equal_id".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "inline".to_string(),
            code: Some(code.to_string()),
            code_path: None,
            runtime_name: Some("shell".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let first = runtime.execute(context("sleep 0.1; echo first"));
        let second = runtime.execute(context("sleep 0.1; echo second"));
        let (first, second) = tokio::join!(first, second);

        assert_eq!(first.unwrap().stdout.trim(), "first");
        assert_eq!(second.unwrap().stdout.trim(), "second");
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep");
        assert_eq!(std::fs::read_dir(inline_actions_dir).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn cancelled_preparation_reports_a_stop_only_without_pack_setup() {
        let temp = TempDir::new().unwrap();
        for (config, expected) in [
            (
                make_shell_config(),
                Some(super::super::WorkloadStop::BeforeLaunch),
            ),
            (make_atomic_test_config("exit 0"), None),
        ] {
            let runtime = ProcessRuntime::new(
                "test".into(),
                config,
                temp.path().to_path_buf(),
                temp.path().join("envs"),
            );
            let mut context = ExecutionContext::test_context("test.shell".into(), None);
            let cancel = tokio_util::sync::CancellationToken::new();
            cancel.cancel();
            context.cancel_token = Some(cancel);
            context.observe_recovery_exit = true;
            let result = runtime.execute(context).await.unwrap();
            assert_eq!(result.workload_stop, expected);
            assert!(result.stdout.is_empty());
        }
    }

    #[tokio::test]
    async fn test_working_dir_set_to_pack_dir() {
        let temp_dir = TempDir::new().unwrap();
        let packs_dir = temp_dir.path().join("packs");
        let pack_dir = packs_dir.join("testpack");
        let actions_dir = pack_dir.join("actions");
        std::fs::create_dir_all(&actions_dir).unwrap();

        // Write a script that prints the working directory
        let script_path = actions_dir.join("pwd.sh");
        std::fs::write(&script_path, "#!/bin/bash\npwd").unwrap();

        let runtime = ProcessRuntime::new(
            "shell".to_string(),
            make_shell_config(),
            packs_dir,
            temp_dir.path().join("runtime_envs"),
        );

        let context = ExecutionContext {
            native_invocation: None,
            installed_preparation: None,
            observe_recovery_exit: false,
            execution_id: 5,
            action_ref: "testpack.pwd".to_string(),
            parameters: HashMap::new(),
            env: HashMap::new(),
            execution_env: HashMap::new(),
            secrets: HashMap::new(),
            timeout: Some(10),
            working_dir: None,
            entry_point: "pwd.sh".to_string(),
            code: None,
            code_path: Some(script_path),
            runtime_name: Some("shell".to_string()),
            runtime_config_override: None,
            runtime_env_dir_suffix: None,
            selected_runtime_version: None,
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            stdout_log_path: None,
            stderr_log_path: None,
            stdout_log_writer: None,
            stderr_log_writer: None,
            parameter_delivery: ParameterDelivery::default(),
            parameter_format: ParameterFormat::default(),
            output_format: OutputFormat::default(),
            output_policy: attune_common::output_policy::ResolvedOutputPolicy::default(),
            out_schema: None,
            cancel_token: None,
        };

        let result = runtime.execute(context).await.unwrap();
        assert_eq!(result.exit_code, 0);
        // Working dir should be the pack dir
        let output_path = result.stdout.trim();
        let actual_dir = std::fs::canonicalize(output_path).unwrap();
        let expected_dir = std::fs::canonicalize(&pack_dir).unwrap();
        assert_eq!(
            actual_dir, expected_dir,
            "Working directory should be set to the pack directory"
        );
    }
}
