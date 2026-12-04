//! Sensor Manager
//!
//! Manages the lifecycle of standalone sensor processes including loading,
//! starting, stopping, and monitoring sensor instances.
//!
//! All sensors are independent processes that communicate with the API
//! to create events. The sensor manager is responsible for:
//! - Starting sensor processes when rules or configured transports need them
//! - Stopping sensor processes when they no longer have demand
//! - Provisioning authentication tokens for sensor processes
//! - Monitoring sensor health and restarting failed sensors

use anyhow::{anyhow, Context, Result};
use attune_common::artifact_transport::{ApiTransport, ArtifactFileTransport, VolumeTransport};
use attune_common::auth::WorkerTokenProvider;
use attune_common::models::{
    runtime::RuntimeExecutionConfig, ArtifactBodyState, Id, OwnedSensorWorkload, Sensor,
    SensorProcess, SensorProcessStatus, SensorWorkloadFence, Trigger,
};
use attune_common::mq::{Connection, Publisher, PublisherConfig};
use attune_common::pack_transport::PackFileTransport;
use attune_common::repositories::sensor_workload::{
    AcquireSensorWorkloadInput, SensorLaunchRevision, SensorWorkloadLeaseInput,
};
use attune_common::repositories::sensor_workload_admission::{
    AcquireEligibleSensorWorkloadOutcome, RenewEligibleSensorWorkloadOutcome,
};
use attune_common::repositories::{
    sensor_process::{
        MarkSensorProcessFailedInput, MarkSensorProcessStoppedInput,
        RecordSensorProcessAlertedInput, UpsertSensorProcessStartInput,
    },
    ArtifactVersionRepository, FindById, FindByRef, List, PackRepository, RuntimeRepository,
    RuntimeVersionRepository, SensorAdmissionRepository, SensorProcessRepository, SensorRepository,
    SensorWorkloadAdmissionRepository, SensorWorkloadRepository, TriggerRepository,
    WorkerRepository,
};
use attune_common::runtime_cache::{
    purge_pack_runtime_environments, sha256_bytes, RuntimeCacheKey,
    RUNTIME_ENVIRONMENT_CLEANUP_RETRY_DELAY,
};
use attune_common::runtime_detection::normalize_runtime_name;
use attune_common::runtime_setup_process::{SetupExitObserver, SetupProcessExit, SetupProcessTree};
use attune_common::sensor_file_delivery::SensorFileDelivery;
use attune_common::system_alert::{emit_core_alert, SystemAlert};
use attune_common::version_matching::select_best_version;
use chrono::{DateTime, Utc};

use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
#[cfg(test)]
use std::io::SeekFrom;
use std::path::PathBuf;
use std::process::{ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
#[cfg(test)]
use tokio::io::AsyncSeekExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::{interval, timeout, timeout_at, Duration, Instant};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, error, info, warn};

use crate::api_client::{ApiClient, SensorTokenScope};
use attune_common::child_process_environment::ChildProcessEnvironment;

const SENSOR_RESTART_BASE_DELAY: Duration = Duration::from_secs(5);
const SENSOR_RESTART_MAX_DELAY: Duration = Duration::from_secs(300);
const SENSOR_ALERT_FAILURE_THRESHOLD: i32 = 3;
const SENSOR_TOKEN_TTL_SECONDS: i64 = 86_400;
const SENSOR_TOKEN_ROTATION_PERCENT: i32 = 80;
const SENSOR_TOKEN_ROTATION_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
const SENSOR_WORKLOAD_LEASE_SECONDS: i64 = 120;
const SENSOR_WORKLOAD_STARTUP_LEASE_SECONDS: i64 = 15;
const SENSOR_STARTUP_RENEW_INTERVAL: Duration = Duration::from_secs(5);
const SENSOR_PROCESS_TERM_GRACE: Duration = Duration::from_secs(5);
const SENSOR_PROCESS_REAP_RESERVE: Duration = Duration::from_secs(2);
const SENSOR_WORKLOAD_STOP_RESERVE: Duration = Duration::from_secs(
    SENSOR_PROCESS_TERM_GRACE.as_secs() + SENSOR_PROCESS_REAP_RESERVE.as_secs(),
);
const SENSOR_PROCESS_STOP_TIMEOUT: Duration = Duration::from_secs(10);
const SENSOR_STARTUP_TIMEOUT: Duration = Duration::from_secs(840);
const SENSOR_FILE_SYNC_TIMEOUT: Duration = Duration::from_secs(30);
const STAGED_FILE_SYNC_ORDER: [ArtifactBodyState; 2] =
    [ArtifactBodyState::Pending, ArtifactBodyState::Ready];
const SENSOR_FILE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_FILE_RECOVERY_RETRY_INITIAL: Duration = Duration::from_secs(5);
const SENSOR_FILE_RECOVERY_RETRY_MAX: Duration = Duration::from_secs(60);
const SENSOR_FILE_UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const SENSOR_FILE_RECOVERY_CONCURRENCY: usize = 4;
const SENSOR_SHUTDOWN_DB_CONCURRENCY: usize = 4;
const SENSOR_EXIT_HANDLING_CONCURRENCY: usize = 4;
const SENSOR_EXIT_DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_WORKLOAD_COMMIT_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_WORKLOAD_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_PROCESS_STATE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_SINGLE_CONNECTION_RELEASE_LOCK_TIMEOUT: Duration = Duration::from_secs(1);
const SENSOR_FAILURE_ALERT_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_LOG_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const SENSOR_WORKLOAD_RENEW_INTERVAL: Duration = Duration::from_secs(30);
const SENSOR_RECONCILIATION_INTERVAL: Duration = Duration::from_secs(2);
const SENSOR_RECONCILIATION_MAX_ATTEMPTS: u32 = 3;
const SENSOR_RECONCILIATION_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const STDERR_EXCERPT_MAX_BYTES: u64 = 16 * 1024;
const STDERR_EXCERPT_MAX_LINES: usize = 80;

pub(crate) async fn deliver_sensor_bootstrap(
    child: &mut Child,
    bootstrap: &[u8],
    deadline: Duration,
) -> Result<()> {
    let delivery = async {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Sensor stdin is unavailable"))?;
        stdin.write_all(bootstrap).await?;
        stdin.shutdown().await?;
        Ok::<(), anyhow::Error>(())
    };
    match tokio::time::timeout(deadline, delivery).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(anyhow!("Sensor bootstrap delivery failed or timed out")),
    }
}

fn existing_command_env(cmd: &Command, key: &str) -> Option<String> {
    cmd.as_std().get_envs().find_map(|(env_key, value)| {
        if env_key == key {
            value.map(|value| value.to_string_lossy().into_owned())
        } else {
            None
        }
    })
}

pub(crate) fn build_recipe_sensor_command(
    target: &attune_common::runtime_lifecycle::PreparedTarget,
    environment: &ChildProcessEnvironment,
) -> Command {
    let mut command = Command::new(&target.command[0]);
    environment.apply(command.as_std_mut());
    command
        .args(&target.command[1..])
        .current_dir(&target.working_dir)
        .envs(&target.env);
    command
}

pub(crate) fn resolve_sensor_script(
    pack_dir: &std::path::Path,
    entrypoint: &str,
) -> Result<std::path::PathBuf> {
    // Registration accepts the conventional relative prefix for legacy scripts.
    let entrypoint = attune_common::artifact_transport::ValidatedRelativePath::new(
        entrypoint.trim_start_matches("./"),
    )?;
    let relative = std::path::Path::new("sensors").join(entrypoint.as_path());
    attune_common::runtime_paths::pack_file(pack_dir, &relative)?
        .ok_or_else(|| anyhow!("Sensor entrypoint is missing from the pack"))
}

pub(crate) fn build_sensor_command(
    sensor_script: &str,
    is_native: bool,
    exec_config: &RuntimeExecutionConfig,
    pack_dir: &std::path::Path,
    env_dir: Option<&std::path::Path>,
    environment: &ChildProcessEnvironment,
) -> (String, Command) {
    let (program, mut command) = if is_native {
        (sensor_script.to_string(), Command::new(sensor_script))
    } else {
        let interpreter = exec_config.resolve_interpreter_with_env(pack_dir, env_dir);
        let mut command = Command::new(&interpreter);
        command
            .args(&exec_config.interpreter.args)
            .arg(sensor_script);
        (interpreter.display().to_string(), command)
    };
    environment.apply(command.as_std_mut());
    (program, command)
}

pub(crate) fn sandbox_sensor_command(
    command: Command,
    environment: &ChildProcessEnvironment,
    pack_dir: &std::path::Path,
    env_dir: Option<&std::path::Path>,
) -> io::Result<Command> {
    let mut paths = vec![pack_dir];
    if let Some(path) = env_dir {
        paths.push(path);
    }
    environment
        .sandbox_workload(command.into_std(), &paths)
        .map(Command::from)
}

fn build_sensor_setup_command(
    program: &str,
    args: &[String],
    pack_dir: &std::path::Path,
    env_dir: &std::path::Path,
    exec_config: &RuntimeExecutionConfig,
    environment: &ChildProcessEnvironment,
) -> io::Result<Command> {
    let mut command = Command::new(program);
    environment.apply(command.as_std_mut());
    apply_runtime_env_vars(&mut command, exec_config, pack_dir, Some(env_dir));
    let home = env_dir.join(".attune-setup");
    command
        .args(args)
        .current_dir(pack_dir)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("PIP_CACHE_DIR", home.join("cache/pip"))
        .env(
            "PIP_CONFIG_FILE",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        );
    environment
        .sandbox_environment_setup(command.into_std(), pack_dir, env_dir)
        .map(Command::from)
}

pub(crate) fn apply_runtime_env_vars(
    cmd: &mut Command,
    exec_config: &RuntimeExecutionConfig,
    pack_dir: &std::path::Path,
    env_dir: Option<&std::path::Path>,
) {
    if exec_config.env_vars.is_empty() {
        return;
    }

    let vars = exec_config.build_template_vars_with_env(pack_dir, env_dir);
    for (key, env_var_config) in &exec_config.env_vars {
        if key.starts_with("ATTUNE_") {
            warn!(
                "Ignoring sensor runtime-configured reserved environment variable {}",
                key
            );
            continue;
        }
        let resolved = env_var_config.resolve(&vars, existing_command_env(cmd, key).as_deref());
        debug!(env_var = %key, "Setting sensor runtime environment variable");
        cmd.env(key, resolved);
    }
}

pub(crate) fn apply_notifier_env(cmd: &mut Command, notifier_ws_url: &str, allow_insecure: bool) {
    cmd.env("ATTUNE_NOTIFIER_WS_URL", notifier_ws_url).env(
        "ATTUNE_ALLOW_INSECURE_NOTIFIER_WS",
        allow_insecure.to_string(),
    );
}

fn runtime_setup_failure(stage: &str, exit_code: i32, stderr: &[u8]) -> anyhow::Error {
    anyhow!(
        "Runtime {} failed (exit {}, stderr_bytes={})",
        stage,
        exit_code,
        stderr.len()
    )
}

fn collect_sensor_token_trigger_types(triggers: &[Trigger]) -> Vec<String> {
    let mut trigger_types: Vec<String> = triggers
        .iter()
        .map(|trigger| trigger.r#ref.trim())
        .filter(|trigger_ref| !trigger_ref.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    trigger_types.sort();
    trigger_types.dedup();
    trigger_types
}

#[cfg(test)]
fn collect_sensor_token_permission_set_refs(
    sensor_ref: &str,
    config: Option<&serde_json::Value>,
) -> Result<Vec<String>> {
    let Some(config) = config.and_then(serde_json::Value::as_object) else {
        return Ok(Vec::new());
    };
    let value = config.get("cache_permission_set_refs");
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let values = value.as_array().ok_or_else(|| {
        anyhow!(
            "Sensor {} cache permission_set_refs must be an array of strings",
            sensor_ref
        )
    })?;
    let mut refs = values
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "Sensor {} cache permission_set_refs entries must be non-empty strings",
                        sensor_ref
                    )
                })
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();
    refs.sort();
    refs.dedup();
    Ok(refs)
}

pub(crate) fn configure_sensor_process(cmd: &mut Command) -> io::Result<()> {
    #[cfg(unix)]
    {
        // Run each sensor in its own process group so shutdown can terminate
        // the interpreter wrapper and any children it spawned.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }

    #[cfg(not(unix))]
    let _ = cmd;

    Ok(())
}

pub(crate) struct StartupProcessGuard {
    #[cfg(unix)]
    pid: Option<u32>,
    armed: bool,
}

impl StartupProcessGuard {
    pub(crate) fn new(pid: Option<u32>) -> Self {
        #[cfg(not(unix))]
        let _ = pid;
        Self {
            #[cfg(unix)]
            pid,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StartupProcessGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            signal_process_group_or_process(pid, libc::SIGKILL);
        }
    }
}

pub(crate) async fn cancellable_command_output(cmd: &mut Command) -> io::Result<Output> {
    configure_sensor_process(cmd)?;
    cmd.kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn()?;
    let mut guard = StartupProcessGuard::new(child.id());
    let output = child.wait_with_output().await;
    if output.is_ok() {
        guard.disarm();
    }
    output
}

#[cfg(unix)]
fn signal_process_group_or_process(pid: u32, signal: i32) {
    #[cfg(unix)]
    {
        let pgid = -(pid as i32);
        let rc = unsafe { libc::kill(pgid, signal) };
        if rc == 0 {
            return;
        }

        let err = io::Error::last_os_error();
        warn!(
            "Failed to signal sensor process group {} with signal {}: {}. Falling back to PID {}",
            pid, signal, err, pid
        );
    }

    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, signal);
    }

    #[cfg(windows)]
    {
        let _ = pid;
        let _ = signal;
        warn!("signal_process_group_or_process not implemented on Windows");
    }
}

fn exit_signal(status: &ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }

    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

fn active_rule_count_i32(count: i64) -> i32 {
    count.clamp(0, i32::MAX as i64) as i32
}

fn check_executable(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        mode & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

pub(crate) fn sensor_restart_backoff_delay(failure_count: i32) -> Duration {
    let exponent = failure_count.max(1).saturating_sub(1).min(10) as u32;
    let multiplier = 2_u64.saturating_pow(exponent);
    let secs = SENSOR_RESTART_BASE_DELAY
        .as_secs()
        .saturating_mul(multiplier)
        .min(SENSOR_RESTART_MAX_DELAY.as_secs());
    Duration::from_secs(secs)
}

async fn retry_lifecycle_reconciliation<F, Fut>(mut reconcile: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut delay = SENSOR_RECONCILIATION_RETRY_BASE_DELAY;
    for attempt in 1..=SENSOR_RECONCILIATION_MAX_ATTEMPTS {
        match reconcile().await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < SENSOR_RECONCILIATION_MAX_ATTEMPTS => {
                warn!(
                    "Sensor lifecycle reconciliation attempt {}/{} failed: {}. Retrying in {}ms",
                    attempt,
                    SENSOR_RECONCILIATION_MAX_ATTEMPTS,
                    error,
                    delay.as_millis()
                );
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2);
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("bounded reconciliation loop always returns")
}

pub(crate) fn parse_sensor_token_expiry(expires_at: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(expires_at)
        .map(|expires_at| expires_at.with_timezone(&Utc))
        .map_err(|e| anyhow!("Invalid sensor token expiration '{}': {}", expires_at, e))
}

pub(crate) fn sensor_token_rotation_delay(
    now: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> Duration {
    let remaining = expires_at.signed_duration_since(now);
    if remaining <= chrono::Duration::zero() {
        return Duration::ZERO;
    }

    (remaining * SENSOR_TOKEN_ROTATION_PERCENT / 100)
        .to_std()
        .unwrap_or(Duration::ZERO)
}

fn sensor_token_rotation_retry_delay(attempt: u32, remaining: Duration) -> Duration {
    let multiplier = 2_u64.saturating_pow(attempt.min(10));
    let delay = Duration::from_secs(
        SENSOR_RESTART_BASE_DELAY
            .as_secs()
            .saturating_mul(multiplier)
            .min(SENSOR_TOKEN_ROTATION_RETRY_MAX_DELAY.as_secs()),
    );
    delay.min(remaining)
}

fn duration_to_chrono(duration: Duration) -> chrono::Duration {
    chrono::Duration::from_std(duration)
        .unwrap_or_else(|_| chrono::Duration::seconds(SENSOR_RESTART_MAX_DELAY.as_secs() as i64))
}

#[cfg(test)]
async fn read_sensor_stderr_excerpt_from_artifacts_dir(
    artifacts_dir: &std::path::Path,
    sensor_ref: &str,
) -> Option<String> {
    let path = artifacts_dir
        .join("sensors")
        .join(sensor_ref)
        .join("stderr.log");

    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) => {
            debug!(
                "No stderr excerpt available for sensor {} from {}: {}",
                sensor_ref,
                path.display(),
                e
            );
            return None;
        }
    };

    let len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(e) => {
            warn!(
                "Failed to stat stderr log for sensor {} at {}: {}",
                sensor_ref,
                path.display(),
                e
            );
            return None;
        }
    };

    let start = len.saturating_sub(STDERR_EXCERPT_MAX_BYTES);
    if let Err(e) = file.seek(SeekFrom::Start(start)).await {
        warn!(
            "Failed to seek stderr log for sensor {} at {}: {}",
            sensor_ref,
            path.display(),
            e
        );
        return None;
    }

    let mut bytes = Vec::with_capacity((len - start) as usize);
    if let Err(e) = file.read_to_end(&mut bytes).await {
        warn!(
            "Failed to read stderr log for sensor {} at {}: {}",
            sensor_ref,
            path.display(),
            e
        );
        return None;
    }

    format_stderr_excerpt(&bytes, start > 0)
}

async fn read_sensor_stderr_excerpt_from_transport(
    transport: &dyn ArtifactFileTransport,
    sensor_ref: &str,
    relative_path: &str,
) -> Option<String> {
    let size = match transport.file_size(relative_path).await {
        Ok(Some(size)) => size,
        Err(e) => {
            debug!(
                "No stderr excerpt available for sensor {} from {} transport path {}: {}",
                sensor_ref,
                transport.transport_mode(),
                relative_path,
                e
            );
            return None;
        }
        Ok(None) => return None,
    };
    let start = size.saturating_sub(STDERR_EXCERPT_MAX_BYTES);
    let reader = match transport.open_reader(relative_path, start).await {
        Ok(reader) => reader,
        Err(e) => {
            debug!(
                "No stderr excerpt available for sensor {} from {} transport path {}: {}",
                sensor_ref,
                transport.transport_mode(),
                relative_path,
                e
            );
            return None;
        }
    };
    let mut bytes = Vec::with_capacity((size - start) as usize);
    if let Err(e) = reader
        .take(STDERR_EXCERPT_MAX_BYTES)
        .read_to_end(&mut bytes)
        .await
    {
        warn!(
            "Failed to read stderr excerpt for sensor {} from {} transport: {}",
            sensor_ref,
            transport.transport_mode(),
            e
        );
        return None;
    }
    format_stderr_excerpt(&bytes, start > 0)
}

fn format_stderr_excerpt(bytes: &[u8], truncated: bool) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<&str> = text.lines().rev().take(STDERR_EXCERPT_MAX_LINES).collect();
    lines.reverse();
    let excerpt = lines.join("\n");
    if excerpt.trim().is_empty() {
        None
    } else if truncated {
        Some(format!("…\n{}", excerpt))
    } else {
        Some(excerpt)
    }
}

#[cfg(all(test, unix))]
async fn terminate_sensor_child(child: &mut Child, sensor_label: &str) -> io::Result<()> {
    let group = SensorProcessGroup::new(child.id());
    terminate_sensor_child_with_grace(
        child,
        &group,
        sensor_label,
        tokio::time::sleep(SENSOR_PROCESS_TERM_GRACE),
    )
    .await
}

pub(crate) async fn terminate_sensor_child_with_grace(
    child: &mut Child,
    group: &SensorProcessGroup,
    sensor_label: &str,
    grace: impl Future<Output = ()>,
) -> io::Result<()> {
    let Some(pid) = child.id() else {
        // A previous successful wait may already have reaped this child.
        return child.wait().await.map(|_| ());
    };

    #[cfg(not(unix))]
    {
        let _ = (pid, grace);
        warn!(
            "Terminating sensor {} without Unix process-group signaling",
            sensor_label
        );
        group.force_stop(None);
        child.start_kill()?;
        child.wait().await.map(|_| ())
    }

    #[cfg(unix)]
    {
        info!(
            "Sending SIGTERM to sensor {} process group {}",
            sensor_label, pid
        );
        if !attune_common::runtime_setup_process::unix_child_has_exited(child)? {
            signal_process_group_or_process(pid, libc::SIGTERM);
        }
        tokio::select! {
            biased;
            result = attune_common::runtime_setup_process::wait_for_unix_child_exit(child) => result?,
            _ = grace => {
                warn!(
                    "Sensor {} did not exit during its SIGTERM grace period, sending SIGKILL",
                    sensor_label
                );
            }
        }
        group.force_stop(Some(child));
        child.wait().await.map(|_| ())
    }
}

pub(crate) struct SensorProcessGroup {
    #[cfg(not(windows))]
    leader: Option<u32>,
    #[cfg(windows)]
    job: Option<attune_common::runtime_windows_process::WindowsProcessTree>,
    termination_attempted: std::sync::Mutex<bool>,
    confirmed: tokio::sync::OnceCell<()>,
}

struct PendingSensorRuntimeCleanup {
    target: attune_common::runtime_lifecycle::PreparedTarget,
    staged_recovery_stopped: Option<CancellationToken>,
    log_tasks_closed: Option<CancellationToken>,
}

struct RuntimeCandidate {
    directory: Option<tempfile::TempDir>,
    runtime_root: std::path::PathBuf,
    cleanup: StoppedSensorCleanup,
    setup_process: Option<RuntimeSetupProcess>,
}

struct RuntimeSetupProcess {
    cancellation: CancellationToken,
    completion: Option<JoinHandle<(io::Result<Output>, SetupProcessExit)>>,
    observer: Option<SetupExitObserver>,
}

struct QuarantinedRuntimeSetup {
    observer: Option<SetupExitObserver>,
    candidate: Option<(PathBuf, PathBuf)>,
}

impl RuntimeSetupProcess {
    async fn output(command: &mut Command, owner: &mut Option<Self>) -> Result<Output> {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let tree = SetupProcessTree::spawn_streaming(command)?;
        let observer = tree.exit_observer();
        let cancellation = CancellationToken::new();
        let completion = tokio::spawn({
            let cancellation = cancellation.clone();
            async move { tree.collect(&cancellation).await }
        });
        // The candidate keeps the join handle while startup awaits output. If
        // startup is cancelled, cleanup can still stop and join the same tree.
        let process = owner.insert(Self {
            cancellation,
            completion: Some(completion),
            observer: Some(observer),
        });
        let output = process.wait_for_teardown().await?;
        owner.take();
        Ok(output?)
    }

    async fn wait_for_teardown(&mut self) -> Result<io::Result<Output>> {
        let result = self
            .completion
            .as_mut()
            .context("Sensor setup process-tree teardown is unconfirmed")?
            .await;
        self.completion.take();
        let (output, exit) = result.context("Could not join sensor runtime setup")?;
        if !exit.shutdown_confirmed() {
            return Err(anyhow!("Sensor setup process-tree teardown is unconfirmed"));
        }
        Ok(output)
    }

    async fn stop(&mut self) -> Result<()> {
        self.cancellation.cancel();
        self.wait_for_teardown().await.map(|_| ())
    }
}

impl Drop for RuntimeSetupProcess {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl RuntimeCandidate {
    fn cleanup(&mut self) -> Option<JoinHandle<()>> {
        self.directory.take().map(|directory| {
            let runtime_root = self.runtime_root.clone();
            let cleanup = self.cleanup.clone();
            let setup_process = self.setup_process.take();
            let path = directory.keep();
            self.cleanup.tasks.spawn(async move {
                if let Some(mut setup) = setup_process {
                    if let Err(error) = setup.stop().await {
                        *cleanup.quarantined_setup.lock().unwrap() = Some(QuarantinedRuntimeSetup {
                            observer: setup.observer.take(),
                            candidate: Some((runtime_root, path)),
                        });
                        warn!(%error, "Retaining temporary sensor runtime because setup teardown is unconfirmed");
                        return;
                    }
                }
                remove_runtime_candidate(runtime_root, path, cleanup.failed).await;
            })
        })
    }
}

async fn remove_runtime_candidate(runtime_root: PathBuf, path: PathBuf, failed: Arc<AtomicBool>) {
    let removed = tokio::task::spawn_blocking(move || {
        attune_common::runtime_paths::remove_environment_directory(&runtime_root, &path)
    })
    .await;
    if !matches!(removed, Ok(Ok(()))) {
        failed.store(true, Ordering::Release);
        warn!(result = ?removed, "Could not remove temporary sensor runtime directory");
    }
}

impl Drop for RuntimeCandidate {
    fn drop(&mut self) {
        // Startup cancellation can drop the owner before setup returns.
        drop(self.cleanup());
    }
}

impl SensorProcessGroup {
    pub(crate) fn new(leader: Option<u32>) -> Self {
        #[cfg(windows)]
        let _ = leader;
        Self {
            #[cfg(not(windows))]
            leader,
            #[cfg(windows)]
            job: None,
            termination_attempted: std::sync::Mutex::new(false),
            confirmed: tokio::sync::OnceCell::new(),
        }
    }

    pub(crate) async fn confirm_exit(&self) -> Result<()> {
        self.confirmed
            .get_or_try_init(|| async {
                #[cfg(unix)]
                {
                    attune_common::runtime_lifecycle::wait_for_group_absence(self.leader).await?;
                }
                #[cfg(not(any(unix, windows)))]
                self.check_absence()?;
                #[cfg(windows)]
                {
                    self.job
                        .as_ref()
                        .context("Sensor process job is unavailable")?
                        .stop_setup()
                        .await?;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    pub(crate) fn force_stop(&self, child: Option<&mut Child>) {
        #[cfg(unix)]
        if child.as_ref().is_some_and(|child| {
            child.id() == self.leader
                && child.id().is_some()
                && attune_common::runtime_setup_process::unix_child_has_exited(child).is_ok()
        }) {
            self.force_owned_group();
        } else {
            *self.termination_attempted.lock().unwrap() = true;
        }
        #[cfg(windows)]
        self.force_owned_group();
        if let Some(child) = child {
            let _ = child.start_kill();
        }
    }

    fn force_owned_group(&self) {
        #[cfg(unix)]
        {
            // All normal reap paths retire signal authority under this lock
            // before reaping the leader. The shutdown owner can signal even
            // when it cannot access the map containing the child handle.
            let mut attempted = self.termination_attempted.lock().unwrap();
            if *attempted {
                return;
            }
            *attempted = true;
            if let Some(leader) = self
                .leader
                .and_then(|pid| i32::try_from(pid).ok())
                .filter(|pid| *pid > 1)
            {
                // Signal only the owned group. The child handle reaps the leader.
                unsafe {
                    libc::kill(-leader, libc::SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
    }

    fn try_reap_exited_leader(&self, child: &mut Child) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        {
            if !attune_common::runtime_setup_process::unix_child_has_exited(child)? {
                return Ok(None);
            }
            // Kill any descendants while the unreaped leader still owns the
            // group. Exit disposition can wait on database or delivery work.
            self.force_stop(Some(child));
        }
        let status = child.try_wait()?;
        #[cfg(not(unix))]
        if status.is_some() {
            self.force_stop(None);
        }
        Ok(status)
    }

    pub(crate) async fn reap_exited_leader(&self, child: &mut Child) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        {
            attune_common::runtime_setup_process::wait_for_unix_child_exit(child).await?;
            self.force_stop(Some(child));
        }
        let status = child.wait().await?;
        #[cfg(not(unix))]
        self.force_stop(None);
        Ok(status)
    }

    pub(crate) async fn observe_exit(&self) -> Result<()> {
        self.confirmed
            .get_or_try_init(|| async { self.check_absence() })
            .await?;
        Ok(())
    }

    #[cfg(unix)]
    fn check_absence(&self) -> Result<()> {
        if let Some(leader) = self
            .leader
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 1)
        {
            // The numeric ID can be reused after the first attempt. Only
            // check for absence once we can no longer establish ownership.
            if unsafe { libc::kill(-leader, 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return Ok(());
            }
        }
        Err(anyhow!("Sensor process group teardown remains unconfirmed"))
    }

    #[cfg(windows)]
    fn check_absence(&self) -> Result<()> {
        let job = self
            .job
            .as_ref()
            .context("Sensor process job is unavailable")?;
        if !job.is_stopped()? {
            return Err(anyhow!("Sensor process job teardown remains unconfirmed"));
        }
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    fn check_absence(&self) -> Result<()> {
        Err(anyhow!(
            "Sensor process-tree teardown is unsupported on this platform"
        ))
    }
}

pub(crate) fn spawn_sensor_process(
    command: &mut Command,
    cutoff: Instant,
) -> io::Result<(Child, SensorProcessGroup)> {
    configure_sensor_process(command)?;
    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "Sensor workload lease has insufficient time to launch and stop",
        )
    };
    if Instant::now() >= cutoff {
        return Err(timed_out());
    }
    #[cfg(not(windows))]
    {
        let child = command.kill_on_drop(true).spawn()?;
        let group = SensorProcessGroup::new(child.id());
        Ok((child, group))
    }
    #[cfg(windows)]
    {
        use attune_common::runtime_windows_process::{
            resume_suspended_setup_thread, WindowsProcessTree,
        };
        let (child, job) = WindowsProcessTree::spawn_suspended_setup(command)?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("No suspended sensor process ID"))?;
        if !resume_suspended_setup_thread(pid, Some(cutoff))? {
            return Err(timed_out());
        }
        let mut group = SensorProcessGroup::new(Some(pid));
        group.job = Some(job);
        Ok((child, group))
    }
}

/// Sensor manager that coordinates all sensor instances
#[derive(Clone)]
pub struct SensorManager {
    inner: Arc<SensorManagerInner>,
}

pub struct SensorManagerConfig {
    pub encryption_key: Option<String>,
    pub child_environment: ChildProcessEnvironment,
    pub api_url: String,
    pub worker_token_provider: Option<Arc<WorkerTokenProvider>>,
    pub notifier_ws_url: String,
    pub allow_insecure_notifier_ws: bool,
    pub insecure_artifact_http_origin: Option<String>,
    pub mq_url: String,
    pub log_level: String,
    pub log_format: String,
    pub packs_base_dir: String,
    pub runtime_envs_dir: String,
    pub pack_transport: Arc<dyn PackFileTransport>,
    pub artifact_transport: Arc<dyn ArtifactFileTransport>,
    pub sensor_log_config: crate::sensor_log::SensorLogConfig,
    pub mirror_runtime_stdout_to_stdio: bool,
    pub mirror_runtime_stderr_to_stdio: bool,
    pub worker_name: String,
}

#[derive(Debug, Clone, Default)]
pub struct SensorActivityMetrics {
    pub monitored_sensors: u64,
    pub running_sensors: u64,
    pub active_rules: u64,
}

#[derive(Clone, Debug)]
struct ExitedSensorProcess {
    sensor: Sensor,
    instance_identity: Arc<SensorTokenRotation>,
    exit_code: Option<i32>,
    signal: Option<i32>,
}

#[derive(Debug, Default)]
struct SensorTokenRotation {
    cancellation: CancellationToken,
    generation_binding: AtomicI64,
    sensitive_logs: AtomicBool,
    lease_stop_requested: AtomicBool,
}

struct SensorStartup {
    shutdown: CancellationToken,
    spawned: AtomicBool,
    lease_deadline: tokio::sync::watch::Sender<Instant>,
}

struct SpawnedSensorStartup<'a> {
    manager: &'a SensorManager,
    startup: &'a SensorStartup,
    instance: Option<SensorInstance>,
    _tracked: tokio_util::task::task_tracker::TaskTrackerToken,
}

impl Drop for SpawnedSensorStartup<'_> {
    fn drop(&mut self) {
        if let Some(instance) = self.instance.take() {
            let lease_deadline = *self.startup.lease_deadline.borrow();
            self.manager
                .track_removed_sensor_stop(instance, Some(lease_deadline));
        }
    }
}

fn is_postgres_lock_timeout(error: &attune_common::Error) -> bool {
    matches!(
        error,
        attune_common::Error::Database(sqlx::Error::Database(error))
            if error.code().as_deref() == Some("55P03")
    )
}

// Startup and spawn each own a cutoff around the whole operation. A lock
// timeout ends a database attempt, but can leave time for another attempt.
async fn retry_startup_lock_timeout<T, F>(
    mut operation: impl FnMut() -> F,
) -> attune_common::Result<T>
where
    F: Future<Output = attune_common::Result<T>>,
{
    loop {
        match operation().await {
            Err(error) if is_postgres_lock_timeout(&error) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            result => return result,
        }
    }
}

impl SensorStartup {
    fn new(shutdown: CancellationToken, lease_deadline: Instant) -> Self {
        Self {
            shutdown,
            spawned: AtomicBool::new(false),
            lease_deadline: tokio::sync::watch::channel(lease_deadline).0,
        }
    }

    fn extend_lease(&self, deadline: Instant) {
        self.lease_deadline.send_if_modified(|current| {
            if deadline <= *current {
                return false;
            }
            *current = deadline;
            true
        });
    }

    fn cutoff(&self, deadline: Instant) -> Instant {
        if self.spawned.load(Ordering::Acquire) {
            deadline - SENSOR_WORKLOAD_STOP_RESERVE
        } else {
            deadline
        }
    }

    fn mark_spawned(&self) {
        self.spawned.store(true, Ordering::Release);
        // The watchdog now needs to wake at the earlier teardown cutoff.
        self.lease_deadline.send_modify(|_| {});
    }

    async fn lease_expired(&self) {
        let mut lease = self.lease_deadline.subscribe();
        loop {
            let deadline = self.cutoff(*lease.borrow_and_update());
            tokio::select! {
                biased;
                changed = lease.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => return,
            }
        }
    }

    async fn run<T>(&self, startup: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::pin!(startup);
        tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => {
                if self.spawned.load(Ordering::Acquire) {
                    // Once launched, startup still owns the child and its output
                    // tasks until it has stopped them or handed them to shutdown.
                    startup.await
                } else {
                    Err(anyhow!("Sensor startup cancelled during shutdown"))
                }
            }
            result = &mut startup => result,
        }
    }

    async fn spawn<T>(
        &self,
        running: &RwLock<bool>,
        command: &mut Command,
        lease_cutoff: std::time::Instant,
        authorize: impl Future<Output = io::Result<(Instant, T)>>,
    ) -> io::Result<(Child, SensorProcessGroup)> {
        let interrupted = || {
            io::Error::new(
                io::ErrorKind::Interrupted,
                "Sensor startup cancelled during shutdown",
            )
        };
        if !*running.read().await || self.shutdown.is_cancelled() {
            return Err(interrupted());
        }
        let cutoff = Instant::from(lease_cutoff) - SENSOR_WORKLOAD_STOP_RESERVE;
        let timed_out = || {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Sensor workload lease has insufficient time to launch and stop",
            )
        };
        if Instant::now() >= cutoff {
            return Err(timed_out());
        }
        let (retained_deadline, _fence_owner) = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err(interrupted()),
            result = timeout_at(cutoff, authorize) => result.map_err(|_| timed_out())??,
        };
        // Bound the final gate too, since the transaction holds both the
        // assignment and worker registration until the child is spawned.
        let cutoff = cutoff.min(retained_deadline - SENSOR_WORKLOAD_STOP_RESERVE);
        let running = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err(interrupted()),
            result = timeout_at(cutoff, running.read()) => result.map_err(|_| timed_out())?,
        };
        if !*running || self.shutdown.is_cancelled() {
            return Err(interrupted());
        }
        let child = spawn_sensor_process(command, cutoff)?;
        self.mark_spawned();
        Ok(child)
    }
}

impl SensorTokenRotation {
    fn cancel(&self) {
        self.cancellation.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

fn remove_if_identity<T>(
    instances: &mut HashMap<Id, T>,
    sensor_id: Id,
    expected: &Arc<SensorTokenRotation>,
    identity: impl FnOnce(&T) -> &Arc<SensorTokenRotation>,
) -> Option<T> {
    if instances
        .get(&sensor_id)
        .is_some_and(|instance| Arc::ptr_eq(identity(instance), expected))
    {
        instances.remove(&sensor_id)
    } else {
        None
    }
}

struct SensorManagerInner {
    encryption_key: Option<String>,
    child_environment: ChildProcessEnvironment,
    db: PgPool,
    sensors: Arc<RwLock<HashMap<Id, SensorInstance>>>,
    shutdown_processes: std::sync::Mutex<ShutdownProcessGroups>,
    pending_restarts: Mutex<HashMap<Id, PendingSensorRestart>>,
    pending_targeted_stops: Mutex<HashMap<Id, PendingTargetedStop>>,
    running: Arc<RwLock<bool>>,
    shutdown: Mutex<CancellationToken>,
    shutdown_deadline: tokio::sync::watch::Sender<Option<SensorShutdownDeadline>>,
    shutdown_attempt_finished: AtomicBool,
    shutdown_handoffs: Mutex<ShutdownHandoffs>,
    pending_shutdown_work: std::sync::Mutex<HashMap<SensorWorkloadFence, PendingShutdownWork>>,
    stopped_sensor_cleanup: StoppedSensorCleanup,
    pending_preparations: std::sync::Mutex<HashMap<Id, PendingSensorPreparation>>,
    stopping_sensors: std::sync::Mutex<HashMap<Id, Option<String>>>,
    unconfirmed_teardown: Mutex<HashMap<Id, PendingSensorTeardown>>,
    manager_lifecycle: Mutex<()>,
    lifecycle_gate: RwLock<()>,
    lifecycle_locks: Mutex<HashMap<Id, Arc<Mutex<()>>>>,
    reconciliation_notify: Notify,
    reconciliation_task: Mutex<Option<JoinHandle<()>>>,
    packs_base_dir: String,
    runtime_envs_dir: String,
    pack_transport: Arc<dyn PackFileTransport>,
    local_pack_revisions: RwLock<HashMap<String, PackRevision>>,
    staged_file_cursors: Mutex<HashMap<(Id, ArtifactBodyState), Id>>,
    staged_file_recovery_slots: tokio::sync::Semaphore,
    staged_file_drain_slot: tokio::sync::Semaphore,
    pack_sync_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    artifact_transport: Arc<dyn ArtifactFileTransport>,
    sensor_log_config: crate::sensor_log::SensorLogConfig,
    mirror_runtime_stdout_to_stdio: bool,
    mirror_runtime_stderr_to_stdio: bool,
    worker_name: String,
    api_client: ApiClient,
    api_url: String,
    notifier_ws_url: String,
    allow_insecure_notifier_ws: bool,
    mq_url: String,
    log_level: String,
    log_format: String,
    /// Worker ID for this sensor service instance (set after registration).
    /// Used to read locally-detected runtime versions from the worker row
    /// when resolving `sensor.runtime_version_constraint`. Zero means unset.
    worker_id: AtomicI64,
    worker_instance: uuid::Uuid,
}

#[derive(Default)]
struct ShutdownProcessGroups {
    lifecycle: Arc<()>,
    force_requested: bool,
    groups: Vec<std::sync::Weak<SensorProcessGroup>>,
}

struct PendingSensorRestart {
    sensor: Sensor,
    identity: Arc<SensorTokenRotation>,
    fence: attune_common::models::SensorWorkloadFence,
    cancelled: bool,
    release_pending: bool,
    deferred_failure: Option<PendingRestartFailure>,
}

#[derive(Clone)]
struct PendingRestartFailure {
    process_write_fence: Option<SensorWorkloadFence>,
    attempt: uuid::Uuid,
    stopped_at: DateTime<Utc>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    stderr_excerpt: Option<String>,
}

#[derive(Clone)]
struct PendingTargetedStop {
    sensor: Sensor,
    fence: SensorWorkloadFence,
    persist_pending: bool,
    release_pending: bool,
}

struct PendingSensorTeardown {
    pack_ref: Option<String>,
    group: Arc<SensorProcessGroup>,
    instance: Option<SensorInstance>,
}

enum SensorExitDisposition {
    Finished,
    RetryStoppedState,
    Restart(PendingRestartFailure),
}

#[derive(Clone, Default)]
pub(crate) struct StoppedSensorCleanup {
    pub(crate) tasks: TaskTracker,
    pub(crate) failed: Arc<AtomicBool>,
    quarantined_setup: Arc<std::sync::Mutex<Option<QuarantinedRuntimeSetup>>>,
}

pub(crate) struct LegacyPreparation(pub(crate) StoppedSensorCleanup);

impl Drop for LegacyPreparation {
    fn drop(&mut self) {
        self.0.tasks.close();
    }
}

#[derive(Clone)]
struct PendingSensorPreparation {
    sensor_ref: String,
    pack_ref: Option<String>,
    fence: SensorWorkloadFence,
    cleanup: SensorPreparationCleanup,
}

type RecipeResult =
    attune_common::runtime_lifecycle::Result<attune_common::runtime_lifecycle::PreparedTarget>;

enum RecipePreparationState {
    Running,
    Finished(
        attune_common::runtime_lifecycle::Result<
            Box<attune_common::runtime_lifecycle::PreparedTarget>,
        >,
    ),
    Confirmed,
}

#[derive(Clone)]
pub(crate) enum SensorPreparationCleanup {
    Legacy(StoppedSensorCleanup),
    Recipe(RecipePreparationCleanup),
}

#[derive(Clone)]
pub(crate) struct RecipePreparationCleanup {
    tasks: TaskTracker,
    state: Arc<std::sync::Mutex<RecipePreparationState>>,
}

pub(crate) struct RecipePreparationOwner {
    cleanup: RecipePreparationCleanup,
    runtime_cleanup: StoppedSensorCleanup,
    cancel: CancellationToken,
}

impl RecipePreparationOwner {
    pub(crate) fn new(cancel: CancellationToken, runtime_cleanup: StoppedSensorCleanup) -> Self {
        Self {
            cleanup: RecipePreparationCleanup {
                tasks: TaskTracker::new(),
                state: Arc::new(std::sync::Mutex::new(RecipePreparationState::Running)),
            },
            runtime_cleanup,
            cancel,
        }
    }

    pub(crate) fn cleanup(&self) -> SensorPreparationCleanup {
        SensorPreparationCleanup::Recipe(self.cleanup.clone())
    }

    pub(crate) fn has_confirmed_result(&self) -> bool {
        matches!(
            *self.cleanup.state.lock().unwrap(),
            RecipePreparationState::Confirmed
        )
    }

    pub(crate) async fn run<F, Fut>(&self, prepare: F) -> RecipeResult
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = RecipeResult> + Send + 'static,
    {
        use attune_common::runtime_lifecycle::Error;

        let cancel = self.cancel.clone();
        let state = self.cleanup.state.clone();
        let runtime_cleanup = self.runtime_cleanup.clone();
        self.cleanup
            .tasks
            .spawn(async move {
                let result = match prepare(cancel).await {
                    Err(Error::CancelledGeneration { generation }) => {
                        runtime_cleanup.clean_cancelled_generation(generation);
                        Err(Error::PreparationCancelled)
                    }
                    result => result.map(Box::new),
                };
                *state.lock().unwrap() = RecipePreparationState::Finished(result);
            })
            .await
            .map_err(|error| Error::Invalid(format!("Runtime preparation task failed: {error}")))?;
        let mut state = self.cleanup.state.lock().unwrap();
        if let RecipePreparationState::Finished(Err(Error::UnconfirmedTeardown { source, group })) =
            &*state
        {
            return Err(Error::UnconfirmedTeardown {
                source: source.clone(),
                group: *group,
            });
        }
        let RecipePreparationState::Finished(result) =
            std::mem::replace(&mut *state, RecipePreparationState::Confirmed)
        else {
            return Err(Error::Invalid(
                "Sensor runtime preparation did not finish".into(),
            ));
        };
        result.map(|target| *target)
    }
}

impl Drop for RecipePreparationOwner {
    fn drop(&mut self) {
        // The registered cleanup outlives the caller and still owns the task.
        self.cancel.cancel();
        self.cleanup.tasks.close();
    }
}

impl SensorPreparationCleanup {
    fn tasks(&self) -> &TaskTracker {
        match self {
            Self::Legacy(cleanup) => &cleanup.tasks,
            Self::Recipe(cleanup) => &cleanup.tasks,
        }
    }

    pub(crate) fn confirmed(&self, runtime_cleanup: &StoppedSensorCleanup) -> bool {
        use attune_common::runtime_lifecycle::{process_group_absent, Error};

        match self {
            Self::Legacy(cleanup) => cleanup.confirm_preparation(runtime_cleanup),
            Self::Recipe(cleanup) => {
                if !cleanup.tasks.is_closed() || !cleanup.tasks.is_empty() {
                    return false;
                }
                let mut state = cleanup.state.lock().unwrap();
                match &*state {
                    RecipePreparationState::Running => return false,
                    RecipePreparationState::Finished(Err(Error::UnconfirmedTeardown {
                        group,
                        ..
                    })) if !group.is_some_and(process_group_absent) => return false,
                    _ => {}
                }
                if let RecipePreparationState::Finished(Ok(target)) =
                    std::mem::replace(&mut *state, RecipePreparationState::Confirmed)
                {
                    runtime_cleanup.clean_runtime(PendingSensorRuntimeCleanup {
                        target: *target,
                        staged_recovery_stopped: None,
                        log_tasks_closed: None,
                    });
                }
                true
            }
        }
    }
}

#[derive(Default)]
struct ShutdownHandoffs {
    stopped: Vec<SensorInstance>,
    unstarted: Vec<(String, OwnedSensorWorkload)>,
    cleanup: Option<Arc<ShutdownDbBudget>>,
}

#[derive(Clone)]
struct PendingShutdownWork {
    sensor_ref: String,
    stopped_state: Option<Sensor>,
    release_pending: bool,
    log_tasks_closed: Option<CancellationToken>,
}

enum ShutdownOperation {
    StoppedState,
    Release,
}

#[derive(Clone, Copy)]
struct SensorShutdownDeadline {
    drain: Instant,
    end: Instant,
}

struct ShutdownAttempt<'a>(&'a AtomicBool);

impl Drop for ShutdownAttempt<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct ShutdownDbBudget {
    deadline: Instant,
    log_deadline: Instant,
    releases: Semaphore,
    writes: Semaphore,
    single_connection: bool,
    batch_writes_done: CancellationToken,
    incomplete: AtomicBool,
}

impl ShutdownDbBudget {
    fn new(deadline: Instant, log_deadline: Instant, pool_size: usize) -> Self {
        let releases = SENSOR_SHUTDOWN_DB_CONCURRENCY.min(pool_size.saturating_sub(1));
        Self {
            deadline,
            log_deadline,
            releases: Semaphore::new(releases.max(1)),
            writes: Semaphore::new(SENSOR_SHUTDOWN_DB_CONCURRENCY.min(pool_size - releases)),
            single_connection: pool_size == 1,
            batch_writes_done: CancellationToken::new(),
            incomplete: AtomicBool::new(false),
        }
    }
}

impl StoppedSensorCleanup {
    fn clean_cancelled_generation(&self, generation: PathBuf) {
        let failed = self.failed.clone();
        self.tasks.spawn(async move {
            for attempt in 1..=3 {
                match tokio::fs::remove_dir_all(&generation).await {
                    Ok(()) => return,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return,
                    Err(error) if attempt == 3 => {
                        failed.store(true, Ordering::Release);
                        warn!(%error, "Could not remove cancelled sensor runtime generation");
                    }
                    Err(_) => tokio::time::sleep(RUNTIME_ENVIRONMENT_CLEANUP_RETRY_DELAY).await,
                }
            }
        });
    }

    pub(crate) fn track_preparation(&self) -> LegacyPreparation {
        LegacyPreparation(Self {
            failed: self.failed.clone(),
            ..Default::default()
        })
    }

    pub(crate) async fn probe_runtime_command(
        &self,
        command: Command,
        duration: Duration,
    ) -> attune_common::Result<Option<Output>> {
        let Ok(tree) = SetupProcessTree::spawn(command) else {
            return Ok(None);
        };
        *self.quarantined_setup.lock().unwrap() = Some(QuarantinedRuntimeSetup {
            observer: Some(tree.exit_observer()),
            candidate: None,
        });
        let cancellation = CancellationToken::new();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let cleanup = self.clone();
        self.tasks
            .spawn(async move {
                let collect = tree.collect(&cancellation);
                tokio::pin!(collect);
                let (output, exit) = tokio::select! {
                    biased;
                    result = &mut collect => result,
                    _ = tokio::time::sleep(duration) => {
                        cancellation.cancel();
                        let (_, exit) = collect.await;
                        (Err(io::Error::new(io::ErrorKind::TimedOut, "Runtime probe timed out")), exit)
                    }
                };
                if !exit.shutdown_confirmed() {
                    return Err(attune_common::Error::internal(
                        "Sensor interpreter probe teardown remains unconfirmed",
                    ));
                }
                cleanup.quarantined_setup.lock().unwrap().take();
                Ok(output.ok())
            })
            .await
            .map_err(|_| attune_common::Error::internal("Could not join sensor interpreter probe"))?
    }

    pub(crate) fn confirm_preparation(&self, runtime_cleanup: &Self) -> bool {
        if !self.tasks.is_closed() || !self.tasks.is_empty() {
            return false;
        }
        let mut pending = self.quarantined_setup.lock().unwrap();
        if let Some(candidate) = pending.as_ref() {
            if !candidate
                .observer
                .as_ref()
                .is_some_and(SetupExitObserver::is_stopped)
            {
                return false;
            }
            if let Some((runtime_root, path)) = pending.take().and_then(|setup| setup.candidate) {
                runtime_cleanup.tasks.spawn(remove_runtime_candidate(
                    runtime_root,
                    path,
                    runtime_cleanup.failed.clone(),
                ));
            }
        }
        true
    }

    fn clean_runtime(&self, pending: PendingSensorRuntimeCleanup) {
        let failed = self.failed.clone();
        self.tasks.spawn(async move {
            if let Some(closed) = pending.log_tasks_closed {
                closed.cancelled().await;
            }
            if let Some(stopped) = pending.staged_recovery_stopped {
                stopped.cancelled().await;
            }
            if let Err(error) = pending.target.cleanup().await {
                failed.store(true, Ordering::Release);
                error!(%error, "Failed to clean owned sensor runtime generation");
            }
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PackRevision {
    release_id: Id,
    digest: String,
    path: std::path::PathBuf,
}

impl SensorManager {
    /// Create a new sensor manager
    pub fn new(db: PgPool, config: SensorManagerConfig) -> Self {
        let worker_instance = config
            .worker_token_provider
            .as_ref()
            .map(|provider| provider.instance_id())
            .unwrap_or_else(uuid::Uuid::new_v4);
        // Create API client for token provisioning via authenticated internal endpoint.
        let api_client = ApiClient::new(config.api_url.clone(), None, config.worker_token_provider)
            .with_insecure_artifact_http_origin(config.insecure_artifact_http_origin);

        Self {
            inner: Arc::new(SensorManagerInner {
                encryption_key: config.encryption_key,
                child_environment: config.child_environment,
                db,
                sensors: Arc::new(RwLock::new(HashMap::new())),
                shutdown_processes: std::sync::Mutex::default(),
                pending_restarts: Mutex::new(HashMap::new()),
                pending_targeted_stops: Mutex::new(HashMap::new()),
                running: Arc::new(RwLock::new(false)),
                shutdown: Mutex::new(CancellationToken::new()),
                shutdown_deadline: tokio::sync::watch::Sender::new(None),
                shutdown_attempt_finished: AtomicBool::new(false),
                shutdown_handoffs: Mutex::new(ShutdownHandoffs::default()),
                pending_shutdown_work: std::sync::Mutex::default(),
                stopped_sensor_cleanup: StoppedSensorCleanup::default(),
                pending_preparations: std::sync::Mutex::default(),
                stopping_sensors: std::sync::Mutex::new(HashMap::new()),
                unconfirmed_teardown: Mutex::new(HashMap::new()),
                manager_lifecycle: Mutex::new(()),
                lifecycle_gate: RwLock::new(()),
                lifecycle_locks: Mutex::new(HashMap::new()),
                reconciliation_notify: Notify::new(),
                reconciliation_task: Mutex::new(None),
                packs_base_dir: config.packs_base_dir,
                runtime_envs_dir: config.runtime_envs_dir,
                pack_transport: config.pack_transport,
                local_pack_revisions: RwLock::new(HashMap::new()),
                staged_file_cursors: Mutex::new(HashMap::new()),
                staged_file_recovery_slots: tokio::sync::Semaphore::new(
                    SENSOR_FILE_RECOVERY_CONCURRENCY - 1,
                ),
                staged_file_drain_slot: tokio::sync::Semaphore::new(1),
                pack_sync_locks: Mutex::new(HashMap::new()),
                artifact_transport: config.artifact_transport,
                sensor_log_config: config.sensor_log_config,
                mirror_runtime_stdout_to_stdio: config.mirror_runtime_stdout_to_stdio,
                mirror_runtime_stderr_to_stdio: config.mirror_runtime_stderr_to_stdio,
                worker_name: config.worker_name,
                api_client,
                api_url: config.api_url,
                notifier_ws_url: config.notifier_ws_url,
                allow_insecure_notifier_ws: config.allow_insecure_notifier_ws,
                mq_url: config.mq_url,
                log_level: config.log_level,
                log_format: config.log_format,
                worker_id: AtomicI64::new(0),
                worker_instance,
            }),
        }
    }

    /// Record the worker ID assigned to this sensor service after
    /// registration. Required for `runtime_version_constraint` resolution
    /// (we read this worker's `capabilities.runtime_versions` to filter
    /// candidate runtime versions to those locally available).
    pub fn set_worker_id(&self, worker_id: Id) {
        self.inner.worker_id.store(worker_id, Ordering::SeqCst);
        self.inner.api_client.set_worker_id(worker_id);
        info!("Sensor manager bound to worker {}", worker_id);
    }

    /// Wake this replica's PostgreSQL-authoritative reconciliation loop.
    pub fn prompt_lifecycle_reconciliation(&self) {
        self.inner.reconciliation_notify.notify_one();
    }

    /// Start the sensor manager
    pub async fn start(&self) -> Result<()> {
        self.start_with_shutdown(CancellationToken::new()).await
    }

    pub(crate) async fn start_with_shutdown(&self, shutdown: CancellationToken) -> Result<()> {
        info!("Starting sensor manager");

        {
            let _manager = self.inner.manager_lifecycle.lock().await;
            if shutdown.is_cancelled() || *self.inner.running.read().await {
                return Ok(());
            }
            // Quiesce prior producers before reusing the shared cleanup result.
            let _lifecycle = self.inner.lifecycle_gate.write().await;
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let cleanup = &self.inner.stopped_sensor_cleanup;
            if !cleanup.tasks.is_empty() {
                return Err(anyhow!("Previous sensor manager cleanup is still running"));
            }
            cleanup.failed.store(false, Ordering::Release);
            cleanup.tasks.reopen();
            let mut shutdown_token = self.inner.shutdown.lock().await;
            {
                let mut processes = self.inner.shutdown_processes.lock().unwrap();
                processes.lifecycle = Arc::new(());
                processes.force_requested = false;
                *shutdown_token = shutdown.clone();
                self.inner.shutdown_deadline.send_replace(None);
                self.inner
                    .shutdown_attempt_finished
                    .store(false, Ordering::Release);
            }
            drop(shutdown_token);
            self.inner.shutdown_handoffs.lock().await.cleanup = None;
            *self.inner.running.write().await = true;
        }

        // Load and start enabled sensors with rule or transport demand.
        let sensors = match self.load_enabled_sensors(&shutdown).await {
            Ok(Some(sensors)) => sensors,
            Ok(None) => return Ok(()),
            Err(error) => {
                let _manager = self.inner.manager_lifecycle.lock().await;
                if !shutdown.is_cancelled() {
                    shutdown.cancel();
                    *self.inner.running.write().await = false;
                }
                return Err(error);
            }
        };
        info!("Loaded {} enabled sensor(s)", sensors.len());

        for sensor in sensors {
            let Some(demand) = shutdown
                .run_until_cancelled(self.sensor_should_run(&sensor))
                .await
            else {
                return Ok(());
            };
            match demand {
                Ok(true) => {
                    info!(
                        "Starting sensor {} - has active rule or transport demand",
                        sensor.r#ref
                    );
                    if let Err(e) = self
                        .start_sensor_in_lifecycle(sensor, true, &shutdown)
                        .await
                    {
                        error!("Failed to start sensor: {}", e);
                    }
                }
                Ok(false) => {
                    info!(
                        "Skipping sensor {} - no rule or transport demand",
                        sensor.r#ref
                    );
                }
                Err(e) => {
                    error!("Failed to check demand for sensor {}: {}", sensor.r#ref, e);
                }
            }
        }

        let Some(_manager) = shutdown
            .run_until_cancelled(self.inner.manager_lifecycle.lock())
            .await
        else {
            return Ok(());
        };
        if shutdown.is_cancelled() || !*self.inner.running.read().await {
            return Ok(());
        }

        // Start monitoring loop
        let manager = self.clone();
        let monitor_shutdown = shutdown.clone();
        tokio::spawn(async move {
            manager.monitoring_loop(monitor_shutdown).await;
        });

        // Rule lifecycle messages are the fast path; this reconciliation loop
        // covers missed messages or deployments where the API publisher is down.
        let manager = self.clone();
        *self.inner.reconciliation_task.lock().await = Some(tokio::spawn(async move {
            manager.lifecycle_reconciliation_loop(shutdown).await;
        }));

        info!("Sensor manager started");

        Ok(())
    }

    pub(crate) fn begin_shutdown(&self, end: Instant) {
        let reserve =
            (end.saturating_duration_since(Instant::now()) / 5).min(Duration::from_secs(5));
        self.inner.shutdown_deadline.send_if_modified(|active| {
            let retrying = self
                .inner
                .shutdown_attempt_finished
                .swap(false, Ordering::AcqRel);
            if !retrying && active.is_some_and(|active| active.end <= end) {
                return false;
            }
            let mut drain = end - reserve;
            if !retrying {
                if let Some(previous) = active {
                    drain = drain.min(previous.drain);
                }
            }
            *active = Some(SensorShutdownDeadline { drain, end });
            true
        });
    }

    /// Stop the sensor manager
    pub async fn stop(&self, deadline: Instant) -> Result<()> {
        let lifecycle = {
            let owned = self.inner.shutdown_processes.lock().unwrap();
            self.begin_shutdown(deadline);
            owned.lifecycle.clone()
        };
        let result = self.stop_within_deadline(deadline, &lifecycle).await;
        if result.is_err() {
            self.force_shutdown_lifecycle(&lifecycle);
        }
        result
    }

    fn force_shutdown_lifecycle(&self, lifecycle: &Arc<()>) {
        let groups = {
            let mut owned = self.inner.shutdown_processes.lock().unwrap();
            if !Arc::ptr_eq(&owned.lifecycle, lifecycle) {
                return;
            }
            if let Ok(shutdown) = self.inner.shutdown.try_lock() {
                shutdown.cancel();
            }
            owned.force_requested = true;
            owned
                .groups
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect::<Vec<_>>()
        };
        for group in groups {
            group.force_owned_group();
        }
    }

    fn track_shutdown_process(&self, group: &Arc<SensorProcessGroup>) {
        let force = {
            let mut owned = self.inner.shutdown_processes.lock().unwrap();
            owned.groups.retain(|group| group.strong_count() != 0);
            owned.groups.push(Arc::downgrade(group));
            owned.force_requested
        };
        if force {
            group.force_owned_group();
        }
    }

    async fn stop_within_deadline(&self, deadline: Instant, lifecycle: &Arc<()>) -> Result<()> {
        let _manager = self
            .wait_for_shutdown_until(
                deadline,
                |shutdown| shutdown.end,
                self.inner.manager_lifecycle.lock(),
            )
            .await
            .context("Sensor manager lifecycle transition timed out")?;
        if !Arc::ptr_eq(
            &self.inner.shutdown_processes.lock().unwrap().lifecycle,
            lifecycle,
        ) {
            return Err(anyhow!("Sensor manager lifecycle changed before shutdown"));
        }
        self.begin_shutdown(deadline);
        let _attempt = ShutdownAttempt(&self.inner.shutdown_attempt_finished);
        let SensorShutdownDeadline {
            drain: drain_deadline,
            end: deadline,
        } = (*self.inner.shutdown_deadline.borrow()).expect("shutdown deadline published");
        info!("Stopping sensor manager");

        // Cancel per-sensor drains that might be holding the lifecycle gate.
        self.inner.shutdown.lock().await.cancel();
        *self
            .wait_for_shutdown_until(
                deadline,
                |shutdown| shutdown.end,
                self.inner.running.write(),
            )
            .await
            .context("Sensor launch gate did not close before shutdown")? = false;

        // Registration and spawn both hold the running read guard. Once it is
        // false, we can stop registered children while in-flight starts and
        // restarts finish handing over their remaining state.
        let mut instances: Vec<_> = {
            let mut sensors = self
                .wait_for_shutdown_until(
                    deadline,
                    |shutdown| shutdown.end,
                    self.inner.sensors.write(),
                )
                .await
                .context("Could not collect sensor processes before shutdown")?;
            let mut stopping = self.inner.stopping_sensors.lock().unwrap();
            stopping.extend(
                sensors
                    .values()
                    .map(|instance| (instance.sensor.id, instance.sensor.pack_ref.clone())),
            );
            std::mem::take(&mut *sensors).into_values().collect()
        };
        for instance in &instances {
            instance.cancel_token_rotation();
        }
        let reap_and_drain = async {
            let stopped = futures::future::join_all(instances.iter_mut().map(|instance| async {
                let grace = async {
                    self.wait_for_shutdown_bound(
                        SENSOR_PROCESS_TERM_GRACE,
                        |shutdown| shutdown.drain - SENSOR_PROCESS_REAP_RESERVE,
                        std::future::pending::<()>(),
                    )
                    .await;
                };
                let error = match self
                    .wait_for_shutdown_until(
                        drain_deadline,
                        |shutdown| shutdown.drain,
                        instance.stop_with_grace(
                            &self.inner.stopped_sensor_cleanup,
                            drain_deadline,
                            grace,
                        ),
                    )
                    .await
                {
                    Some(Ok(())) => {
                        self.clear_confirmed_teardown(instance.sensor.id, &instance.process_group)
                            .await;
                        return None;
                    }
                    Some(Err(error)) => error,
                    None => {
                        instance
                            .process_group
                            .force_stop(instance.child_process.as_mut());
                        anyhow!("Sensor stop reached its shutdown cutoff")
                    }
                };
                Some(error)
            }))
            .await;
            let mut confirmed = Vec::with_capacity(instances.len());
            for (instance, error) in instances.into_iter().zip(stopped) {
                let sensor_id = instance.sensor.id;
                if let Some(error) = error {
                    self.retain_failed_stop(instance, &error).await;
                } else {
                    confirmed.push(instance);
                }
                self.inner
                    .stopping_sensors
                    .lock()
                    .unwrap()
                    .remove(&sensor_id);
            }

            // The closed launch gate and the removed, confirmed instances
            // give this batch exclusive ownership while lifecycle work exits.
            let ready_deadlines = self
                .drain_shutdown_pending_files(&confirmed, drain_deadline)
                .await;
            (confirmed, ready_deadlines)
        };
        let (shutdown_guard, (mut instances, mut ready_deadlines)) = tokio::join!(
            self.wait_for_shutdown_until(
                drain_deadline,
                |shutdown| shutdown.drain,
                self.inner.lifecycle_gate.write()
            ),
            reap_and_drain,
        );
        let mut incomplete = shutdown_guard.is_none();
        if incomplete {
            warn!("Sensor lifecycle work reached its shutdown cutoff");
        }
        let already_drained = instances.len();
        instances.extend(self.confirm_shutdown_teardowns(deadline).await);
        for pending in
            std::mem::take(&mut *self.inner.pending_targeted_stops.lock().await).into_values()
        {
            self.remember_shutdown_work(
                pending.fence,
                pending.sensor.r#ref.clone(),
                pending.persist_pending.then_some(pending.sensor),
                pending.release_pending,
                None,
            );
        }
        for pending in std::mem::take(&mut *self.inner.pending_restarts.lock().await).into_values()
        {
            self.remember_shutdown_work(
                pending.fence,
                pending.sensor.r#ref.clone(),
                Some(pending.sensor),
                pending.release_pending,
                None,
            );
        }
        let budget = Arc::new(ShutdownDbBudget::new(
            deadline,
            drain_deadline,
            self.inner.db.options().get_max_connections().max(1) as usize,
        ));
        let unstarted = {
            let mut handoffs = self.inner.shutdown_handoffs.lock().await;
            handoffs.cleanup = Some(budget.clone());
            instances.append(&mut handoffs.stopped);
            std::mem::take(&mut handoffs.unstarted)
        };
        for (sensor_ref, workload) in unstarted {
            self.remember_shutdown_work(workload.fence(), sensor_ref, None, true, None);
        }

        ready_deadlines.extend(
            self.drain_shutdown_pending_files(&instances[already_drained..], drain_deadline)
                .await,
        );
        self.drain_shutdown_ready_files(&instances, &ready_deadlines, drain_deadline)
            .await;

        let cleanup = self.finish_sensor_shutdown(&instances, &budget, true);
        let finished = if shutdown_guard.is_none() {
            // Keep the pool available for late handoffs while the collected
            // batch finishes its database work.
            let (finished, _) = tokio::join!(
                cleanup,
                self.wait_for_shutdown_until(
                    deadline,
                    |shutdown| shutdown.end,
                    self.inner.lifecycle_gate.write()
                )
            );
            finished
        } else {
            cleanup.await
        };
        incomplete |= !finished;
        drop(shutdown_guard);

        if let Some(mut task) = self.inner.reconciliation_task.lock().await.take() {
            match self
                .wait_for_shutdown_until(deadline, |shutdown| shutdown.end, &mut task)
                .await
            {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    warn!(%error, "Sensor lifecycle reconciliation task failed");
                    incomplete = true;
                }
                None => {
                    task.abort();
                    let _ = task.await;
                    warn!("Sensor lifecycle reconciliation reached the shutdown deadline");
                    incomplete = true;
                }
            }
        }

        let pending_setup: Vec<_> = self
            .inner
            .pending_preparations
            .lock()
            .unwrap()
            .values()
            .map(|pending| pending.cleanup.tasks().clone())
            .collect();
        let _ = self
            .wait_for_shutdown_until(
                drain_deadline,
                |shutdown| shutdown.drain,
                futures::future::join_all(pending_setup.iter().map(TaskTracker::wait)),
            )
            .await;
        self.retry_pending_preparations(&CancellationToken::new(), Some(&budget))
            .await;

        // Local task joins and directory removal run alongside database
        // cleanup. A live log writer retains its workload through the cutoff.
        self.inner.stopped_sensor_cleanup.tasks.close();
        if self
            .wait_for_shutdown_until(
                deadline,
                |shutdown| shutdown.end,
                self.inner.stopped_sensor_cleanup.tasks.wait(),
            )
            .await
            .is_none()
        {
            warn!("Sensor restart or local cleanup reached the shutdown deadline");
            incomplete = true;
        }

        incomplete |= budget.incomplete.load(Ordering::Acquire)
            || !self.inner.unconfirmed_teardown.lock().await.is_empty()
            || !self.inner.pending_targeted_stops.lock().await.is_empty()
            || !self.inner.pending_shutdown_work.lock().unwrap().is_empty()
            || !self.inner.pending_preparations.lock().unwrap().is_empty();
        incomplete |= self
            .inner
            .stopped_sensor_cleanup
            .failed
            .load(Ordering::Acquire);
        if incomplete {
            return Err(anyhow!("Sensor shutdown did not finish all cleanup"));
        }

        info!("Sensor manager stopped");
        Ok(())
    }

    async fn finish_sensor_shutdown(
        &self,
        instances: &[SensorInstance],
        budget: &ShutdownDbBudget,
        is_batch: bool,
    ) -> bool {
        use futures::StreamExt;

        let drained = futures::future::join_all(instances.iter().map(|instance| async {
            let closed = instance
                .log_tasks_closed
                .as_ref()
                .is_none_or(CancellationToken::is_cancelled)
                || self
                    .wait_for_shutdown_until(
                        budget.log_deadline,
                        |shutdown| shutdown.drain,
                        instance.wait_for_logs(),
                    )
                    .await
                    .is_some();
            instance.workload_renewal.cancel();
            closed
        }))
        .await;
        if drained.contains(&false) {
            budget.incomplete.store(true, Ordering::Release);
        }
        let split_writes_at = (budget.single_connection && is_batch).then(Instant::now);
        for instance in instances {
            self.remember_shutdown_work(
                instance.workload.fence(),
                instance.sensor.r#ref.clone(),
                Some(instance.sensor.clone()),
                true,
                instance.log_tasks_closed.clone(),
            );
        }
        let work: Vec<_> = self
            .inner
            .pending_shutdown_work
            .lock()
            .unwrap()
            .iter()
            .filter(|(fence, _)| {
                is_batch
                    || instances
                        .iter()
                        .any(|instance| instance.workload.fence() == **fence)
            })
            .map(|(fence, work)| (*fence, work.clone()))
            .collect();
        let mut releases = Vec::with_capacity(work.len());
        let mut writes = Vec::with_capacity(work.len());
        for (fence, job) in &work {
            if job.release_pending {
                releases.push(self.release_shutdown_workload_after_logs(job, *fence, budget));
            }
            if let Some(sensor) = &job.stopped_state {
                writes.push(self.persist_shutdown_sensor(
                    sensor,
                    *fence,
                    budget,
                    budget.deadline,
                    split_writes_at,
                ));
            }
        }
        let write_states = futures::stream::iter(writes)
            .buffer_unordered(SENSOR_SHUTDOWN_DB_CONCURRENCY)
            .fold(true, |ok, finished| std::future::ready(ok && finished));
        let release_workloads = async {
            // Waiting for an individual writer takes no database slot and
            // cannot keep another sensor from entering its release.
            futures::future::join_all(releases)
                .await
                .into_iter()
                .all(|finished| finished)
        };
        let (persisted, released) = if budget.single_connection {
            // With only one connection, let the initial batch write its
            // stopped states before any release can occupy that connection.
            let persisted = write_states.await;
            if is_batch {
                budget.batch_writes_done.cancel();
            }
            (persisted, release_workloads.await)
        } else {
            tokio::join!(write_states, release_workloads)
        };
        if !persisted || !released {
            budget.incomplete.store(true, Ordering::Release);
        }
        persisted && released && !drained.contains(&false)
    }

    fn remember_shutdown_work(
        &self,
        fence: SensorWorkloadFence,
        sensor_ref: String,
        stopped_state: Option<Sensor>,
        release_pending: bool,
        log_tasks_closed: Option<CancellationToken>,
    ) {
        self.inner
            .pending_shutdown_work
            .lock()
            .unwrap()
            .entry(fence)
            .or_insert(PendingShutdownWork {
                sensor_ref,
                stopped_state,
                release_pending,
                log_tasks_closed,
            });
    }

    fn acknowledge_shutdown_work(&self, fence: SensorWorkloadFence, operation: ShutdownOperation) {
        let mut pending = self.inner.pending_shutdown_work.lock().unwrap();
        if let Some(job) = pending.get_mut(&fence) {
            match operation {
                ShutdownOperation::StoppedState => job.stopped_state = None,
                ShutdownOperation::Release => job.release_pending = false,
            }
            if job.stopped_state.is_none() && !job.release_pending {
                pending.remove(&fence);
            }
        }
    }

    async fn release_shutdown_workload_after_logs(
        &self,
        job: &PendingShutdownWork,
        fence: SensorWorkloadFence,
        budget: &ShutdownDbBudget,
    ) -> bool {
        if let Some(closed) = &job.log_tasks_closed {
            if !closed.is_cancelled()
                && self
                    .wait_for_shutdown_until(
                        budget.deadline,
                        |shutdown| shutdown.end,
                        closed.cancelled(),
                    )
                    .await
                    .is_none()
            {
                return false;
            }
        }
        self.release_shutdown_workload(&job.sensor_ref, fence, budget)
            .await
    }

    async fn release_shutdown_workload(
        &self,
        sensor_ref: &str,
        fence: attune_common::models::SensorWorkloadFence,
        budget: &ShutdownDbBudget,
    ) -> bool {
        let released = self
            .wait_for_shutdown_until(budget.deadline, |shutdown| shutdown.end, async {
                if budget.single_connection {
                    budget.batch_writes_done.cancelled().await;
                    return self
                        .retry_single_connection_release(sensor_ref, fence, budget)
                        .await;
                }
                let _slot = budget
                    .releases
                    .acquire()
                    .await
                    .expect("shutdown release slots");
                self.release_sensor_workload_by(sensor_ref, fence, budget.deadline)
                    .await
            })
            .await
            .unwrap_or(false);
        if released {
            self.acknowledge_shutdown_work(fence, ShutdownOperation::Release);
        } else {
            budget.incomplete.store(true, Ordering::Release);
        }
        released
    }

    async fn retry_single_connection_release(
        &self,
        sensor_ref: &str,
        fence: attune_common::models::SensorWorkloadFence,
        budget: &ShutdownDbBudget,
    ) -> bool {
        loop {
            let result = {
                let _slot = budget
                    .releases
                    .acquire()
                    .await
                    .expect("shutdown release slots");
                let timeout = (budget.deadline.saturating_duration_since(Instant::now()) / 2)
                    .min(SENSOR_SINGLE_CONNECTION_RELEASE_LOCK_TIMEOUT);
                SensorWorkloadRepository::release_with_lock_timeout(&self.inner.db, fence, timeout)
                    .await
            };
            match result {
                Ok(_) => return true,
                Err(error) if is_postgres_lock_timeout(&error) => {
                    // The transaction and release permit are both returned.
                    // Yield before rejoining the queue for the sole connection.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => {
                    warn!(sensor_ref, workload = fence.workload_id, %error, "Failed to release sensor workload");
                    return false;
                }
            }
        }
    }

    async fn release_sensor_workload_by(
        &self,
        sensor_ref: &str,
        fence: attune_common::models::SensorWorkloadFence,
        deadline: Instant,
    ) -> bool {
        if Instant::now() < deadline {
            let release = SensorWorkloadRepository::release(&self.inner.db, fence);
            match timeout_at(deadline, release).await {
                Ok(Ok(_)) => return true,
                Ok(Err(error)) => {
                    warn!(sensor_ref, workload = fence.workload_id, %error, "Failed to release sensor workload");
                    return false;
                }
                Err(_) => {}
            }
        }
        warn!(
            sensor_ref,
            workload = fence.workload_id,
            "Sensor workload release reached its deadline"
        );
        false
    }

    async fn persist_shutdown_sensor(
        &self,
        sensor: &Sensor,
        fence: attune_common::models::SensorWorkloadFence,
        budget: &ShutdownDbBudget,
        deadline: Instant,
        split_writes_at: Option<Instant>,
    ) -> bool {
        let write_cutoff = |deadline: Instant| {
            split_writes_at.map_or(deadline, |start| {
                start + deadline.saturating_duration_since(start) / 2
            })
        };
        let deadline = write_cutoff(deadline);
        if Instant::now() < deadline {
            if let Some(result) = self
                .wait_for_shutdown_until(deadline, |shutdown| write_cutoff(shutdown.end), async {
                    loop {
                        let result = {
                            let _slot =
                                budget.writes.acquire().await.expect("shutdown write slots");
                            let lock_timeout = budget.single_connection.then(|| {
                                (deadline.saturating_duration_since(Instant::now()) / 2)
                                    .min(Duration::from_millis(500))
                            });
                            self.persist_sensor_process_stopped(sensor, fence, lock_timeout)
                                .await
                        };
                        if !result.as_ref().err().is_some_and(is_postgres_lock_timeout) {
                            break result;
                        }
                        // Return the permit and connection before entering the queue again.
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
            {
                match result {
                    Ok(()) => {
                        self.acknowledge_shutdown_work(fence, ShutdownOperation::StoppedState);
                        return true;
                    }
                    Err(error) => {
                        warn!(sensor_ref = %sensor.r#ref, %error, "Failed to persist stopped sensor state during shutdown");
                        return false;
                    }
                }
            }
        }
        warn!(
            sensor_ref = %sensor.r#ref,
            "Stopped sensor state write reached the shutdown deadline"
        );
        false
    }

    /// Load all enabled sensors from the database.
    async fn load_enabled_sensors(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<Option<Vec<Sensor>>> {
        self.reconciliation_query(shutdown, None, async |connection| {
            let mut sensors = SensorRepository::list(connection).await?;
            sensors.retain(|sensor| sensor.enabled && sensor.retired_at.is_none());
            Ok(sensors)
        })
        .await
    }

    async fn reconciliation_query<T>(
        &self,
        shutdown: &CancellationToken,
        deadline: Option<Instant>,
        query: impl AsyncFnOnce(&mut sqlx::PgConnection) -> attune_common::Result<T>,
    ) -> Result<Option<T>> {
        let interrupted = async {
            match deadline {
                Some(deadline) => timeout_at(deadline, shutdown.cancelled())
                    .await
                    .context("Sensor reconciliation query timed out"),
                None => {
                    shutdown.cancelled().await;
                    Ok(())
                }
            }
        };
        tokio::pin!(interrupted);
        let mut connection = tokio::select! {
            biased;
            cancelled = &mut interrupted => return cancelled.map(|()| None),
            connection = attune_common::db::SessionLease::acquire(&self.inner.db) => connection?,
        };
        tokio::select! {
            biased;
            cancelled = &mut interrupted => {
                connection.discard();
                cancelled.map(|()| None)
            }
            result = query(&mut connection) => {
                connection.release_clean();
                Ok(Some(result?))
            }
        }
    }

    pub(crate) async fn ensure_runtime_environment(
        child_environment: &ChildProcessEnvironment,
        exec_config: &RuntimeExecutionConfig,
        pack_dir: &std::path::Path,
        runtime_root: &std::path::Path,
        cache_key: &RuntimeCacheKey,
        pack_ref: &str,
        cleanup: &StoppedSensorCleanup,
    ) -> Result<()> {
        if exec_config
            .environment
            .as_ref()
            .is_none_or(|environment| environment.env_type == "none")
        {
            return Ok(());
        }
        let env_dir = cache_key.path(runtime_root);
        attune_common::runtime_paths::validate_environment_path(runtime_root, &env_dir)?;
        if cache_key.is_ready(&env_dir) {
            return Ok(());
        }
        if env_dir.exists() {
            return Err(anyhow!(
                "Runtime cache destination {} exists without a valid ready marker",
                env_dir.display()
            ));
        }
        let parent = env_dir
            .parent()
            .ok_or_else(|| anyhow!("Runtime cache destination has no parent"))?;
        tokio::fs::create_dir_all(parent).await?;
        let temporary_owner = tempfile::Builder::new()
            .prefix(".sensor-runtime-")
            .tempdir_in(parent)?;
        let temporary = temporary_owner.path().join("candidate");
        let mut temporary_owner = RuntimeCandidate {
            directory: Some(temporary_owner),
            runtime_root: runtime_root.to_path_buf(),
            cleanup: cleanup.clone(),
            setup_process: None,
        };
        let result = async {
            Self::ensure_runtime_environment_in_place(
                exec_config,
                pack_dir,
                &temporary,
                child_environment,
                &mut temporary_owner.setup_process,
            )
            .await?;
            attune_common::runtime_paths::validate_environment_path(runtime_root, &temporary)?;
            attune_common::runtime_paths::validate_environment_path(runtime_root, &env_dir)?;
            if let Some(interpreter_template) = exec_config
                .environment
                .as_ref()
                .and_then(|environment| environment.interpreter_path.as_ref())
            {
                let mut vars = HashMap::new();
                vars.insert("env_dir", temporary.to_string_lossy().into_owned());
                vars.insert("pack_dir", pack_dir.to_string_lossy().into_owned());
                let interpreter =
                    RuntimeExecutionConfig::resolve_template(interpreter_template, &vars);
                if !std::path::Path::new(&interpreter).exists() {
                    return Err(anyhow!(
                        "Runtime environment validation failed: interpreter '{}' is missing",
                        interpreter
                    ));
                }
            }
            RuntimeCacheKey::write_candidate_owner(&temporary, pack_ref)?;
            cache_key.write_ready_marker(&temporary)?;
            cache_key.publish(&temporary, &env_dir)?;
            Ok(())
        }
        .await;
        if let Some(cleanup) = temporary_owner.cleanup() {
            let _ = cleanup.await;
        }
        result
    }

    async fn ensure_runtime_environment_in_place(
        exec_config: &RuntimeExecutionConfig,
        pack_dir: &std::path::Path,
        env_dir: &std::path::Path,
        child_environment: &ChildProcessEnvironment,
        setup_process: &mut Option<RuntimeSetupProcess>,
    ) -> Result<()> {
        let env_cfg = match &exec_config.environment {
            Some(cfg) if cfg.env_type != "none" => cfg,
            _ => return Ok(()),
        };

        let manifest_path = exec_config.dependency_manifest_path(pack_dir)?;
        let vars = exec_config.build_template_vars_with_env(pack_dir, Some(env_dir));

        if !env_dir.exists() {
            if env_cfg.create_command.is_empty() {
                return Err(anyhow!(
                    "Runtime environment '{}' requires create_command but none is configured",
                    env_cfg.env_type
                ));
            }

            if let Some(parent) = env_dir.parent() {
                attune_common::utils::create_shared_dir_all(parent)
                    .await
                    .map_err(|e| {
                        anyhow!(
                            "Failed to create runtime environment parent directory {}: {}",
                            parent.display(),
                            e
                        )
                    })?;
            }

            let resolved_cmd =
                RuntimeExecutionConfig::resolve_command(&env_cfg.create_command, &vars);
            let (program, args) = resolved_cmd
                .split_first()
                .ok_or_else(|| anyhow!("Empty create_command for runtime environment"))?;

            info!(
                env_dir = %env_dir.display(),
                environment_type = %env_cfg.env_type,
                command_arg_count = args.len(),
                "Creating sensor runtime environment"
            );

            let output = RuntimeSetupProcess::output(
                &mut build_sensor_setup_command(
                    program,
                    args,
                    pack_dir,
                    env_dir,
                    exec_config,
                    child_environment,
                )?,
                setup_process,
            )
            .await
            .map_err(|e| anyhow!("Failed to run runtime environment create command: {e}"))?;

            if !output.status.success() {
                return Err(runtime_setup_failure(
                    "environment creation",
                    output.status.code().unwrap_or(-1),
                    &output.stderr,
                ));
            }
        }

        // Environment creation makes its interpreter available for dependency templates.
        let vars = exec_config.build_template_vars_with_env(pack_dir, Some(env_dir));

        let dep_cfg = match &exec_config.dependencies {
            Some(cfg) => cfg,
            None => return Ok(()),
        };

        if manifest_path.is_none() || dep_cfg.install_command.is_empty() {
            return Ok(());
        }

        let install_marker = env_dir.join(".attune_sensor_deps_installed");
        if attune_common::runtime_cache::read_runtime_marker(&install_marker)
            .is_ok_and(|marker| marker == "ok")
        {
            return Ok(());
        }

        let resolved_cmd = RuntimeExecutionConfig::resolve_command(&dep_cfg.install_command, &vars);
        let (program, args) = resolved_cmd
            .split_first()
            .ok_or_else(|| anyhow!("Empty install_command for runtime dependencies"))?;

        info!(
            pack_dir = %pack_dir.display(),
            command_arg_count = args.len(),
            "Installing sensor runtime dependencies"
        );

        let output = RuntimeSetupProcess::output(
            &mut build_sensor_setup_command(
                program,
                args,
                pack_dir,
                env_dir,
                exec_config,
                child_environment,
            )?,
            setup_process,
        )
        .await
        .map_err(|e| anyhow!("Failed to run runtime dependency install command: {e}"))?;

        if !output.status.success() {
            return Err(runtime_setup_failure(
                "dependency installation",
                output.status.code().unwrap_or(-1),
                &output.stderr,
            ));
        }

        attune_common::runtime_cache::write_runtime_marker(&install_marker, "ok").map_err(|e| {
            anyhow!(
                "Failed to write dependency install marker {}: {}",
                install_marker.display(),
                e
            )
        })?;

        Ok(())
    }

    /// Start a sensor instance
    async fn start_sensor(&self, sensor: Sensor, reset_failure_count: bool) -> Result<()> {
        let shutdown = self.inner.shutdown.lock().await.clone();
        self.start_sensor_in_lifecycle(sensor, reset_failure_count, &shutdown)
            .await
    }

    async fn start_sensor_in_lifecycle(
        &self,
        sensor: Sensor,
        reset_failure_count: bool,
        shutdown: &CancellationToken,
    ) -> Result<()> {
        let _lifecycle_guard = self.inner.lifecycle_gate.read().await;
        if shutdown.is_cancelled() {
            return Ok(());
        }
        let sensor_lock = self.sensor_lifecycle_lock(sensor.id).await;
        let _sensor_guard = sensor_lock.lock().await;
        self.start_sensor_locked(sensor, reset_failure_count).await
    }

    async fn start_sensor_locked(&self, sensor: Sensor, reset_failure_count: bool) -> Result<()> {
        // The monitor owns a reaped child's disposition until it records the
        // exit or hands it to teardown reconciliation.
        if self
            .inner
            .sensors
            .read()
            .await
            .get(&sensor.id)
            .is_some_and(|instance| instance.pending_exit.is_some())
        {
            return Ok(());
        }
        if self
            .inner
            .pending_restarts
            .lock()
            .await
            .contains_key(&sensor.id)
        {
            return Ok(());
        }
        self.prepare_sensor_start(sensor, reset_failure_count, &mut None)
            .await
    }

    async fn prepare_sensor_start(
        &self,
        sensor: Sensor,
        reset_failure_count: bool,
        process_write_fence: &mut Option<SensorWorkloadFence>,
    ) -> Result<()> {
        info!("Starting sensor {} ({})", sensor.r#ref, sensor.id);

        let shutdown = self.inner.shutdown.lock().await.clone();
        if !*self.inner.running.read().await {
            debug!(
                "Skipping sensor {} start because the manager is stopping",
                sensor.r#ref
            );
            return Ok(());
        }

        if self.sensor_instance_running(sensor.id).await {
            return Ok(());
        }
        if self
            .inner
            .pending_preparations
            .lock()
            .unwrap()
            .contains_key(&sensor.id)
        {
            return Ok(());
        }
        self.confirm_pending_sensor_teardown(sensor.id).await?;

        // The monitor can reap a child while this start is checking its
        // workload, so check ownership again under the map's write lock.
        let previous = {
            let mut sensors = self.inner.sensors.write().await;
            if sensors
                .get(&sensor.id)
                .is_some_and(|instance| instance.pending_exit.is_some())
            {
                return Ok(());
            }
            sensors.remove(&sensor.id)
        };
        if let Some(previous) = previous {
            self.stop_and_settle_removed_sensor(previous, None).await?;
        }
        let pack_ref = sensor
            .pack_ref
            .as_deref()
            .ok_or_else(|| anyhow!("Sensor {} has no pack_ref", sensor.r#ref))?;
        // Load all triggers this sensor can emit so token scope remains aligned
        // even when some triggers are currently disabled.
        let Some(sensor_triggers) = shutdown
            .run_until_cancelled(TriggerRepository::find_by_sensor(&self.inner.db, sensor.id))
            .await
        else {
            return Ok(());
        };
        let sensor_triggers = sensor_triggers
            .map_err(|e| anyhow!("Failed to load triggers for sensor {}: {}", sensor.r#ref, e))?;

        let token_trigger_types = collect_sensor_token_trigger_types(&sensor_triggers);
        if token_trigger_types.is_empty() {
            warn!(
                "Sensor {} has no valid trigger refs for token scope, skipping start",
                sensor.r#ref
            );
            return Ok(());
        }

        let enabled_triggers: Vec<_> = sensor_triggers
            .iter()
            .filter(|trigger| trigger.enabled)
            .cloned()
            .collect();

        if enabled_triggers.is_empty() && !sensor.has_transport_demand() {
            warn!(
                "Sensor {} has no enabled associated triggers, skipping start",
                sensor.r#ref
            );
            return Ok(());
        }

        if shutdown.is_cancelled() {
            return Ok(());
        }
        let Some((workload, lease_deadline)) =
            self.acquire_sensor_workload(sensor.id, &shutdown).await?
        else {
            debug!(sensor_ref = %sensor.r#ref, "Sensor workload was not admitted");
            return Ok(());
        };
        let startup = SensorStartup::new(shutdown, lease_deadline);
        let mut prepared_target = None;
        let mut spawned = SpawnedSensorStartup {
            manager: self,
            startup: &startup,
            instance: None,
            _tracked: self.inner.stopped_sensor_cleanup.tasks.token(),
        };
        let startup_work = async {
            use attune_common::repositories::sensor_schema::SensorSchemaRepository;
            let release_id = workload.pack_release.ok_or_else(|| {
                anyhow!(
                    "Sensor workload {} has no pinned pack release",
                    workload.workload_id
                )
            })?;
            let release_digest = workload.pack_release_digest.as_deref().ok_or_else(|| {
                anyhow!(
                    "Sensor workload {} has no pinned pack release digest",
                    workload.workload_id
                )
            })?;
            let pack_revision = self
                .ensure_required_pack_local(pack_ref, release_id, release_digest)
                .await?;
            let mut connection = self.inner.db.acquire().await?;
            let generation = SensorSchemaRepository::find_with_read_time(
                &mut *connection,
                workload.workload_id,
                workload.generation,
            )
            .await?
            .ok_or_else(|| anyhow!("Sensor generation binding is unavailable"))?;
            let config = SensorSchemaRepository::restore_config(
                &mut connection,
                generation.id,
                &generation.binding,
                generation.config,
                self.inner.encryption_key.as_deref(),
            )
            .await?;
            drop(connection);
            let mut sensor = generation.binding.executable.sensor.clone();
            sensor.config = Some(config);
            let token_trigger_types = generation.binding.triggers.keys().cloned().collect();
            let launch_revision = SensorLaunchRevision {
                definition_updated: workload.definition_updated,
                release: generation.binding.executable.release.id,
                metadata_revision: generation.binding.metadata_revision,
            };
            let sensor_ref = sensor.r#ref.clone();
            timeout(
                SENSOR_STARTUP_TIMEOUT,
                self.start_standalone_sensor(
                    &startup,
                    &mut prepared_target,
                    &mut spawned.instance,
                    process_write_fence,
                    sensor,
                    token_trigger_types,
                    reset_failure_count,
                    workload.clone(),
                    pack_revision,
                    launch_revision,
                    Some(generation.binding.executable),
                ),
            )
            .await
            .map_err(|_| anyhow!("Sensor {sensor_ref} startup timed out"))??;
            Ok(generation.read_at)
        };
        let started = tokio::select! {
            biased;
            _ = startup.lease_expired() => Err(anyhow!("Sensor startup workload lease expired")),
            result = startup.run(startup_work) => result,
            error = self.maintain_sensor_startup_lease(&startup, &workload, &sensor.r#ref, pack_ref) => Err(error),
        };
        let recovery_cutoff = match started {
            Ok(cutoff) => cutoff,
            Err(error) => {
                if let Some(instance) = spawned.instance.take() {
                    let lease_deadline = *startup.lease_deadline.borrow();
                    self.stop_and_settle_removed_sensor(instance, Some(lease_deadline))
                        .await?;
                    return Err(error);
                }
                if let Some(target) = prepared_target {
                    self.inner
                        .stopped_sensor_cleanup
                        .clean_runtime(PendingSensorRuntimeCleanup {
                            target,
                            staged_recovery_stopped: None,
                            log_tasks_closed: None,
                        });
                }
                if self
                    .inner
                    .pending_preparations
                    .lock()
                    .unwrap()
                    .contains_key(&sensor.id)
                {
                    // Cancellation may have dropped an installer future. Its
                    // exact fence stays with the pending preparation.
                    self.inner.reconciliation_notify.notify_one();
                    return Err(error);
                }
                if startup
                    .shutdown
                    .run_until_cancelled(self.release_sensor_workload_by(
                        &sensor.r#ref,
                        workload.fence(),
                        Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT,
                    ))
                    .await
                    .is_none()
                {
                    self.handoff_unstarted_sensor(sensor.r#ref, workload).await;
                    return Ok(());
                }
                return Err(error);
            }
        };

        let lease_deadline = *startup.lease_deadline.borrow();
        let registration_cutoff = startup.cutoff(lease_deadline);
        let registration = self
            .wait_for_shutdown_until(registration_cutoff, |shutdown| shutdown.drain, async {
                let running = self.inner.running.read().await;
                let sensors = self.inner.sensors.write().await;
                (running, sensors)
            })
            .await;
        // Keep the guard through the registration wait. Once it yields, the
        // instance moves directly into the running map or a tracked stop.
        let mut instance = spawned
            .instance
            .take()
            .expect("successful startup owns its spawned child");
        let (running, mut sensors) = match registration {
            Some((running, sensors))
                if *running
                    && !startup.shutdown.is_cancelled()
                    && Instant::now() < registration_cutoff =>
            {
                (running, sensors)
            }
            expired_or_stopping => {
                drop(expired_or_stopping);
                self.stop_and_settle_removed_sensor(instance, Some(lease_deadline))
                    .await?;
                debug!(
                    "Terminated sensor {} because startup authority ended before registration",
                    sensor.r#ref
                );
                return Ok(());
            }
        };

        // Store instance
        let token_expires_at = instance.token_expires_at;
        let workload = instance.workload.clone();
        let rotation = instance.token_rotation.clone();
        let renewal = instance.workload_renewal.clone();
        let manager = self.clone();
        let recovery_sensor = instance.sensor.clone();
        let recovery_workload = workload.clone();
        instance.staged_file_recovery = Some(tokio::spawn(async move {
            manager
                .recover_staged_sensor_files(&recovery_sensor, &recovery_workload, recovery_cutoff)
                .await;
        }));
        sensors.insert(sensor.id, instance);
        drop(sensors);
        drop(running);
        self.schedule_sensor_token_rotation(
            sensor.id,
            sensor.r#ref.clone(),
            token_expires_at,
            rotation.clone(),
        );
        self.schedule_sensor_workload_renewal(
            sensor.id,
            sensor.r#ref.clone(),
            workload,
            lease_deadline,
            rotation,
            renewal,
        );

        info!("Sensor {} started successfully", sensor.r#ref);

        Ok(())
    }

    /// Start a standalone sensor with token provisioning
    #[allow(clippy::too_many_arguments)] // Startup inputs preserve the fenced workload and release identity.
    async fn start_standalone_sensor(
        &self,
        startup: &SensorStartup,
        prepared_target: &mut Option<attune_common::runtime_lifecycle::PreparedTarget>,
        spawned_instance: &mut Option<SensorInstance>,
        process_write_fence: &mut Option<SensorWorkloadFence>,
        sensor: Sensor,
        token_trigger_types: Vec<String>,
        reset_failure_count: bool,
        workload: OwnedSensorWorkload,
        pack_revision: PackRevision,
        launch_revision: SensorLaunchRevision,
        executable_snapshot: Option<attune_common::models::SensorExecutableSnapshot>,
    ) -> Result<()> {
        info!("Starting standalone sensor: {}", sensor.r#ref);

        let pack_ref = sensor
            .pack_ref
            .as_ref()
            .ok_or_else(|| anyhow!("Sensor {} has no pack_ref", sensor.r#ref))?;
        let token_scope = SensorTokenScope {
            sensor_ref: sensor.r#ref.clone(),
            pack_ref: pack_ref.clone(),
            trigger_types: token_trigger_types,
            permission_set_refs: executable_snapshot
                .as_ref()
                .ok_or_else(|| anyhow!("Sensor executable snapshot is unavailable"))?
                .cache_permission_set_refs
                .clone(),
            workload_fence: workload.fence(),
        };

        // Provision sensor token via API
        info!(
            "Provisioning token for sensor {} with {} trigger scope ref(s) and {} permission set ref(s)",
            sensor.r#ref,
            token_scope.trigger_types.len(),
            token_scope.permission_set_refs.len()
        );
        let token_response = self
            .inner
            .api_client
            .create_sensor_token(&token_scope, Some(SENSOR_TOKEN_TTL_SECONDS))
            .await
            .map_err(|e| anyhow!("Failed to provision sensor token: {}", e))?;
        let token_expires_at = parse_sensor_token_expiry(&token_response.expires_at)?;
        let artifact_transport = Arc::new(self.inner.api_client.artifact_transport(
            &token_response.token,
            self.inner.artifact_transport.base_dir(),
        )?);

        info!(
            "Token provisioned for sensor {} (expires: {})",
            sensor.r#ref, token_response.expires_at
        );

        // Skip sensors with protocol-based entrypoints (e.g., internal://timer)
        // These are placeholders created by tests and have no corresponding binary.
        if sensor.entrypoint.contains("://") {
            return Err(anyhow!(
                "Sensor '{}' has protocol-based entrypoint '{}' which cannot be spawned as a process. \
                 Use the core pack's built-in sensor instead.",
                sensor.r#ref, sensor.entrypoint
            ));
        }

        let pack_dir = pack_revision.path.clone();

        // Load the runtime to determine how to execute the sensor
        let runtime = match executable_snapshot.as_ref() {
            Some(snapshot) => snapshot.runtime.clone(),
            None => RuntimeRepository::find_by_id(&self.inner.db, sensor.runtime)
                .await?
                .ok_or_else(|| {
                    anyhow!(
                        "Runtime {} not found for sensor {}",
                        sensor.runtime,
                        sensor.r#ref
                    )
                })?,
        };

        // Resolve runtime version constraint. If the sensor declares one,
        // pick the best locally-available version from the runtime_version
        // table, filtered against this sensor worker's reported runtime_versions.
        // If no compatible version is available locally, refuse to start the
        // sensor so a sensor worker that does have it can pick it up.
        let (version, version_env_suffix) = self
            .resolve_runtime_version(
                &runtime,
                &sensor,
                executable_snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.runtime_versions.as_slice()),
            )
            .await?;

        attune_common::execution_env::validate_runtime_environment(&runtime.execution_config)?;
        let selected_version = version.as_ref().map(|version| version.version.clone());
        let exec_config = version
            .as_ref()
            .map(|version| version.parsed_execution_config())
            .unwrap_or_else(|| runtime.parsed_execution_config());
        // Determine whether we need an interpreter or can execute directly.
        // Determine native vs interpreted purely from the runtime's execution_config.
        // A native runtime (e.g., core.native) has no interpreter configured —
        // its binary field is empty. Interpreted runtimes (Python, Node, etc.)
        // declare their interpreter binary explicitly in execution_config.
        let interpreter_binary = &exec_config.interpreter.binary;
        let is_native = interpreter_binary.is_empty()
            || interpreter_binary == "native"
            || interpreter_binary == "none";

        let sensor_script = if exec_config.lifecycle.is_some() {
            pack_dir.join("sensors").join(&sensor.entrypoint)
        } else {
            attune_common::runtime_detection::require_legacy_sensor_runtime(
                &runtime.r#ref,
                selected_version.as_deref(),
                &exec_config,
                is_native,
                &self.inner.child_environment,
            )?;
            resolve_sensor_script(&pack_dir, &sensor.entrypoint)?
        };
        let exec_config = match version.as_ref() {
            Some(version) => {
                let preparation = self.track_legacy_sensor_preparation(&sensor, workload.fence());
                let selected =
                    crate::sensor_worker_registration::select_sensor_version_interpreter(
                        version,
                        exec_config,
                        &self.inner.child_environment,
                        &preparation.0,
                    )
                    .await;
                self.finish_legacy_sensor_preparation(sensor.id, preparation)?;
                selected?
            }
            None => exec_config,
        };
        let rt_name = runtime.name.to_lowercase();
        let base_runtime_suffix = runtime
            .r#ref
            .rsplit('.')
            .next()
            .filter(|suffix| !suffix.is_empty())
            .unwrap_or(&rt_name)
            .to_string();
        let runtime_env_suffix = version_env_suffix.unwrap_or(base_runtime_suffix);

        *prepared_target = if let Some(recipe) = &exec_config.lifecycle {
            use attune_common::repositories::runtime_preparation::RuntimePreparationRepository;
            use attune_common::runtime_lifecycle::{
                PreparationScope, PreparationTarget, RuntimeSource,
            };
            let runtime_root = std::path::Path::new(&self.inner.runtime_envs_dir);
            let environment = &self.inner.child_environment;
            let target = if let Some(target) =
                PreparationTarget::for_sensor(&sensor, &runtime, recipe)?
            {
                let scope = PreparationScope::open(runtime_root, environment)?;
                let ready = RuntimePreparationRepository::ready_for(
                    &self.inner.db,
                    pack_revision.release_id,
                    &pack_revision.digest,
                    &target,
                )
                .await?
                .into_iter()
                .find(|ready| Some(&ready.scope) == scope.as_ref())
                .ok_or_else(|| {
                    anyhow!("No ready installed runtime generation in this sensor manager's scope")
                })?;
                self.inner
                    .pack_transport
                    .sync_prepared_runtime(pack_revision.release_id, &ready)
                    .await?;
                let recipe = recipe.clone();
                let runtime_root = runtime_root.to_owned();
                let environment = environment.clone();
                self.prepare_tracked_sensor_recipe(
                    &sensor,
                    workload.fence(),
                    move |cancel| async move {
                        recipe
                            .open_installed_with_cancellation(
                                &ready,
                                &runtime_root,
                                &environment,
                                Some(&cancel),
                            )
                            .await
                    },
                )
                .await?
            } else {
                let recipe = recipe.clone();
                let pack = pack_dir.clone();
                let script = sensor_script.clone();
                let root = runtime_root.join("lifecycle-generations");
                let environment = environment.clone();
                self.prepare_tracked_sensor_recipe(
                    &sensor,
                    workload.fence(),
                    move |cancel| async move {
                        recipe
                            .prepare_with_cancellation(
                                &pack,
                                RuntimeSource::File(&script),
                                &root,
                                &environment,
                                Some(&cancel),
                            )
                            .await
                    },
                )
                .await?
            };
            Some(target)
        } else {
            None
        };
        if let (Some(target), Some(expected)) = (prepared_target.as_ref(), &selected_version) {
            target
                .validate_selected_version(expected)
                .map_err(|error| anyhow!("Sensor toolchain selection changed: {error}"))?;
        }

        info!(
            "Sensor {} runtime details: id={}, ref='{}', name='{}', selected_version={:?}, env_suffix='{}'",
            sensor.r#ref,
            runtime.id,
            runtime.r#ref,
            runtime.name,
            selected_version,
            runtime_env_suffix,
        );

        let env_dir = if let Some(target) = prepared_target.as_ref() {
            target.generation.clone()
        } else {
            let dependency_digest = exec_config
                .dependency_manifest_checksum(&pack_dir)
                .await?
                .unwrap_or_else(|| sha256_bytes(&[]));
            let cache_key = RuntimeCacheKey::for_sensor(
                &pack_revision.digest,
                &dependency_digest,
                &rt_name,
                selected_version.as_deref().unwrap_or("default"),
                &std::env::var("ATTUNE_WORKER_IMAGE_FORMAT_VERSION")
                    .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string()),
                &exec_config,
            )?;
            let runtime_root = std::path::Path::new(&self.inner.runtime_envs_dir);
            let env_dir = cache_key.path(runtime_root);
            attune_common::runtime_paths::validate_environment_path(runtime_root, &env_dir)?;
            let preparation = self.track_legacy_sensor_preparation(&sensor, workload.fence());
            let prepared = Self::ensure_runtime_environment(
                &self.inner.child_environment,
                &exec_config,
                &pack_dir,
                runtime_root,
                &cache_key,
                pack_ref,
                &preparation.0,
            )
            .await;
            self.finish_legacy_sensor_preparation(sensor.id, preparation)?;
            if let Err(e) = prepared {
                if self.inner.child_environment.uses_workload_sandbox() {
                    return Err(e.context("Failed to prepare sandboxed sensor environment"));
                }
                warn!(
                    "Failed to ensure sensor runtime environment for {} at {}: {}",
                    sensor.r#ref,
                    env_dir.display(),
                    e
                );
            }
            attune_common::runtime_paths::validate_environment_path(runtime_root, &env_dir)?;
            if cache_key.is_ready(&env_dir) {
                cache_key.write_pack_ref_marker(&env_dir, pack_ref)?;
            }
            env_dir
        };

        let env_dir_opt = if env_dir.exists() {
            Some(env_dir.as_path())
        } else {
            None
        };

        info!(
            sensor_id = sensor.id,
            sensor_ref = %sensor.r#ref,
            runtime_id = runtime.id,
            runtime_ref = %runtime.r#ref,
            selected_version = ?selected_version,
            is_native,
            env_dir_exists = env_dir.exists(),
            "Resolved sensor runtime"
        );

        // Initial rule values are pinned at admission, not refetched after token
        // provisioning or runtime setup.
        let (binding_id, generation_binding, _) =
            attune_common::repositories::sensor_schema::SensorSchemaRepository::find(
                &self.inner.db,
                workload.workload_id,
                workload.generation,
            )
            .await?
            .ok_or_else(|| anyhow!("Sensor generation binding is unavailable"))?;
        let sensitive_logs = generation_binding.requires_protected_logs()?;
        let mut connection = self.inner.db.acquire().await?;
        let trigger_instances = attune_common::repositories::sensor_schema::SensorSchemaRepository::restore_initial_rules(
            &mut connection, binding_id, &generation_binding, self.inner.encryption_key.as_deref()).await?;
        drop(connection);

        // Rule-instance parameters can contain secrets too. Both value sections
        // use one stdin bootstrap, never environment variables.
        let config = sensor
            .config
            .clone()
            .filter(|value| !value.is_null())
            .unwrap_or_else(|| serde_json::json!({}));
        if !config.is_object() {
            return Err(anyhow!("Sensor configuration must be a flat object"));
        }
        let bootstrap = serde_json::to_vec(&serde_json::json!({
            "config": config,
            "triggers": trigger_instances,
        }))
        .map_err(|_| anyhow!("Failed to encode sensor bootstrap"))?;
        if bootstrap.len() > 32 * 1024 * 1024 {
            return Err(anyhow!(
                "Sensor bootstrap exceeds its 32 MiB delivery limit"
            ));
        }
        let trigger_types_json = serde_json::to_string(&token_scope.trigger_types)
            .map_err(|e| anyhow!("Failed to serialize sensor trigger types: {}", e))?;
        info!(
            sensor_id = sensor.id,
            sensor_ref = %sensor.r#ref,
            trigger_instance_count = trigger_instances.len(),
            "Prepared sensor trigger instances"
        );

        // Build the command: use the interpreter for non-native runtimes,
        // execute the script directly for native binaries.
        let (spawn_binary, mut cmd) = if let Some(target) = &prepared_target {
            (
                target.command[0].clone(),
                build_recipe_sensor_command(target, &self.inner.child_environment),
            )
        } else {
            build_sensor_command(
                &sensor_script.to_string_lossy(),
                is_native,
                &exec_config,
                &pack_dir,
                env_dir_opt,
                &self.inner.child_environment,
            )
        };

        info!(
            sensor_id = sensor.id,
            sensor_ref = %sensor.r#ref,
            runtime_id = runtime.id,
            runtime_ref = %runtime.r#ref,
            is_native,
            "Spawning sensor process"
        );

        // Pre-flight check: verify the binary exists and is accessible
        let spawn_path = std::path::Path::new(&spawn_binary);
        if spawn_path.is_absolute() || spawn_path.components().count() > 1 {
            // Absolute or relative path with directory component — check it directly
            match std::fs::metadata(spawn_path) {
                Ok(meta) => {
                    let is_exec = check_executable(&meta);
                    if !is_exec {
                        error!(
                            sensor_id = sensor.id,
                            sensor_ref = %sensor.r#ref,
                            runtime_id = runtime.id,
                            runtime_ref = %runtime.r#ref,
                            "Sensor process binary is not executable"
                        );
                    }
                }
                Err(e) => {
                    error!(
                        sensor_id = sensor.id,
                        sensor_ref = %sensor.r#ref,
                        runtime_id = runtime.id,
                        runtime_ref = %runtime.r#ref,
                        error = %e,
                        "Cannot access sensor process binary"
                    );
                }
            }
        }

        // Start the standalone sensor with token and configuration
        // Pass sensor ref (e.g., "core.interval_timer_sensor") for proper identification
        cmd.env("ATTUNE_API_URL", &self.inner.api_url)
            .env("ATTUNE_API_TOKEN", &token_response.token)
            .env("ATTUNE_PACK_REF", pack_ref)
            .env("ATTUNE_SENSOR_ID", sensor.id.to_string())
            .env("ATTUNE_SENSOR_REF", &sensor.r#ref)
            .env(
                "ATTUNE_SENSOR_WORKLOAD_ID",
                workload.workload_id.to_string(),
            )
            .env(
                "ATTUNE_SENSOR_ASSIGNMENT_GENERATION",
                workload.generation.to_string(),
            )
            .env("ATTUNE_SENSOR_TRIGGER_TYPES", &trigger_types_json)
            .env(
                "ATTUNE_ARTIFACTS_DIR",
                self.inner.artifact_transport.base_dir(),
            )
            .env("ATTUNE_LOG_LEVEL", &self.inner.log_level)
            .env("ATTUNE_LOG_FORMAT", &self.inner.log_format);
        apply_notifier_env(
            &mut cmd,
            &self.inner.notifier_ws_url,
            self.inner.allow_insecure_notifier_ws,
        );

        apply_runtime_env_vars(&mut cmd, &exec_config, &pack_dir, env_dir_opt);
        cmd.env_remove("ATTUNE_SENSOR_TRIGGERS")
            .env_remove("ATTUNE_SENSOR_CONFIG_JSON");
        let mut cmd = match &prepared_target {
            Some(target) => Command::from(
                target.sandbox_invocation(cmd.into_std(), &self.inner.child_environment)?,
            ),
            _ => {
                sandbox_sensor_command(cmd, &self.inner.child_environment, &pack_dir, env_dir_opt)?
            }
        };
        // Preparation can consume the original lease. Renew the same live
        // assignment immediately before launch so bootstrap has a fresh lease.
        let RenewEligibleSensorWorkloadOutcome::Renewed(workload) =
            retry_startup_lock_timeout(|| {
                SensorWorkloadAdmissionRepository::renew(
                    &self.inner.db,
                    sensor.id,
                    SensorWorkloadLeaseInput {
                        fence: workload.fence(),
                        lease_seconds: SENSOR_WORKLOAD_STARTUP_LEASE_SECONDS,
                    },
                )
            })
            .await?
        else {
            return Err(anyhow!(
                "Sensor {} workload is ineligible, expired, or no longer owned at launch",
                sensor.r#ref
            ));
        };
        let Some(lease_cutoff) = retry_startup_lock_timeout(|| {
            SensorWorkloadRepository::current_fence_deadline_for_sensor_scope(
                &self.inner.db,
                workload.fence(),
                &sensor.r#ref,
                pack_ref,
            )
        })
        .await?
        else {
            return Err(anyhow!(
                "Sensor {} workload is no longer eligible or held for launch",
                sensor.r#ref
            ));
        };
        startup.extend_lease(lease_cutoff.into());
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let (mut child, process_group) = startup
            .spawn(&self.inner.running, &mut cmd, lease_cutoff, async {
                let retained = retry_startup_lock_timeout(|| async {
                    let mut tx = self.inner.db.begin().await?;
                    let deadline = SensorWorkloadRepository::retain_launch_fence(
                        &mut tx,
                        workload.fence(),
                        &sensor.r#ref,
                        pack_ref,
                    )
                    .await?;
                    Ok(deadline.map(|deadline| (deadline.into(), tx)))
                })
                .await
                .map_err(io::Error::other)?;
                retained.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Sensor workload is no longer held for launch",
                    )
                })
            })
            .await
            .map_err(|e| {
                anyhow!(
                    "Failed to start sensor process for '{}' with runtime '{}' (native={}): {}",
                    sensor.r#ref,
                    runtime.r#ref,
                    is_native,
                    e
                )
            })?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let instance = spawned_instance.insert(SensorInstance::new_standalone(
            sensor.clone(),
            child,
            None,
            (token_expires_at, artifact_transport.clone()),
            workload.clone(),
            launch_revision,
        ));
        instance.process_group = Arc::new(process_group);
        self.track_shutdown_process(&instance.process_group);
        instance.prepared_target = prepared_target.take();
        instance
            .token_rotation
            .generation_binding
            .store(binding_id, Ordering::Release);
        instance
            .token_rotation
            .sensitive_logs
            .store(sensitive_logs, Ordering::Release);
        let child = instance
            .child_process
            .as_mut()
            .expect("newly spawned child");
        let stdout = stdout.ok_or_else(|| anyhow!("Failed to capture sensor stdout"))?;
        let stderr = stderr.ok_or_else(|| anyhow!("Failed to capture sensor stderr"))?;

        // Artifact-backed logs remain authoritative. Optional structured mirroring
        // makes the same output available to container log collectors.
        let mut log_config = self
            .inner
            .sensor_log_config
            .with_retention_overrides(sensor.log_retention_policy, sensor.log_retention_limit);
        log_config.generation_binding_id = Some(binding_id);
        // Register sensor log artifacts in DB before the log tasks start so
        // written segments can be associated with artifact versions.
        let log_artifacts = startup
            .shutdown
            .run_until_cancelled(crate::sensor_log::register_sensor_log_artifacts(
                &self.inner.db,
                &sensor.r#ref,
                self.inner.artifact_transport.as_ref(),
                &log_config,
            ))
            .await;
        let Some(log_artifacts) = log_artifacts else {
            // The caller retains the instance and hands it to shutdown.
            return Ok(());
        };
        let log_artifacts = log_artifacts?;
        let (stdout_mirror_source, stderr_mirror_source) =
            attune_common::runtime_log_mirror::select_mirror_sources(
                attune_common::runtime_log_mirror::RuntimeLogSource::Sensor {
                    sensor_id: sensor.id,
                    sensor_ref: sensor.r#ref.clone(),
                    pack_ref: pack_ref.clone(),
                    worker_id: workload.worker_id,
                    worker_name: self.inner.worker_name.clone(),
                    worker_instance: workload.worker_instance,
                    workload_id: workload.workload_id,
                    assignment_generation: workload.generation,
                    process_id: child.id(),
                },
                self.inner.mirror_runtime_stdout_to_stdio && !sensitive_logs,
                self.inner.mirror_runtime_stderr_to_stdio && !sensitive_logs,
            );

        let (stdout_task, stdout_writer) = crate::sensor_log::spawn_stdout_log_task(
            stdout,
            sensor.r#ref.clone(),
            artifact_transport.clone(),
            log_config.clone(),
            self.inner.db.clone(),
            log_artifacts.stdout,
            stdout_mirror_source,
        );
        let (stderr_task, stderr_writer) = crate::sensor_log::spawn_stderr_log_task(
            stderr,
            sensor.r#ref.clone(),
            artifact_transport.clone(),
            log_config.clone(),
            self.inner.db.clone(),
            log_artifacts.stderr,
            stderr_mirror_source,
        );
        instance.stdout_handle = Some(stdout_task);
        instance.stderr_handle = Some(stderr_task);
        instance.segment_writers = [stdout_writer, stderr_writer];

        // Start output readers before writing a potentially large bootstrap so
        // startup logging cannot deadlock the stdin/stdout pipes.
        let delivered = startup
            .shutdown
            .run_until_cancelled(deliver_sensor_bootstrap(
                child,
                &bootstrap,
                Duration::from_secs(30),
            ))
            .await;
        if matches!(delivered, Some(Err(_))) {
            return Err(anyhow!("Sensor bootstrap delivery failed or timed out"));
        }

        if delivered.is_some() {
            startup
                .shutdown
                .run_until_cancelled(async {
                    *process_write_fence = Some(workload.fence());
                    self.persist_sensor_process_started(
                        &sensor,
                        workload.fence(),
                        child.id(),
                        reset_failure_count,
                    )
                    .await
                })
                .await
                .transpose()?;
        }
        Ok(())
    }

    async fn ensure_required_pack_local(
        &self,
        pack_ref: &str,
        release_id: Id,
        release_digest: &str,
    ) -> Result<PackRevision> {
        let desired = PackRevision {
            release_id,
            digest: release_digest.to_string(),
            path: attune_common::pack_transport::release_cache_path(
                &self.inner.packs_base_dir,
                pack_ref,
                release_digest,
            )?,
        };
        let lock = {
            let mut locks = self.inner.pack_sync_locks.lock().await;
            locks
                .entry(pack_ref.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        let local = self
            .inner
            .pack_transport
            .is_release_local(pack_ref, release_digest)
            .await;
        let revision_matches =
            self.inner.local_pack_revisions.read().await.get(pack_ref) == Some(&desired);
        if local && (self.inner.pack_transport.transport_mode() == "volume" || revision_matches) {
            return Ok(desired);
        }

        if self.inner.pack_transport.transport_mode() == "volume" {
            return Err(anyhow!(
                "Required pack '{}' is not local on the shared volume",
                pack_ref
            ));
        }

        self.inner
            .pack_transport
            .sync_release(pack_ref, release_id, release_digest)
            .await
            .map_err(|error| anyhow!("Failed to sync required pack '{}': {}", pack_ref, error))?;
        if !self
            .inner
            .pack_transport
            .is_release_local(pack_ref, release_digest)
            .await
        {
            return Err(anyhow!(
                "Pack transport reported a successful sync for '{}', but the pack is not local",
                pack_ref
            ));
        }
        self.inner
            .local_pack_revisions
            .write()
            .await
            .insert(pack_ref.to_string(), desired.clone());
        Ok(desired)
    }

    async fn wait_for_shutdown_bound<F: Future>(
        &self,
        budget: Duration,
        shutdown_cutoff: impl Fn(SensorShutdownDeadline) -> Instant,
        operation: F,
    ) -> Option<F::Output> {
        self.wait_for_shutdown_until(Instant::now() + budget, shutdown_cutoff, operation)
            .await
    }

    async fn wait_for_shutdown_until<F: Future>(
        &self,
        deadline: Instant,
        shutdown_cutoff: impl Fn(SensorShutdownDeadline) -> Instant,
        operation: F,
    ) -> Option<F::Output> {
        let mut shutdown = self.inner.shutdown_deadline.subscribe();
        tokio::pin!(operation);
        loop {
            let cutoff = shutdown
                .borrow_and_update()
                .map_or(deadline, |cutoff| deadline.min(shutdown_cutoff(cutoff)));
            tokio::select! {
                biased;
                changed = shutdown.changed() => changed.ok()?,
                _ = tokio::time::sleep_until(cutoff) => return None,
                result = &mut operation => return Some(result),
            }
        }
    }

    async fn acquire_sensor_workload(
        &self,
        sensor_id: Id,
        shutdown: &CancellationToken,
    ) -> Result<Option<(OwnedSensorWorkload, Instant)>> {
        let worker_id = self.inner.worker_id.load(Ordering::SeqCst);
        if worker_id <= 0 {
            return Err(anyhow!(
                "Sensor manager cannot acquire a workload before worker registration"
            ));
        }

        let Some(session) = shutdown
            .run_until_cancelled(attune_common::db::SessionLease::acquire(&self.inner.db))
            .await
        else {
            return Ok(None);
        };
        let mut session = session?;
        let prepared = shutdown
            .run_until_cancelled(async {
                session.begin_transaction().await?;
                SensorWorkloadAdmissionRepository::prepare_admission(
                    &mut session,
                    AcquireSensorWorkloadInput {
                        sensor_id,
                        worker_id,
                        worker_instance: self.inner.worker_instance,
                        lease_seconds: SENSOR_WORKLOAD_STARTUP_LEASE_SECONDS,
                    },
                    self.inner.encryption_key.as_deref(),
                )
                .await
            })
            .await;
        let Some(prepared) = prepared else {
            // No COMMIT was sent. Dropping the lease disposes its session
            // even when PostgreSQL is still waiting for an admission lock.
            return Ok(None);
        };
        let workload = match prepared? {
            AcquireEligibleSensorWorkloadOutcome::Acquired(workload) => workload,
            _ => {
                self.wait_for_shutdown_bound(
                    SENSOR_WORKLOAD_COMMIT_TIMEOUT,
                    |shutdown| shutdown.end,
                    session.rollback_transaction(),
                )
                .await
                .context("Sensor admission rollback timed out")??;
                session.release_clean();
                return Ok(None);
            }
        };

        let sampled_at = Instant::now();
        let Some(remaining) = shutdown
            .run_until_cancelled(SensorWorkloadRepository::remaining_lease_ms(
                &mut session,
                workload.lease_expires_at,
            ))
            .await
        else {
            return Ok(None);
        };
        let lease_deadline = sampled_at + Duration::from_millis(remaining?);
        if shutdown.is_cancelled() || Instant::now() >= lease_deadline {
            return Ok(None);
        }
        // Once COMMIT is sent, retain the exact possible generation until
        // PostgreSQL acknowledges it or the bounded recovery ends.
        let error = match self
            .wait_for_shutdown_bound(
                SENSOR_WORKLOAD_COMMIT_TIMEOUT,
                |shutdown| shutdown.drain,
                session.commit_transaction(),
            )
            .await
        {
            Some(Ok(())) => {
                session.release_clean();
                return Ok(Some((workload, lease_deadline)));
            }
            Some(Err(error)) => error.into(),
            None => anyhow!("Sensor admission commit timed out"),
        };
        drop(session);
        if !matches!(
            self.wait_for_shutdown_bound(
                SENSOR_WORKLOAD_RELEASE_TIMEOUT,
                |shutdown| shutdown.end,
                SensorWorkloadAdmissionRepository::release_uncertain_admission(
                    &self.inner.db,
                    workload.fence(),
                ),
            )
            .await,
            Some(Ok(()))
        ) {
            self.inner
                .stopped_sensor_cleanup
                .failed
                .store(true, Ordering::Release);
            warn!(
                sensor_id,
                workload = workload.workload_id,
                "Could not confirm release after an unacknowledged sensor admission"
            );
        }
        Err(error)
    }

    async fn persist_sensor_process_started(
        &self,
        sensor: &Sensor,
        fence: attune_common::models::SensorWorkloadFence,
        pid: Option<u32>,
        reset_failure_count: bool,
    ) -> Result<()> {
        let worker_id = fence.worker_id;
        let worker = WorkerRepository::find_by_id(&self.inner.db, worker_id)
            .await?
            .ok_or_else(|| anyhow!("Sensor worker {worker_id} disappeared during startup"))?;

        let active_rule_count = match self.sensor_active_rule_count(sensor.id).await {
            Ok(count) => active_rule_count_i32(count),
            Err(e) => {
                warn!(
                    "Failed to count active rules while persisting sensor_process start for {}: {}",
                    sensor.r#ref, e
                );
                0
            }
        };

        let mut tx = self.inner.db.begin().await?;
        if !SensorWorkloadRepository::lock_current_fence(&mut tx, sensor.id, fence).await? {
            return Err(anyhow!(
                "Sensor workload changed before process registration"
            ));
        }
        SensorProcessRepository::upsert_starting_or_running(
            &mut *tx,
            UpsertSensorProcessStartInput {
                sensor: sensor.id,
                sensor_ref: sensor.r#ref.clone(),
                worker: worker_id,
                worker_name: worker.name,
                status: SensorProcessStatus::Running,
                pid: pid.and_then(|p| i32::try_from(p).ok()),
                started_at: Some(Utc::now()),
                active_rule_count,
                log_artifact_ref: Some(format!("sensor.{}.stderr", sensor.r#ref)),
                meta: Some(serde_json::json!({
                    "manager": "attune-sensor",
                    "workload_fence": fence,
                    "reset_failure_count": reset_failure_count,
                })),
                reset_failure_count,
            },
        )
        .await?;
        SensorWorkloadRepository::recheck_locked_fence(&mut tx, sensor.id, fence).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn persist_sensor_process_stopped(
        &self,
        sensor: &Sensor,
        fence: attune_common::models::SensorWorkloadFence,
        lock_timeout: Option<Duration>,
    ) -> attune_common::Result<()> {
        let worker_id = fence.worker_id;
        if worker_id <= 0 {
            return Err(attune_common::Error::validation(
                "Sensor worker ID is not set",
            ));
        }

        let mut session = attune_common::db::SessionLease::acquire(&self.inner.db).await?;
        if let Some(limit) = lock_timeout {
            session.begin_transaction().await?;
            sqlx::query("SELECT set_config('lock_timeout', $1, true)")
                .bind(format!("{}ms", limit.as_millis().max(1)))
                .execute(&mut *session)
                .await?;
        }
        let write = async {
            let active_rule_count =
                match SensorAdmissionRepository::count_active_rules(&mut *session, sensor.id).await
                {
                    Ok(count) => Some(active_rule_count_i32(count)),
                    Err(error) if lock_timeout.is_some() => return Err(error),
                    Err(error) => {
                        warn!(sensor_ref = %sensor.r#ref, %error, "Failed to count active rules during stopped-state persistence");
                        None
                    }
                };

            let updated = SensorProcessRepository::mark_stopped(
                &mut *session,
                MarkSensorProcessStoppedInput {
                    sensor: sensor.id,
                    worker: worker_id,
                    stopped_at: Some(Utc::now()),
                    active_rule_count,
                    workload_fence: Some(fence),
                },
            )
            .await?;
            if updated.is_none() {
                let observed = SensorProcessRepository::find_by_sensor_and_worker(
                    &mut *session,
                    sensor.id,
                    worker_id,
                )
                .await?;
                let fence = serde_json::to_value(fence)?;
                if observed.is_some_and(|process| {
                    process.meta.get("workload_fence") == Some(&fence)
                        && (process.pid.is_some() || process.status != SensorProcessStatus::Stopped)
                }) {
                    // A newer assignment may exclude this write before its
                    // start replaces the old process row. Retain the repair.
                    return Err(attune_common::Error::invalid_state(
                        "The departing sensor process row still needs stopped-state persistence",
                    ));
                }
            }
            Ok::<(), attune_common::Error>(())
        }
        .await;
        if lock_timeout.is_some() {
            if write.is_ok() {
                session.commit_transaction().await?;
            } else {
                session.rollback_transaction().await?;
            }
        }
        session.release_clean();
        write
    }

    async fn read_sensor_stderr_excerpt(
        &self,
        sensor_ref: &str,
        expected_binding: i64,
        transport: &ApiTransport,
    ) -> Option<String> {
        use attune_common::repositories::sensor_schema::SensorSchemaRepository;
        use attune_common::repositories::{
            artifact::{ArtifactRepository, ArtifactVersionRepository},
            FindByRef,
        };
        let artifact =
            ArtifactRepository::find_by_ref(&self.inner.db, &format!("sensor.{sensor_ref}.stderr"))
                .await
                .ok()??;
        let version = ArtifactVersionRepository::find_latest(&self.inner.db, artifact.id)
            .await
            .ok()??;
        let (binding_id, _) =
            SensorSchemaRepository::find_log_generation(&self.inner.db, version.id)
                .await
                .ok()??;
        if binding_id != expected_binding {
            return None;
        }
        let (binding, _) = SensorSchemaRepository::find_by_binding_id(&self.inner.db, binding_id)
            .await
            .ok()??;
        if binding.requires_protected_logs().ok()? {
            return Some(
                "Sensor diagnostics are protected; inspect its authorized runtime logs".into(),
            );
        }
        let path = version.file_path.as_deref()?;
        read_sensor_stderr_excerpt_from_transport(transport, sensor_ref, path).await
    }

    async fn sensor_instance_running(&self, sensor_id: Id) -> bool {
        let instance_state = {
            let sensors = self.inner.sensors.read().await;
            sensors
                .get(&sensor_id)
                .map(|instance| (instance.status.clone(), instance.child_process.is_some()))
        };

        let Some((status, has_child)) = instance_state else {
            return false;
        };

        let status = status.read().await;
        has_child && status.running && !status.failed
    }

    #[cfg(all(test, unix))]
    async fn pending_restart_fence(
        &self,
        sensor_id: Id,
        identity: &Arc<SensorTokenRotation>,
    ) -> Option<attune_common::models::SensorWorkloadFence> {
        self.inner
            .pending_restarts
            .lock()
            .await
            .get(&sensor_id)
            .filter(|restart| !restart.cancelled && Arc::ptr_eq(&restart.identity, identity))
            .map(|restart| restart.fence)
    }

    async fn sensor_lifecycle_lock(&self, sensor_id: Id) -> Arc<Mutex<()>> {
        self.inner
            .lifecycle_locks
            .lock()
            .await
            .entry(sensor_id)
            .or_default()
            .clone()
    }

    /// Returns whether shutdown took responsibility for the drain.
    async fn sync_sensor_file_artifacts(
        &self,
        sensor: &Sensor,
        workload: &OwnedSensorWorkload,
        staged_recovery_stopped: Option<&CancellationToken>,
        deadline: Instant,
    ) -> bool {
        let shutdown = self.inner.shutdown.lock().await.clone();
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => true,
            _ = self.drain_sensor_files_once(sensor, workload, staged_recovery_stopped, deadline) => false,
        }
    }

    async fn drain_or_handoff_stopped_sensor(
        &self,
        instance: SensorInstance,
        deadline: Instant,
    ) -> Option<SensorInstance> {
        if self
            .sync_sensor_file_artifacts(
                &instance.sensor,
                &instance.workload,
                instance.staged_recovery_stopped.as_ref(),
                deadline,
            )
            .await
        {
            self.handoff_stopped_sensor(instance).await;
            None
        } else {
            Some(instance)
        }
    }

    async fn record_unconfirmed_teardown(
        &self,
        sensor: &Sensor,
        group: &Arc<SensorProcessGroup>,
        error: &anyhow::Error,
    ) {
        let mut unconfirmed = self.inner.unconfirmed_teardown.lock().await;
        if group.confirmed.get().is_some() {
            return;
        }
        *group.termination_attempted.lock().unwrap() = true;
        unconfirmed
            .entry(sensor.id)
            .or_insert_with(|| PendingSensorTeardown {
                pack_ref: sensor.pack_ref.clone(),
                group: group.clone(),
                instance: None,
            });
        warn!(sensor_ref = %sensor.r#ref, %error, "Sensor teardown is unconfirmed; retaining its workload");
    }

    async fn confirm_pending_sensor_teardown(&self, sensor_id: Id) -> Result<()> {
        if self
            .inner
            .stopping_sensors
            .lock()
            .unwrap()
            .contains_key(&sensor_id)
        {
            return Err(anyhow!("Sensor {sensor_id} is still stopping"));
        }
        self.retry_pending_targeted_stop(sensor_id).await?;
        if let Some(mut instance) = self.take_confirmed_sensor_teardown(sensor_id).await? {
            instance.cleanup_runtime(&self.inner.stopped_sensor_cleanup);
            self.finish_targeted_sensor_stop(instance).await?;
        }
        Ok(())
    }

    async fn take_confirmed_sensor_teardown(
        &self,
        sensor_id: Id,
    ) -> Result<Option<SensorInstance>> {
        let group = {
            let mut unconfirmed = self.inner.unconfirmed_teardown.lock().await;
            let Some(teardown) = unconfirmed.get_mut(&sensor_id) else {
                return Ok(None);
            };
            if let Some(child) = teardown
                .instance
                .as_mut()
                .and_then(|instance| instance.child_process.as_mut())
            {
                if child.try_wait()?.is_none() {
                    return Err(anyhow!("Sensor leader teardown remains unconfirmed"));
                }
            }
            teardown.group.clone()
        };
        group.observe_exit().await?;
        let mut unconfirmed = self.inner.unconfirmed_teardown.lock().await;
        if !unconfirmed
            .get(&sensor_id)
            .is_some_and(|pending| Arc::ptr_eq(&pending.group, &group))
        {
            return Ok(None);
        }
        if unconfirmed
            .get(&sensor_id)
            .and_then(|pending| pending.instance.as_ref())
            .and_then(|instance| instance.log_tasks_closed.as_ref())
            .is_some_and(|closed| !closed.is_cancelled())
        {
            return Err(anyhow!("Sensor log teardown remains unconfirmed"));
        }
        Ok(unconfirmed
            .remove(&sensor_id)
            .and_then(|teardown| teardown.instance))
    }

    async fn confirm_shutdown_teardowns(&self, deadline: Instant) -> Vec<SensorInstance> {
        let pending: Vec<_> = self
            .inner
            .unconfirmed_teardown
            .lock()
            .await
            .keys()
            .copied()
            .collect();
        // A forced stop can be reapable just after the drain cutoff. Use half
        // of the reserved interval for observation and preserve the rest for
        // stopped-state writes and fenced release.
        futures::future::join_all(pending.into_iter().map(|sensor| async move {
            let instance = self
                .wait_for_shutdown_until(
                    deadline,
                    |shutdown| {
                        shutdown.drain + shutdown.end.saturating_duration_since(shutdown.drain) / 2
                    },
                    async {
                        loop {
                            match self.take_confirmed_sensor_teardown(sensor).await {
                                Ok(instance) => return instance,
                                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                            }
                        }
                    },
                )
                .await
                .flatten();
            instance.map(|mut instance| {
                instance.cleanup_runtime(&self.inner.stopped_sensor_cleanup);
                instance
            })
        }))
        .await
        .into_iter()
        .flatten()
        .collect()
    }

    async fn clear_confirmed_teardown(&self, sensor_id: Id, group: &Arc<SensorProcessGroup>) {
        if group.confirmed.get().is_none() {
            return;
        }
        let mut unconfirmed = self.inner.unconfirmed_teardown.lock().await;
        if unconfirmed
            .get(&sensor_id)
            .is_some_and(|pending| pending.instance.is_none() && Arc::ptr_eq(&pending.group, group))
        {
            unconfirmed.remove(&sensor_id);
        }
    }

    async fn retain_failed_stop(&self, mut instance: SensorInstance, error: &anyhow::Error) {
        let cleanup = &self.inner.stopped_sensor_cleanup;
        instance.workload_renewal.cancel();
        instance.cancel_staged_recovery(cleanup);
        instance.start_log_finalization(cleanup, Instant::now());
        warn!(sensor_ref = %instance.sensor_ref, %error, "Retaining sensor stop until teardown is confirmed");
        self.inner.unconfirmed_teardown.lock().await.insert(
            instance.sensor.id,
            PendingSensorTeardown {
                pack_ref: instance.sensor.pack_ref.clone(),
                group: instance.process_group.clone(),
                instance: Some(instance),
            },
        );
        self.inner.reconciliation_notify.notify_one();
    }

    async fn stop_removed_sensor(&self, instance: SensorInstance) -> Result<SensorInstance> {
        self.stop_removed_sensor_with_lease(instance, None).await
    }

    async fn stop_removed_sensor_with_lease(
        &self,
        mut instance: SensorInstance,
        lease_deadline: Option<Instant>,
    ) -> Result<SensorInstance> {
        if let Err(error) = self.stop_owned_sensor(&mut instance, lease_deadline).await {
            self.retain_failed_stop(instance, &error).await;
            return Err(error);
        }
        Ok(instance)
    }

    async fn stop_owned_sensor(
        &self,
        instance: &mut SensorInstance,
        lease_deadline: Option<Instant>,
    ) -> Result<()> {
        instance.cancel_token_rotation();
        let deadline = Instant::now() + SENSOR_PROCESS_STOP_TIMEOUT + SENSOR_LOG_DRAIN_TIMEOUT;
        let grace = async {
            let budget = lease_deadline.map_or(SENSOR_PROCESS_TERM_GRACE, |lease| {
                SENSOR_PROCESS_TERM_GRACE.min(
                    (lease - SENSOR_PROCESS_REAP_RESERVE).saturating_duration_since(Instant::now()),
                )
            });
            self.wait_for_shutdown_bound(
                budget,
                |shutdown| shutdown.drain - SENSOR_PROCESS_REAP_RESERVE,
                std::future::pending::<()>(),
            )
            .await;
        };
        timeout(
            SENSOR_PROCESS_STOP_TIMEOUT,
            instance.stop_with_grace(&self.inner.stopped_sensor_cleanup, deadline, grace),
        )
        .await
        .context("Sensor process termination timed out")??;
        self.clear_confirmed_teardown(instance.sensor.id, &instance.process_group)
            .await;
        Ok(())
    }

    async fn persist_stopped_sensor_before_timeout(
        &self,
        sensor: &Sensor,
        fence: attune_common::models::SensorWorkloadFence,
    ) -> bool {
        match timeout(
            SENSOR_PROCESS_STATE_WRITE_TIMEOUT,
            self.persist_sensor_process_stopped(sensor, fence, None),
        )
        .await
        {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                warn!(sensor_ref = %sensor.r#ref, %error, "Failed to persist stopped sensor state");
                false
            }
            Err(_) => {
                warn!(sensor_ref = %sensor.r#ref, "Stopped sensor state write reached its deadline");
                false
            }
        }
    }

    async fn persist_sensor_backoff(
        &self,
        input: MarkSensorProcessFailedInput,
        attempt: Option<uuid::Uuid>,
    ) -> Result<Option<SensorProcess>> {
        timeout(SENSOR_PROCESS_STATE_WRITE_TIMEOUT, async {
            let mut session =
                attune_common::db::SessionLease::acquire_autocommit(&self.inner.db).await?;
            let stopped = input
                .workload_fence
                .map(|fence| MarkSensorProcessStoppedInput {
                    sensor: input.sensor,
                    worker: input.worker,
                    stopped_at: input.stopped_at,
                    active_rule_count: Some(input.active_rule_count),
                    workload_fence: Some(fence),
                });
            let process = match attempt {
                Some(attempt) => {
                    SensorProcessRepository::mark_restart_failure(&mut session, input, attempt)
                        .await?
                }
                None => {
                    SensorProcessRepository::mark_failed_or_backoff(&mut *session, input).await?
                }
            };
            // A takeover can make Backoff inapplicable while the departing
            // worker's exact row still holds the reaped child's PID.
            if process.is_none() {
                if let Some(stopped) = stopped {
                    SensorProcessRepository::mark_stopped(&mut *session, stopped).await?;
                }
            }
            session.release_clean();
            Ok(process)
        })
        .await
        .context("Sensor backoff state write reached its deadline")?
    }

    async fn stop_and_settle_removed_sensor(
        &self,
        instance: SensorInstance,
        lease_deadline: Option<Instant>,
    ) -> Result<()> {
        self.track_removed_sensor_stop(instance, lease_deadline)
            .await?
    }

    fn track_removed_sensor_stop(
        &self,
        instance: SensorInstance,
        lease_deadline: Option<Instant>,
    ) -> tokio::task::JoinHandle<Result<()>> {
        let manager = self.clone();
        let sensor = instance.sensor.id;
        // Register ownership before the first await so a cancelled caller
        // cannot leave a live generation invisible to the next start.
        self.inner
            .stopping_sensors
            .lock()
            .unwrap()
            .insert(sensor, instance.sensor.pack_ref.clone());
        // The tracked task owns teardown and fenced cleanup if its caller is cancelled.
        self.inner.stopped_sensor_cleanup.tasks.spawn(async move {
            let result = async {
                let instance = manager
                    .stop_removed_sensor_with_lease(instance, lease_deadline)
                    .await?;
                manager.finish_targeted_sensor_stop(instance).await
            }
            .await;
            if result.is_err() && manager.inner.shutdown.lock().await.is_cancelled() {
                manager
                    .inner
                    .stopped_sensor_cleanup
                    .failed
                    .store(true, Ordering::Release);
            }
            manager
                .inner
                .stopping_sensors
                .lock()
                .unwrap()
                .remove(&sensor);
            manager.inner.reconciliation_notify.notify_one();
            result
        })
    }

    async fn maintain_sensor_startup_lease(
        &self,
        startup: &SensorStartup,
        workload: &OwnedSensorWorkload,
        sensor_ref: &str,
        pack_ref: &str,
    ) -> anyhow::Error {
        let mut delay = SENSOR_STARTUP_RENEW_INTERVAL;
        loop {
            tokio::time::sleep(delay).await;
            let renewal = async {
                match SensorWorkloadAdmissionRepository::renew(
                    &self.inner.db,
                    workload.sensor_id,
                    SensorWorkloadLeaseInput {
                        fence: workload.fence(),
                        lease_seconds: SENSOR_WORKLOAD_STARTUP_LEASE_SECONDS,
                    },
                )
                .await?
                {
                    RenewEligibleSensorWorkloadOutcome::Renewed(_) => {
                        SensorWorkloadRepository::current_fence_deadline_for_sensor_scope(
                            &self.inner.db,
                            workload.fence(),
                            sensor_ref,
                            pack_ref,
                        )
                        .await
                    }
                    _ => Ok(None),
                }
            };
            match renewal.await {
                Ok(Some(deadline)) => {
                    startup.extend_lease(deadline.into());
                    delay = SENSOR_STARTUP_RENEW_INTERVAL;
                }
                Ok(None) => return anyhow!("Sensor startup lost its workload lease"),
                Err(error) => {
                    warn!(sensor_ref, %error, "Sensor startup lease refresh failed; retrying");
                    delay = Duration::from_secs(1);
                }
            }
        }
    }

    async fn finish_targeted_sensor_stop(&self, instance: SensorInstance) -> Result<()> {
        let deadline = Instant::now() + SENSOR_FILE_SYNC_TIMEOUT;
        let Some(instance) = self
            .drain_or_handoff_stopped_sensor(instance, deadline)
            .await
        else {
            return Ok(());
        };
        let shutdown = self.inner.shutdown.lock().await.clone();
        let finished = shutdown
            .run_until_cancelled(async {
                if timeout_at(deadline, instance.wait_for_logs()).await.is_err() {
                    self.inner.stopped_sensor_cleanup.failed.store(true, Ordering::Release);
                    warn!(sensor_ref = %instance.sensor_ref, "Sensor log cleanup exceeded the drain cutoff");
                    return None;
                }
                instance.workload_renewal.cancel();
                let persisted = self
                    .persist_stopped_sensor_before_timeout(&instance.sensor, instance.workload.fence())
                    .await;
                let released = self.release_sensor_workload_by(
                    &instance.sensor_ref,
                    instance.workload.fence(),
                    Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT,
                ).await;
                Some((persisted, released))
            })
            .await;
        match finished {
            Some(Some((true, true))) => Ok(()),
            Some(Some((persisted, released))) => {
                let mut pending = self.inner.pending_targeted_stops.lock().await;
                if shutdown.is_cancelled() {
                    drop(pending);
                    self.handoff_stopped_sensor(instance).await;
                } else {
                    pending.insert(
                        instance.sensor.id,
                        PendingTargetedStop {
                            sensor: instance.sensor.clone(),
                            fence: instance.workload.fence(),
                            persist_pending: !persisted,
                            release_pending: !released,
                        },
                    );
                    self.inner.reconciliation_notify.notify_one();
                }
                if persisted {
                    Err(anyhow!("Failed to release stopped sensor workload"))
                } else {
                    Err(anyhow!("Failed to persist stopped sensor state"))
                }
            }
            Some(None) => {
                let error = anyhow!("Sensor log teardown remains unconfirmed");
                self.retain_failed_stop(instance, &error).await;
                Err(error)
            }
            None => {
                self.handoff_stopped_sensor(instance).await;
                Ok(())
            }
        }
    }

    async fn retry_pending_targeted_stop(&self, sensor_id: Id) -> Result<()> {
        let Some(stop) = self
            .inner
            .pending_targeted_stops
            .lock()
            .await
            .get(&sensor_id)
            .cloned()
        else {
            return Ok(());
        };
        let persisted = !stop.persist_pending
            || self
                .persist_stopped_sensor_before_timeout(&stop.sensor, stop.fence)
                .await;
        let released = !stop.release_pending
            || self
                .release_sensor_workload_by(
                    &stop.sensor.r#ref,
                    stop.fence,
                    Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT,
                )
                .await;

        let mut pending = self.inner.pending_targeted_stops.lock().await;
        if let Some(entry) = pending
            .get_mut(&sensor_id)
            .filter(|entry| entry.fence == stop.fence)
        {
            entry.persist_pending = !persisted;
            entry.release_pending = !released;
            if persisted && released {
                pending.remove(&sensor_id);
            }
        }
        if !persisted {
            return Err(anyhow!("Failed to persist stopped sensor state"));
        }
        if !released {
            return Err(anyhow!("Failed to release stopped sensor workload"));
        }
        Ok(())
    }

    async fn handoff_stopped_sensor(&self, instance: SensorInstance) {
        let budget = {
            let mut handoffs = self.inner.shutdown_handoffs.lock().await;
            let Some(budget) = handoffs.cleanup.clone() else {
                handoffs.stopped.push(instance);
                return;
            };
            budget
        };
        // A late handoff uses the same connection budget as the main batch.
        let instances = std::slice::from_ref(&instance);
        let ready_deadlines = self
            .drain_shutdown_pending_files(instances, budget.log_deadline)
            .await;
        self.drain_shutdown_ready_files(instances, &ready_deadlines, budget.log_deadline)
            .await;
        self.finish_sensor_shutdown(instances, &budget, false).await;
    }

    async fn handoff_unstarted_sensor(&self, sensor_ref: String, workload: OwnedSensorWorkload) {
        let budget = {
            let mut handoffs = self.inner.shutdown_handoffs.lock().await;
            let Some(budget) = handoffs.cleanup.clone() else {
                handoffs.unstarted.push((sensor_ref, workload));
                return;
            };
            budget
        };
        let fence = workload.fence();
        self.remember_shutdown_work(fence, sensor_ref.clone(), None, true, None);
        self.release_shutdown_workload(&sensor_ref, fence, &budget)
            .await;
    }

    async fn retry_pending_preparations(
        &self,
        shutdown: &CancellationToken,
        budget: Option<&ShutdownDbBudget>,
    ) {
        use futures::StreamExt;

        let confirmed: Vec<_> = self
            .inner
            .pending_preparations
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, pending)| {
                pending
                    .cleanup
                    .confirmed(&self.inner.stopped_sensor_cleanup)
            })
            .map(|(sensor, pending)| (*sensor, pending.clone()))
            .collect();
        let deadline = Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT;
        let mut releases = Vec::with_capacity(confirmed.len());
        for (sensor, pending) in confirmed {
            releases.push(async move {
                let fence = pending.fence;
                let released = if let Some(budget) = budget {
                    self.release_shutdown_workload(&pending.sensor_ref, fence, budget)
                        .await
                } else {
                    self.release_sensor_workload_by(&pending.sensor_ref, fence, deadline)
                        .await
                };
                if released {
                    let mut preparations = self.inner.pending_preparations.lock().unwrap();
                    if preparations
                        .get(&sensor)
                        .is_some_and(|pending| pending.fence == fence)
                    {
                        preparations.remove(&sensor);
                    }
                }
            });
        }
        let settle = futures::stream::iter(releases)
            .buffer_unordered(SENSOR_SHUTDOWN_DB_CONCURRENCY)
            .for_each(|()| std::future::ready(()));
        shutdown.run_until_cancelled(settle).await;
    }

    fn track_legacy_sensor_preparation(
        &self,
        sensor: &Sensor,
        fence: SensorWorkloadFence,
    ) -> LegacyPreparation {
        let preparation = self.inner.stopped_sensor_cleanup.track_preparation();
        self.inner.pending_preparations.lock().unwrap().insert(
            sensor.id,
            PendingSensorPreparation {
                sensor_ref: sensor.r#ref.clone(),
                pack_ref: sensor.pack_ref.clone(),
                fence,
                cleanup: SensorPreparationCleanup::Legacy(preparation.0.clone()),
            },
        );
        preparation
    }

    fn finish_legacy_sensor_preparation(
        &self,
        sensor: Id,
        preparation: LegacyPreparation,
    ) -> Result<()> {
        let mut pending = self.inner.pending_preparations.lock().unwrap();
        let cleanup = preparation.0.clone();
        drop(preparation);
        if !cleanup.confirm_preparation(&self.inner.stopped_sensor_cleanup) {
            return Err(anyhow!("Sensor runtime setup teardown remains unconfirmed"));
        }
        pending.remove(&sensor);
        Ok(())
    }

    async fn prepare_tracked_sensor_recipe<F, Fut>(
        &self,
        sensor: &Sensor,
        fence: SensorWorkloadFence,
        prepare: F,
    ) -> Result<attune_common::runtime_lifecycle::PreparedTarget>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = RecipeResult> + Send + 'static,
    {
        let preparation = RecipePreparationOwner::new(
            CancellationToken::new(),
            self.inner.stopped_sensor_cleanup.clone(),
        );
        self.inner.pending_preparations.lock().unwrap().insert(
            sensor.id,
            PendingSensorPreparation {
                sensor_ref: sensor.r#ref.clone(),
                pack_ref: sensor.pack_ref.clone(),
                fence,
                cleanup: preparation.cleanup(),
            },
        );
        let result = preparation.run(prepare).await;
        if preparation.has_confirmed_result() {
            self.inner
                .pending_preparations
                .lock()
                .unwrap()
                .remove(&sensor.id);
        }
        result.context("Sensor runtime preparation failed")
    }

    async fn drain_shutdown_pending_files(
        &self,
        instances: &[SensorInstance],
        deadline: Instant,
    ) -> HashMap<SensorWorkloadFence, Instant> {
        use futures::StreamExt;

        if instances.is_empty() || Instant::now() >= deadline {
            return HashMap::new();
        }
        // Scan pending uploads while lifecycle handoffs settle. Ready cleanup
        // runs after both the initial and the handed-off pending scans.
        let mut jobs = Vec::with_capacity(instances.len());
        for instance in instances {
            jobs.push(async move {
                let deadline = deadline.min(Instant::now() + SENSOR_FILE_SYNC_TIMEOUT);
                self.drain_sensor_file_states(
                    &instance.sensor,
                    &instance.workload,
                    instance.staged_recovery_stopped.as_ref(),
                    &[ArtifactBodyState::Pending],
                    deadline,
                )
                .await
                .then_some((instance.workload.fence(), deadline))
            });
        }
        let drain = futures::stream::iter(jobs)
            .buffer_unordered(SENSOR_FILE_RECOVERY_CONCURRENCY)
            .filter_map(std::future::ready)
            .collect();
        match self
            .wait_for_shutdown_until(deadline, |shutdown| shutdown.drain, drain)
            .await
        {
            Some(ready_deadlines) => ready_deadlines,
            None => {
                warn!("Shutdown staged file drain reached its deadline");
                HashMap::new()
            }
        }
    }

    async fn drain_shutdown_ready_files(
        &self,
        instances: &[SensorInstance],
        ready_deadlines: &HashMap<SensorWorkloadFence, Instant>,
        deadline: Instant,
    ) {
        use futures::StreamExt;

        let mut jobs = Vec::with_capacity(ready_deadlines.len());
        for instance in instances {
            let Some(&deadline) = ready_deadlines.get(&instance.workload.fence()) else {
                continue;
            };
            if Instant::now() < deadline {
                jobs.push(self.drain_sensor_file_states(
                    &instance.sensor,
                    &instance.workload,
                    instance.staged_recovery_stopped.as_ref(),
                    &[ArtifactBodyState::Ready],
                    deadline,
                ));
            }
        }
        let drain = futures::stream::iter(jobs)
            .buffer_unordered(SENSOR_FILE_RECOVERY_CONCURRENCY)
            .for_each(|_| std::future::ready(()));
        if self
            .wait_for_shutdown_until(deadline, |shutdown| shutdown.drain, drain)
            .await
            .is_none()
        {
            warn!("Shutdown published staging cleanup reached its deadline");
        }
    }

    async fn drain_sensor_files_once(
        &self,
        sensor: &Sensor,
        workload: &OwnedSensorWorkload,
        staged_recovery_stopped: Option<&CancellationToken>,
        deadline: Instant,
    ) {
        self.drain_sensor_file_states(
            sensor,
            workload,
            staged_recovery_stopped,
            &STAGED_FILE_SYNC_ORDER,
            deadline.min(Instant::now() + SENSOR_FILE_SYNC_TIMEOUT),
        )
        .await;
    }

    async fn drain_sensor_file_states(
        &self,
        sensor: &Sensor,
        workload: &OwnedSensorWorkload,
        staged_recovery_stopped: Option<&CancellationToken>,
        states: &[ArtifactBodyState],
        deadline: Instant,
    ) -> bool {
        if Instant::now() >= deadline {
            warn!(sensor_ref = %sensor.r#ref, "Staged file synchronization budget was exhausted");
            return false;
        }
        if let Some(stopped) = staged_recovery_stopped {
            if timeout_at(deadline, stopped.cancelled()).await.is_err() {
                warn!(sensor_ref = %sensor.r#ref, "Staged file recovery did not stop before drain cutoff");
                return false;
            }
        }
        let drain = async {
            for &state in states {
                self.attempt_staged_sensor_files(sensor, workload, None, state, true)
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        match timeout_at(deadline, drain).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                warn!(sensor_ref = %sensor.r#ref, %error, "Could not list staged files during drain");
                false
            }
            Err(_) => {
                warn!(sensor_ref = %sensor.r#ref, "Staged file synchronization timed out");
                false
            }
        }
    }

    async fn recover_staged_sensor_files(
        &self,
        sensor: &Sensor,
        workload: &OwnedSensorWorkload,
        created_before: DateTime<Utc>,
    ) {
        let mut retry_delay = SENSOR_FILE_RECOVERY_RETRY_INITIAL;
        loop {
            let result = async {
                let mut retry_needed = false;
                for state in STAGED_FILE_SYNC_ORDER {
                    retry_needed |= self
                        .attempt_staged_sensor_files(
                            sensor,
                            workload,
                            Some(created_before),
                            state,
                            false,
                        )
                        .await?;
                }
                Ok::<_, anyhow::Error>(retry_needed)
            }
            .await;
            match result {
                Ok(false) => return,
                Ok(true) => {}
                Err(error) => {
                    warn!(sensor_ref = %sensor.r#ref, %error, "Could not list staged files for recovery")
                }
            }
            tokio::time::sleep(retry_delay).await;
            retry_delay = (retry_delay * 2).min(SENSOR_FILE_RECOVERY_RETRY_MAX);
        }
    }

    async fn attempt_staged_sensor_files(
        &self,
        sensor: &Sensor,
        workload: &OwnedSensorWorkload,
        created_before: Option<DateTime<Utc>>,
        body_state: ArtifactBodyState,
        draining: bool,
    ) -> Result<bool> {
        use sqlx::Connection;

        const PAGE_SIZE: i64 = 64;
        let cursor_key = (sensor.id, body_state);
        let last_attempt = self
            .inner
            .staged_file_cursors
            .lock()
            .await
            .get(&cursor_key)
            .copied()
            .unwrap_or(0);
        let mut retry_needed = false;
        // Resume after the last attempted file, then wrap once so an interrupted
        // transfer cannot keep all later files waiting.
        for (mut after_id, through_id) in [(last_attempt, Id::MAX), (0, last_attempt)] {
            while after_id < through_id {
                let versions = timeout(SENSOR_FILE_LOOKUP_TIMEOUT, async {
                    // A timed-out read owns no committed effects. Dispose its
                    // checkout immediately so shutdown can use the pool slot.
                    let mut session =
                        attune_common::db::SessionLease::acquire_autocommit(&self.inner.db).await?;
                    let mut tx = session.begin().await?;
                    let current =
                        SensorWorkloadRepository::is_current_fence_in(&mut tx, workload.fence())
                            .await?;
                    tx.commit().await?;
                    let versions = if current {
                        ArtifactVersionRepository::find_sensor_file_delivery_candidates(
                            &mut *session,
                            &sensor.r#ref,
                            created_before,
                            after_id,
                            through_id,
                            PAGE_SIZE,
                            Some(body_state),
                        )
                        .await?
                    } else {
                        Vec::new()
                    };
                    session.release_clean();
                    Ok::<_, attune_common::Error>(versions)
                })
                .await
                .context("Timed out listing staged files")??;
                let Some(last) = versions.last() else { break };
                after_id = last.id;
                retry_needed |= self
                    .sync_staged_sensor_files(sensor, workload, &versions, body_state, draining)
                    .await;
                if versions.len() < PAGE_SIZE as usize {
                    break;
                }
            }
        }
        self.inner
            .staged_file_cursors
            .lock()
            .await
            .remove(&cursor_key);
        Ok(retry_needed)
    }

    async fn sync_staged_sensor_files(
        &self,
        sensor: &Sensor,
        workload: &OwnedSensorWorkload,
        versions: &[attune_common::models::ArtifactVersion],
        body_state: ArtifactBodyState,
        draining: bool,
    ) -> bool {
        let base_dir = self.inner.artifact_transport.base_dir();
        let staging = VolumeTransport::new(base_dir);
        let mut synced_count = 0usize;
        let mut retry_needed = false;

        for version in versions {
            // Record the attempt before I/O so cancelling a slow file leaves
            // the next pass positioned after it.
            self.inner
                .staged_file_cursors
                .lock()
                .await
                .insert((sensor.id, body_state), version.id);
            let Some(file_path) = version.file_path.as_deref() else {
                continue;
            };
            let shared_slot = self.inner.staged_file_recovery_slots.acquire();
            let permit = if draining {
                tokio::select! {
                    biased;
                    permit = shared_slot => permit,
                    permit = self.inner.staged_file_drain_slot.acquire() => permit,
                }
            } else {
                shared_slot.await
            };
            let Ok(_slot) = permit else {
                return true;
            };
            let transfer = async {
                let staging_exists = timeout(
                    SENSOR_FILE_UPLOAD_IDLE_TIMEOUT,
                    staging.file_exists(file_path),
                )
                .await
                .context("Local staging check exceeded its idle timeout")?;
                match staging_exists {
                    Ok(true) => {}
                    Ok(false) => return Ok(false),
                    Err(attune_common::Error::Io(message))
                        if message.contains("No such file or directory") =>
                    {
                        return Ok(false)
                    }
                    Err(error) => return Err(error).context("Could not check local staging"),
                }
                let delivery = SensorFileDelivery {
                    sensor_id: sensor.id,
                    sensor_ref: sensor.r#ref.clone(),
                    fence: workload.fence(),
                    version: version.id,
                };
                let transport = self
                    .inner
                    .api_client
                    .staged_file_transport(&delivery, base_dir, SENSOR_FILE_UPLOAD_IDLE_TIMEOUT)
                    .context("Could not authorize delivery")?;
                if body_state == ArtifactBodyState::Ready {
                    let size = version
                        .size_bytes
                        .and_then(|size| u64::try_from(size).ok())
                        .context("Published staged file has no valid size")?;
                    let digest = version
                        .sha256
                        .as_deref()
                        .context("Published staged file has no digest")?;
                    if !transport
                        .complete_ready_staged_file(file_path, size, digest)
                        .await
                        .context("Could not confirm published staged file")?
                    {
                        return Ok(false);
                    }
                } else {
                    if !transport
                        .recover_staged_file(file_path, version.content_type.as_deref())
                        .await
                        .context("Could not recover staged file")?
                    {
                        return Ok(false);
                    }
                }
                timeout(
                    SENSOR_FILE_UPLOAD_IDLE_TIMEOUT,
                    staging.delete_file(file_path),
                )
                .await
                .context("Local staging cleanup exceeded its idle timeout")?
                .context("Could not remove local staging")?;
                Ok::<_, anyhow::Error>(true)
            };
            match transfer.await {
                Ok(true) => synced_count += 1,
                Ok(false) => {}
                Err(error) => {
                    retry_needed = true;
                    warn!(sensor_ref = %sensor.r#ref, version = version.id, %file_path, error = %format_args!("{error:#}"), "Staged file synchronization failed");
                }
            }
        }
        if synced_count > 0 {
            info!(
                "Synced {} local file-backed artifact version(s) for sensor '{}' to {} transport",
                synced_count,
                sensor.r#ref,
                self.inner.artifact_transport.transport_mode(),
            );
        }
        retry_needed
    }

    /// Resolve a sensor's `runtime_version_constraint` against the locally
    /// available runtime versions for this sensor service instance.
    ///
    /// Returns `(execution_config_override, env_dir_suffix, version_string)`:
    /// - When the sensor declares no constraint AND the runtime has no
    ///   registered versions, both are `None` and the parent runtime's
    ///   config is used as-is.
    /// - When the sensor declares a constraint and a matching version is
    ///   available locally, returns the selected version and per-version env
    ///   suffix (e.g., `"python-3.12"`).
    /// - When the sensor declares a constraint but no compatible version is
    ///   available locally, returns an error so this sensor service refuses
    ///   to start the sensor (allowing another sensor worker with a matching
    ///   version to pick it up).
    async fn resolve_runtime_version(
        &self,
        runtime: &attune_common::models::Runtime,
        sensor: &Sensor,
        pinned_versions: Option<&[attune_common::models::RuntimeVersion]>,
    ) -> Result<(
        Option<attune_common::models::RuntimeVersion>,
        Option<String>,
    )> {
        let constraint = sensor.runtime_version_constraint.as_deref();

        // Load all registered versions for this runtime.
        let versions = match pinned_versions {
            Some(versions) => versions.to_vec(),
            None => RuntimeVersionRepository::find_by_runtime(&self.inner.db, runtime.id)
                .await
                .map_err(|e| {
                    anyhow!(
                        "Failed to load runtime versions for runtime '{}' (id {}): {}",
                        runtime.name,
                        runtime.id,
                        e
                    )
                })?,
        };

        if versions.is_empty() {
            if constraint.is_some() {
                return Err(anyhow!(
                    "Sensor '{}' declares runtime_version_constraint '{}' but runtime '{}' \
                     has no registered versions; refusing to start.",
                    sensor.r#ref,
                    constraint.unwrap_or(""),
                    runtime.name,
                ));
            }
            return Ok((None, None));
        }

        let versions = versions
            .into_iter()
            .filter(|version| {
                attune_common::runtime_lifecycle::validate_version_mode(
                    &runtime.execution_config,
                    &version.execution_config,
                )
                .is_ok()
            })
            .collect();

        // Filter to versions actually available on THIS sensor worker.
        let local_versions = self
            .filter_versions_for_local_worker(runtime, versions)
            .await;

        match select_best_version(&local_versions, constraint) {
            Some(selected) => {
                let rt_name = runtime.name.to_lowercase();
                let env_suffix = format!("{}-{}", rt_name, selected.version);
                info!(
                    "Selected runtime version '{}' (id {}) for sensor '{}' \
                     (constraint: {}, runtime: '{}'). Env dir suffix: '{}'",
                    selected.version,
                    selected.id,
                    sensor.r#ref,
                    constraint.unwrap_or("none"),
                    runtime.name,
                    env_suffix,
                );
                Ok((Some(selected.clone()), Some(env_suffix)))
            }
            None => {
                if let Some(c) = constraint {
                    Err(anyhow!(
                        "No locally available runtime version matches constraint '{}' for \
                         sensor '{}' (runtime: '{}'); refusing to start. Another sensor worker \
                         with a matching version may pick it up.",
                        c,
                        sensor.r#ref,
                        runtime.name,
                    ))
                } else {
                    debug!(
                        "No default or available version found for runtime '{}'. \
                         Using parent runtime config for sensor '{}'.",
                        runtime.name, sensor.r#ref,
                    );
                    Ok((None, None))
                }
            }
        }
    }

    /// Filter a list of registered runtime versions down to the ones actually
    /// present on this sensor worker, based on `worker.capabilities.runtime_versions`
    /// (populated at registration time from agent runtime detection).
    async fn filter_versions_for_local_worker(
        &self,
        runtime: &attune_common::models::Runtime,
        versions: Vec<attune_common::models::RuntimeVersion>,
    ) -> Vec<attune_common::models::RuntimeVersion> {
        let worker_id = self.inner.worker_id.load(Ordering::SeqCst);
        if worker_id == 0 {
            warn!(
                "Sensor manager has no worker_id assigned; cannot filter runtime versions for '{}'. \
                 Falling back to all registered versions.",
                runtime.name,
            );
            return versions;
        }

        let worker = match WorkerRepository::find_by_id(&self.inner.db, worker_id).await {
            Ok(Some(w)) => w,
            Ok(None) => {
                warn!(
                    "Sensor worker {} not found in DB while resolving runtime versions for '{}'; \
                     using all registered versions as fallback.",
                    worker_id, runtime.name,
                );
                return versions;
            }
            Err(e) => {
                warn!(
                    "Failed to load sensor worker {} while resolving runtime versions for '{}': {}. \
                     Using all registered versions as fallback.",
                    worker_id, runtime.name, e,
                );
                return versions;
            }
        };

        let advertised = Self::worker_runtime_versions_for_runtime(&worker, runtime);
        if advertised.is_empty() {
            warn!(
                "Sensor worker {} does not advertise local runtime versions for '{}'.",
                worker.name, runtime.name,
            );
            return Vec::new();
        }

        versions
            .into_iter()
            .filter(|v| Self::version_matches_worker(v, &advertised))
            .map(|mut version| {
                version.available = true;
                version
            })
            .collect()
    }

    /// Extract the list of locally-detected version strings for `runtime`
    /// from a worker's `capabilities.runtime_versions` (or fall back to
    /// `capabilities.detected_interpreters`).
    fn worker_runtime_versions_for_runtime(
        worker: &attune_common::models::Worker,
        runtime: &attune_common::models::Runtime,
    ) -> Vec<String> {
        if runtime.execution_config.get("lifecycle").is_some() {
            return attune_common::runtime_lifecycle::available_versions(
                worker.capabilities.as_ref(),
                runtime,
            );
        }
        let mut versions = Vec::new();
        let candidate_runtime_names: Vec<String> = runtime
            .aliases
            .iter()
            .map(|alias| normalize_runtime_name(alias))
            .chain(std::iter::once(normalize_runtime_name(&runtime.name)))
            .collect();

        let Some(capabilities) = worker
            .capabilities
            .as_ref()
            .and_then(|value| value.as_object())
        else {
            return versions;
        };

        if let Some(runtime_versions) = capabilities.get("runtime_versions") {
            if let Some(map) = runtime_versions.as_object() {
                for runtime_name in &candidate_runtime_names {
                    if let Some(values) = map.get(runtime_name).and_then(|v| v.as_array()) {
                        versions.extend(
                            values
                                .iter()
                                .filter_map(|v| v.as_str().map(ToOwned::to_owned)),
                        );
                    }
                }
            }
        }

        if versions.is_empty() {
            if let Some(detected) = capabilities
                .get("detected_interpreters")
                .and_then(|v| v.as_array())
            {
                for interp in detected {
                    let Some(name) = interp.get("name").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if !candidate_runtime_names
                        .iter()
                        .any(|c| c == &normalize_runtime_name(name))
                    {
                        continue;
                    }
                    if let Some(version) = interp.get("version").and_then(|v| v.as_str()) {
                        versions.push(version.to_string());
                    }
                }
            }
        }

        versions
    }

    /// True if the registered `RuntimeVersion` matches one of the worker's
    /// advertised version strings (using the same lenient prefix match the
    /// action worker uses).
    fn version_matches_worker(
        version: &attune_common::models::RuntimeVersion,
        advertised: &[String],
    ) -> bool {
        advertised.iter().any(|advertised| {
            attune_common::version_matching::runtime_version_matches_worker(version, advertised)
        })
    }

    /// Check if a sensor has active rules across any of its triggers
    async fn sensor_has_active_rules(&self, sensor_id: Id) -> Result<bool> {
        let count = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*)
            FROM rule r
            JOIN trigger t ON r.trigger = t.id
            WHERE t.sensor = $1
              AND r.effective_enabled
              AND t.effective_enabled
              AND r.retired_at IS NULL
              AND t.retired_at IS NULL
            "#,
        )
        .bind(sensor_id)
        .fetch_one(&self.inner.db)
        .await?;

        Ok(count > 0)
    }

    async fn sensor_should_run(&self, sensor: &Sensor) -> Result<bool> {
        Ok(sensor.has_transport_demand() || self.sensor_has_active_rules(sensor.id).await?)
    }

    /// Get count of active rules across all triggers for a sensor
    async fn sensor_active_rule_count(&self, sensor_id: Id) -> Result<i64> {
        Ok(SensorAdmissionRepository::count_active_rules(&self.inner.db, sensor_id).await?)
    }

    fn schedule_sensor_token_rotation(
        &self,
        sensor_id: Id,
        sensor_ref: String,
        expires_at: DateTime<Utc>,
        rotation: Arc<SensorTokenRotation>,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            let delay = sensor_token_rotation_delay(Utc::now(), expires_at);
            debug!(
                "Scheduled token rotation for sensor {} in {}s (expires: {})",
                sensor_ref,
                delay.as_secs(),
                expires_at
            );
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = rotation.cancellation.cancelled() => return,
            }
            manager
                .rotate_sensor_token(sensor_id, sensor_ref, expires_at, rotation)
                .await;
        });
    }

    fn schedule_sensor_workload_renewal(
        &self,
        sensor_id: Id,
        sensor_ref: String,
        workload: OwnedSensorWorkload,
        mut lease_deadline: Instant,
        rotation: Arc<SensorTokenRotation>,
        renewal: CancellationToken,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            let mut next = Instant::now();
            loop {
                // Leave time for the owned child to exit before another
                // worker can acquire its workload.
                let stop_by = lease_deadline - SENSOR_WORKLOAD_STOP_RESERVE;
                if renewal
                    .run_until_cancelled(tokio::time::sleep_until(next.min(stop_by)))
                    .await
                    .is_none()
                {
                    return;
                }
                if Instant::now() < stop_by {
                    let renew_and_sample = async {
                        let result = SensorWorkloadAdmissionRepository::renew(
                            &manager.inner.db,
                            sensor_id,
                            SensorWorkloadLeaseInput {
                                fence: workload.fence(),
                                lease_seconds: SENSOR_WORKLOAD_LEASE_SECONDS,
                            },
                        )
                        .await?;
                        let RenewEligibleSensorWorkloadOutcome::Renewed(renewed) = result else {
                            return Ok(None);
                        };
                        let mut conn = manager.inner.db.acquire().await?;
                        let sample = Instant::now();
                        let remaining = SensorWorkloadRepository::remaining_lease_ms(
                            &mut conn,
                            renewed.lease_expires_at,
                        )
                        .await?;
                        Ok::<_, attune_common::Error>(Some(
                            sample + Duration::from_millis(remaining),
                        ))
                    };
                    match renewal
                        .run_until_cancelled(timeout_at(stop_by, renew_and_sample))
                        .await
                    {
                        None => return,
                        Some(Ok(Ok(Some(deadline)))) => {
                            lease_deadline = deadline;
                            next = Instant::now() + SENSOR_WORKLOAD_RENEW_INTERVAL;
                            continue;
                        }
                        Some(Ok(Err(error))) => {
                            warn!(sensor_ref, workload = workload.workload_id, %error, "Sensor workload renewal failed");
                            next = Instant::now() + Duration::from_secs(1);
                            continue;
                        }
                        Some(Ok(Ok(None)) | Err(_)) => {}
                    }
                }
                warn!(
                    sensor_ref,
                    workload = workload.workload_id,
                    "Stopping sensor without a confirmed workload renewal"
                );
                manager
                    .stop_sensor_after_lease_loss(sensor_id, &rotation)
                    .await;
                return;
            }
        });
    }

    async fn stop_sensor_after_lease_loss(
        &self,
        sensor_id: Id,
        rotation: &Arc<SensorTokenRotation>,
    ) {
        // A lifecycle operation can be waiting on PostgreSQL. Signal the exact
        // child while the process map still owns it, then settle under the
        // lifecycle lock as usual.
        let exit_pending = {
            let mut sensors = self.inner.sensors.write().await;
            let Some(instance) = sensors
                .get_mut(&sensor_id)
                .filter(|instance| Arc::ptr_eq(&instance.token_rotation, rotation))
            else {
                return;
            };
            rotation.lease_stop_requested.store(true, Ordering::Release);
            instance.cancel_token_rotation();
            instance
                .process_group
                .force_stop(instance.child_process.as_mut());
            instance.pending_exit.is_some()
        };
        if !exit_pending {
            self.stop_current_sensor_rotation(sensor_id, rotation).await;
        }
    }

    async fn token_rotation_is_current(
        &self,
        sensor_id: Id,
        rotation: &Arc<SensorTokenRotation>,
    ) -> bool {
        self.inner
            .sensors
            .read()
            .await
            .get(&sensor_id)
            .is_some_and(|instance| {
                !rotation.is_cancelled() && Arc::ptr_eq(&instance.token_rotation, rotation)
            })
    }

    async fn stop_current_sensor_rotation(
        &self,
        sensor_id: Id,
        rotation: &Arc<SensorTokenRotation>,
    ) {
        let _lifecycle_guard = self.inner.lifecycle_gate.read().await;
        let sensor_lock = self.sensor_lifecycle_lock(sensor_id).await;
        let _sensor_guard = sensor_lock.lock().await;
        if let Err(e) = self
            .stop_sensor_if_identity_locked(sensor_id, rotation)
            .await
        {
            warn!(
                "Failed to stop sensor {} during token rotation: {}",
                sensor_id, e
            );
        }
    }

    async fn rotate_sensor_token(
        &self,
        sensor_id: Id,
        sensor_ref: String,
        expires_at: DateTime<Utc>,
        rotation: Arc<SensorTokenRotation>,
    ) {
        let mut retry_attempt = 0;
        loop {
            if !*self.inner.running.read().await
                || !self.token_rotation_is_current(sensor_id, &rotation).await
            {
                return;
            }

            let Some(sensor) = rotation
                .cancellation
                .run_until_cancelled(SensorRepository::find_by_id(&self.inner.db, sensor_id))
                .await
            else {
                return;
            };
            let sensor = match sensor {
                Ok(Some(sensor)) if sensor.enabled => sensor,
                Ok(_) => {
                    self.stop_current_sensor_rotation(sensor_id, &rotation)
                        .await;
                    return;
                }
                Err(e) => {
                    warn!(
                        "Failed to load sensor {} for token rotation: {}",
                        sensor_ref, e
                    );
                    if !self
                        .wait_for_sensor_token_rotation_retry(
                            &sensor_ref,
                            expires_at,
                            retry_attempt,
                            &rotation,
                        )
                        .await
                    {
                        self.stop_current_sensor_rotation(sensor_id, &rotation)
                            .await;
                        return;
                    }
                    retry_attempt = retry_attempt.saturating_add(1);
                    continue;
                }
            };
            let Some(eligibility) = rotation
                .cancellation
                .run_until_cancelled(async {
                    Ok::<_, anyhow::Error>(
                        self.sensor_should_run(&sensor).await?
                            && self.sensor_matches_this_worker(&sensor).await?,
                    )
                })
                .await
            else {
                return;
            };
            match eligibility {
                Ok(true) => {}
                Ok(false) => {
                    self.stop_current_sensor_rotation(sensor_id, &rotation)
                        .await;
                    return;
                }
                Err(e) => {
                    warn!(
                        "Failed to verify sensor {} eligibility for token rotation: {}",
                        sensor_ref, e
                    );
                    if !self
                        .wait_for_sensor_token_rotation_retry(
                            &sensor_ref,
                            expires_at,
                            retry_attempt,
                            &rotation,
                        )
                        .await
                    {
                        self.stop_current_sensor_rotation(sensor_id, &rotation)
                            .await;
                        return;
                    }
                    retry_attempt = retry_attempt.saturating_add(1);
                    continue;
                }
            }

            if !self.token_rotation_is_current(sensor_id, &rotation).await {
                return;
            }

            info!(
                "Rotating managed sensor token for {} with a new process generation",
                sensor_ref
            );
            if let Err(e) = self
                .restart_sensor_for_token_rotation(sensor_id, &rotation)
                .await
            {
                warn!(
                    "Controlled token-rotation restart failed for sensor {}: {}",
                    sensor_ref, e
                );
                if self.token_rotation_is_current(sensor_id, &rotation).await {
                    if self
                        .wait_for_sensor_token_rotation_retry(
                            &sensor_ref,
                            expires_at,
                            retry_attempt,
                            &rotation,
                        )
                        .await
                    {
                        retry_attempt = retry_attempt.saturating_add(1);
                        continue;
                    }
                    self.stop_current_sensor_rotation(sensor_id, &rotation)
                        .await;
                }
            }
            return;
        }
    }

    async fn restart_sensor_for_token_rotation(
        &self,
        sensor_id: Id,
        rotation: &Arc<SensorTokenRotation>,
    ) -> Result<()> {
        let shutdown = self.inner.shutdown.lock().await.clone();
        let Some(_lifecycle_guard) = shutdown
            .run_until_cancelled(self.inner.lifecycle_gate.read())
            .await
        else {
            return Ok(());
        };
        let sensor_lock = self.sensor_lifecycle_lock(sensor_id).await;
        let Some(_sensor_guard) = shutdown.run_until_cancelled(sensor_lock.lock()).await else {
            return Ok(());
        };

        if !*self.inner.running.read().await {
            return Ok(());
        }

        // Cancel database waits before removing the child. After removal the
        // shutdown path must retain ownership through teardown or handoff.
        let Some(latest) = shutdown
            .run_until_cancelled(async {
                let latest = SensorRepository::find_by_id(&self.inner.db, sensor_id)
                    .await?
                    .filter(|sensor| sensor.enabled);
                let Some(latest) = latest else {
                    return Ok::<_, anyhow::Error>(None);
                };
                let desired =
                    SensorWorkloadRepository::current_launch_revision(&self.inner.db, sensor_id)
                        .await?;
                if !self
                    .inner
                    .sensors
                    .read()
                    .await
                    .get(&sensor_id)
                    .is_some_and(|instance| Some(instance.launch_revision) == desired)
                    || !self.sensor_should_run(&latest).await?
                    || !self.sensor_matches_this_worker(&latest).await?
                {
                    return Ok(None);
                }
                Ok(Some(latest))
            })
            .await
        else {
            return Ok(());
        };
        let Some(latest) = latest? else {
            return Ok(());
        };

        // Identity and exit ownership are checked under the removal lock.
        let old_instance = {
            let mut sensors = self.inner.sensors.write().await;
            if sensors
                .get(&sensor_id)
                .is_some_and(|instance| instance.pending_exit.is_some())
            {
                return Ok(());
            }
            remove_if_identity(&mut sensors, sensor_id, rotation, |instance| {
                &instance.token_rotation
            })
        };
        let Some(old_instance) = old_instance else {
            return Ok(());
        };
        self.stop_and_settle_removed_sensor(old_instance, None)
            .await?;

        if !*self.inner.running.read().await {
            return Ok(());
        }
        self.start_sensor_locked(latest, false).await
    }

    async fn wait_for_sensor_token_rotation_retry(
        &self,
        sensor_ref: &str,
        expires_at: DateTime<Utc>,
        attempt: u32,
        rotation: &SensorTokenRotation,
    ) -> bool {
        let Ok(remaining) = expires_at.signed_duration_since(Utc::now()).to_std() else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }

        let delay = sensor_token_rotation_retry_delay(attempt, remaining);
        warn!(
            "Retrying managed sensor token renewal for {} in {}s",
            sensor_ref,
            delay.as_secs()
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => Utc::now() < expires_at,
            _ = rotation.cancellation.cancelled() => false,
        }
    }

    /// Stop a sensor
    pub async fn stop_sensor(&self, sensor_id: Id) -> Result<()> {
        let _lifecycle_guard = self.inner.lifecycle_gate.read().await;
        let sensor_lock = self.sensor_lifecycle_lock(sensor_id).await;
        let _sensor_guard = sensor_lock.lock().await;
        self.stop_sensor_locked(sensor_id).await
    }

    async fn stop_sensor_if_identity_locked(
        &self,
        sensor_id: Id,
        identity: &Arc<SensorTokenRotation>,
    ) -> Result<()> {
        let instance = {
            let mut sensors = self.inner.sensors.write().await;
            remove_if_identity(&mut sensors, sensor_id, identity, |instance| {
                &instance.token_rotation
            })
        };
        self.stop_removed_sensor_instance(sensor_id, instance).await
    }

    async fn stop_sensor_locked(&self, sensor_id: Id) -> Result<()> {
        info!("Stopping sensor {}", sensor_id);
        self.confirm_pending_sensor_teardown(sensor_id).await?;

        let instance = {
            let mut sensors = self.inner.sensors.write().await;
            sensors.remove(&sensor_id)
        };

        if instance.is_none() && self.cancel_pending_sensor_restart(sensor_id).await? {
            return Ok(());
        }
        self.stop_removed_sensor_instance(sensor_id, instance).await
    }

    async fn cancel_pending_sensor_restart(&self, sensor_id: Id) -> Result<bool> {
        let (sensor, fence, release_pending) = {
            let mut pending = self.inner.pending_restarts.lock().await;
            let Some(restart) = pending.get_mut(&sensor_id) else {
                return Ok(false);
            };
            restart.cancelled = true;
            restart.deferred_failure = None;
            (
                restart.sensor.clone(),
                restart.fence,
                restart.release_pending,
            )
        };
        // Try both effects so a stuck assignment cannot hide a reaped
        // process. With one connection, the status write gets its own turn.
        let persisted = self
            .persist_stopped_sensor_before_timeout(&sensor, fence)
            .await;
        let released = !release_pending || self.retry_pending_sensor_release(&sensor, fence).await;
        if !persisted {
            return Err(anyhow!("Failed to persist stopped sensor state"));
        }
        if !released {
            return Err(anyhow!("Failed to release stopped sensor workload"));
        }
        self.inner.pending_restarts.lock().await.remove(&sensor_id);
        Ok(true)
    }

    async fn retry_pending_sensor_release(
        &self,
        sensor: &Sensor,
        fence: attune_common::models::SensorWorkloadFence,
    ) -> bool {
        let released = self
            .release_sensor_workload_by(
                &sensor.r#ref,
                fence,
                Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT,
            )
            .await;
        if released {
            let mut pending = self.inner.pending_restarts.lock().await;
            if let Some(restart) = pending
                .get_mut(&sensor.id)
                .filter(|restart| restart.fence == fence)
            {
                restart.release_pending = false;
            }
        }
        released
    }

    async fn stop_removed_sensor_instance(
        &self,
        sensor_id: Id,
        instance: Option<SensorInstance>,
    ) -> Result<()> {
        if let Some(instance) = instance {
            self.stop_and_settle_removed_sensor(instance, None).await?;
            info!("Sensor {} stopped", sensor_id);
        } else {
            warn!("Sensor {} not found in running instances", sensor_id);
        }

        Ok(())
    }

    async fn handle_unexpected_sensor_exit(
        &self,
        exited: ExitedSensorProcess,
        drain_deadline: Instant,
    ) {
        let _lifecycle_guard = self.inner.lifecycle_gate.read().await;
        let sensor_lock = self.sensor_lifecycle_lock(exited.sensor.id).await;
        let _sensor_guard = sensor_lock.lock().await;
        self.handle_unexpected_sensor_exit_locked(exited, drain_deadline)
            .await;
    }

    async fn handle_unexpected_sensor_exit_locked(
        &self,
        exited: ExitedSensorProcess,
        drain_deadline: Instant,
    ) {
        let (workload, renewal, artifact_transport, process_group, recovery_stopped, saved_stderr) = {
            let mut sensors = self.inner.sensors.write().await;
            let Some(instance) = sensors.get_mut(&exited.sensor.id).filter(|instance| {
                Arc::ptr_eq(&instance.token_rotation, &exited.instance_identity)
            }) else {
                return;
            };
            instance.pending_exit = Some(exited.clone());
            instance.cancel_token_rotation();
            (
                instance.workload.clone(),
                instance.workload_renewal.clone(),
                instance.artifact_transport.clone(),
                instance.process_group.clone(),
                instance.staged_recovery_stopped.clone(),
                instance.exit_stderr_excerpt.clone(),
            )
        };
        let deferred = self
            .inner
            .unconfirmed_teardown
            .lock()
            .await
            .contains_key(&exited.sensor.id);
        let group_exit = if deferred {
            process_group.observe_exit().await
        } else {
            process_group.confirm_exit().await
        };
        if let Err(error) = group_exit {
            renewal.cancel();
            self.record_unconfirmed_teardown(&exited.sensor, &process_group, &error)
                .await;
            return;
        }
        self.clear_confirmed_teardown(exited.sensor.id, &process_group)
            .await;
        let log_tasks_closed = {
            let mut sensors = self.inner.sensors.write().await;
            let Some(instance) = sensors.get_mut(&exited.sensor.id) else {
                return;
            };
            instance.start_log_finalization(&self.inner.stopped_sensor_cleanup, drain_deadline);
            instance.log_tasks_closed.clone()
        };
        let shutdown = self.inner.shutdown.lock().await.clone();
        let diagnostics = async {
            if saved_stderr.is_some() {
                return saved_stderr;
            }
            let manager_running = *self.inner.running.read().await;
            if !manager_running {
                None
            } else if exited
                .instance_identity
                .sensitive_logs
                .load(Ordering::Acquire)
            {
                Some("Sensor diagnostics are protected; inspect its authorized runtime logs".into())
            } else {
                let now = Instant::now();
                if now >= drain_deadline {
                    return None;
                }
                timeout_at(
                    drain_deadline.min(now + SENSOR_EXIT_DIAGNOSTICS_TIMEOUT),
                    self.read_sensor_stderr_excerpt(
                        &exited.sensor.r#ref,
                        exited
                            .instance_identity
                            .generation_binding
                            .load(Ordering::Acquire),
                        &artifact_transport,
                    ),
                )
                .await
                .unwrap_or_else(|_| {
                    warn!(sensor_ref = %exited.sensor.r#ref, "Sensor exit diagnostics timed out");
                    None
                })
            }
        };
        let (stderr_excerpt, interrupted) = tokio::join!(
            shutdown.run_until_cancelled(async {
                if let Some(closed) = log_tasks_closed {
                    if timeout_at(drain_deadline, closed.cancelled()).await.is_err() {
                        self.inner.stopped_sensor_cleanup.failed.store(true, Ordering::Release);
                        warn!(sensor_ref = %exited.sensor.r#ref, "Sensor log cleanup exceeded the exit drain cutoff");
                        return Err(());
                    }
                }
                Ok(diagnostics.await)
            }),
            self.sync_sensor_file_artifacts(
                &exited.sensor,
                &workload,
                recovery_stopped.as_ref(),
                drain_deadline
            )
        );
        if interrupted || shutdown.is_cancelled() {
            // The reaped instance is still in the map for the batch shutdown.
            return;
        }
        let Some(Ok(stderr_excerpt)) = stderr_excerpt else {
            return;
        };
        if let Some(excerpt) = &stderr_excerpt {
            // Disposition can be retried after the release revokes log access.
            if let Some(instance) = self
                .inner
                .sensors
                .write()
                .await
                .get_mut(&exited.sensor.id)
                .filter(|instance| Arc::ptr_eq(&instance.token_rotation, &exited.instance_identity))
            {
                instance.exit_stderr_excerpt = Some(excerpt.clone());
            }
        }
        renewal.cancel();
        let Some(released) = shutdown
            .run_until_cancelled(self.release_sensor_workload_by(
                &exited.sensor.r#ref,
                workload.fence(),
                Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT,
            ))
            .await
        else {
            return;
        };

        let demand = self
            .reconciliation_query(
                &shutdown,
                Some(Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT),
                async |connection| {
                    SensorAdmissionRepository::current_demand(connection, exited.sensor.id).await
                },
            )
            .await;
        let (active_rule_count, transport_demand) = match demand {
            Ok(Some((count, transport_demand))) => (active_rule_count_i32(count), transport_demand),
            Err(error) => {
                warn!(sensor_ref = %exited.sensor.r#ref, %error, "Will retry sensor exit demand lookup");
                return;
            }
            Ok(None) => return,
        };

        let instance = {
            let mut sensors = self.inner.sensors.write().await;
            remove_if_identity(
                &mut sensors,
                exited.sensor.id,
                &exited.instance_identity,
                |instance| &instance.token_rotation,
            )
        };
        let Some(instance) = instance else {
            return;
        };
        let Ok(instance) = self.stop_removed_sensor(instance).await else {
            return;
        };
        if shutdown.is_cancelled() || !*self.inner.running.read().await {
            self.handoff_stopped_sensor(instance).await;
            return;
        }
        let disposition = shutdown.run_until_cancelled(async {
            if active_rule_count <= 0 && !transport_demand {
                info!(
                    "Sensor {} exited without rule or transport demand; marking stopped and not restarting",
                    exited.sensor.r#ref
                );
                return Some(if self.persist_stopped_sensor_before_timeout(&exited.sensor, workload.fence()).await {
                    SensorExitDisposition::Finished
                } else {
                    SensorExitDisposition::RetryStoppedState
                });
            }

            Some(SensorExitDisposition::Restart(PendingRestartFailure {
                process_write_fence: None,
                attempt: uuid::Uuid::new_v4(),
                stopped_at: Utc::now(),
                exit_code: exited.exit_code,
                signal: exited.signal,
                stderr_excerpt,
            }))
        }).await;
        let Some(disposition) = disposition.flatten() else {
            self.handoff_stopped_sensor(instance).await;
            return;
        };
        if released && matches!(disposition, SensorExitDisposition::Finished) {
            return;
        }
        let mut pending = self.inner.pending_restarts.lock().await;
        if shutdown.is_cancelled() {
            drop(pending);
            self.handoff_stopped_sensor(instance).await;
            return;
        }
        let deferred_failure = match disposition {
            SensorExitDisposition::Restart(failure) => Some(failure),
            _ => None,
        };
        let restart = deferred_failure.is_some();
        pending.insert(
            exited.sensor.id,
            PendingSensorRestart {
                sensor: exited.sensor.clone(),
                identity: exited.instance_identity.clone(),
                fence: workload.fence(),
                cancelled: !restart,
                release_pending: !released,
                deferred_failure,
            },
        );
        drop(pending);
        if !restart {
            self.inner.reconciliation_notify.notify_one();
            return;
        }
        shutdown
            .run_until_cancelled(self.handle_sensor_restart_failure(
                exited.sensor,
                exited.instance_identity,
                None,
            ))
            .await;
    }

    fn schedule_sensor_restart(
        &self,
        sensor_id: Id,
        identity: Arc<SensorTokenRotation>,
        delay: Duration,
    ) {
        let manager = self.clone();
        // Shutdown joins this task with the stopped generation's local cleanup.
        self.inner.stopped_sensor_cleanup.tasks.spawn(async move {
            let shutdown = manager.inner.shutdown.lock().await.clone();
            if shutdown
                .run_until_cancelled(tokio::time::sleep(delay))
                .await
                .is_some()
            {
                manager
                    .attempt_sensor_restart(sensor_id, identity, &shutdown)
                    .await;
            }
        });
    }

    async fn attempt_sensor_restart(
        &self,
        sensor_id: Id,
        identity: Arc<SensorTokenRotation>,
        shutdown: &CancellationToken,
    ) {
        let Some((_lifecycle_guard, _sensor_guard)) = shutdown
            .run_until_cancelled(async {
                let lifecycle_guard = self.inner.lifecycle_gate.read().await;
                let sensor_guard = self
                    .sensor_lifecycle_lock(sensor_id)
                    .await
                    .lock_owned()
                    .await;
                (lifecycle_guard, sensor_guard)
            })
            .await
        else {
            return;
        };

        if !*self.inner.running.read().await {
            debug!(
                "Skipping sensor {} restart because sensor manager is no longer running",
                sensor_id
            );
            return;
        }

        let pending = self.inner.pending_restarts.lock().await;
        let Some(restart) = pending
            .get(&sensor_id)
            .filter(|restart| !restart.cancelled && Arc::ptr_eq(&restart.identity, &identity))
        else {
            debug!(
                "Skipping sensor {} restart because no failed instance is awaiting restart",
                sensor_id
            );
            return;
        };
        let deferred_failure = restart
            .deferred_failure
            .as_ref()
            .map(|failure| (restart.sensor.clone(), failure.process_write_fence));
        drop(pending);
        if let Some((sensor, fence)) = deferred_failure {
            self.handle_sensor_restart_failure(sensor, identity, fence)
                .await;
            return;
        }

        if self.sensor_instance_running(sensor_id).await {
            debug!(
                "Skipping sensor {} restart because an instance is already running",
                sensor_id
            );
            self.inner.pending_restarts.lock().await.remove(&sensor_id);
            return;
        }

        let worker_id = self.inner.worker_id.load(Ordering::SeqCst);
        let admission = self
            .reconciliation_query(
                shutdown,
                Some(Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT),
                async |connection| {
                    let Some(sensor) =
                        SensorRepository::find_by_id(&mut *connection, sensor_id).await?
                    else {
                        return Ok(None);
                    };
                    let (rules, transport) =
                        SensorAdmissionRepository::current_demand(connection, sensor_id).await?;
                    let demand = rules > 0 || transport;
                    let eligible = demand
                        && worker_id > 0
                        && SensorAdmissionRepository::worker_is_eligible(
                            connection, sensor_id, worker_id,
                        )
                        .await?;
                    Ok(Some((sensor, demand, eligible)))
                },
            )
            .await;
        let (sensor, demand, eligible) = match admission {
            Ok(Some(Some(admission))) => admission,
            Ok(Some(None)) => {
                info!(sensor_id, "Skipping restart because the sensor was deleted");
                self.inner.pending_restarts.lock().await.remove(&sensor_id);
                return;
            }
            Ok(None) => return,
            Err(error) => {
                warn!(sensor_id, %error, "Could not evaluate sensor restart eligibility");
                self.schedule_sensor_restart(sensor_id, identity, sensor_restart_backoff_delay(1));
                return;
            }
        };
        if !demand || !eligible {
            info!(
                sensor_id,
                demand, eligible, "Skipping restart for an ineligible sensor"
            );
            let _ = self.cancel_pending_sensor_restart(sensor_id).await;
            return;
        }

        let release = self
            .inner
            .pending_restarts
            .lock()
            .await
            .get(&sensor_id)
            .filter(|restart| restart.release_pending)
            .map(|restart| restart.fence);
        if let Some(fence) = release {
            if !self.retry_pending_sensor_release(&sensor, fence).await {
                self.schedule_sensor_restart(sensor_id, identity, sensor_restart_backoff_delay(1));
                return;
            }
        }

        info!("Restarting sensor {} after backoff", sensor.r#ref);
        let mut process_write_fence = None;
        match self
            .prepare_sensor_start(sensor.clone(), false, &mut process_write_fence)
            .await
        {
            Ok(()) if self.sensor_instance_running(sensor.id).await => {
                self.inner.pending_restarts.lock().await.remove(&sensor.id);
            }
            Ok(()) => {
                self.schedule_sensor_restart(sensor.id, identity, sensor_restart_backoff_delay(1));
            }
            Err(e) => {
                warn!("Failed to restart sensor {}: {}", sensor.r#ref, e);
                self.handle_sensor_restart_failure(sensor, identity, process_write_fence)
                    .await;
            }
        }
    }

    async fn handle_sensor_restart_failure(
        &self,
        sensor: Sensor,
        identity: Arc<SensorTokenRotation>,
        process_write_fence: Option<SensorWorkloadFence>,
    ) {
        let (fence, failure) = {
            let mut pending = self.inner.pending_restarts.lock().await;
            let Some(restart) = pending
                .get_mut(&sensor.id)
                .filter(|restart| !restart.cancelled && Arc::ptr_eq(&restart.identity, &identity))
            else {
                return;
            };
            let failure = restart
                .deferred_failure
                .get_or_insert_with(|| PendingRestartFailure {
                    process_write_fence,
                    attempt: uuid::Uuid::new_v4(),
                    stopped_at: Utc::now(),
                    exit_code: None,
                    signal: None,
                    stderr_excerpt: Some(
                        "Sensor restart failed; inspect its authorized runtime logs".into(),
                    ),
                })
                .clone();
            (restart.fence, failure)
        };
        if let Err(error) = self.confirm_pending_sensor_teardown(sensor.id).await {
            debug!(sensor_ref = %sensor.r#ref, %error, "Waiting for teardown before settling restart failure");
            self.schedule_sensor_restart(sensor.id, identity, sensor_restart_backoff_delay(1));
            return;
        }
        let worker_id = self.inner.worker_id.load(Ordering::SeqCst);
        if worker_id <= 0 {
            warn!(
                "Cannot persist restart failure for sensor {} because worker_id is unset: {}",
                sensor.r#ref, "protected startup diagnostics"
            );
            self.inner.pending_restarts.lock().await.remove(&sensor.id);
            return;
        }

        let shutdown = self.inner.shutdown.lock().await.clone();
        let (active_rule_count, transport_demand) = match self
            .reconciliation_query(
                &shutdown,
                Some(Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT),
                async |connection| {
                    SensorAdmissionRepository::current_demand(connection, sensor.id).await
                },
            )
            .await
        {
            Ok(Some((count, transport_demand))) => (active_rule_count_i32(count), transport_demand),
            Ok(None) => return,
            Err(e) => {
                warn!(
                    "Failed to count active rules after restart failure for sensor {}: {}",
                    sensor.r#ref, e
                );
                self.schedule_sensor_restart(sensor.id, identity, sensor_restart_backoff_delay(1));
                return;
            }
        };

        if active_rule_count <= 0 && !transport_demand {
            let _ = self.cancel_pending_sensor_restart(sensor.id).await;
            return;
        }

        let process = match self
            .reconciliation_query(
                &shutdown,
                Some(Instant::now() + SENSOR_WORKLOAD_RELEASE_TIMEOUT),
                async |connection| {
                    SensorProcessRepository::find_by_sensor_and_worker(
                        connection, sensor.id, worker_id,
                    )
                    .await
                },
            )
            .await
        {
            Ok(Some(process)) => process,
            Ok(None) => return,
            Err(error) => {
                warn!(sensor_id = sensor.id, %error, "Could not load the sensor restart failure count");
                self.schedule_sensor_restart(sensor.id, identity, sensor_restart_backoff_delay(1));
                return;
            }
        };
        let fence = if let Some(attempted) = failure.process_write_fence.filter(|attempted| {
            process
                .as_ref()
                .and_then(|process| process.meta.get("workload_fence"))
                == Some(&serde_json::json!(attempted))
        }) {
            // The start may have committed despite returning an error. Only
            // adopt a fence written by this attempt on the row we observed.
            if let Some(restart) = self
                .inner
                .pending_restarts
                .lock()
                .await
                .get_mut(&sensor.id)
                .filter(|restart| !restart.cancelled && Arc::ptr_eq(&restart.identity, &identity))
            {
                restart.fence = attempted;
            }
            attempted
        } else {
            fence
        };
        let next_failure_count = process.map_or(1, |process| {
            if process.meta.get("restart_failure_attempt")
                == Some(&serde_json::json!(failure.attempt))
            {
                process.consecutive_failures
            } else {
                process.consecutive_failures.saturating_add(1)
            }
        });
        let backoff_delay = sensor_restart_backoff_delay(next_failure_count);
        let next_restart_at = Utc::now() + duration_to_chrono(backoff_delay);
        let stderr_excerpt = failure.stderr_excerpt;

        let process = match self
            .persist_sensor_backoff(
                MarkSensorProcessFailedInput {
                    sensor: sensor.id,
                    worker: worker_id,
                    status: SensorProcessStatus::Backoff,
                    exit_code: failure.exit_code,
                    signal: failure.signal,
                    stopped_at: Some(failure.stopped_at),
                    stderr_excerpt: stderr_excerpt.clone(),
                    active_rule_count,
                    next_restart_at: Some(next_restart_at),
                    workload_fence: Some(fence),
                },
                Some(failure.attempt),
            )
            .await
        {
            Ok(process) => process,
            Err(e) => {
                warn!(
                    "Failed to persist restart backoff for sensor {} on worker {}: {}",
                    sensor.r#ref, worker_id, e
                );
                self.schedule_sensor_restart(sensor.id, identity, sensor_restart_backoff_delay(1));
                return;
            }
        };

        if let Some(restart) = self.inner.pending_restarts.lock().await.get_mut(&sensor.id) {
            restart.deferred_failure = None;
        }
        self.schedule_sensor_restart(sensor.id, identity, backoff_delay);
        if let Some(process) = process {
            self.queue_sensor_failure_alert(
                sensor,
                process,
                transport_demand,
                backoff_delay,
                stderr_excerpt,
            )
            .await;
        }
    }

    async fn queue_sensor_failure_alert(
        &self,
        sensor: Sensor,
        process: SensorProcess,
        transport_demand: bool,
        backoff_delay: Duration,
        stderr_excerpt: Option<String>,
    ) {
        if process.active_rule_count <= 0 && !transport_demand {
            return;
        }
        let shutdown = self.inner.shutdown.lock().await.clone();
        let manager = self.clone();
        self.inner.stopped_sensor_cleanup.tasks.spawn(async move {
            let delivery = manager.maybe_emit_sensor_failure_alert(
                &sensor,
                &process,
                backoff_delay,
                stderr_excerpt.as_deref(),
            );
            if matches!(
                shutdown
                    .run_until_cancelled(timeout(SENSOR_FAILURE_ALERT_TIMEOUT, delivery))
                    .await,
                Some(Err(_))
            ) {
                warn!(sensor_ref = %sensor.r#ref, "Sensor failure alert timed out");
            }
        });
    }

    async fn maybe_emit_sensor_failure_alert(
        &self,
        sensor: &Sensor,
        process: &SensorProcess,
        backoff_delay: Duration,
        stderr_excerpt: Option<&str>,
    ) {
        if process.consecutive_failures < SENSOR_ALERT_FAILURE_THRESHOLD
            || process.last_alerted_failure_count >= process.consecutive_failures
        {
            return;
        }

        let alert = SystemAlert {
            severity: "error".to_string(),
            category: "sensor_process_health".to_string(),
            failure_type: "sensor_process_repeated_failure".to_string(),
            component_type: "sensor".to_string(),
            component_id: Some(sensor.id),
            component_ref: Some(sensor.r#ref.clone()),
            worker_role: Some("sensor".to_string()),
            observed_at: Utc::now(),
            summary: format!(
                "Sensor '{}' failed {} consecutive time(s); restarting after {}s backoff",
                sensor.r#ref,
                process.consecutive_failures,
                backoff_delay.as_secs()
            ),
            details: serde_json::json!({
                "sensor_id": sensor.id,
                "sensor_ref": sensor.r#ref,
                "worker_id": process.worker,
                "worker_name": process.worker_name,
                "process_status": process.status,
                "consecutive_failures": process.consecutive_failures,
                "last_exit_code": process.last_exit_code,
                "last_signal": process.last_signal,
                "backoff_delay_seconds": backoff_delay.as_secs(),
                "next_restart_at": process.next_restart_at,
                "active_rule_count": process.active_rule_count,
                "stderr_excerpt": stderr_excerpt,
            }),
            correlation_id: Some(format!(
                "sensor:{}:worker:{}:repeated_failure",
                sensor.id, process.worker
            )),
        };

        let emit_result = match Connection::connect(&self.inner.mq_url).await {
            Ok(connection) => match Publisher::new(
                &connection,
                PublisherConfig {
                    confirm_publish: true,
                    timeout_secs: 30,
                    exchange: "attune.events".to_string(),
                },
            )
            .await
            {
                Ok(publisher) => emit_core_alert(&self.inner.db, Some(&publisher), alert).await,
                Err(e) => {
                    warn!(
                        "Failed to create alert publisher for sensor {}: {}. Recording alert event without MQ publish.",
                        sensor.r#ref, e
                    );
                    emit_core_alert(&self.inner.db, None, alert).await
                }
            },
            Err(e) => {
                warn!(
                    "Failed to connect to MQ for sensor {} alert: {}. Recording alert event without MQ publish.",
                    sensor.r#ref, e
                );
                emit_core_alert(&self.inner.db, None, alert).await
            }
        };

        match emit_result {
            Ok(Some(_)) => {
                if let Err(e) = SensorProcessRepository::record_alerted(
                    &self.inner.db,
                    RecordSensorProcessAlertedInput {
                        sensor: sensor.id,
                        worker: process.worker,
                        failure_count: process.consecutive_failures,
                        alerted_at: Some(Utc::now()),
                        process_meta: process.meta.clone(),
                    },
                )
                .await
                {
                    warn!(
                        "Failed to record sensor_process alert marker for sensor {} on worker {}: {}",
                        sensor.r#ref, process.worker, e
                    );
                }
            }
            Ok(None) => {}
            Err(e) => {
                warn!(
                    "Failed to emit repeated-failure alert for sensor {} on worker {}: {}",
                    sensor.r#ref, process.worker, e
                );
            }
        }
    }

    /// Handle rule changes (created, enabled, disabled)
    pub async fn handle_rule_change(&self, trigger_id: Id) -> Result<()> {
        info!("Handling rule change for trigger {}", trigger_id);

        // Load the trigger through the repository so column selection stays in
        // sync with the Trigger model as fields are added.
        let trigger = TriggerRepository::find_by_id(&self.inner.db, trigger_id).await?;

        let sensor_id = match trigger.and_then(|t| t.sensor) {
            Some(id) => id,
            None => {
                info!("Trigger {} has no associated sensor, skipping", trigger_id);
                return Ok(());
            }
        };

        // Load the sensor through the repository so column selection stays in
        // sync with the Sensor model.
        if let Some(sensor) = SensorRepository::find_by_id(&self.inner.db, sensor_id).await? {
            if !sensor.enabled {
                if self.sensor_instance_running(sensor.id).await {
                    info!("Stopping disabled sensor {}", sensor.r#ref);
                    if let Err(e) = self.stop_sensor(sensor.id).await {
                        error!("Failed to stop disabled sensor {}: {}", sensor.r#ref, e);
                    }
                }
                return Ok(());
            }

            // Check if sensor is actively running
            let is_running = self.sensor_instance_running(sensor.id).await;

            let should_run = self.sensor_should_run(&sensor).await?;

            match (is_running, should_run) {
                (false, true) => {
                    if !self.sensor_matches_this_worker(&sensor).await? {
                        debug!(
                            "Skipping sensor {} because placement does not match this sensor worker",
                            sensor.r#ref
                        );
                        return Ok(());
                    }
                    // Start sensor
                    info!("Starting sensor {} due to rule change", sensor.r#ref);
                    if let Err(e) = self.start_sensor(sensor, true).await {
                        error!("Failed to start sensor: {}", e);
                    }
                }
                (true, false) => {
                    // Stop sensor
                    info!(
                        "Stopping sensor {} - no rule or transport demand",
                        sensor.r#ref
                    );
                    if let Err(e) = self.stop_sensor(sensor.id).await {
                        error!("Failed to stop sensor: {}", e);
                    }
                }
                (true, true) => {
                    if !self.sensor_matches_this_worker(&sensor).await? {
                        info!(
                            "Stopping sensor {} because placement no longer matches this sensor worker",
                            sensor.r#ref
                        );
                        if let Err(e) = self.stop_sensor(sensor.id).await {
                            error!("Failed to stop sensor after placement mismatch: {}", e);
                        }
                        return Ok(());
                    }
                    info!(
                        "Sensor {} already running; lifecycle message will update trigger instances in-process",
                        sensor.r#ref
                    );
                }
                (false, false) => {
                    // No action needed
                    debug!("Sensor {} - no action needed", sensor.r#ref);
                }
            }
        }

        Ok(())
    }

    /// Monitoring loop to check sensor health
    async fn monitoring_loop(&self, shutdown: CancellationToken) {
        let mut interval = interval(Duration::from_secs(60));

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => {}
            }

            debug!("Sensor manager monitoring check");

            let exited = {
                let mut sensors = self.inner.sensors.write().await;
                if shutdown.is_cancelled() {
                    break;
                }
                let mut exited = Vec::new();

                for (sensor_id, instance) in sensors.iter_mut() {
                    if instance
                        .token_rotation
                        .lease_stop_requested
                        .load(Ordering::Acquire)
                    {
                        continue;
                    }
                    if let Some(child) = instance.child_process.as_mut() {
                        match instance.process_group.try_reap_exited_leader(child) {
                            Ok(Some(exit_status)) => {
                                warn!(
                                    "Sensor {} ({}) exited unexpectedly: {:?}",
                                    instance.sensor_ref, sensor_id, exit_status
                                );
                                instance.cancel_staged_recovery(&self.inner.stopped_sensor_cleanup);
                                instance.cancel_token_rotation();
                                instance.child_process = None;
                                let process = ExitedSensorProcess {
                                    sensor: instance.sensor.clone(),
                                    instance_identity: instance.token_rotation.clone(),
                                    exit_code: exit_status.code(),
                                    signal: exit_signal(&exit_status),
                                };
                                instance.pending_exit = Some(process.clone());
                                exited.push(process);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                warn!(
                                    "Failed to poll sensor {} ({}) process status: {}",
                                    instance.sensor_ref, sensor_id, e
                                );
                            }
                        }
                    } else {
                        let status = instance.status.try_read();
                        if let Ok(status) = status {
                            if status.failed {
                                warn!(
                                    "Sensor {} has failed (failure_count: {})",
                                    sensor_id, status.failure_count
                                );
                            }
                        }
                    }
                }

                exited
            };

            use futures::StreamExt;
            futures::stream::iter(exited)
                .for_each_concurrent(SENSOR_EXIT_HANDLING_CONCURRENCY, |process| {
                    let deadline = Instant::now() + SENSOR_FILE_SYNC_TIMEOUT;
                    self.handle_unexpected_sensor_exit(process, deadline)
                })
                .await;
        }

        info!("Sensor manager monitoring loop stopped");
    }

    async fn lifecycle_reconciliation_loop(&self, shutdown: CancellationToken) {
        let mut interval = interval(SENSOR_RECONCILIATION_INTERVAL);

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = interval.tick() => {}
                _ = self.inner.reconciliation_notify.notified() => {}
            }

            if let Err(e) =
                retry_lifecycle_reconciliation(|| self.reconcile_sensor_lifecycles(&shutdown)).await
            {
                warn!("Sensor lifecycle reconciliation failed: {}", e);
            }
        }

        info!("Sensor lifecycle reconciliation loop stopped");
    }

    async fn reconcile_sensor_lifecycles(&self, shutdown: &CancellationToken) -> Result<()> {
        if shutdown.is_cancelled() {
            return Ok(());
        }
        self.retry_pending_preparations(shutdown, None).await;
        let Some(sensors) = self.load_enabled_sensors(shutdown).await? else {
            return Ok(());
        };
        let enabled_sensor_ids = sensors
            .iter()
            .map(|sensor| sensor.id)
            .collect::<HashSet<_>>();
        let managed_sensor_ids = self.monitored_sensor_ids().await;
        for sensor_id in managed_sensor_ids {
            if !enabled_sensor_ids.contains(&sensor_id) {
                let _lifecycle_guard = self.inner.lifecycle_gate.read().await;
                if shutdown.is_cancelled() {
                    return Ok(());
                }
                let sensor_lock = self.sensor_lifecycle_lock(sensor_id).await;
                let _sensor_guard = sensor_lock.lock().await;
                info!(
                    "Stopping sensor {} during lifecycle reconciliation because it is disabled or deleted",
                    sensor_id
                );
                if let Err(error) = self.stop_sensor_locked(sensor_id).await {
                    error!(
                        "Failed to stop disabled or deleted sensor during reconciliation: {}",
                        error
                    );
                }
            }
        }
        let worker_id = self.inner.worker_id.load(Ordering::SeqCst);
        let Some(eligibility_by_sensor) = self
            .reconciliation_query(shutdown, None, async |connection| {
                SensorAdmissionRepository::worker_eligibility_by_sensor(
                    connection, &sensors, worker_id,
                )
                .await
            })
            .await?
        else {
            return Ok(());
        };

        for sensor in sensors {
            let _lifecycle_guard = self.inner.lifecycle_gate.read().await;
            if shutdown.is_cancelled() {
                return Ok(());
            }
            let sensor_lock = self.sensor_lifecycle_lock(sensor.id).await;
            let _sensor_guard = sensor_lock.lock().await;
            let (registered, pending_exit) = self
                .inner
                .sensors
                .read()
                .await
                .get(&sensor.id)
                .map_or((false, None), |instance| {
                    (true, instance.pending_exit.clone())
                });
            if let Some(exited) = pending_exit {
                self.handle_unexpected_sensor_exit_locked(
                    exited,
                    Instant::now() + SENSOR_FILE_SYNC_TIMEOUT,
                )
                .await;
                continue;
            }
            let registered_teardown = registered
                && self
                    .inner
                    .unconfirmed_teardown
                    .lock()
                    .await
                    .contains_key(&sensor.id);
            let teardown = if registered_teardown {
                self.stop_sensor_locked(sensor.id).await
            } else {
                self.confirm_pending_sensor_teardown(sensor.id).await
            };
            if let Err(error) = teardown {
                warn!(sensor_ref = %sensor.r#ref, %error, "Sensor teardown remains pending");
                continue;
            }
            let is_running = self.sensor_instance_running(sensor.id).await;
            let admission = eligibility_by_sensor.get(&sensor.id).ok_or_else(|| {
                anyhow!(
                    "Sensor admission batch omitted enabled sensor {} ({})",
                    sensor.r#ref,
                    sensor.id
                )
            })?;
            let should_run = admission.active_rule_count > 0 || sensor.has_transport_demand();
            let restart_pending = self
                .inner
                .pending_restarts
                .lock()
                .await
                .get(&sensor.id)
                .map(|restart| restart.cancelled);
            if let Some(cancelled) = restart_pending {
                if cancelled || !should_run || !admission.eligible {
                    if let Err(error) = self.stop_sensor_locked(sensor.id).await {
                        warn!(sensor_ref = %sensor.r#ref, %error, "Failed to stop a pending sensor restart");
                    }
                }
                continue;
            }

            if is_running && should_run && admission.eligible {
                let Some(desired) = self
                    .reconciliation_query(shutdown, None, async |connection| {
                        SensorWorkloadRepository::current_launch_revision(connection, sensor.id)
                            .await
                    })
                    .await?
                else {
                    return Ok(());
                };
                let definition_changed = self
                    .inner
                    .sensors
                    .read()
                    .await
                    .get(&sensor.id)
                    .is_some_and(|instance| Some(instance.launch_revision) != desired);
                if definition_changed {
                    info!(
                        "Restarting sensor {} during lifecycle reconciliation because its launch revision changed",
                        sensor.r#ref
                    );
                    if let Err(error) = self.stop_sensor_locked(sensor.id).await {
                        warn!(sensor_ref = %sensor.r#ref, %error, "Could not finish sensor stop before restarting");
                        continue;
                    }
                    let sensor_id = sensor.id;
                    if let Err(error) = self.start_sensor_locked(sensor, true).await {
                        error!(sensor_id, %error, "Failed to restart sensor during reconciliation");
                    }
                }
                continue;
            }

            match (is_running, should_run) {
                (false, true) => {
                    if self.inner.sensors.read().await.contains_key(&sensor.id) {
                        debug!(
                            "Skipping reconciled start for sensor {} while its failure restart is pending",
                            sensor.r#ref
                        );
                        continue;
                    }
                    if !admission.eligible {
                        debug!(
                            "Skipping reconciled start for sensor {} because placement does not match this sensor worker",
                            sensor.r#ref
                        );
                        continue;
                    }

                    info!(
                        "Starting sensor {} during lifecycle reconciliation",
                        sensor.r#ref
                    );
                    let sensor_id = sensor.id;
                    if let Err(error) = self.start_sensor_locked(sensor, true).await {
                        error!(sensor_id, %error, "Failed to start sensor during reconciliation");
                    }
                }
                (true, false) => {
                    info!(
                        "Stopping sensor {} during lifecycle reconciliation - no rule or transport demand",
                        sensor.r#ref
                    );
                    if let Err(e) = self.stop_sensor_locked(sensor.id).await {
                        error!("Failed to stop sensor during reconciliation: {}", e);
                    }
                }
                (true, true) => {
                    info!(
                        "Stopping sensor {} during lifecycle reconciliation because placement no longer matches",
                        sensor.r#ref
                    );
                    if let Err(e) = self.stop_sensor_locked(sensor.id).await {
                        error!(
                            "Failed to stop placement-mismatched sensor during reconciliation: {}",
                            e
                        );
                    }
                }
                (false, false) => {}
            }
        }

        Ok(())
    }

    /// Handle a pack change event — restart any sensors belonging to this pack.
    ///
    /// Called when `pack.registered` fires, indicating that pack files may have
    /// been updated. Any running sensors for this pack are stopped and restarted
    /// so they pick up the new files.
    pub async fn handle_pack_change(&self, pack_ref: &str) -> Result<()> {
        info!("Handling pack change for pack '{}'", pack_ref);

        let pack = PackRepository::find_by_ref(&self.inner.db, pack_ref)
            .await?
            .ok_or_else(|| anyhow!("Changed pack '{}' is not registered", pack_ref))?;
        for sensor in SensorRepository::find_by_pack(&self.inner.db, pack.id).await? {
            SensorWorkloadRepository::refresh_default_for_sensor(&self.inner.db, sensor.id).await?;
        }

        let sensors = self.inner.sensors.read().await;
        let affected_ids: Vec<Id> = sensors
            .iter()
            .filter(|(_, inst)| inst.sensor.pack_ref.as_deref() == Some(pack_ref))
            .map(|(id, _)| *id)
            .collect();
        drop(sensors);

        if affected_ids.is_empty() {
            info!(
                "No running sensors for pack '{}', nothing to restart",
                pack_ref
            );
            return Ok(());
        }

        info!(
            "Restarting {} sensor(s) for updated pack '{}'",
            affected_ids.len(),
            pack_ref,
        );

        for sensor_id in &affected_ids {
            if let Err(e) = self.stop_sensor(*sensor_id).await {
                warn!(
                    "Failed to stop sensor {} for pack restart: {}",
                    sensor_id, e
                );
            }
        }

        // Re-trigger reconciliation to restart sensors from the database
        self.reconcile_sensors().await;

        Ok(())
    }

    /// Handle a pack deleted event — stop any sensors belonging to this pack.
    pub async fn handle_pack_deleted(
        &self,
        pack_id: Id,
        pack_ref: &str,
        runtime_environment_paths: &[String],
        release_digests: &[String],
    ) -> Result<()> {
        info!("Handling pack deletion for pack '{}'", pack_ref);

        // Exclude local starts throughout the teardown and cache removal. Release
        // the database connection while stopping children, then check for a
        // reinstall again under the catalog lock before removing any files.
        let lifecycle_guard = self.inner.lifecycle_gate.write().await;
        let Some(deletion_tx) = self.lock_deleted_pack(pack_id, pack_ref).await? else {
            return Ok(());
        };
        deletion_tx.commit().await?;

        let mut affected_ids: HashSet<Id> = self
            .inner
            .sensors
            .read()
            .await
            .iter()
            .filter(|(_, inst)| inst.sensor.pack_ref.as_deref() == Some(pack_ref))
            .map(|(id, _)| *id)
            .collect();
        affected_ids.extend(
            self.inner
                .unconfirmed_teardown
                .lock()
                .await
                .iter()
                .filter(|(_, pending)| pending.pack_ref.as_deref() == Some(pack_ref))
                .map(|(id, _)| *id),
        );
        let mut incomplete = false;
        for sensor_id in affected_ids {
            if let Err(error) = self.stop_sensor_locked(sensor_id).await {
                warn!(sensor_id, pack_ref, %error, "Sensor teardown for deleted pack is incomplete");
                incomplete = true;
            }
        }
        // Shutdown retains unconfirmed children before removing their
        // stopping marker. Check both in that handoff's observation order.
        let stopping = self
            .inner
            .stopping_sensors
            .lock()
            .unwrap()
            .values()
            .any(|pack| pack.as_deref() == Some(pack_ref));
        if incomplete
            || stopping
            || self
                .inner
                .unconfirmed_teardown
                .lock()
                .await
                .values()
                .any(|pending| pending.pack_ref.as_deref() == Some(pack_ref))
            || self
                .inner
                .pending_preparations
                .lock()
                .unwrap()
                .values()
                .any(|pending| pending.pack_ref.as_deref() == Some(pack_ref))
        {
            drop(lifecycle_guard);
            tokio::time::sleep(RUNTIME_ENVIRONMENT_CLEANUP_RETRY_DELAY).await;
            return Err(anyhow!("Pack {pack_ref} still has sensor teardown pending"));
        }

        let Some(deletion_tx) = self.lock_deleted_pack(pack_id, pack_ref).await? else {
            return Ok(());
        };

        let runtime_root = std::path::Path::new(&self.inner.runtime_envs_dir);
        let recorded_paths = runtime_environment_paths
            .iter()
            .map(|path| {
                let relative = std::path::Path::new(path);
                if relative.is_absolute() {
                    return Err(anyhow!(
                        "PackDeleted runtime environment paths must be relative"
                    ));
                }
                Ok(runtime_root.join(relative))
            })
            .collect::<Result<Vec<_>>>()?;
        if let Err(error) = purge_pack_runtime_environments(runtime_root, pack_ref, &recorded_paths)
        {
            deletion_tx.rollback().await?;
            drop(lifecycle_guard);
            tokio::time::sleep(RUNTIME_ENVIRONMENT_CLEANUP_RETRY_DELAY).await;
            return Err(error.into());
        }
        self.inner.pack_transport.remove_pack(pack_ref).await?;
        self.inner
            .pack_transport
            .remove_pack_releases(pack_ref, release_digests)
            .await?;
        deletion_tx.commit().await?;

        Ok(())
    }

    async fn lock_deleted_pack(
        &self,
        pack_id: Id,
        pack_ref: &str,
    ) -> Result<Option<sqlx::Transaction<'static, sqlx::Postgres>>> {
        let mut tx = self.inner.db.begin().await?;
        PackRepository::acquire_mutation_lock(&mut tx, pack_ref).await?;
        if let Some(current_pack) = PackRepository::find_by_ref(&mut *tx, pack_ref).await? {
            warn!(
                deleted_pack_id = pack_id,
                current_pack_id = current_pack.id,
                pack_ref,
                "Ignoring stale pack.deleted event after pack ref was reinstalled"
            );
            tx.commit().await?;
            return Ok(None);
        }
        Ok(Some(tx))
    }

    /// Reconcile the running sensor set against the database.
    ///
    /// Loads enabled sensors with rule or transport demand and starts any that
    /// are not already running.
    async fn reconcile_sensors(&self) {
        let shutdown = self.inner.shutdown.lock().await.clone();
        let sensors = match self.load_enabled_sensors(&shutdown).await {
            Ok(Some(sensors)) => sensors,
            Ok(None) => return,
            Err(e) => {
                warn!("Failed to load sensors for reconciliation: {}", e);
                return;
            }
        };

        for sensor in sensors {
            // Skip sensors already running
            if self.sensor_instance_running(sensor.id).await {
                continue;
            }

            match self.sensor_should_run(&sensor).await {
                Ok(true) => {
                    match self.sensor_matches_this_worker(&sensor).await {
                        Ok(true) => {}
                        Ok(false) => {
                            debug!(
                                "Reconcile: skipping sensor {} because placement does not match this sensor worker",
                                sensor.r#ref
                            );
                            continue;
                        }
                        Err(e) => {
                            warn!(
                                "Reconcile: failed to evaluate placement for sensor {}: {}",
                                sensor.r#ref, e
                            );
                            continue;
                        }
                    }
                    info!("Reconcile: starting sensor {}", sensor.r#ref);
                    if let Err(e) = self.start_sensor(sensor, true).await {
                        warn!("Reconcile: failed to start sensor: {}", e);
                    }
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(
                        "Reconcile: failed to check demand for sensor {}: {}",
                        sensor.r#ref, e,
                    );
                }
            }
        }
    }

    async fn sensor_matches_this_worker(&self, sensor: &Sensor) -> Result<bool> {
        let worker_id = self.inner.worker_id.load(Ordering::SeqCst);
        if worker_id <= 0 {
            return Ok(false);
        }
        let mut connection = self.inner.db.acquire().await?;
        Ok(
            SensorAdmissionRepository::worker_is_eligible(&mut connection, sensor.id, worker_id)
                .await?,
        )
    }

    /// Get count of active sensors
    pub async fn active_count(&self) -> usize {
        let sensors = self.inner.sensors.read().await;
        Self::count_active_sensors(&sensors).await
    }

    async fn count_active_sensors(sensors: &HashMap<Id, SensorInstance>) -> usize {
        let mut active = 0;

        for instance in sensors.values() {
            let status = instance.status().await;
            if instance.child_process.is_some() && status.running && !status.failed {
                active += 1;
            }
        }

        active
    }

    /// Get count of failed sensors
    pub async fn failed_count(&self) -> usize {
        let sensors = self.inner.sensors.read().await;
        let mut failed = 0;

        for instance in sensors.values() {
            let status = instance.status().await;
            if status.failed {
                failed += 1;
            }
        }

        drop(sensors);
        failed
            + self
                .inner
                .pending_restarts
                .lock()
                .await
                .values()
                .filter(|restart| !restart.cancelled)
                .count()
    }

    /// Get total count of sensors
    pub async fn total_count(&self) -> usize {
        self.monitored_sensor_ids().await.len()
    }

    async fn monitored_sensor_ids(&self) -> Vec<Id> {
        let ids = self.inner.sensors.read().await.keys().copied().collect();
        self.include_pending_sensors(ids).await
    }

    async fn include_pending_sensors(&self, mut ids: Vec<Id>) -> Vec<Id> {
        ids.extend(self.inner.pending_restarts.lock().await.keys().copied());
        ids.extend(
            self.inner
                .pending_targeted_stops
                .lock()
                .await
                .keys()
                .copied(),
        );
        ids.extend(self.inner.unconfirmed_teardown.lock().await.keys().copied());
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Get sensor activity metrics suitable for worker heartbeat/capability reporting.
    pub(crate) async fn activity_metrics(
        &self,
        cancellation: &CancellationToken,
        deadline: Instant,
    ) -> Result<Option<SensorActivityMetrics>> {
        let mut shutdown = self.inner.shutdown_deadline.subscribe();
        let stopped = async {
            let _ = shutdown.wait_for(Option::is_some).await;
        };
        tokio::pin!(stopped);
        let snapshot = async {
            let sensors = self.inner.sensors.read().await;
            let (registered, running) = (
                sensors.keys().copied().collect(),
                Self::count_active_sensors(&sensors).await as u64,
            );
            drop(sensors);
            (self.include_pending_sensors(registered).await, running)
        };
        let (monitored_sensor_ids, running_sensors) = tokio::select! {
            biased;
            _ = &mut stopped => return Ok(None),
            _ = cancellation.cancelled() => return Ok(None),
            result = timeout_at(deadline, snapshot) => result.context("Sensor metrics snapshot timed out")?,
        };

        if monitored_sensor_ids.is_empty() {
            return Ok(Some(SensorActivityMetrics {
                monitored_sensors: 0,
                running_sensors,
                active_rules: 0,
            }));
        }

        let query_stop = cancellation.child_token();
        let query = self.reconciliation_query(&query_stop, Some(deadline), async |connection| {
            SensorAdmissionRepository::count_monitored_sensor_rules(
                connection,
                &monitored_sensor_ids,
            )
            .await
        });
        tokio::pin!(query);
        let active_rules = tokio::select! {
            biased;
            _ = &mut stopped => {
                // Let the query owner discard its checkout promptly.
                query_stop.cancel();
                query.await?
            }
            result = &mut query => result?,
        };
        Ok(active_rules.map(|active_rules| SensorActivityMetrics {
            monitored_sensors: monitored_sensor_ids.len() as u64,
            running_sensors,
            active_rules: active_rules.max(0) as u64,
        }))
    }
}

type SensorLogTask = JoinHandle<Result<()>>;

/// Sensor instance managing a running sensor
struct SensorInstance {
    prepared_target: Option<attune_common::runtime_lifecycle::PreparedTarget>,
    sensor: Sensor,
    sensor_ref: String,
    status: Arc<RwLock<SensorStatus>>,
    child_process: Option<Child>,
    pending_exit: Option<ExitedSensorProcess>,
    exit_stderr_excerpt: Option<String>,
    process_group: Arc<SensorProcessGroup>,
    stderr_handle: Option<SensorLogTask>,
    staged_file_recovery: Option<JoinHandle<()>>,
    staged_recovery_stopped: Option<CancellationToken>,
    stdout_handle: Option<SensorLogTask>,
    segment_writers: [crate::sensor_log::SegmentWriterCompletion; 2],
    log_tasks_closed: Option<CancellationToken>,
    token_expires_at: DateTime<Utc>,
    artifact_transport: Arc<ApiTransport>,
    token_rotation: Arc<SensorTokenRotation>,
    // Rotation stops with the child; renewal can continue through staged file delivery.
    workload_renewal: CancellationToken,
    workload: OwnedSensorWorkload,
    launch_revision: SensorLaunchRevision,
}

impl SensorInstance {
    /// Create a new standalone sensor instance
    fn new_standalone(
        sensor: Sensor,
        child_process: Child,
        output_handles: Option<(SensorLogTask, SensorLogTask)>,
        artifact_credential: (DateTime<Utc>, Arc<ApiTransport>),
        workload: OwnedSensorWorkload,
        launch_revision: SensorLaunchRevision,
    ) -> Self {
        let sensor_ref = sensor.r#ref.clone();
        let (stdout_handle, stderr_handle) = output_handles.unzip();
        Self {
            prepared_target: None,
            sensor,
            sensor_ref,
            status: Arc::new(RwLock::new(SensorStatus {
                running: true,
                failed: false,
                failure_count: 0,
                last_poll: Some(chrono::Utc::now()),
            })),
            process_group: Arc::new(SensorProcessGroup::new(child_process.id())),
            child_process: Some(child_process),
            pending_exit: None,
            exit_stderr_excerpt: None,
            stderr_handle,
            staged_file_recovery: None,
            staged_recovery_stopped: None,
            stdout_handle,
            segment_writers: Default::default(),
            log_tasks_closed: None,
            token_expires_at: artifact_credential.0,
            artifact_transport: artifact_credential.1,
            token_rotation: Arc::new(SensorTokenRotation::default()),
            workload_renewal: CancellationToken::new(),
            workload,
            launch_revision,
        }
    }

    fn cancel_token_rotation(&self) {
        self.token_rotation.cancel();
    }

    fn cancel_staged_recovery(&mut self, cleanup: &StoppedSensorCleanup) {
        if let Some(recovery) = self.staged_file_recovery.take() {
            recovery.abort();
            let stopped = CancellationToken::new();
            self.staged_recovery_stopped = Some(stopped.clone());
            cleanup.tasks.spawn(async move {
                let _ = recovery.await;
                stopped.cancel();
            });
        }
    }

    /// Confirm that the process exited and hand local cleanup to the manager.
    #[cfg(test)]
    async fn stop(&mut self, cleanup: &StoppedSensorCleanup, log_deadline: Instant) -> Result<()> {
        self.stop_with_grace(
            cleanup,
            log_deadline,
            tokio::time::sleep(SENSOR_PROCESS_TERM_GRACE),
        )
        .await
    }

    async fn stop_with_grace(
        &mut self,
        cleanup: &StoppedSensorCleanup,
        log_deadline: Instant,
        grace: impl Future<Output = ()>,
    ) -> Result<()> {
        self.cancel_staged_recovery(cleanup);
        self.status.write().await.running = false;
        let reaped = match self.child_process.as_mut() {
            Some(child) => {
                terminate_sensor_child_with_grace(
                    child,
                    &self.process_group,
                    &self.sensor_ref,
                    grace,
                )
                .await
            }
            None => Ok(()),
        };
        let teardown = match reaped.context("Failed to reap sensor process") {
            Ok(()) => self.process_group.confirm_exit().await,
            Err(error) => Err(error),
        };
        self.start_log_finalization(
            cleanup,
            if teardown.is_ok() {
                log_deadline
            } else {
                Instant::now()
            },
        );
        if teardown.is_ok() {
            self.cleanup_runtime(cleanup);
        }
        teardown
    }

    fn cleanup_runtime(&mut self, cleanup: &StoppedSensorCleanup) {
        if let Some(target) = self.prepared_target.take() {
            cleanup.clean_runtime(PendingSensorRuntimeCleanup {
                target,
                staged_recovery_stopped: self.staged_recovery_stopped.clone(),
                log_tasks_closed: self.log_tasks_closed.clone(),
            });
        }
    }

    fn start_log_finalization(&mut self, cleanup: &StoppedSensorCleanup, deadline: Instant) {
        let tasks = [self.stdout_handle.take(), self.stderr_handle.take()];
        if tasks.iter().all(Option::is_none) {
            return;
        }
        let deadline = deadline.min(Instant::now() + SENSOR_LOG_DRAIN_TIMEOUT);
        let closed = CancellationToken::new();
        self.log_tasks_closed = Some(closed.clone());
        let sensor_ref = self.sensor_ref.clone();
        let failed = cleanup.failed.clone();
        let segment_writers = self.segment_writers.clone();
        cleanup.tasks.spawn(async move {
            let results =
                futures::future::join_all(tasks.into_iter().flatten().map(|mut task| async move {
                    match timeout_at(deadline, &mut task).await {
                        Ok(result) => (matches!(result, Ok(Ok(()))), None),
                        Err(_) => {
                            task.abort();
                            (false, Some(task))
                        }
                    }
                }))
                .await;
            if results.iter().any(|(closed, _)| !closed) {
                failed.store(true, Ordering::Release);
                warn!(%sensor_ref, "Sensor log finalization failed or did not finish before cleanup");
            }
            for task in results.into_iter().filter_map(|(_, task)| task) {
                let _ = task.await;
            }
            for result in futures::future::join_all(
                segment_writers.iter().map(|writer| writer.abort_and_join()),
            ).await {
                if let Err(error) = result {
                    failed.store(true, Ordering::Release);
                    warn!(%sensor_ref, %error, "Could not join the sensor segment writer");
                }
            }
            closed.cancel();
        });
    }

    async fn wait_for_logs(&self) {
        if let Some(closed) = &self.log_tasks_closed {
            closed.cancelled().await;
        }
    }

    /// Get sensor status
    async fn status(&self) -> SensorStatus {
        self.status.read().await.clone()
    }
}

impl Drop for SensorInstance {
    fn drop(&mut self) {
        self.process_group.force_stop(self.child_process.as_mut());
        if let Some(handle) = &self.staged_file_recovery {
            handle.abort();
        }
        for handle in [&self.stdout_handle, &self.stderr_handle]
            .into_iter()
            .flatten()
        {
            handle.abort();
        }
        self.workload_renewal.cancel();
    }
}

/// Sensor status information
#[derive(Clone, Debug, Default)]
pub struct SensorStatus {
    /// Whether the sensor is running
    pub running: bool,

    /// Whether the sensor has failed
    pub failed: bool,

    /// Number of consecutive failures
    pub failure_count: u32,

    /// Last successful poll time
    pub last_poll: Option<chrono::DateTime<chrono::Utc>>,
}

#[cfg(all(test, unix))]
#[path = "../../../tests/sqlx-session/src/commit_relay.rs"]
mod commit_relay;

#[cfg(test)]
mod tests {
    use super::*;
    use attune_common::models::enums::ActionReferenceVisibility;
    use attune_common::models::runtime::{
        RuntimeEnvVarConfig, RuntimeEnvVarOperation, RuntimeEnvVarSpec,
    };
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::fs;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[cfg(unix)]
    #[test]
    fn legacy_sensor_entrypoint_is_confined_to_release_sensors() {
        use std::os::unix::fs::symlink;

        let release = tempfile::TempDir::new().unwrap();
        let sensors = release.path().join("sensors");
        std::fs::create_dir_all(sensors.join("nested")).unwrap();
        let inside = sensors.join("nested/sensor.sh");
        let sibling = release.path().join("outside.sh");
        std::fs::write(&inside, "fixture").unwrap();
        std::fs::write(&sibling, "fixture").unwrap();
        symlink(&sibling, sensors.join("linked.sh")).unwrap();
        assert_eq!(
            resolve_sensor_script(release.path(), "nested/sensor.sh").unwrap(),
            inside
        );
        assert_eq!(
            resolve_sensor_script(release.path(), "././nested/sensor.sh").unwrap(),
            inside
        );
        for path in [
            sibling.to_str().unwrap(),
            "../outside.sh",
            "linked.sh",
            "./../outside.sh",
            "missing.sh",
        ] {
            assert!(resolve_sensor_script(release.path(), path).is_err());
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires Linux bubblewrap and unprivileged namespaces"]
    async fn sandbox_sensor_preserves_bootstrap_and_scoped_token() {
        let root = tempfile::TempDir::new().unwrap();
        let pack = root.path().join("pack");
        std::fs::create_dir(&pack).unwrap();
        let script = pack.join("sensor.sh");
        let hidden = root.path().join("manager-secret");
        std::fs::write(&hidden, "owned-dummy-secret").unwrap();
        std::fs::write(&script, format!("set -eu\n[ ! -e '{}' ]\n[ \"$ATTUNE_API_TOKEN\" = scoped-sensor-token ]\nbootstrap=$(cat)\n[ \"$bootstrap\" = '{{\"config\":{{}}}}' ]\necho sensor-ok\n", hidden.display())).unwrap();
        let environment = ChildProcessEnvironment::from_parent([], &[])
            .unwrap()
            .with_workload_sandbox(attune_common::workload_sandbox::WorkloadSandbox::Bubblewrap);
        let mut config = RuntimeExecutionConfig::default();
        config.interpreter.binary = "/bin/sh".into();
        let (_, mut command) = build_sensor_command(
            script.to_str().unwrap(),
            false,
            &config,
            &pack,
            None,
            &environment,
        );
        command.env("ATTUNE_API_TOKEN", "scoped-sensor-token");
        let mut command = sandbox_sensor_command(command, &environment, &pack, None).unwrap();
        configure_sensor_process(&mut command).unwrap();
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        deliver_sensor_bootstrap(&mut child, br#"{"config":{}}"#, Duration::from_secs(5))
            .await
            .unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"sensor-ok\n");
        assert_eq!(
            std::fs::read_to_string(hidden).unwrap(),
            "owned-dummy-secret"
        );
        let missing = root.path().join("absent-pack");
        assert!(
            sandbox_sensor_command(Command::new("/bin/sh"), &environment, &missing, None).is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sensor_bootstrap_survives_full_output_pipes_and_restarts_with_stdin_eof() {
        use tokio::io::AsyncReadExt;
        let root = tempfile::TempDir::new().unwrap();
        let script = root.path().join("bootstrap.sh");
        std::fs::write(&script,"#!/bin/sh\ntest -z \"${ATTUNE_SENSOR_CONFIG+x}\" || exit 41\nhead -c 131072 /dev/zero >&2\ncat\n").unwrap();
        let environment = ChildProcessEnvironment::capture(&[]).unwrap();
        let mut config = RuntimeExecutionConfig::default();
        config.interpreter.binary = "/bin/sh".into();
        let bootstrap = serde_json::to_vec(&serde_json::json!({
            "config":{"token":"stdin-secret-fixture".repeat(16384)},
            "triggers":[{"rule_ref":"fixture.rule","parameters":{"token":"rule-secret-fixture"}}]
        }))
        .unwrap();
        for _ in 0..2 {
            let (_, mut command) = build_sensor_command(
                script.to_str().unwrap(),
                false,
                &config,
                root.path(),
                None,
                &environment,
            );
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let mut child = command.spawn().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let mut stderr = child.stderr.take().unwrap();
            let output = tokio::spawn(async move {
                let mut bytes = Vec::new();
                stdout.read_to_end(&mut bytes).await.unwrap();
                bytes
            });
            let diagnostics = tokio::spawn(async move {
                let mut bytes = Vec::new();
                stderr.read_to_end(&mut bytes).await.unwrap();
                bytes
            });
            let delivery =
                deliver_sensor_bootstrap(&mut child, &bootstrap, Duration::from_secs(5)).await;
            if delivery.is_err() {
                child.kill().await.unwrap();
            }
            let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            if status.is_err() {
                child.kill().await.unwrap();
                child.wait().await.unwrap();
            }
            let received = output.await.unwrap();
            let logs = diagnostics.await.unwrap();
            assert!(delivery.is_ok());
            assert!(status.unwrap().unwrap().success());
            // Do not use assert_eq on secret-bearing buffers: failure output must stay safe.
            assert!(
                received == bootstrap,
                "Sensor bootstrap changed during delivery"
            );
            assert_eq!(logs.len(), 131072);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_sensor_bootstrap_times_out_without_disclosing_input() {
        let environment = ChildProcessEnvironment::capture(&[]).unwrap();
        let mut command = Command::new("/bin/sleep");
        environment.apply(command.as_std_mut());
        command
            .arg("60")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let bootstrap = b"secret-fixture".repeat(131072);
        let result =
            deliver_sensor_bootstrap(&mut child, &bootstrap, Duration::from_millis(100)).await;
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "Sensor bootstrap delivery failed or timed out");
        assert!(child.stdin.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sensor_processes_and_install_hooks_do_not_inherit_service_credentials() {
        const TEST_NAME: &str = "sensor_manager::tests::sensor_processes_and_install_hooks_do_not_inherit_service_credentials";
        const MARKER: &str = "ATTUNE_SENSOR_ENVIRONMENT_TEST_CHILD";
        if std::env::var_os(MARKER).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--nocapture", "--test-threads=4"])
                .env(MARKER, "1")
                .env("ATTUNE__SECURITY__JWT_SECRET", "dummy-jwt")
                .env("ATTUNE__SECURITY__ENCRYPTION_KEY", "dummy-encryption")
                .env("ATTUNE_API_TOKEN", "dummy-service-token")
                .env("ATTUNE_MQ_URL", "amqp://dummy-broker")
                .env("AWS_SECRET_ACCESS_KEY", "dummy-storage")
                .env("SERVICE_ONLY_SENTINEL", "dummy-service")
                .env("PYTHONPATH", "/ambient/unselected-python")
                .env("SENSOR_PASSTHROUGH_SENTINEL", "selected")
                .output()
                .await
                .unwrap();
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                "The isolated sensor fixture must run its exact test"
            );
            assert!(
                output.status.success(),
                "Sensor-process environment check failed:\n{}\n{}",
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
            test -z "${ATTUNE_MQ_URL+x}" || exit 35
            test "$SENSOR_PASSTHROUGH_SENTINEL" = selected || exit 36
            test "$RUNTIME_OPTION" = configured || exit 37
            test "$PYTHONPATH" = "$EXPECTED_PYTHONPATH" || exit 38
            if test "${EXPECT_TOKEN:-0}" = 1; then
                test "$ATTUNE_API_TOKEN" = sensor-token || exit 39
            else
                test -z "${ATTUNE_API_TOKEN+x}" || exit 40
            fi
        "#;
        let root = tempfile::TempDir::new().unwrap();
        let pack_dir = root.path().join("pack");
        let env_dir = root.path().join("environment");
        std::fs::create_dir(&pack_dir).unwrap();
        let script = pack_dir.join("sensor.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n{CHECK}\nprintf 'safe sensor'\n"),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let baseline =
            ChildProcessEnvironment::capture(&["SENSOR_PASSTHROUGH_SENTINEL".into()]).unwrap();
        let mut config = RuntimeExecutionConfig::default();
        config.interpreter.binary = "/bin/sh".into();
        config.env_vars = HashMap::from([
            (
                "RUNTIME_OPTION".into(),
                RuntimeEnvVarConfig::Value("configured".into()),
            ),
            (
                "EXPECTED_PYTHONPATH".into(),
                RuntimeEnvVarConfig::Value("{pack_dir}/lib".into()),
            ),
            (
                "PYTHONPATH".into(),
                RuntimeEnvVarConfig::Spec(RuntimeEnvVarSpec {
                    value: "{pack_dir}/lib".into(),
                    operation: RuntimeEnvVarOperation::Prepend,
                    separator: ":".into(),
                }),
            ),
            (
                "ATTUNE_API_TOKEN".into(),
                RuntimeEnvVarConfig::Value("untrusted-token".into()),
            ),
        ]);
        for native in [false, true] {
            let (_, mut command) = build_sensor_command(
                script.to_str().unwrap(),
                native,
                &config,
                &pack_dir,
                None,
                &baseline,
            );
            command
                .env("ATTUNE_API_TOKEN", "sensor-token")
                .env("EXPECT_TOKEN", "1");
            apply_runtime_env_vars(&mut command, &config, &pack_dir, None);
            let output = command.output().await.unwrap();
            assert!(
                output.status.success(),
                "Sensor environment failed for native={native}, exit={:?}",
                output.status.code()
            );
            assert_eq!(output.stdout, b"safe sensor");
        }
        std::fs::write(pack_dir.join("requirements.txt"), "offline fixture").unwrap();
        config.environment = Some(attune_common::models::runtime::EnvironmentConfig {
            env_type: "test".into(),
            dir_name: "environment".into(),
            create_command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("{CHECK}\nmkdir -p \"$1/bin\" && ln -s /bin/sh \"$1/bin/sh\""),
                "setup".into(),
                "{env_dir}".into(),
            ],
            interpreter_path: Some("{env_dir}/bin/sh".into()),
        });
        config.dependencies = Some(attune_common::models::runtime::DependencyConfig {
            manifest_file: "requirements.txt".into(),
            install_command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("{CHECK}\nprintf 'safe installer' > \"$1/installed\""),
                "install".into(),
                "{env_dir}".into(),
            ],
        });
        SensorManager::ensure_runtime_environment_in_place(
            &config, &pack_dir, &env_dir, &baseline, &mut None,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(env_dir.join("installed")).unwrap(),
            "safe installer"
        );
    }

    fn test_workspace_path(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after epoch")
            .as_nanos();
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/sensor-manager-tests")
            .join(format!("{}-{}-{}", name, std::process::id(), unique))
    }

    fn test_owned_workload() -> OwnedSensorWorkload {
        OwnedSensorWorkload {
            workload_id: 10,
            sensor_id: 1,
            worker_id: 20,
            worker_instance: uuid::Uuid::nil(),
            generation: 3,
            lease_expires_at: Utc::now() + chrono::Duration::minutes(2),
            definition_updated: Utc::now(),
            pack_release: None,
            pack_release_digest: None,
            executable_snapshot: None,
        }
    }

    fn test_trigger(trigger_ref: &str, enabled: bool) -> Trigger {
        Trigger {
            id: 1,
            r#ref: trigger_ref.to_string(),
            pack: None,
            pack_ref: Some("core".to_string()),
            label: "Trigger".to_string(),
            description: None,
            enabled,
            enabled_override: None,
            param_schema: None,
            event_config_schema: None,
            out_schema: None,
            webhook_enabled: false,
            webhook_key: None,
            webhook_config: None,
            sensor: Some(1),
            sensor_ref: Some("core.timer_sensor".to_string()),
            is_adhoc: false,
            reference_visibility: ActionReferenceVisibility::Public,
            reference_allowed_pack_refs: Vec::new(),
            retired_at: None,
            created: chrono::Utc::now(),
            updated: chrono::Utc::now(),
        }
    }

    #[test]
    fn test_sensor_status_default() {
        let status = SensorStatus::default();
        assert!(!status.running);
        assert!(!status.failed);
        assert_eq!(status.failure_count, 0);
        assert!(status.last_poll.is_none());
    }

    fn test_file_manager(
        pool: PgPool,
        api_url: String,
        base_dir: &str,
        provider: Option<Arc<WorkerTokenProvider>>,
    ) -> SensorManager {
        use attune_common::pack_transport::VolumePackTransport;

        SensorManager::new(
            pool,
            SensorManagerConfig {
                encryption_key: None,
                child_environment: ChildProcessEnvironment::from_parent([], &[]).unwrap(),
                pack_transport: Arc::new(VolumePackTransport::new(base_dir)),
                artifact_transport: Arc::new(
                    ApiTransport::new(&api_url, "fixture", base_dir).unwrap(),
                ),
                insecure_artifact_http_origin: api_url
                    .starts_with("http://")
                    .then(|| api_url.clone()),
                api_url,
                worker_token_provider: provider,
                notifier_ws_url: String::new(),
                allow_insecure_notifier_ws: false,
                mq_url: String::new(),
                log_level: String::new(),
                log_format: String::new(),
                packs_base_dir: base_dir.to_owned(),
                runtime_envs_dir: base_dir.to_owned(),
                sensor_log_config: Default::default(),
                mirror_runtime_stdout_to_stdio: false,
                mirror_runtime_stderr_to_stdio: false,
                worker_name: "test-manager".into(),
            },
        )
    }

    #[tokio::test]
    async fn staged_file_recovery_renews_while_the_same_upload_is_in_flight() {
        use attune_common::auth::{crypto_provider, JwtConfig};
        use attune_common::sensor_file_delivery::{
            STAGED_RESERVATION_REMAINING_HEADER, STAGED_UPLOAD_HEADER, TOKEN_TTL,
        };
        use futures::FutureExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::sync::mpsc;

        crypto_provider::install();
        // Real TCP backpressure keeps the source streaming while the test clock
        // advances. Each batch drains several MiB to make room for new writes.
        const CHUNK_BYTES: usize = 5 * 1024 * 1024;
        let time_step = Duration::from_secs(4 * 60);
        let steps = TOKEN_TTL.as_secs() / time_step.as_secs() + 1;
        let size = (steps + 1) * CHUNK_BYTES as u64;
        let staging = tempfile::tempdir().unwrap();
        let base_dir = staging.path().to_str().unwrap().to_owned();
        let source = staging.path().join("staged.txt");
        fs::File::create(&source)
            .await
            .unwrap()
            .set_len(size)
            .await
            .unwrap();

        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(128 * 1024).unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(16).unwrap();
        let api_url = format!("http://{}", listener.local_addr().unwrap());
        let jwt = JwtConfig::default();
        let provider = Arc::new(WorkerTokenProvider::new(1, "20", jwt.clone()));
        let mut workload = test_owned_workload();
        workload.worker_instance = provider.instance_id();
        let manager = test_file_manager(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
                .unwrap(),
            api_url,
            &base_dir,
            Some(provider),
        );
        manager.set_worker_id(workload.worker_id);
        let mut sensor = test_stoppable_sensor(Utc::now());
        sensor.id = workload.sensor_id;
        let version = serde_json::from_value(serde_json::json!({
            "id": 10,
            "artifact": 1,
            "version": 1,
            "file_path": "staged.txt",
            "created": "2026-01-01T00:00:00Z",
        }))
        .unwrap();

        let (chunk_sent, mut chunks) = mpsc::channel(1);
        let (next_chunk, resume_body) = mpsc::channel(1);
        let (renewal_response, mut renewals) = mpsc::channel(1);
        let expected_fence = workload.fence();
        let (send_first_upload, first_upload) = tokio::sync::oneshot::channel();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let requests = [
                ("POST", "/api/v1/internal/artifacts/complete-staged/staged.txt", "409 Conflict"),
                ("PUT", "/api/v1/internal/files/staged.txt", "202 Accepted"),
            ]
                .into_iter()
                .chain([
                    (
                        "POST",
                        "/api/v1/internal/artifacts/renew-staged/staged.txt",
                        "409 Conflict",
                    ),
                    (
                        "POST",
                        "/api/v1/internal/artifacts/renew-staged/staged.txt",
                        "409 Conflict",
                    ),
                    (
                        "POST",
                        "/api/v1/internal/artifacts/renew-staged/staged.txt",
                        "503 Service Unavailable",
                    ),
                ])
                .chain(std::iter::repeat_n(
                    (
                        "POST",
                        "/api/v1/internal/artifacts/renew-staged/staged.txt",
                        "204 No Content",
                    ),
                    steps as usize,
                ))
                .chain([
                    (
                        "POST",
                        "/api/v1/internal/artifacts/complete-staged/staged.txt",
                        "503 Service Unavailable",
                    ),
                    (
                        "POST",
                        "/api/v1/internal/artifacts/complete-staged/staged.txt",
                        "503 Service Unavailable",
                    ),
                    (
                        "POST",
                        "/api/v1/internal/artifacts/complete-staged/staged.txt",
                        "200 OK",
                    ),
                ]);
            let mut send_first_upload = Some(send_first_upload);
            for (index, (method, path, status)) in requests.enumerate() {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("{method} {path} HTTP/1.1\r\n"));
                let mut authorized = false;
                let mut staging_header = false;
                let mut content_length = None;
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(token) = line.strip_prefix("authorization: Bearer ") {
                        let claims =
                            attune_common::sensor_file_delivery::validate_token(token.trim(), &jwt)
                                .unwrap();
                        let delivery = attune_common::sensor_file_delivery::credential(&claims)
                            .unwrap()
                            .unwrap();
                        assert_eq!(delivery.version, 10);
                        assert_eq!(delivery.fence, expected_fence);
                        authorized = true;
                    }
                    staging_header |= line.trim_end() == format!("{STAGED_UPLOAD_HEADER}: 1");
                    if let Some(length) = line.strip_prefix("content-length: ") {
                        content_length = length.trim().parse::<u64>().ok();
                    }
                }
                assert!(authorized);
                let renew_request = path.contains("/renew-staged/");
                assert_eq!(staging_header, !renew_request);
                let renewed = status == "204 No Content";
                let reservation = if renewed {
                    format!(
                        "{STAGED_RESERVATION_REMAINING_HEADER}: {}\r\n",
                        TOKEN_TTL.as_secs()
                    )
                } else {
                    String::new()
                };
                let response_body = if status == "409 Conflict" {
                    if renew_request {
                        attune_common::artifact_transport::PROXY_UPLOAD_SETTLEMENT_EXPIRED
                    } else {
                        attune_common::sensor_file_delivery::STAGED_UPLOAD_RECEIPT_REQUIRED
                    }
                } else {
                    ""
                };
                // The first renewal has a complete status line and a truncated
                // body. The following renewal sends the explicit retryable conflict.
                let response_size = response_body.len() + usize::from(index == 2);
                let response = format!("HTTP/1.1 {status}\r\n{reservation}x-attune-size: {size}\r\nContent-Length: {response_size}\r\nConnection: close\r\n\r\n{response_body}");
                if method == "PUT" {
                    assert_eq!(content_length, Some(size));
                    assert!(send_first_upload.take().unwrap().send((stream, response)).is_ok());
                    continue;
                }
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
                if renew_request {
                    renewal_response.send(renewed).await.unwrap();
                }
            }
        });

        let retry_source = source.clone();
        let recovery = tasks.spawn(async move {
            let versions = [version];
            assert!(
                manager
                    .sync_staged_sensor_files(
                        &sensor,
                        &workload,
                        &versions,
                        ArtifactBodyState::Pending,
                        false,
                    )
                    .await
            );
            assert!(retry_source.is_file());
            let _occupied_recovery = manager
                .inner
                .staged_file_recovery_slots
                .acquire_many((SENSOR_FILE_RECOVERY_CONCURRENCY - 1) as u32)
                .await
                .unwrap();
            assert!(
                !manager
                    .sync_staged_sensor_files(
                        &sensor,
                        &workload,
                        &versions,
                        ArtifactBodyState::Pending,
                        true,
                    )
                    .await
            );
        });
        let test_timeout = Duration::from_secs(20);
        let check = std::panic::AssertUnwindSafe(async {
            let (mut stream, response) =
                timeout(test_timeout, first_upload).await.unwrap().unwrap();
            let mut resume_body = resume_body;
            tasks.spawn(async move {
                let mut body = vec![0; CHUNK_BYTES];
                for chunk in 0..=steps {
                    stream.read_exact(&mut body).await.unwrap();
                    chunk_sent.send(chunk).await.unwrap();
                    if chunk < steps {
                        resume_body.recv().await.unwrap();
                    }
                }
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            });
            assert_eq!(timeout(test_timeout, chunks.recv()).await.unwrap(), Some(0));
            for chunk in 1..=steps {
                tokio::time::pause();
                tokio::time::advance(time_step).await;
                tokio::time::resume();
                assert!(!recovery.is_finished());
                assert!(source.is_file());
                let mut renewed = timeout(test_timeout, renewals.recv()).await.unwrap();
                if chunk == 1 {
                    assert_eq!(renewed, Some(false));
                    for _ in 0..10 {
                        tokio::time::pause();
                        tokio::time::advance(Duration::from_secs(6)).await;
                        tokio::time::resume();
                        if let Ok(response) =
                            timeout(Duration::from_millis(20), renewals.recv()).await
                        {
                            renewed = response;
                            if renewed == Some(true) {
                                break;
                            }
                        }
                    }
                }
                assert_eq!(renewed, Some(true));
                next_chunk.send(()).await.unwrap();
                assert_eq!(
                    timeout(test_timeout, chunks.recv()).await.unwrap(),
                    Some(chunk)
                );
            }
            timeout(test_timeout, async {
                while let Some(joined) = tasks.join_next().await {
                    joined.unwrap();
                }
            })
            .await
            .unwrap();
            assert!(!source.exists());
        })
        .catch_unwind()
        .await;
        tasks.shutdown().await;
        if let Err(panic) = check {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn shutdown_cancels_preparation_and_closes_the_launch_gate() {
        let directory = tempfile::tempdir().unwrap();
        let manager = test_file_manager(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
                .unwrap(),
            "http://127.0.0.1:1".into(),
            directory.path().to_str().unwrap(),
            None,
        );
        *manager.inner.running.write().await = true;
        let (preparing, preparation_started) = tokio::sync::oneshot::channel();
        let startup = {
            let manager = manager.clone();
            tokio::spawn(async move {
                let _gate = manager.inner.lifecycle_gate.read().await;
                let startup = SensorStartup::new(
                    manager.inner.shutdown.lock().await.clone(),
                    Instant::now() + SENSOR_STARTUP_TIMEOUT,
                );
                let error = startup
                    .run(async move {
                        preparing.send(()).unwrap();
                        std::future::pending::<Result<()>>().await
                    })
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("startup cancelled"));
                assert!(!startup.spawned.load(Ordering::Acquire));
            })
        };
        preparation_started.await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        manager.stop(deadline).await.unwrap();
        startup.await.unwrap();

        // Check the final spawn gate on its own, including the interval after
        // the manager stops accepting launches and before it signals cancellation.
        let uncancelled = SensorStartup::new(
            CancellationToken::new(),
            Instant::now() + SENSOR_STARTUP_TIMEOUT,
        );
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg("--list").kill_on_drop(true);
        let rejected = uncancelled
            .spawn(
                &manager.inner.running,
                &mut command,
                std::time::Instant::now() + Duration::from_secs(5),
                std::future::ready(Ok((Instant::now() + Duration::from_secs(5), ()))),
            )
            .await;
        assert_eq!(rejected.err().unwrap().kind(), io::ErrorKind::Interrupted);
    }

    #[cfg(unix)]
    struct ShutdownFixture {
        database: attune_common::test_database::TestDatabase,
        _directory: tempfile::TempDir,
        manager: SensorManager,
        worker_id: Id,
        assignments: Vec<(Id, attune_common::models::SensorWorkloadFence)>,
        statuses: Vec<Arc<RwLock<SensorStatus>>>,
        child_pids: Vec<libc::pid_t>,
    }

    #[cfg(unix)]
    async fn shutdown_fixture(max_connections: u32, sensor_count: usize) -> ShutdownFixture {
        shutdown_fixture_with_manager(max_connections, sensor_count, |pool, base_dir| {
            test_file_manager(pool, "http://127.0.0.1:1".into(), base_dir, None)
        })
        .await
    }

    #[cfg(unix)]
    async fn shutdown_fixture_with_manager(
        max_connections: u32,
        sensor_count: usize,
        build_manager: impl FnOnce(PgPool, &str) -> SensorManager,
    ) -> ShutdownFixture {
        use attune_common::models::{WorkerRole, WorkerType};
        use attune_common::repositories::{
            component_lifecycle::PackProjectionIds,
            pack::CreatePackInput,
            pack_release::{CreatePackReleaseInput, PackReleaseRepository},
            runtime::{CreateRuntimeInput, CreateWorkerInput},
            sensor_workload::AcquireSensorWorkloadOutcome,
            trigger::CreateSensorInput,
            Create,
        };

        let mut config = attune_common::config::Config::load_from_file(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config.test.yaml"
        ))
        .unwrap();
        config.database.max_connections = max_connections;
        config.database.min_connections = 0;
        let database = attune_common::test_database::TestDatabase::create(&config.database)
            .await
            .unwrap()
            .with_cleanup_on_drop();
        let pool = database.pool();
        let pack = PackRepository::create(
            pool,
            CreatePackInput {
                r#ref: "shutdown_fixture".into(),
                label: "Shutdown test pack".into(),
                description: None,
                version: "1.0.0".into(),
                conf_schema: serde_json::json!({}),
                config: serde_json::json!({}),
                meta: serde_json::json!({}),
                tags: Vec::new(),
                runtime_deps: Vec::new(),
                dependencies: Vec::new(),
                is_standard: false,
                installers: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let runtime = RuntimeRepository::create(
            pool,
            CreateRuntimeInput {
                r#ref: format!("{}.runtime", pack.r#ref),
                pack: Some(pack.id),
                pack_ref: Some(pack.r#ref.clone()),
                description: None,
                name: "shutdown-fixture".into(),
                aliases: Vec::new(),
                distributions: serde_json::json!({}),
                installation: None,
                execution_config: serde_json::json!({}),
                auto_detected: false,
                detection_config: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let base_dir = directory.path().to_str().unwrap();
        let manager = build_manager(pool.clone(), base_dir);
        let worker = WorkerRepository::register_incarnation(
            pool,
            CreateWorkerInput {
                name: "shutdown-manager".into(),
                worker_type: WorkerType::Local,
                runtime: None,
                host: None,
                port: None,
                status: None,
                capabilities: None,
                meta: None,
            },
            WorkerRole::Sensor,
            manager.inner.worker_instance,
        )
        .await
        .unwrap();
        manager.set_worker_id(worker.id);
        let mut sensors = Vec::new();
        for sequence in 1..=sensor_count {
            let sensor = SensorRepository::create(
                pool,
                CreateSensorInput {
                    r#ref: format!("{}.sensor_{sequence}", pack.r#ref),
                    pack: Some(pack.id),
                    pack_ref: Some(pack.r#ref.clone()),
                    label: format!("Shutdown test sensor {sequence}"),
                    description: None,
                    entrypoint: "test".into(),
                    runtime: runtime.id,
                    runtime_ref: runtime.r#ref.clone(),
                    runtime_version_constraint: None,
                    enabled: true,
                    param_schema: None,
                    config: None,
                    worker_selector: serde_json::json!({}),
                    worker_tolerations: serde_json::json!([]),
                    worker_affinity: serde_json::json!({}),
                    log_retention_policy: None,
                    log_retention_limit: None,
                    artifact_retention_policy: None,
                    artifact_retention_limit: None,
                },
            )
            .await
            .unwrap();
            sensors.push(sensor);
        }
        let mut tx = pool.begin().await.unwrap();
        let release = PackReleaseRepository::create_or_get(
            &mut tx,
            CreatePackReleaseInput {
                pack: pack.id,
                pack_ref: pack.r#ref.clone(),
                version: pack.version,
                digest: "a".repeat(64),
                object_key: "packs/shutdown-fixture.tar.gz".into(),
                provider_version: "e:shutdown-fixture".into(),
                content_path: "/packs/.releases/shutdown-fixture".into(),
                archive_size: 1,
                manifest: serde_json::json!({}),
            },
        )
        .await
        .unwrap();
        PackReleaseRepository::activate_projected(
            &mut tx,
            pack.id,
            release.id,
            &PackProjectionIds {
                runtimes: vec![runtime.id],
                sensors: sensors.iter().map(|sensor| sensor.id).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        let mut assignments = Vec::new();
        let mut statuses = Vec::new();
        let mut child_pids = Vec::new();
        for sensor in sensors {
            let AcquireSensorWorkloadOutcome::Acquired(lease) =
                SensorWorkloadRepository::acquire_or_renew(
                    pool,
                    AcquireSensorWorkloadInput {
                        sensor_id: sensor.id,
                        worker_id: worker.id,
                        worker_instance: manager.inner.worker_instance,
                        lease_seconds: 60,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("fixture workload was not acquired");
            };
            let workload = SensorWorkloadRepository::begin_process(pool, lease)
                .await
                .unwrap()
                .unwrap();
            let launch_revision = SensorLaunchRevision {
                definition_updated: workload.definition_updated,
                release: release.id,
                metadata_revision: None,
            };
            let child = Command::new("sleep")
                .arg("60")
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            child_pids.push(child.id().unwrap() as libc::pid_t);
            manager
                .persist_sensor_process_started(&sensor, workload.fence(), child.id(), true)
                .await
                .unwrap();
            let process =
                SensorProcessRepository::find_by_sensor_and_worker(pool, sensor.id, worker.id)
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(process.status, SensorProcessStatus::Running);
            let id = sensor.id;
            assignments.push((id, workload.fence()));
            let instance = SensorInstance::new_standalone(
                sensor,
                child,
                Some((
                    tokio::spawn(async { Ok(()) }),
                    tokio::spawn(async { Ok(()) }),
                )),
                (
                    Utc::now(),
                    Arc::new(ApiTransport::new("http://127.0.0.1:1", "fixture", base_dir).unwrap()),
                ),
                workload,
                launch_revision,
            );
            statuses.push(instance.status.clone());
            manager.track_shutdown_process(&instance.process_group);
            manager.inner.sensors.write().await.insert(id, instance);
        }
        ShutdownFixture {
            database,
            _directory: directory,
            manager,
            worker_id: worker.id,
            assignments,
            statuses,
            child_pids,
        }
    }

    #[cfg(unix)]
    async fn term_resistant_test_child() -> Child {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; printf 'ready\n'; exec /bin/sleep 60"])
            .process_group(0)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut ready = String::new();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        timeout(Duration::from_secs(3), stdout.read_line(&mut ready))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready, "ready\n");

        child
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn batch_shutdown_reaps_a_term_resistant_child_before_the_drain_cutoff() {
        let child = term_resistant_test_child().await;
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor, fence) = fixture.assignments[0];
        {
            let mut sensors = fixture.manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&sensor).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            instance.process_group = Arc::new(SensorProcessGroup::new(child.id()));
            instance.child_process = Some(child);
        }

        let stopped = fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await;
        let pool = fixture.database.pool();
        let current = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await;
        fixture.database.cleanup().await.unwrap();

        stopped.unwrap();
        assert!(!current.unwrap());
        let process = process.unwrap().unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_settles_a_removed_child_after_the_stop_caller_is_aborted() {
        let child = term_resistant_test_child().await;
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor, fence) = fixture.assignments[0];
        let definition = {
            let mut sensors = fixture.manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&sensor).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            instance.process_group = Arc::new(SensorProcessGroup::new(child.id()));
            instance.child_process = Some(child);
            instance.sensor.clone()
        };
        *fixture.manager.inner.running.write().await = true;

        let manager = fixture.manager.clone();
        let stop = tokio::spawn(async move { manager.stop_sensor(sensor).await });
        let removed = timeout(Duration::from_secs(2), async {
            while fixture
                .manager
                .inner
                .sensors
                .read()
                .await
                .contains_key(&sensor)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        stop.abort();
        let cancelled = stop.await;
        let start = fixture.manager.start_sensor_locked(definition, false).await;
        let fence_during_stop =
            SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence).await;
        let stopped = fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(3))
            .await;
        let pool = fixture.database.pool();
        let current = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await;
        fixture.database.cleanup().await.unwrap();

        removed.unwrap();
        assert!(cancelled.unwrap_err().is_cancelled());
        assert!(start.unwrap_err().to_string().contains("is still stopping"));
        assert!(fence_during_stop.unwrap());
        stopped.unwrap();
        assert!(!current.unwrap());
        assert_eq!(
            process.unwrap().unwrap().status,
            SensorProcessStatus::Stopped
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pending_admission_observes_a_shorter_shutdown_cutoff() {
        let directory = tempfile::tempdir().unwrap();
        let manager = test_file_manager(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
                .unwrap(),
            "http://127.0.0.1:1".into(),
            directory.path().to_str().unwrap(),
            None,
        );
        let start = Instant::now();
        let earlier = start + Duration::from_secs(5);
        manager.begin_shutdown(start + Duration::from_secs(20));
        let (result, ()) = tokio::join!(
            manager.wait_for_shutdown_bound(
                Duration::from_secs(30),
                |shutdown| shutdown.end,
                std::future::pending::<()>(),
            ),
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                manager.begin_shutdown(earlier);
            }
        );
        assert!(result.is_none());
        assert_eq!(Instant::now(), earlier);
    }

    #[tokio::test(start_paused = true)]
    async fn shorter_shutdown_keeps_the_earlier_drain_cutoff() {
        let directory = tempfile::tempdir().unwrap();
        let manager = test_file_manager(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
                .unwrap(),
            "http://127.0.0.1:1".into(),
            directory.path().to_str().unwrap(),
            None,
        );
        let start = Instant::now();
        manager.begin_shutdown(start + Duration::from_secs(30));
        tokio::time::sleep(Duration::from_secs(24)).await;
        let earlier_end = start + Duration::from_secs(29);
        manager.begin_shutdown(earlier_end);
        let budget = manager.inner.shutdown_deadline.borrow().unwrap();
        assert_eq!(budget.end, earlier_end);
        assert_eq!(budget.drain, start + Duration::from_secs(25));
    }

    #[tokio::test(start_paused = true)]
    async fn active_stop_observes_a_shorter_cleanup_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let manager = test_file_manager(
            sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgresql://unused@127.0.0.1:1/unused")
                .unwrap(),
            "http://127.0.0.1:1".into(),
            directory.path().to_str().unwrap(),
            None,
        );
        let tasks = &manager.inner.stopped_sensor_cleanup.tasks;
        let done = CancellationToken::new();
        tasks.spawn(done.clone().cancelled_owned());
        let (first, second) = tokio::join!(
            manager.stop(Instant::now() + Duration::from_secs(30)),
            async {
                timeout(Duration::from_secs(1), async {
                    while !tasks.is_closed() {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("first stop did not reach tracked cleanup");
                let deadline = Instant::now() + Duration::from_secs(3);
                (manager.stop(deadline).await, deadline)
            }
        );
        let finished = Instant::now();
        done.cancel();
        tasks.wait().await;
        assert!(first.is_err());
        assert!(second.0.is_err());
        assert_eq!(finished, second.1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_stops_every_sensor_before_starting_file_drain() {
        let ShutdownFixture {
            database,
            _directory,
            manager,
            worker_id,
            assignments,
            statuses,
            child_pids,
        } = shutdown_fixture(1, 3).await;
        let pool = database.pool();
        let handoff = assignments[0].0;
        let handoff_renewal = manager.inner.sensors.read().await[&handoff]
            .workload_renewal
            .clone();
        manager.inner.shutdown.lock().await.cancel();
        manager.stop_sensor(handoff).await.unwrap();
        assert!(!manager.inner.sensors.read().await.contains_key(&handoff));
        assert_eq!(
            manager.inner.shutdown_handoffs.lock().await.stopped.len(),
            1
        );
        assert!(!handoff_renewal.is_cancelled());
        // Hold the only connection until every child is reaped. The real
        // fenced drain lookup and both shutdown writes then get the same pool.
        let pause_drain = pool.acquire().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stop = tokio::spawn(async move { manager.stop(deadline).await });
        let reaped = timeout(Duration::from_secs(3), async {
            loop {
                // Signal zero only checks whether a child is still present.
                if child_pids.iter().all(|pid| unsafe { libc::kill(*pid, 0) } == -1
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let mut all_stopped = true;
        for status in statuses {
            all_stopped &= !status.read().await.running;
        }
        let draining = !stop.is_finished();
        drop(pause_drain);
        match timeout_at(deadline, &mut stop).await {
            Ok(result) => result.unwrap().unwrap(),
            Err(error) => {
                stop.abort();
                let _ = stop.await;
                panic!("Sensor fixture shutdown did not complete: {error}");
            }
        }
        reaped.expect("all children should be reaped while the drain is paused");
        assert!(all_stopped);
        assert!(draining);
        assert!(handoff_renewal.is_cancelled());
        for (sensor, fence) in assignments {
            let assignment = SensorWorkloadRepository::find_assignment(pool, fence.workload_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(assignment.generation, fence.generation);
            assert_eq!(assignment.worker, None);
            let process =
                SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, worker_id)
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(process.status, SensorProcessStatus::Stopped);
            assert_eq!(process.pid, None);
        }
        database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_writes_fifth_sensor_state_while_four_releases_are_blocked() {
        use sqlx::Acquire;

        const BLOCKED_RELEASES: usize = 4;
        // Reserve a connection for the fifth write alongside the lock holder
        // and four waiting releases.
        let fixture = shutdown_fixture(6, BLOCKED_RELEASES + 1).await;
        let pool = fixture.database.pool();
        fixture.manager.inner.shutdown.lock().await.cancel();
        for (sensor, _) in &fixture.assignments {
            fixture.manager.stop_sensor(*sensor).await.unwrap();
        }

        let mut release_locks = pool.begin().await.unwrap();
        for &(sensor, fence) in &fixture.assignments[..BLOCKED_RELEASES] {
            assert!(SensorWorkloadRepository::lock_current_fence(
                &mut release_locks,
                sensor,
                fence
            )
            .await
            .unwrap());
        }

        let (fifth_sensor, _) = fixture.assignments[BLOCKED_RELEASES];
        let mut fifth_lock = release_locks.begin().await.unwrap();
        sqlx::query("SELECT id FROM sensor_process WHERE sensor = $1 AND worker = $2 FOR UPDATE")
            .bind(fifth_sensor)
            .bind(fixture.worker_id)
            .execute(&mut *fifth_lock)
            .await
            .unwrap();
        let manager = fixture.manager.clone();
        let deadline = Instant::now() + Duration::from_secs(10);
        let stop = tokio::spawn(async move { manager.stop(deadline).await });
        let releases_waiting = timeout(Duration::from_secs(4), async {
            loop {
                sqlx::query("SELECT pg_stat_clear_snapshot()")
                    .execute(&mut *fifth_lock)
                    .await?;
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM pg_stat_activity
                     WHERE query LIKE 'UPDATE sensor_workload_assignment%'
                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                )
                .fetch_one(&mut *fifth_lock)
                .await?;
                if count == BLOCKED_RELEASES as i64 {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let fifth_unlocked = fifth_lock.rollback().await;
        let observed = timeout(Duration::from_secs(3), async {
            loop {
                let process = SensorProcessRepository::find_by_sensor_and_worker(
                    pool,
                    fifth_sensor,
                    fixture.worker_id,
                )
                .await
                .unwrap()
                .unwrap();
                if process.status == SensorProcessStatus::Stopped {
                    break process;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        release_locks.rollback().await.unwrap();
        stop.await.unwrap().unwrap();

        let mut assignments = Vec::new();
        for (_, fence) in &fixture.assignments {
            let assignment =
                SensorWorkloadRepository::find_assignment(pool, fence.workload_id).await;
            assignments.push((assignment, fence.generation));
        }
        fixture.database.cleanup().await.unwrap();
        releases_waiting
            .expect("four fenced releases should wait for the fixture locks")
            .unwrap();
        fifth_unlocked.unwrap();
        assert_eq!(
            observed
                .expect("fifth sensor state should persist while releases are blocked")
                .pid,
            None
        );
        for (assignment, generation) in assignments {
            let assignment = assignment.unwrap().unwrap();
            assert_eq!(assignment.generation, generation);
            assert_eq!(assignment.worker, None);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_stopped_state_write_can_use_the_only_shutdown_connection() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(1, 2).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let mut instances = std::mem::take(&mut *manager.inner.sensors.write().await).into_values();
        let mut batch = instances.next().unwrap();
        let mut late = instances.next().unwrap();
        manager.stop_owned_sensor(&mut batch, None).await.unwrap();
        manager.stop_owned_sensor(&mut late, None).await.unwrap();
        let late_sensor = late.sensor.id;
        let late_fence = late.workload.fence();

        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        let mut blocked = blocker.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(fixture.database.schema())
            .execute(&mut *blocked)
            .await
            .unwrap();
        assert!(SensorWorkloadRepository::lock_current_fence(
            &mut blocked,
            batch.sensor.id,
            batch.workload.fence(),
        )
        .await
        .unwrap());

        let budget = Arc::new(ShutdownDbBudget::new(
            Instant::now() + Duration::from_secs(6),
            Instant::now() + Duration::from_secs(4),
            1,
        ));
        manager.inner.shutdown_handoffs.lock().await.cleanup = Some(budget.clone());
        let mut batch_cleanup =
            Box::pin(manager.finish_sensor_shutdown(std::slice::from_ref(&batch), &budget, true));
        tokio::select! {
            _ = &mut batch_cleanup => panic!("expected the first release to wait for its assignment"),
            observed = wait_for_blocked_shutdown_query(&mut blocked) => observed.unwrap(),
        }
        tokio::select! {
            _ = &mut batch_cleanup => panic!("the first release must keep retrying while locked"),
            _ = manager.handoff_stopped_sensor(late) => {}
        }
        let process = SensorProcessRepository::find_by_sensor_and_worker(
            pool,
            late_sensor,
            fixture.worker_id,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
        assert!(
            !SensorWorkloadRepository::is_current_fence(pool, late_fence)
                .await
                .unwrap()
        );

        blocked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        assert!(batch_cleanup.await);
        assert!(!budget.incomplete.load(Ordering::Acquire));
        assert!(
            !SensorWorkloadRepository::is_current_fence(pool, batch.workload.fence())
                .await
                .unwrap()
        );
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_retries_a_stopped_state_write_after_lock_timeout() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(1, 1).await;
        let (sensor, fence) = fixture.assignments[0];
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        let mut locked = blocker.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(fixture.database.schema())
            .execute(&mut *locked)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM sensor_process WHERE sensor = $1 FOR UPDATE")
            .bind(sensor)
            .fetch_one(&mut *locked)
            .await
            .unwrap();

        let manager = fixture.manager.clone();
        let shutdown =
            tokio::spawn(
                async move { manager.stop(Instant::now() + Duration::from_secs(6)).await },
            );
        let observed_retry = timeout(Duration::from_secs(3), async {
            let mut first_attempt = None;
            loop {
                sqlx::query("SELECT pg_stat_clear_snapshot()")
                    .execute(&mut *locked)
                    .await?;
                let waiting: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
                    "SELECT query_start FROM pg_stat_activity
                     WHERE pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                )
                .fetch_optional(&mut *locked)
                .await?;
                if let Some(attempt) = waiting {
                    if first_attempt.is_some_and(|first| first != attempt) {
                        return Ok::<_, sqlx::Error>(());
                    }
                    first_attempt = Some(attempt);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        locked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        let stopped = shutdown.await;
        let pool = fixture.database.pool();
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await;
        let current = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        fixture.database.cleanup().await.unwrap();

        observed_retry
            .expect("the stopped-state UPDATE should retry")
            .unwrap();
        stopped.unwrap().unwrap();
        let process = process.unwrap().unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
        assert!(!current.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_releases_leases_when_one_connection_cannot_write_stopped_state() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(1, 2).await;
        let manager = &fixture.manager;
        let (blocked_sensor, _) = fixture.assignments[0];
        let pool = fixture.database.pool();
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        let mut locked = blocker.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(fixture.database.schema())
            .execute(&mut *locked)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM sensor_process WHERE sensor = $1 FOR UPDATE")
            .bind(blocked_sensor)
            .fetch_one(&mut *locked)
            .await
            .unwrap();

        let stopped = manager.stop(Instant::now() + Duration::from_secs(4)).await;
        let mut released = Vec::new();
        for &(_, fence) in &fixture.assignments {
            released.push(SensorWorkloadRepository::is_current_fence(pool, fence).await);
        }
        locked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        let retry_deadline = Instant::now() + Duration::from_secs(5);
        let retried = manager.stop(retry_deadline).await;
        let published_retry_deadline = manager.inner.shutdown_deadline.borrow().unwrap().end;
        let row = SensorProcessRepository::find_by_sensor_and_worker(
            pool,
            blocked_sensor,
            fixture.worker_id,
        )
        .await
        .unwrap()
        .unwrap();
        fixture.database.cleanup().await.unwrap();
        assert!(
            stopped.is_err(),
            "the locked process row should remain incomplete"
        );
        assert!(released.into_iter().all(|current| !current.unwrap()));
        retried.unwrap();
        assert_eq!(published_retry_deadline, retry_deadline);
        assert_eq!(row.status, SensorProcessStatus::Stopped);
        assert_eq!(row.pid, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_demand_exit_retries_release_in_reconciliation() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor_id, fence) = fixture.assignments[0];
        let exited = {
            let mut sensors = manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&sensor_id).unwrap();
            let mut child = instance.child_process.take().unwrap();
            terminate_sensor_child(&mut child, &instance.sensor_ref)
                .await
                .unwrap();
            ExitedSensorProcess {
                sensor: instance.sensor.clone(),
                instance_identity: instance.token_rotation.clone(),
                exit_code: None,
                signal: None,
            }
        };
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        let mut blocked = blocker.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(fixture.database.schema())
            .execute(&mut *blocked)
            .await
            .unwrap();
        assert!(
            SensorWorkloadRepository::lock_current_fence(&mut blocked, sensor_id, fence,)
                .await
                .unwrap()
        );
        *manager.inner.running.write().await = true;
        let handling =
            manager.handle_unexpected_sensor_exit(exited, Instant::now() + Duration::from_secs(2));
        let finished = timeout(
            SENSOR_WORKLOAD_RELEASE_TIMEOUT + Duration::from_secs(2),
            handling,
        )
        .await;
        let pool = fixture.database.pool();
        // A timed-out write may still finish after PostgreSQL releases the
        // blocking lock. Reconciliation must accept either outcome.
        let held = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        blocked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor_id, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        let release_pending = manager
            .inner
            .pending_restarts
            .lock()
            .await
            .get(&sensor_id)
            .is_some_and(|pending| pending.cancelled && pending.release_pending);
        let reconciled = reconcile_once(manager).await;
        let settled = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let shutdown = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(finished.is_ok());
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
        assert!(held.unwrap());
        assert!(release_pending);
        reconciled.unwrap();
        assert!(!settled.unwrap());
        shutdown.unwrap();
    }

    #[cfg(unix)]
    async fn reconcile_once(manager: &SensorManager) -> Result<()> {
        let shutdown = manager.inner.shutdown.lock().await.clone();
        manager.reconcile_sensor_lifecycles(&shutdown).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_drains_staged_files_while_lifecycle_work_is_pending() {
        check_shutdown_staged_file_drain(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_shutdown_handoff_drains_staged_files_before_releasing_workload() {
        check_shutdown_staged_file_drain(true).await;
    }

    #[cfg(unix)]
    async fn check_shutdown_staged_file_drain(late_handoff: bool) {
        use attune_common::auth::{crypto_provider, JwtConfig};
        use attune_common::models::{
            ArtifactClassification, ArtifactType, ArtifactVisibility, OwnerType,
            RetentionPolicyType,
        };
        use attune_common::repositories::{
            artifact::{ArtifactRepository, CreateArtifactInput},
            Create,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        crypto_provider::install();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let jwt = JwtConfig::default();
        let provider = Arc::new(WorkerTokenProvider::new(1, "fixture", jwt.clone()));
        let fixture = shutdown_fixture_with_manager(2, 1, |pool, dir| {
            let mut manager = test_file_manager(pool, url, dir, Some(provider));
            Arc::get_mut(&mut manager.inner).unwrap().artifact_transport =
                Arc::new(VolumeTransport::new(dir));
            manager
        })
        .await;
        let (id, fence) = fixture.assignments[0];
        let sensor = fixture.manager.inner.sensors.read().await[&id]
            .sensor
            .clone();
        let pool = fixture.database.pool();
        let artifact = ArtifactRepository::create(
            pool,
            CreateArtifactInput {
                r#ref: "volume-drain-fixture".into(),
                scope: OwnerType::Sensor,
                owner: sensor.r#ref.clone(),
                r#type: ArtifactType::FileText,
                visibility: ArtifactVisibility::Private,
                classification: ArtifactClassification::General,
                retention_policy: RetentionPolicyType::Versions,
                retention_limit: 2,
                name: None,
                description: None,
                content_type: None,
                data: None,
            },
        )
        .await
        .unwrap();
        let allocate = || {
            ArtifactVersionRepository::create_file_backed(
                pool,
                artifact.id,
                &artifact.r#ref,
                "text/plain".into(),
                None,
                None,
                None,
            )
        };
        const BODY: &[u8] = b"completed volume file";
        let published = allocate().await.unwrap();
        ArtifactVersionRepository::mark_body_ready(
            pool,
            published.id,
            "e:published-drain-fixture",
            BODY.len() as i64,
            &attune_common::runtime_cache::sha256_bytes(BODY),
        )
        .await
        .unwrap()
        .unwrap();
        let version = allocate().await.unwrap();
        let path = version.file_path.unwrap();
        let published_path = published.file_path.unwrap();
        let base_dir = fixture.manager.inner.artifact_transport.base_dir();
        let source = std::path::Path::new(base_dir).join(&path);
        let published_source = std::path::Path::new(base_dir).join(&published_path);
        for staged in [&source, &published_source] {
            fs::create_dir_all(staged.parent().unwrap()).await.unwrap();
            fs::write(staged, BODY).await.unwrap();
        }
        let server_pool = pool.clone();
        let (pending_sent, pending_received) = tokio::sync::oneshot::channel();
        let mut server = tokio::spawn(async move {
            let mut pending_sent = Some(pending_sent);
            // The Ready version has the lower ID and still has a local copy.
            // The newer Pending upload must get the first transfer slot.
            for (method, route, status, path, expected_version) in [
                (
                    "POST",
                    "artifacts/complete-staged",
                    "409 Conflict",
                    &path,
                    version.id,
                ),
                ("PUT", "files", "202 Accepted", &path, version.id),
                (
                    "POST",
                    "artifacts/complete-staged",
                    "200 OK",
                    &path,
                    version.id,
                ),
                (
                    "POST",
                    "artifacts/complete",
                    "200 OK",
                    &published_path,
                    published.id,
                ),
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(
                    line,
                    format!("{method} /api/v1/internal/{route}/{path} HTTP/1.1\r\n")
                );
                let mut authorized = false;
                loop {
                    line.clear();
                    assert!(stream.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(token) = line.strip_prefix("authorization: Bearer ") {
                        let claims =
                            attune_common::sensor_file_delivery::validate_token(token.trim(), &jwt)
                                .unwrap();
                        let delivery = attune_common::sensor_file_delivery::credential(&claims)
                            .unwrap()
                            .unwrap();
                        assert_eq!(delivery.fence, fence);
                        assert_eq!(delivery.version, expected_version);
                        authorized = true;
                    }
                }
                assert!(authorized);
                assert!(
                    SensorWorkloadRepository::is_current_fence(&server_pool, fence)
                        .await
                        .unwrap()
                );
                if method == "PUT" {
                    let mut uploaded = [0; BODY.len()];
                    stream.read_exact(&mut uploaded).await.unwrap();
                    assert_eq!(&uploaded, BODY);
                }
                let response_body = if status == "409 Conflict" {
                    attune_common::sensor_file_delivery::STAGED_UPLOAD_RECEIPT_REQUIRED
                } else {
                    ""
                };
                let response = format!("HTTP/1.1 {status}\r\nx-attune-size: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}", BODY.len(), response_body.len());
                stream.write_all(response.as_bytes()).await.unwrap();
                if route == "artifacts/complete-staged" && status == "200 OK" {
                    let _ = pending_sent.take().unwrap().send(());
                }
            }
        });
        let manager = fixture.manager.clone();
        let (served, shutdown, pending_while_blocked) = if late_handoff {
            let mut instance = manager.inner.sensors.write().await.remove(&id).unwrap();
            instance
                .stop(
                    &manager.inner.stopped_sensor_cleanup,
                    Instant::now() + SENSOR_LOG_DRAIN_TIMEOUT,
                )
                .await
                .unwrap();
            let budget = Arc::new(ShutdownDbBudget::new(
                Instant::now() + Duration::from_secs(6),
                Instant::now() + Duration::from_secs(4),
                2,
            ));
            manager.inner.shutdown_handoffs.lock().await.cleanup = Some(budget);
            let (_, served) = tokio::join!(
                manager.handoff_stopped_sensor(instance),
                timeout(Duration::from_secs(4), &mut server)
            );
            (
                served,
                manager.stop(Instant::now() + Duration::from_secs(3)).await,
                None,
            )
        } else {
            let lifecycle = manager.inner.lifecycle_gate.read().await;
            let shutdown_manager = manager.clone();
            let shutdown = tokio::spawn(async move {
                shutdown_manager
                    .stop(Instant::now() + Duration::from_secs(6))
                    .await
            });
            let pending_while_blocked = timeout(Duration::from_secs(4), pending_received).await;
            drop(lifecycle);
            let served = timeout(Duration::from_secs(4), &mut server).await;
            (served, shutdown.await.unwrap(), Some(pending_while_blocked))
        };
        if served.is_err() {
            server.abort();
            let _ = server.await;
        }
        let removed = !source.exists() && !published_source.exists();
        let fence_current = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        fixture.database.cleanup().await.unwrap();
        if let Some(pending) = pending_while_blocked {
            pending.unwrap().unwrap();
        }
        served.unwrap().unwrap();
        assert!(removed);
        assert!(!fence_current.unwrap());
        shutdown.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn start_preserves_an_exit_queued_by_the_monitor() {
        let fixture = shutdown_fixture(2, 1).await;
        let (id, fence) = fixture.assignments[0];
        let manager = &fixture.manager;
        *manager.inner.running.write().await = true;
        let mut sensor = {
            let mut sensors = manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&id).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            instance.pending_exit = Some(ExitedSensorProcess {
                sensor: instance.sensor.clone(),
                instance_identity: instance.token_rotation.clone(),
                exit_code: None,
                signal: None,
            });
            instance.sensor.clone()
        };
        sensor.pack_ref = None;
        let start = manager.start_sensor(sensor, true).await;
        let pending = manager.inner.sensors.read().await.contains_key(&id);
        let held = SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence).await;
        let shutdown = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        start.unwrap();
        assert!(pending);
        assert!(held.unwrap());
        shutdown.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconciliation_retries_a_failed_no_demand_stop_write() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor_id, fence) = fixture.assignments[0];
        let exited = {
            let mut sensors = manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&sensor_id).unwrap();
            terminate_sensor_child(
                &mut instance.child_process.take().unwrap(),
                &instance.sensor_ref,
            )
            .await
            .unwrap();
            ExitedSensorProcess {
                sensor: instance.sensor.clone(),
                instance_identity: instance.token_rotation.clone(),
                exit_code: None,
                signal: None,
            }
        };
        let pool = fixture.database.pool();
        reject_fixture_stopped_state_writes(pool).await;
        *manager.inner.running.write().await = true;
        manager
            .handle_unexpected_sensor_exit(exited, Instant::now() + Duration::from_secs(2))
            .await;
        {
            let pending = manager.inner.pending_restarts.lock().await;
            let cleanup = pending.get(&sensor_id).unwrap();
            assert!(cleanup.cancelled);
            assert_eq!(cleanup.fence, fence);
        }
        sqlx::query("DROP TRIGGER reject_fixture_stop ON sensor_process")
            .execute(pool)
            .await
            .unwrap();
        reconcile_once(manager).await.unwrap();
        assert!(manager.inner.pending_restarts.lock().await.is_empty());
        assert!(!manager.sensor_instance_running(sensor_id).await);
        let row =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor_id, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.status, SensorProcessStatus::Stopped);
        assert_eq!(row.pid, None);
        manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_stop_retains_a_failed_stopped_state_write() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (id, fence) = fixture.assignments[0];
        let pool = fixture.database.pool();
        reject_fixture_stopped_state_writes(pool).await;
        assert!(manager.stop_sensor(id).await.is_err());
        assert!(!SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap());
        assert!(
            manager
                .inner
                .pending_targeted_stops
                .lock()
                .await
                .get(&id)
                .unwrap()
                .persist_pending
        );
        assert_eq!(manager.failed_count().await, 0);
        assert_eq!(manager.total_count().await, 1);
        sqlx::query("DROP TRIGGER reject_fixture_stop ON sensor_process")
            .execute(pool)
            .await
            .unwrap();
        reconcile_once(manager).await.unwrap();
        assert!(manager.inner.pending_targeted_stops.lock().await.is_empty());
        let state = SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.status, SensorProcessStatus::Stopped);
        assert_eq!(state.pid, None);
        manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_stop_releases_the_workload_while_its_process_row_is_locked() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 1).await;
        let (id, fence) = fixture.assignments[0];
        let pool = fixture.database.pool();
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        let mut tx = blocker.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(fixture.database.schema())
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM sensor_process WHERE sensor = $1 FOR UPDATE")
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
        let stopped = timeout(
            SENSOR_PROCESS_STATE_WRITE_TIMEOUT + Duration::from_secs(3),
            fixture.manager.stop_sensor(id),
        )
        .await;
        let released = !SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        blocker.close().await.unwrap();
        assert!(stopped.unwrap().is_err());
        assert!(released);
        reconcile_once(&fixture.manager).await.unwrap();
        assert!(fixture
            .manager
            .inner
            .pending_targeted_stops
            .lock()
            .await
            .is_empty());
        fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_stop_retries_process_state_while_workload_release_is_blocked() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (id, fence) = fixture.assignments[0];
        let pool = fixture.database.pool();
        let mut instance = manager.inner.sensors.write().await.remove(&id).unwrap();
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();
        manager.inner.pending_targeted_stops.lock().await.insert(
            id,
            PendingTargetedStop {
                sensor: instance.sensor.clone(),
                fence,
                persist_pending: true,
                release_pending: true,
            },
        );
        let mut blocker = pool.begin().await.unwrap();
        assert!(
            SensorWorkloadRepository::lock_current_fence(&mut blocker, id, fence)
                .await
                .unwrap()
        );
        let mut retry = Box::pin(manager.retry_pending_targeted_stop(id));
        let result = tokio::select! {
            ready = wait_for_blocked_shutdown_query(&mut blocker) => ready,
            _ = &mut retry => Err(anyhow!("Workload release did not wait for the assignment lock")),
        };
        let process = SensorProcessRepository::find_by_sensor_and_worker(
            &mut *blocker,
            id,
            fixture.worker_id,
        )
        .await;
        blocker.rollback().await.unwrap();
        let finished = if result.is_ok() {
            Some(retry.await)
        } else {
            None
        };
        let shutdown = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        result.unwrap();
        finished.unwrap().unwrap();
        let process = process.unwrap().unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
        shutdown.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_takes_over_exit_disposition_after_the_child_is_removed() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 1).await;
        let (sensor_id, _) = fixture.assignments[0];
        let exited = {
            let mut sensors = fixture.manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&sensor_id).unwrap();
            let mut child = instance.child_process.take().unwrap();
            terminate_sensor_child(&mut child, &instance.sensor_ref)
                .await
                .unwrap();
            ExitedSensorProcess {
                sensor: instance.sensor.clone(),
                instance_identity: instance.token_rotation.clone(),
                exit_code: None,
                signal: None,
            }
        };
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        let mut blocked = blocker.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(fixture.database.schema())
            .execute(&mut *blocked)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM sensor_process WHERE sensor = $1 FOR UPDATE")
            .bind(sensor_id)
            .execute(&mut *blocked)
            .await
            .unwrap();
        *fixture.manager.inner.running.write().await = true;
        let handler = {
            let manager = fixture.manager.clone();
            tokio::spawn(async move {
                manager
                    .handle_unexpected_sensor_exit(exited, Instant::now() + Duration::from_secs(2))
                    .await;
            })
        };
        wait_for_blocked_shutdown_query(&mut blocked).await.unwrap();
        assert!(fixture.manager.inner.sensors.read().await.is_empty());
        let shutdown = {
            let manager = fixture.manager.clone();
            tokio::spawn(
                async move { manager.stop(Instant::now() + Duration::from_secs(10)).await },
            )
        };
        let handed_off = timeout(Duration::from_secs(3), handler).await;
        blocked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        handed_off.unwrap().unwrap();
        shutdown.await.unwrap().unwrap();
        let process = SensorProcessRepository::find_by_sensor_and_worker(
            fixture.database.pool(),
            sensor_id,
            fixture.worker_id,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn duplicate_start_keeps_the_running_sensor() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor_id, fence) = fixture.assignments[0];
        let sensor = manager.inner.sensors.read().await[&sensor_id]
            .sensor
            .clone();
        *manager.inner.running.write().await = true;
        manager.start_sensor(sensor, false).await.unwrap();
        let instances = manager.inner.sensors.read().await;
        let instance = &instances[&sensor_id];
        assert_eq!(instance.workload.fence(), fence);
        assert_eq!(
            instance.child_process.as_ref().and_then(Child::id),
            Some(fixture.child_pids[0] as u32)
        );
        drop(instances);
        manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    async fn reject_fixture_stopped_state_writes(pool: &PgPool) {
        sqlx::raw_sql(
            "CREATE FUNCTION reject_fixture_stop() RETURNS trigger LANGUAGE plpgsql AS
              $$ BEGIN RAISE EXCEPTION 'fixture stop unavailable'; END; $$;
             CREATE TRIGGER reject_fixture_stop BEFORE UPDATE ON sensor_process
             FOR EACH ROW WHEN (NEW.status = 'stopped')
             EXECUTE FUNCTION reject_fixture_stop()",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    #[cfg(unix)]
    async fn enable_fixture_callback_demand(fixture: &ShutdownFixture, sensor_id: Id) {
        use attune_common::repositories::{
            runtime::UpdateWorkerInput, trigger::UpdateSensorInput, Update,
        };

        let pool = fixture.database.pool();
        let sensor = SensorRepository::update(
            pool,
            sensor_id,
            UpdateSensorInput {
                config: Some(serde_json::json!({
                    "inquiry_callback_adapters": {
                        "test.callback": {
                            "provider": "test",
                            "subject_kind": "user",
                            "request": {
                                "delivery_id_pointer": "/id",
                                "tenant_pointer": "/tenant",
                                "external_subject_pointer": "/user",
                                "response_handle_pointer": "/handle"
                            }
                        }
                    }
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(sensor.has_transport_demand());
        WorkerRepository::update(
            pool,
            fixture.worker_id,
            UpdateWorkerInput {
                capabilities: Some(serde_json::json!({"runtimes": ["shutdown-fixture"]})),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        {
            let mut connection = pool.acquire().await.unwrap();
            assert!(SensorAdmissionRepository::worker_is_eligible(
                &mut connection,
                sensor_id,
                fixture.worker_id
            )
            .await
            .unwrap());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_identity_survives_failed_preparation_after_the_child_is_removed() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor_id, fence) = fixture.assignments[0];
        let mut instance = manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor_id)
            .unwrap();
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();
        let mut sensor = instance.sensor.clone();
        let identity = instance.token_rotation.clone();
        manager.finish_targeted_sensor_stop(instance).await.unwrap();
        sensor.pack_ref = None;
        *manager.inner.running.write().await = true;
        manager.inner.pending_restarts.lock().await.insert(
            sensor_id,
            PendingSensorRestart {
                sensor: sensor.clone(),
                identity: identity.clone(),
                fence,
                cancelled: false,
                release_pending: false,
                deferred_failure: None,
            },
        );

        manager.start_sensor(sensor.clone(), true).await.unwrap();
        assert!(manager
            .prepare_sensor_start(sensor, false, &mut None)
            .await
            .is_err());
        assert_eq!(
            manager.pending_restart_fence(sensor_id, &identity).await,
            Some(fence)
        );
        assert!(!manager.sensor_instance_running(sensor_id).await);
        assert_eq!(manager.failed_count().await, 1);
        let pool = fixture.database.pool();
        reject_fixture_stopped_state_writes(pool).await;
        assert!(manager.stop_sensor(sensor_id).await.is_err());
        assert!(manager
            .pending_restart_fence(sensor_id, &identity)
            .await
            .is_none());
        assert!(manager
            .inner
            .pending_restarts
            .lock()
            .await
            .contains_key(&sensor_id));
        sqlx::query("DROP TRIGGER reject_fixture_stop ON sensor_process")
            .execute(pool)
            .await
            .unwrap();
        // Demand can return while the cancelled restart still needs cleanup.
        enable_fixture_callback_demand(&fixture, sensor_id).await;
        reconcile_once(manager).await.unwrap();
        assert!(!manager.sensor_instance_running(sensor_id).await);
        assert!(!manager
            .inner
            .pending_restarts
            .lock()
            .await
            .contains_key(&sensor_id));
        manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_failure_uses_the_replacement_process_fence() {
        use attune_common::repositories::sensor_workload::AcquireSensorWorkloadOutcome;

        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let (id, old_fence) = fixture.assignments[0];
        let previous = manager.inner.sensors.write().await.remove(&id).unwrap();
        let previous = manager.stop_removed_sensor(previous).await.unwrap();
        let sensor = previous.sensor.clone();
        let identity = previous.token_rotation.clone();
        manager.finish_targeted_sensor_stop(previous).await.unwrap();
        enable_fixture_callback_demand(&fixture, id).await;
        let AcquireSensorWorkloadOutcome::Acquired(lease) =
            SensorWorkloadRepository::acquire_or_renew(
                pool,
                AcquireSensorWorkloadInput {
                    sensor_id: id,
                    worker_id: fixture.worker_id,
                    worker_instance: manager.inner.worker_instance,
                    lease_seconds: 60,
                },
            )
            .await
            .unwrap()
        else {
            panic!("replacement workload was not acquired")
        };
        let attempted = SensorWorkloadRepository::begin_process(pool, lease)
            .await
            .unwrap()
            .unwrap()
            .fence();
        manager
            .persist_sensor_process_started(&sensor, attempted, Some(7), false)
            .await
            .unwrap();
        assert!(
            manager
                .persist_stopped_sensor_before_timeout(&sensor, attempted)
                .await
        );
        assert!(SensorWorkloadRepository::release(pool, attempted)
            .await
            .unwrap());
        manager.inner.pending_restarts.lock().await.insert(
            id,
            PendingSensorRestart {
                sensor: sensor.clone(),
                identity: identity.clone(),
                fence: old_fence,
                cancelled: false,
                release_pending: false,
                deferred_failure: None,
            },
        );
        let mut demand_blocker = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE rule IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *demand_blocker)
            .await
            .unwrap();
        manager
            .handle_sensor_restart_failure(sensor, identity.clone(), Some(attempted))
            .await;
        let queued = manager.inner.pending_restarts.lock().await[&id]
            .deferred_failure
            .clone()
            .unwrap();
        demand_blocker.rollback().await.unwrap();
        *manager.inner.running.write().await = true;
        let shutdown = manager.inner.shutdown.lock().await.clone();
        sqlx::raw_sql(
            "CREATE FUNCTION reject_fixture_restart_failure() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'fixture write rejected'; END; $$;
             CREATE TRIGGER reject_fixture_restart BEFORE UPDATE ON sensor_process FOR EACH ROW
             WHEN (NEW.status = 'backoff') EXECUTE FUNCTION reject_fixture_restart_failure()",
        )
        .execute(pool)
        .await
        .unwrap();
        manager
            .attempt_sensor_restart(id, identity.clone(), &shutdown)
            .await;
        let pending_attempt = manager.inner.pending_restarts.lock().await[&id]
            .deferred_failure
            .clone();
        sqlx::query("DROP TRIGGER reject_fixture_restart ON sensor_process")
            .execute(pool)
            .await
            .unwrap();
        // Model a write that committed while its acknowledgement was lost.
        let accounted = {
            let mut conn = pool.acquire().await.unwrap();
            SensorProcessRepository::mark_restart_failure(
                &mut conn,
                MarkSensorProcessFailedInput {
                    sensor: id,
                    worker: fixture.worker_id,
                    status: SensorProcessStatus::Backoff,
                    exit_code: None,
                    signal: None,
                    stopped_at: None,
                    stderr_excerpt: None,
                    active_rule_count: 1,
                    next_restart_at: None,
                    workload_fence: Some(attempted),
                },
                queued.attempt,
            )
            .await
            .unwrap()
            .unwrap()
        };
        manager
            .attempt_sensor_restart(id, identity.clone(), &shutdown)
            .await;
        let pending = manager.pending_restart_fence(id, &identity).await;
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id).await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert_ne!(attempted, old_fence);
        assert_eq!(queued.process_write_fence, Some(attempted));
        assert_eq!(
            pending_attempt.map(|pending| pending.attempt),
            Some(queued.attempt)
        );
        assert_eq!(pending, Some(attempted));
        let process = process.unwrap().unwrap();
        assert_eq!(process.status, SensorProcessStatus::Backoff);
        assert_eq!(process.consecutive_failures, 1);
        assert_eq!(process.last_stopped_at, accounted.last_stopped_at);
        assert_eq!(process.updated, accounted.updated);
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_failure_resumes_after_replacement_stop_cleanup() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let (id, attempted) = fixture.assignments[0];
        let old_fence = SensorWorkloadFence {
            generation: attempted.generation - 1,
            ..attempted
        };
        let instance = manager.inner.sensors.write().await.remove(&id).unwrap();
        let instance = manager.stop_removed_sensor(instance).await.unwrap();
        let sensor = instance.sensor.clone();
        let identity = Arc::new(SensorTokenRotation::default());
        enable_fixture_callback_demand(&fixture, id).await;
        manager.inner.pending_restarts.lock().await.insert(
            id,
            PendingSensorRestart {
                sensor: sensor.clone(),
                identity: identity.clone(),
                fence: old_fence,
                cancelled: false,
                release_pending: false,
                deferred_failure: None,
            },
        );
        reject_fixture_stopped_state_writes(pool).await;
        let stop_result = manager.finish_targeted_sensor_stop(instance).await;
        manager
            .handle_sensor_restart_failure(sensor, identity.clone(), Some(attempted))
            .await;
        let pending_before = manager.pending_restart_fence(id, &identity).await;
        let cleanup_fence = manager
            .inner
            .pending_targeted_stops
            .lock()
            .await
            .get(&id)
            .filter(|stop| stop.persist_pending && !stop.release_pending)
            .map(|stop| stop.fence);
        sqlx::query("DROP TRIGGER reject_fixture_stop ON sensor_process")
            .execute(pool)
            .await
            .unwrap();
        *manager.inner.running.write().await = true;
        let reconciled = reconcile_once(manager).await;
        let shutdown = manager.inner.shutdown.lock().await.clone();
        manager
            .attempt_sensor_restart(id, identity.clone(), &shutdown)
            .await;
        let pending_after = manager.pending_restart_fence(id, &identity).await;
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id).await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(stop_result.is_err());
        assert_eq!(pending_before, Some(old_fence));
        assert_eq!(cleanup_fence, Some(attempted));
        reconciled.unwrap();
        assert_eq!(pending_after, Some(attempted));
        let process = process.unwrap().unwrap();
        assert_eq!(process.status, SensorProcessStatus::Backoff);
        assert_eq!(process.consecutive_failures, 1);
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_rechecks_the_owned_group_after_it_exits() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor_id, _) = fixture.assignments[0];
        let mut instance = manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor_id)
            .unwrap();
        let mut sensor = instance.sensor.clone();
        sensor.pack_ref = None;
        let group = instance.process_group.clone();
        manager
            .record_unconfirmed_teardown(&sensor, &group, &anyhow!("fixture group still present"))
            .await;
        *manager.inner.running.write().await = true;

        let error = manager
            .start_sensor(sensor.clone(), false)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("teardown remains unconfirmed"));
        terminate_sensor_child(instance.child_process.as_mut().unwrap(), &sensor.r#ref)
            .await
            .unwrap();
        let error = manager.start_sensor(sensor, false).await.unwrap_err();
        assert!(error.to_string().contains("has no pack_ref"));
        assert!(group.confirmed.get().is_some());
        assert!(!manager
            .inner
            .unconfirmed_teardown
            .lock()
            .await
            .contains_key(&sensor_id));

        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();
        manager.finish_targeted_sensor_stop(instance).await.unwrap();
        manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconciliation_visits_other_sensors_after_unconfirmed_teardown() {
        let fixture = shutdown_fixture(2, 2).await;
        let manager = &fixture.manager;
        let (blocked_id, _) = fixture.assignments[0];
        let (unrelated_id, _) = fixture.assignments[1];
        enable_fixture_callback_demand(&fixture, blocked_id).await;
        let mut blocked = manager
            .inner
            .sensors
            .write()
            .await
            .remove(&blocked_id)
            .unwrap();
        manager
            .record_unconfirmed_teardown(
                &blocked.sensor,
                &blocked.process_group,
                &anyhow!("fixture process group is still running"),
            )
            .await;
        *manager.inner.running.write().await = true;

        reconcile_once(manager).await.unwrap();
        assert!(manager
            .inner
            .unconfirmed_teardown
            .lock()
            .await
            .contains_key(&blocked_id));
        assert!(!manager.sensor_instance_running(unrelated_id).await);
        manager.stop_owned_sensor(&mut blocked, None).await.unwrap();
        manager.finish_targeted_sensor_stop(blocked).await.unwrap();
        manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconciliation_finishes_confirmed_teardown_without_demand() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (id, fence) = fixture.assignments[0];
        let mut member = Command::new("sleep")
            .arg("60")
            .process_group(fixture.child_pids[0])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (sensor, group) = {
            let mut instances = manager.inner.sensors.write().await;
            let instance = instances.get_mut(&id).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            (instance.sensor.clone(), instance.process_group.clone())
        };
        manager
            .record_unconfirmed_teardown(&sensor, &group, &anyhow!("fixture group member is live"))
            .await;
        *manager.inner.running.write().await = true;
        reconcile_once(manager).await.unwrap();
        assert!(manager
            .inner
            .unconfirmed_teardown
            .lock()
            .await
            .contains_key(&id));
        member.kill().await.unwrap();
        reconcile_once(manager).await.unwrap();
        assert!(manager.inner.unconfirmed_teardown.lock().await.is_empty());
        assert!(!manager.inner.sensors.read().await.contains_key(&id));
        let pool = fixture.database.pool();
        assert!(!SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap());
        let row = SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, SensorProcessStatus::Stopped);
        assert_eq!(row.pid, None);
        manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_classification_uses_demand_added_during_workload_release() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor_id, fence) = fixture.assignments[0];
        let exited = {
            let mut sensors = manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&sensor_id).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            assert!(!instance.sensor.has_transport_demand());
            ExitedSensorProcess {
                sensor: instance.sensor.clone(),
                instance_identity: instance.token_rotation.clone(),
                exit_code: Some(7),
                signal: None,
            }
        };
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        let mut locked = blocker.begin().await.unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), true)")
            .bind(fixture.database.schema())
            .execute(&mut *locked)
            .await
            .unwrap();
        sqlx::query("SELECT 1 FROM sensor_workload_assignment WHERE workload = $1 FOR UPDATE")
            .bind(fence.workload_id)
            .fetch_one(&mut *locked)
            .await
            .unwrap();
        *manager.inner.running.write().await = true;
        let mut handling = Box::pin(
            manager.handle_unexpected_sensor_exit(exited, Instant::now() + Duration::from_secs(2)),
        );
        let waiting = tokio::select! {
            _ = &mut handling => None,
            result = wait_for_blocked_shutdown_query(&mut locked) => Some(result),
        };
        if matches!(waiting, Some(Ok(()))) {
            enable_fixture_callback_demand(&fixture, sensor_id).await;
        }
        locked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        if waiting.is_some() {
            handling.await;
        }
        let row = SensorProcessRepository::find_by_sensor_and_worker(
            fixture.database.pool(),
            sensor_id,
            fixture.worker_id,
        )
        .await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        waiting
            .expect("exit handling returned before its release could wait")
            .unwrap();
        let row = row.unwrap().unwrap();
        assert_eq!(row.status, SensorProcessStatus::Backoff);
        assert_eq!(row.last_exit_code, Some(7));
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exit_diagnostic_survives_a_failed_demand_lookup() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let (id, fence) = fixture.assignments[0];
        enable_fixture_callback_demand(&fixture, id).await;
        let exited = {
            let mut sensors = manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&id).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            instance
                .token_rotation
                .sensitive_logs
                .store(true, Ordering::Release);
            ExitedSensorProcess {
                sensor: instance.sensor.clone(),
                instance_identity: instance.token_rotation.clone(),
                exit_code: Some(7),
                signal: None,
            }
        };
        let mut blocker = pool.acquire().await.unwrap();
        let mut locked = blocker.begin().await.unwrap();
        sqlx::query("LOCK TABLE rule IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locked)
            .await
            .unwrap();
        *manager.inner.running.write().await = true;
        manager
            .handle_unexpected_sensor_exit(exited.clone(), Instant::now() + Duration::from_secs(2))
            .await;
        locked.rollback().await.unwrap();
        drop(blocker);
        let released = !SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap();
        let retained = manager
            .inner
            .sensors
            .read()
            .await
            .get(&id)
            .and_then(|instance| instance.exit_stderr_excerpt.clone());
        // The retry has no readable diagnostics. Its backoff record needs the
        // protected-log notice collected while the workload was live.
        exited
            .instance_identity
            .sensitive_logs
            .store(false, Ordering::Release);
        manager
            .handle_unexpected_sensor_exit(exited, Instant::now() + Duration::from_secs(2))
            .await;
        let row =
            SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id).await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(released);
        assert_eq!(
            retained.as_deref(),
            Some("Sensor diagnostics are protected; inspect its authorized runtime logs")
        );
        assert_eq!(row.unwrap().unwrap().stderr_excerpt, retained);
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_stop_fallback_cannot_cancel_a_later_lifecycle() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let old_lifecycle = {
            let mut owned = manager.inner.shutdown_processes.lock().unwrap();
            std::mem::replace(&mut owned.lifecycle, Arc::new(()))
        };
        let shutdown = manager.inner.shutdown.lock().await.clone();
        manager.force_shutdown_lifecycle(&old_lifecycle);
        let forced = manager
            .inner
            .shutdown_processes
            .lock()
            .unwrap()
            .force_requested;
        let cancelled = shutdown.is_cancelled();
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(!forced);
        assert!(!cancelled);
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deferred_crash_records_backoff_after_the_group_exits() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (id, fence) = fixture.assignments[0];
        let pool = fixture.database.pool();
        let sensor = SensorRepository::find_by_id(pool, id)
            .await
            .unwrap()
            .unwrap();
        assert!(!sensor.has_transport_demand());
        enable_fixture_callback_demand(&fixture, id).await;
        let mut member = Command::new("sleep")
            .arg("60")
            .process_group(fixture.child_pids[0])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (exited, group) = {
            let mut instances = manager.inner.sensors.write().await;
            let instance = instances.get_mut(&id).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            (
                ExitedSensorProcess {
                    sensor,
                    instance_identity: instance.token_rotation.clone(),
                    exit_code: Some(7),
                    signal: None,
                },
                instance.process_group.clone(),
            )
        };
        manager
            .record_unconfirmed_teardown(
                &exited.sensor,
                &group,
                &anyhow!("fixture group member is live"),
            )
            .await;
        *manager.inner.running.write().await = true;
        let identity = exited.instance_identity.clone();
        manager
            .handle_unexpected_sensor_exit(exited, Instant::now() + Duration::from_secs(2))
            .await;
        let held = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        member.kill().await.unwrap();
        sqlx::raw_sql(
            "CREATE FUNCTION reject_fixture_crash_accounting() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'fixture write rejected'; END; $$;
             CREATE TRIGGER reject_fixture_crash BEFORE UPDATE ON sensor_process FOR EACH ROW
             WHEN (NEW.status = 'backoff') EXECUTE FUNCTION reject_fixture_crash_accounting()",
        )
        .execute(pool)
        .await
        .unwrap();
        let reconciled = reconcile_once(manager).await;
        let pending = manager
            .inner
            .pending_restarts
            .lock()
            .await
            .get(&id)
            .and_then(|restart| restart.deferred_failure.clone());
        sqlx::query("DROP TRIGGER reject_fixture_crash ON sensor_process")
            .execute(pool)
            .await
            .unwrap();
        let shutdown = manager.inner.shutdown.lock().await.clone();
        manager
            .attempt_sensor_restart(id, identity, &shutdown)
            .await;
        let row =
            SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id).await;
        let shutdown = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(held.unwrap());
        reconciled.unwrap();
        let row = row.unwrap().unwrap();
        let attempt = pending.expect("the crashed generation must remain queued for accounting");
        assert_eq!(
            row.meta.get("restart_failure_attempt"),
            Some(&serde_json::json!(attempt.attempt))
        );
        assert_eq!(row.status, SensorProcessStatus::Backoff);
        assert_eq!(row.last_exit_code, Some(7));
        assert_eq!(row.consecutive_failures, 1);
        assert_eq!(row.active_rule_count, 0);
        shutdown.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn targeted_stop_settles_after_the_retained_group_exits() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (id, fence) = fixture.assignments[0];
        let pool = fixture.database.pool();
        *manager.inner.running.write().await = true;
        let mut member = Command::new("sleep")
            .arg("60")
            .process_group(fixture.child_pids[0])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stopped = manager.stop_sensor(id).await;
        let held = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let before =
            SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id).await;
        // The targeted stop can signal the member, but this test owns its reap.
        member.wait().await.unwrap();
        let reconciled = reconcile_once(manager).await;
        let released = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let after =
            SensorProcessRepository::find_by_sensor_and_worker(pool, id, fixture.worker_id).await;
        let shutdown = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(stopped.is_err());
        assert!(held.unwrap());
        assert_eq!(
            before.unwrap().unwrap().status,
            SensorProcessStatus::Running
        );
        reconciled.unwrap();
        assert!(!released.unwrap());
        let row = after.unwrap().unwrap();
        assert_eq!(row.status, SensorProcessStatus::Stopped);
        assert_eq!(row.pid, None);
        shutdown.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn manager_restart_clears_the_previous_cleanup_failure() {
        let fixture = shutdown_fixture(2, 0).await;
        let manager = &fixture.manager;
        let cleanup = &manager.inner.stopped_sensor_cleanup;
        cleanup.failed.store(true, Ordering::Release);
        let first_stop = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        let start = manager.start().await;
        let second_stop = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(first_stop.is_err());
        start.unwrap();
        second_stop.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_joins_reconciliation_with_blocked_eligibility_query() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        // Keep an enabled sensor for discovery without leaving a shutdown
        // batch that also needs the worker table held by this test.
        manager.stop_sensor(fixture.assignments[0].0).await.unwrap();
        let pool = fixture.database.pool();
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), false)")
            .bind(fixture.database.schema())
            .execute(&mut blocker)
            .await
            .unwrap();
        let mut locked = blocker.begin().await.unwrap();
        sqlx::query("LOCK TABLE worker IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locked)
            .await
            .unwrap();
        let shutdown = manager.inner.shutdown.lock().await.clone();
        let reconciliation = manager.clone();
        *manager.inner.reconciliation_task.lock().await = Some(tokio::spawn(async move {
            reconciliation.lifecycle_reconciliation_loop(shutdown).await;
        }));

        let blocked = wait_for_blocked_shutdown_query(&mut locked).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        let shut_down = manager.stop(deadline).await;
        let closed = timeout_at(deadline, pool.close()).await;
        locked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        fixture.database.cleanup().await.unwrap();

        blocked.expect("reconciliation must reach the locked worker query");
        shut_down.expect("shutdown must join cancelled reconciliation");
        closed.expect("pool still had a checked-out connection after shutdown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_releases_lifecycle_gate_before_joining_reconciliation() {
        let fixture = shutdown_fixture(2, 0).await;
        let manager = &fixture.manager;
        let gate = manager.inner.lifecycle_gate.read().await;
        let deadline = Instant::now() + Duration::from_secs(5);
        let stopping = manager.clone();
        let stop = tokio::spawn(async move { stopping.stop(deadline).await });
        let writer_queued = timeout_at(deadline, async {
            while manager.inner.lifecycle_gate.try_read().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let reconciliation = manager.clone();
        *manager.inner.reconciliation_task.lock().await = Some(tokio::spawn(async move {
            let _gate = reconciliation.inner.lifecycle_gate.read().await;
        }));
        drop(gate);
        let result = stop.await;
        fixture.database.cleanup().await.unwrap();
        writer_queued.expect("shutdown should queue behind the lifecycle reader");
        result.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_joins_a_restart_with_blocked_sensor_lookup() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor_id, fence) = fixture.assignments[0];
        let pool = fixture.database.pool();
        let mut instance = manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor_id)
            .unwrap();
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();
        SensorWorkloadRepository::release(pool, fence)
            .await
            .unwrap();
        manager.inner.pending_restarts.lock().await.insert(
            sensor_id,
            PendingSensorRestart {
                sensor: instance.sensor.clone(),
                identity: instance.token_rotation.clone(),
                fence,
                cancelled: false,
                release_pending: false,
                deferred_failure: None,
            },
        );
        *manager.inner.running.write().await = true;

        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), false)")
            .bind(fixture.database.schema())
            .execute(&mut blocker)
            .await
            .unwrap();
        let mut locked = blocker.begin().await.unwrap();
        // Block the restart lookup while allowing shutdown to count rules
        // and write the process's stopped state.
        sqlx::query("LOCK TABLE sensor IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locked)
            .await
            .unwrap();
        manager.schedule_sensor_restart(sensor_id, instance.token_rotation.clone(), Duration::ZERO);
        let blocked = wait_for_blocked_shutdown_query(&mut locked).await;
        let deadline = Instant::now() + Duration::from_secs(3);
        let stopped = manager.stop(deadline).await;
        let joined = manager.inner.stopped_sensor_cleanup.tasks.is_empty();
        let closed = timeout_at(deadline, pool.close()).await;

        locked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        fixture.database.cleanup().await.unwrap();

        blocked.expect("scheduled restart must reach the locked sensor query");
        stopped.expect("shutdown must join the cancelled restart");
        assert!(joined);
        closed.expect("the cancelled restart still held a pool connection");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lease_loss_signals_the_child_while_its_lifecycle_lock_is_held() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor, _) = fixture.assignments[0];
        let rotation = manager.inner.sensors.read().await[&sensor]
            .token_rotation
            .clone();
        let lifecycle_lock = manager.sensor_lifecycle_lock(sensor).await;
        let locked = lifecycle_lock.lock().await;
        let mut stopping = Box::pin(manager.stop_sensor_after_lease_loss(sensor, &rotation));
        let observed = timeout(Duration::from_secs(2), async {
            loop {
                {
                    let mut sensors = manager.inner.sensors.write().await;
                    let child = sensors
                        .get_mut(&sensor)
                        .unwrap()
                        .child_process
                        .as_mut()
                        .unwrap();
                    if child.try_wait().unwrap().is_some() {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let exited = tokio::select! {
            _ = &mut stopping => None,
            result = observed => Some(result.is_ok()),
        };
        drop(locked);
        if exited.is_some() {
            stopping.await;
        }
        manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();

        assert!(
            exited == Some(true),
            "lease loss must signal the child before waiting for the lifecycle lock"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn late_unstarted_release_shares_shutdown_connection_budget() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(2, 2).await;
        let manager = &fixture.manager;
        let mut instances = std::mem::take(&mut *manager.inner.sensors.write().await)
            .into_values()
            .collect::<Vec<_>>();
        for instance in &mut instances {
            manager.stop_owned_sensor(instance, None).await.unwrap();
        }
        let [batch, late] = instances.as_slice() else {
            panic!("expected two stopped instances");
        };
        let mut blocker = sqlx::PgConnection::connect(fixture.database.database_url())
            .await
            .unwrap();
        sqlx::query("SELECT set_config('search_path', quote_ident($1), false)")
            .bind(fixture.database.schema())
            .execute(&mut blocker)
            .await
            .unwrap();
        let mut blocked = blocker.begin().await.unwrap();
        for instance in [batch, late] {
            assert!(SensorWorkloadRepository::lock_current_fence(
                &mut blocked,
                instance.sensor.id,
                instance.workload.fence(),
            )
            .await
            .unwrap());
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let budget = Arc::new(ShutdownDbBudget::new(deadline, deadline, 2));
        manager.inner.shutdown_handoffs.lock().await.cleanup = Some(budget.clone());
        let mut batch_release = Box::pin(manager.release_shutdown_workload(
            &batch.sensor.r#ref,
            batch.workload.fence(),
            &budget,
        ));
        tokio::select! {
            _ = &mut batch_release => panic!("batch release reached a locked assignment"),
            ready = wait_for_blocked_shutdown_query(&mut blocked) => ready.unwrap(),
        }
        let mut late_release = Box::pin(
            manager.handoff_unstarted_sensor(late.sensor.r#ref.clone(), late.workload.clone()),
        );
        let persisted = tokio::select! {
            biased;
            _ = &mut late_release => panic!("late release reached a locked assignment"),
            _ = &mut batch_release => panic!("batch release reached a locked assignment"),
            result = timeout(Duration::from_secs(3), manager.persist_shutdown_sensor(&batch.sensor, batch.workload.fence(), &budget, budget.deadline, None)) => result,
        };
        blocked.rollback().await.unwrap();
        let (released, ()) = tokio::join!(batch_release, late_release);
        assert!(released);
        assert!(persisted.expect("a stopped-state write should have its reserved connection"));
        assert!(!budget.incomplete.load(Ordering::Acquire));
        drop(blocker);
        manager.stop(deadline).await.unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_persists_a_child_handed_off_after_the_drain_cutoff() {
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor, fence) = fixture.assignments[0];
        let lifecycle = fixture.manager.inner.lifecycle_gate.read().await;
        let mut instance = fixture
            .manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor)
            .unwrap();
        instance
            .stop(
                &fixture.manager.inner.stopped_sensor_cleanup,
                Instant::now() + SENSOR_LOG_DRAIN_TIMEOUT,
            )
            .await
            .unwrap();
        let manager = fixture.manager.clone();
        let deadline = Instant::now() + Duration::from_secs(25);
        let stop = tokio::spawn(async move { manager.stop(deadline).await });
        let shutdown = fixture.manager.inner.shutdown.lock().await.clone();
        shutdown.cancelled().await;
        // Run the lifecycle cutoff with the caller still holding its read
        // guard. Leave the final five seconds for the database operations.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(21)).await;
        tokio::time::resume();
        timeout(Duration::from_secs(2), async {
            while fixture
                .manager
                .inner
                .shutdown_handoffs
                .lock()
                .await
                .cleanup
                .is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!stop.is_finished());
        let log_closure = CancellationToken::new();
        instance.log_tasks_closed = Some(log_closure.clone());
        let handoff = fixture.manager.handoff_stopped_sensor(instance);
        let ((), still_owned) = tokio::join!(handoff, async {
            let pending = timeout(Duration::from_secs(2), async {
                loop {
                    if fixture
                        .manager
                        .inner
                        .pending_shutdown_work
                        .lock()
                        .unwrap()
                        .contains_key(&fence)
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await;
            let still_owned =
                SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence).await;
            log_closure.cancel();
            pending.unwrap();
            still_owned
        });
        drop(lifecycle);
        assert!(stop.await.unwrap().is_err());
        assert!(still_owned.unwrap());

        let pool = fixture.database.pool();
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
        let assignment = SensorWorkloadRepository::find_assignment(pool, fence.workload_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(assignment.generation, fence.generation);
        assert_eq!(assignment.worker, None);
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_runtime_candidate_cleanup_is_tracked() {
        for valid_root in [true, false] {
            let fixture = tempfile::tempdir().unwrap();
            let runtime_root = fixture.path().join("runtimes");
            let namespace = runtime_root.join("fixture");
            tokio::fs::create_dir_all(&namespace).await.unwrap();
            let directory = tempfile::tempdir_in(&namespace).unwrap();
            let path = directory.path().to_path_buf();
            let cleanup = StoppedSensorCleanup::default();
            let leader_path = fixture.path().join("setup.pid");
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", "printf '%s' \"$$\" > \"$1\"; exec sleep 60", "setup"])
                .arg(&leader_path);
            let mut setup_process = None;
            let mut setup = Box::pin(RuntimeSetupProcess::output(
                &mut command,
                &mut setup_process,
            ));
            let ready = timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(pid) = fs::read_to_string(&leader_path)
                        .await
                        .ok()
                        .and_then(|pid| pid.parse::<i32>().ok())
                    {
                        return pid;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            let group = tokio::select! {
                result = &mut setup => panic!("setup exited before cancellation: {result:?}"),
                ready = ready => ready.unwrap(),
            };
            drop(setup);
            drop(RuntimeCandidate {
                directory: Some(directory),
                runtime_root: if valid_root {
                    runtime_root
                } else {
                    fixture.path().join("unowned")
                },
                cleanup: cleanup.clone(),
                setup_process,
            });
            cleanup.tasks.close();
            cleanup.tasks.wait().await;
            assert_eq!(cleanup.failed.load(Ordering::Acquire), !valid_root);
            assert_eq!(path.exists(), !valid_root);
            assert_eq!(unsafe { libc::kill(-group, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
        }
    }

    #[tokio::test]
    async fn interrupted_runtime_candidate_is_retained_without_process_tree_confirmation() {
        let runtime_root = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir_in(runtime_root.path()).unwrap();
        let path = directory.path().to_path_buf();
        let cleanup = StoppedSensorCleanup::default();
        drop(RuntimeCandidate {
            directory: Some(directory),
            runtime_root: runtime_root.path().to_path_buf(),
            cleanup: cleanup.clone(),
            setup_process: Some(RuntimeSetupProcess {
                cancellation: CancellationToken::new(),
                completion: None,
                observer: None,
            }),
        });
        cleanup.tasks.close();
        cleanup.tasks.wait().await;
        assert!(!cleanup.confirm_preparation(&StoppedSensorCleanup::default()));
        assert!(path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_interpreter_probe_joins_before_releasing_its_fence() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor, fence) = fixture.assignments[0];
        let mut instance = manager.inner.sensors.write().await.remove(&sensor).unwrap();
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();

        let preparation = manager.track_legacy_sensor_preparation(&instance.sensor, fence);
        let cleanup = preparation.0.clone();
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        let mut probe = Box::pin(cleanup.probe_runtime_command(command, Duration::from_secs(10)));
        let observer = tokio::select! {
            biased;
            _ = &mut probe => None,
            _ = tokio::task::yield_now() => cleanup
                .quarantined_setup
                .lock()
                .unwrap()
                .as_mut()
                .and_then(|setup| setup.observer.take()),
        };
        drop(probe);
        drop(preparation);
        let still_current =
            SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence).await;
        let joined = timeout(Duration::from_secs(5), cleanup.tasks.wait()).await;
        let confirmed = observer.is_some_and(|observer| observer.is_stopped());

        manager
            .retry_pending_preparations(&CancellationToken::new(), None)
            .await;
        let released =
            SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence).await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(still_current.unwrap());
        joined.unwrap();
        assert!(confirmed, "the probe must be reaped and both pipes drained");
        assert!(!released.unwrap());
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn deferred_legacy_setup_retains_the_lease_until_its_tree_exits() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let (sensor_id, fence) = fixture.assignments[0];
        let mut instance = manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor_id)
            .unwrap();
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();
        let runtime_cleanup = &manager.inner.stopped_sensor_cleanup;
        let preparation = runtime_cleanup.track_preparation();
        let cleanup = preparation.0.clone();
        let root = tempfile::tempdir().unwrap();
        let namespace = root.path().join("fixture");
        tokio::fs::create_dir(&namespace).await.unwrap();
        let directory = tempfile::tempdir_in(&namespace).unwrap();
        let path = directory.path().to_owned();
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        let tree = SetupProcessTree::spawn(command).unwrap();
        let observer = tree.exit_observer();
        drop(RuntimeCandidate {
            directory: Some(directory),
            runtime_root: root.path().to_owned(),
            cleanup: cleanup.clone(),
            setup_process: Some(RuntimeSetupProcess {
                cancellation: CancellationToken::new(),
                completion: None,
                observer: Some(observer),
            }),
        });
        drop(preparation);
        manager.inner.pending_preparations.lock().unwrap().insert(
            sensor_id,
            PendingSensorPreparation {
                sensor_ref: instance.sensor_ref.clone(),
                pack_ref: instance.sensor.pack_ref.clone(),
                fence,
                cleanup: SensorPreparationCleanup::Legacy(cleanup.clone()),
            },
        );
        cleanup.tasks.wait().await;
        let shutdown = CancellationToken::new();
        manager.retry_pending_preparations(&shutdown, None).await;
        let still_current = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let quarantined = path.exists();

        shutdown.cancel();
        let (_, setup_exit) = tree.collect(&shutdown).await;
        manager
            .retry_pending_preparations(&CancellationToken::new(), None)
            .await;
        let released = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        let removed = !path.exists();
        fixture.database.cleanup().await.unwrap();
        assert!(still_current.unwrap());
        assert!(quarantined);
        assert!(setup_exit.shutdown_confirmed());
        assert!(!released.unwrap());
        stopped.unwrap();
        assert!(removed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropped_recipe_startup_retains_its_fence_until_preparation_settles() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let (sensor, fence) = fixture.assignments[0];
        let mut instance = manager.inner.sensors.write().await.remove(&sensor).unwrap();
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();

        let (task_started, started) = tokio::sync::oneshot::channel();
        let (cancel_seen, cancelled) = tokio::sync::oneshot::channel();
        let (allow_exit, exiting) = tokio::sync::oneshot::channel();
        let mut preparation = Box::pin(manager.prepare_tracked_sensor_recipe(
            &instance.sensor,
            fence,
            |stop| async move {
                task_started.send(()).unwrap();
                stop.cancelled().await;
                cancel_seen.send(()).unwrap();
                exiting.await.unwrap();
                Err(attune_common::runtime_lifecycle::Error::PreparationCancelled)
            },
        ));
        tokio::select! {
            result = &mut preparation => panic!("preparation settled before cancellation: {:?}", result.err()),
            outcome = timeout(Duration::from_secs(2), started) => outcome.unwrap().unwrap(),
        }
        drop(preparation);
        timeout(Duration::from_secs(2), cancelled)
            .await
            .unwrap()
            .unwrap();
        let cleanup = manager.inner.pending_preparations.lock().unwrap()[&sensor]
            .cleanup
            .tasks()
            .clone();
        let shutdown = CancellationToken::new();
        manager.retry_pending_preparations(&shutdown, None).await;
        let still_current = SensorWorkloadRepository::is_current_fence(pool, fence).await;

        allow_exit.send(()).unwrap();
        timeout(Duration::from_secs(2), cleanup.wait())
            .await
            .unwrap();
        manager.retry_pending_preparations(&shutdown, None).await;
        let still_held = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();
        assert!(still_current.unwrap());
        assert!(!still_held.unwrap());
        stopped.unwrap();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn runtime_setup_descendant_fixture() {
        let Some(root) = std::env::var_os("ATTUNE_TEST_SETUP_TREE_ROOT").map(PathBuf::from) else {
            return;
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let ready = root.join("ready");
        if std::env::var_os("ATTUNE_TEST_SETUP_TREE_DESCENDANT").is_some() {
            std::fs::write(&ready, b"started").unwrap();
            while !root.join("release").is_file() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
        }
        let mut descendant = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sensor_manager::tests::runtime_setup_descendant_fixture",
            ])
            .env("ATTUNE_TEST_SETUP_TREE_DESCENDANT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        while std::time::Instant::now() < deadline {
            if ready.is_file() {
                // Complete the setup leader normally while its descendant is active.
                std::process::exit(0);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = descendant.kill();
        let _ = descendant.wait();
        panic!("Setup descendant did not start");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_sensor_job_confirms_stop_and_allows_a_replacement() {
        let root = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "sensor_manager::tests::runtime_setup_descendant_fixture",
            ])
            .env("ATTUNE_TEST_SETUP_TREE_ROOT", root.path())
            .env_remove("ATTUNE_TEST_SETUP_TREE_DESCENDANT")
            .kill_on_drop(true);
        let (mut child, group) =
            spawn_sensor_process(&mut command, Instant::now() + Duration::from_secs(6)).unwrap();
        let leader = timeout(Duration::from_secs(6), child.wait()).await;
        let before_stop = group.observe_exit().await;
        group.force_stop(None);
        let stopped = timeout(Duration::from_secs(2), async {
            while group.observe_exit().await.is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        // Release the fixture helper before asserting. It also has a local deadline.
        fs::write(root.path().join("release"), b"release")
            .await
            .unwrap();
        assert!(leader.unwrap().unwrap().success());
        assert!(root.path().join("ready").is_file());
        assert!(before_stop.is_err());
        stopped.unwrap();
        group.observe_exit().await.unwrap();

        let mut replacement = Command::new(std::env::current_exe().unwrap());
        replacement.arg("--list").stdout(Stdio::null());
        let (mut child, group) =
            spawn_sensor_process(&mut replacement, Instant::now() + Duration::from_secs(6))
                .unwrap();
        assert!(timeout(Duration::from_secs(6), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        group.confirm_exit().await.unwrap();
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn runtime_setup_rejects_success_while_a_descendant_is_still_running() {
        let root = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "sensor_manager::tests::runtime_setup_descendant_fixture",
            ])
            .env("ATTUNE_TEST_SETUP_TREE_ROOT", root.path())
            .env_remove("ATTUNE_TEST_SETUP_TREE_DESCENDANT");
        let mut owner = None;
        let result = timeout(
            Duration::from_secs(6),
            RuntimeSetupProcess::output(&mut command, &mut owner),
        )
        .await;
        std::fs::write(root.path().join("release"), b"release").unwrap();
        assert!(root.path().join("ready").is_file());
        let error = result.unwrap().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Runtime setup did not finish before process-tree teardown"),
            "{error:#}"
        );
        assert!(owner.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_keeps_the_workload_live_through_log_finalization() {
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor, fence) = fixture.assignments[0];
        let (finish_output, output_finished) = tokio::sync::oneshot::channel::<()>();
        let output_task = tokio::spawn(async move {
            output_finished.await.unwrap();
            Ok(())
        });
        let (previous_output, process_group) = {
            let mut instances = fixture.manager.inner.sensors.write().await;
            let instance = instances.get_mut(&sensor).unwrap();
            (
                instance.stdout_handle.replace(output_task),
                instance.process_group.clone(),
            )
        };
        previous_output.unwrap().await.unwrap().unwrap();

        let manager = fixture.manager.clone();
        let shutdown =
            tokio::spawn(
                async move { manager.stop(Instant::now() + Duration::from_secs(10)).await },
            );
        timeout(Duration::from_secs(4), async {
            while process_group.confirmed.get().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let pool = fixture.database.pool();
        let retained = SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap();
        finish_output.send(()).unwrap();
        shutdown.await.unwrap().unwrap();
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        assert_eq!(process.pid, None);
        assert!(!SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap());
        fixture.database.cleanup().await.unwrap();
        assert!(retained);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn log_seal_failure_is_reported_after_fenced_shutdown() {
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor, fence) = fixture.assignments[0];
        let old = fixture
            .manager
            .inner
            .sensors
            .write()
            .await
            .get_mut(&sensor)
            .unwrap()
            .stdout_handle
            .replace(tokio::spawn(async { Err(anyhow!("fixture seal failed")) }));
        old.unwrap().await.unwrap().unwrap();
        assert!(fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .is_err());
        let pool = fixture.database.pool();
        assert!(!SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap());
        let row =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(row.status, SensorProcessStatus::Stopped);
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reap_terminates_descendants_before_the_exit_enters_the_queue() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (id, _) = fixture.assignments[0];
        let mut member = Command::new("sleep")
            .arg("60")
            .process_group(fixture.child_pids[0])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let rotation = {
            let mut sensors = manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&id).unwrap();
            let child = instance.child_process.as_mut().unwrap();
            // Terminate the leader alone, as an unexpected crash would.
            child.start_kill().unwrap();
            timeout(
                Duration::from_secs(2),
                attune_common::runtime_setup_process::wait_for_unix_child_exit(child),
            )
            .await
            .unwrap()
            .unwrap();
            let exit_status = instance
                .process_group
                .try_reap_exited_leader(child)
                .unwrap()
                .unwrap();
            instance.child_process = None;
            instance.pending_exit = Some(ExitedSensorProcess {
                sensor: instance.sensor.clone(),
                instance_identity: instance.token_rotation.clone(),
                exit_code: exit_status.code(),
                signal: exit_signal(&exit_status),
            });
            instance.cancel_token_rotation();
            instance.token_rotation.clone()
        };
        manager.stop_sensor_after_lease_loss(id, &rotation).await;
        let member_status = timeout(Duration::from_secs(2), member.wait()).await;
        if member_status.is_err() {
            member.kill().await.unwrap();
        }
        let preserved = manager.inner.sensors.read().await[&id]
            .pending_exit
            .is_some();
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();
        assert!(preserved);
        assert_eq!(
            exit_signal(&member_status.unwrap().unwrap()),
            Some(libc::SIGKILL)
        );
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_startup_transfers_its_spawned_instance_to_tracked_teardown() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor, fence) = fixture.assignments[0];
        let instance = manager.inner.sensors.write().await.remove(&sensor).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let startup = SensorStartup::new(CancellationToken::new(), deadline);
        startup.mark_spawned();
        let owned = SpawnedSensorStartup {
            manager,
            startup: &startup,
            instance: Some(instance),
            _tracked: manager.inner.stopped_sensor_cleanup.tasks.token(),
        };
        drop(owned);
        let stopped = manager.stop(deadline).await;
        let current =
            SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence).await;
        fixture.database.cleanup().await.unwrap();
        stopped.unwrap();
        assert!(!current.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_signals_the_child_even_when_the_sensor_map_is_locked() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor, _) = fixture.assignments[0];
        let sensors = manager.inner.sensors.write().await;
        let stopped = manager
            .stop(Instant::now() + Duration::from_millis(100))
            .await;
        let exit = timeout(
            Duration::from_secs(2),
            attune_common::runtime_setup_process::wait_for_unix_child_exit(
                sensors[&sensor].child_process.as_ref().unwrap(),
            ),
        )
        .await;
        drop(sensors);
        let drained = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();
        assert!(stopped.is_err());
        exit.expect("the map lock must not prevent termination")
            .unwrap();
        drained.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_settles_a_forced_stop_after_the_drain_cutoff() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let (sensor, fence) = fixture.assignments[0];
        let mut instance = manager.inner.sensors.write().await.remove(&sensor).unwrap();
        instance
            .process_group
            .force_stop(instance.child_process.as_mut());
        manager
            .retain_failed_stop(instance, &anyhow!("fixture drain cutoff"))
            .await;
        let deadline = Instant::now() + Duration::from_secs(4);
        manager
            .inner
            .shutdown_deadline
            .send_replace(Some(SensorShutdownDeadline {
                drain: Instant::now(),
                end: deadline,
            }));
        let _ = manager.stop(deadline).await;
        let pool = fixture.database.pool();
        let current = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        let row =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await;
        fixture.database.cleanup().await.unwrap();
        assert_eq!(row.unwrap().unwrap().status, SensorProcessStatus::Stopped);
        assert!(!current.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_retains_workload_when_group_teardown_is_unconfirmed() {
        let fixture = shutdown_fixture(1, 1).await;
        let (sensor, fence) = fixture.assignments[0];
        let renewal = {
            let mut sensors = fixture.manager.inner.sensors.write().await;
            let instance = sensors.get_mut(&sensor).unwrap();
            instance.process_group = Arc::new(SensorProcessGroup::new(None));
            instance.workload_renewal.clone()
        };
        assert!(fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .is_err());
        assert!(renewal.is_cancelled());
        let pool = fixture.database.pool();
        assert!(SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap());
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(process.status, SensorProcessStatus::Running);
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_observes_a_previously_signaled_group_without_signaling_again() {
        let fixture = shutdown_fixture(2, 1).await;
        let (id, fence) = fixture.assignments[0];
        let mut member = Command::new("sleep")
            .arg("60")
            .process_group(fixture.child_pids[0])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (sensor, group) = {
            let mut instances = fixture.manager.inner.sensors.write().await;
            let instance = instances.get_mut(&id).unwrap();
            instance.child_process.take().unwrap().kill().await.unwrap();
            (instance.sensor.clone(), instance.process_group.clone())
        };
        fixture
            .manager
            .record_unconfirmed_teardown(
                &sensor,
                &group,
                &anyhow!("fixture previously attempted group teardown"),
            )
            .await;
        let stopped = fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await;
        let still_running = member.try_wait();
        member.kill().await.unwrap();
        let held = SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence).await;
        fixture.database.cleanup().await.unwrap();

        assert!(stopped.is_err());
        assert!(still_running.unwrap().is_none());
        assert!(held.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pack_deletion_waits_for_retained_sensor_teardown() {
        let fixture = shutdown_fixture(1, 1).await;
        let manager = &fixture.manager;
        let (id, _) = fixture.assignments[0];
        let pack_ref = "deleted_fixture";
        let runtime = std::path::Path::new(&manager.inner.runtime_envs_dir).join(pack_ref);
        tokio::fs::create_dir_all(&runtime).await.unwrap();
        let mut descendant = Command::new("sleep")
            .arg("60")
            .process_group(fixture.child_pids[0])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut instance = manager.inner.sensors.write().await.remove(&id).unwrap();
        instance.sensor.pack_ref = Some(pack_ref.into());
        instance
            .child_process
            .as_mut()
            .unwrap()
            .kill()
            .await
            .unwrap();
        manager
            .retain_failed_stop(instance, &anyhow!("fixture descendant still live"))
            .await;

        let deferred = manager.handle_pack_deleted(0, pack_ref, &[], &[]).await;
        let preserved = runtime.exists();
        descendant.kill().await.unwrap();
        let cleaned = manager.handle_pack_deleted(0, pack_ref, &[], &[]).await;
        let removed = !runtime.exists();
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        assert!(deferred
            .unwrap_err()
            .to_string()
            .contains("teardown pending"));
        assert!(preserved);
        cleaned.unwrap();
        assert!(removed);
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_retries_release_after_log_writers_join() {
        let fixture = shutdown_fixture(2, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let (sensor_id, fence) = fixture.assignments[0];
        let mut instance = manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor_id)
            .unwrap();
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();
        let closed = CancellationToken::new();
        instance.log_tasks_closed = Some(closed.clone());
        let budget =
            ShutdownDbBudget::new(Instant::now() + Duration::from_secs(1), Instant::now(), 2);
        let first = manager
            .finish_sensor_shutdown(std::slice::from_ref(&instance), &budget, true)
            .await;
        let held = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        closed.cancel();
        let budget =
            ShutdownDbBudget::new(Instant::now() + Duration::from_secs(5), Instant::now(), 2);
        let retry = manager.finish_sensor_shutdown(&[], &budget, true).await;
        let released = SensorWorkloadRepository::is_current_fence(pool, fence).await;
        fixture.database.cleanup().await.unwrap();
        assert!(!first);
        assert!(held.unwrap());
        assert!(retry);
        assert!(!released.unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pack_deletion_sees_children_owned_by_shutdown() {
        let fixture = shutdown_fixture(3, 1).await;
        let manager = &fixture.manager;
        let (id, _) = fixture.assignments[0];
        let pid = fixture.child_pids[0];
        let pack_ref = "deleted_fixture";
        let runtime = std::path::Path::new(&manager.inner.runtime_envs_dir).join(pack_ref);
        tokio::fs::create_dir_all(&runtime).await.unwrap();
        manager
            .inner
            .sensors
            .write()
            .await
            .get_mut(&id)
            .unwrap()
            .sensor
            .pack_ref = Some(pack_ref.into());
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);

        let mut catalog = fixture.database.pool().begin().await.unwrap();
        PackRepository::acquire_mutation_lock(&mut catalog, pack_ref)
            .await
            .unwrap();
        let deleting = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.handle_pack_deleted(0, pack_ref, &[], &[]).await })
        };
        let catalog_wait = wait_for_blocked_shutdown_query(&mut catalog).await;
        let stop = {
            let manager = manager.clone();
            tokio::spawn(
                async move { manager.stop(Instant::now() + Duration::from_secs(12)).await },
            )
        };
        let removed = timeout(Duration::from_secs(2), async {
            while manager.inner.sensors.read().await.contains_key(&id) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let catalog_unlocked = catalog.rollback().await;
        let deferred = deleting.await;
        let preserved = runtime.exists();
        // The batch still owns the leader. Resuming it delivers the TERM
        // queued by shutdown so the fixture can finish without the full grace.
        unsafe { libc::kill(pid, libc::SIGCONT) };
        let stopped = stop.await;
        fixture.database.cleanup().await.unwrap();

        catalog_wait.unwrap();
        removed.unwrap();
        catalog_unlocked.unwrap();
        assert!(deferred
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("teardown pending"));
        assert!(preserved);
        stopped.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_cancels_admission_waiting_on_a_database_lock() {
        use attune_common::repositories::sensor_admission::SensorAdmissionRepository;
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor, old) = fixture.assignments[0];
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        // Own a database lock that blocks a new admission before COMMIT.
        let mut blocker = pool.begin().await.unwrap();
        SensorAdmissionRepository::lock_mutations(&mut blocker)
            .await
            .unwrap();
        let shutdown = CancellationToken::new();
        let (cancelled, ready) = tokio::join!(
            timeout(
                Duration::from_secs(6),
                manager.acquire_sensor_workload(sensor, &shutdown)
            ),
            async {
                let ready = wait_for_blocked_shutdown_query(&mut blocker).await;
                shutdown.cancel();
                ready
            }
        );
        blocker.rollback().await.unwrap();
        let assignment = SensorWorkloadRepository::find_assignment(pool, old.workload_id).await;
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();

        ready.unwrap();
        assert!(cancelled.unwrap().unwrap().is_none());
        assert_eq!(assignment.unwrap().unwrap().generation, old.generation);
        stopped.unwrap();
    }

    #[tokio::test]
    async fn startup_rejects_a_lease_that_expired_before_spawn() {
        let startup = SensorStartup::new(CancellationToken::new(), Instant::now());
        let running = RwLock::new(true);
        let mut command = Command::new("attune-unused-expired-startup-fixture");
        let error = startup
            .spawn(
                &running,
                &mut command,
                std::time::Instant::now(),
                std::future::ready(Ok((Instant::now(), ()))),
            )
            .await
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(!startup.spawned.load(Ordering::Acquire));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_rejects_a_released_fence_before_lease_expiry() {
        use attune_common::repositories::{
            runtime::UpdateWorkerInput, trigger::UpdateSensorInput, Update,
        };

        let fixture = shutdown_fixture(2, 1).await;
        let pool = fixture.database.pool();
        let (id, fence) = fixture.assignments[0];
        enable_fixture_callback_demand(&fixture, id).await;
        let set_worker_zone = |zone| {
            WorkerRepository::update(
                pool,
                fence.worker_id,
                UpdateWorkerInput {
                    capabilities: Some(serde_json::json!({
                        "runtimes": ["shutdown-fixture"],
                        "labels": { "zone": zone }
                    })),
                    ..Default::default()
                },
            )
        };
        set_worker_zone("east").await.unwrap();
        SensorRepository::update(
            pool,
            id,
            UpdateSensorInput {
                worker_selector: Some(serde_json::json!({"zone": "east"})),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sensor = fixture.manager.inner.sensors.read().await[&id]
            .sensor
            .clone();
        let pack = sensor.pack_ref.as_deref().unwrap();
        let cutoff = SensorWorkloadRepository::current_fence_deadline_for_sensor_scope(
            pool,
            fence,
            &sensor.r#ref,
            pack,
        )
        .await
        .unwrap()
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        let available =
            SensorWorkloadRepository::retain_launch_fence(&mut tx, fence, &sensor.r#ref, pack)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        set_worker_zone("west").await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        let misplaced =
            SensorWorkloadRepository::retain_launch_fence(&mut tx, fence, &sensor.r#ref, pack)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        set_worker_zone("east").await.unwrap();
        WorkerRepository::set_cordoned(pool, fence.worker_id, true, None, None)
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        let cordoned =
            SensorWorkloadRepository::retain_launch_fence(&mut tx, fence, &sensor.r#ref, pack)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        WorkerRepository::set_cordoned(pool, fence.worker_id, false, None, None)
            .await
            .unwrap();
        assert!(SensorWorkloadRepository::release(pool, fence)
            .await
            .unwrap());
        let startup = SensorStartup::new(CancellationToken::new(), cutoff.into());
        let mut command = Command::new("/bin/true");
        let result = startup
            .spawn(&RwLock::new(true), &mut command, cutoff, async {
                let mut tx = pool.begin().await.map_err(io::Error::other)?;
                let deadline = SensorWorkloadRepository::retain_launch_fence(
                    &mut tx,
                    fence,
                    &sensor.r#ref,
                    pack,
                )
                .await
                .map_err(io::Error::other)?
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Fixture's fence was released",
                    )
                })?;
                Ok((deadline.into(), tx))
            })
            .await;
        let stopped = fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await;
        fixture.database.cleanup().await.unwrap();
        assert!(
            available.is_some(),
            "the fixture starts with an eligible worker"
        );
        assert!(misplaced.is_none(), "changed placement invalidates launch");
        assert!(
            cordoned.is_none(),
            "a cordoned worker cannot retain launch authority"
        );
        assert_eq!(
            result.err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!startup.spawned.load(Ordering::Acquire));
        stopped.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn startup_watchdog_uses_the_latest_confirmed_lease() {
        let began = Instant::now();
        let startup = SensorStartup::new(CancellationToken::new(), began + Duration::from_secs(15));
        let expired = startup.lease_expired();
        tokio::pin!(expired);
        assert!(timeout(Duration::from_secs(10), &mut expired)
            .await
            .is_err());
        startup.extend_lease(began + Duration::from_secs(25));
        startup.extend_lease(began + Duration::from_secs(19));
        assert!(timeout(Duration::from_secs(14), &mut expired)
            .await
            .is_err());
        expired.await;
        assert_eq!(Instant::now(), began + Duration::from_secs(25));
    }

    #[tokio::test(start_paused = true)]
    async fn startup_watchdog_reserves_teardown_time_when_the_child_spawns() {
        let began = Instant::now();
        let deadline = began + Duration::from_secs(15);
        let startup = SensorStartup::new(CancellationToken::new(), deadline);
        let expired = startup.lease_expired();
        tokio::pin!(expired);
        assert!(timeout(Duration::from_secs(1), &mut expired).await.is_err());
        startup.mark_spawned();
        expired.await;
        assert_eq!(Instant::now(), deadline - SENSOR_WORKLOAD_STOP_RESERVE);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_releases_committed_admission_without_acknowledgement() {
        use super::commit_relay::{Class, Decision, OwnedCommitRelay};
        use anyhow::{bail, ensure};
        use attune_common::models::{WorkerRole, WorkerType};
        use attune_common::repositories::runtime::CreateWorkerInput;
        use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};

        let fixture = shutdown_fixture(4, 2).await;
        let (sensor, previous) = fixture.assignments[0];
        let (_, unrelated) = fixture.assignments[1];
        fixture.manager.stop_sensor(sensor).await.unwrap();
        enable_fixture_callback_demand(&fixture, sensor).await;
        let observer = fixture.database.pool();
        let opts: PgConnectOptions = fixture.database.database_url().parse().unwrap();
        let mut relay = OwnedCommitRelay::start_with_selection(
            format!("{}:{}", opts.get_host(), opts.get_port()),
            previous.workload_id,
            vec![Class::SelectedOnly],
            Some(|sql| {
                sql.starts_with(
                    b"UPDATE sensor_workload_assignment AS assignment SET generation = generation + 1, renewed_at = clock_timestamp()",
                )
            }),
        )
        .await
        .unwrap();
        let pool = PgPoolOptions::new().max_connections(2).connect_lazy_with(
            opts.host("127.0.0.1")
                .port(relay.port)
                .ssl_mode(PgSslMode::Disable)
                .options([("search_path", fixture.database.schema())]),
        );
        let manager = test_file_manager(
            pool.clone(),
            "http://127.0.0.1:1".into(),
            fixture._directory.path().to_str().unwrap(),
            None,
        );
        let case = async {
            let worker = WorkerRepository::register_incarnation(
                observer,
                CreateWorkerInput {
                    name: "shutdown-manager".into(),
                    worker_type: WorkerType::Local,
                    runtime: None,
                    host: None,
                    port: None,
                    status: None,
                    capabilities: Some(serde_json::json!({"runtimes": ["shutdown-fixture"]})),
                    meta: None,
                },
                WorkerRole::Sensor,
                manager.inner.worker_instance,
            )
            .await?;
            manager.set_worker_id(worker.id);
            let shutdown = manager.inner.shutdown.lock().await.clone();
            let admission = async {
                let _lifecycle = manager.inner.lifecycle_gate.read().await;
                manager.acquire_sensor_workload(sensor, &shutdown).await
            };
            tokio::pin!(admission);
            let held = tokio::select! {
                event = timeout(Duration::from_secs(5), relay.next_event()) => event??,
                _ = &mut admission => bail!("admission returned ahead of the acknowledgement gate"),
            };
            ensure!(
                held.connection == 1 && held.status == b'I' && held.class == Class::SelectedOnly
            );
            let observer_pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
                .fetch_one(observer)
                .await?;
            ensure!(
                observer_pid != held.backend_pid,
                "the commit witness needs an independent connection"
            );
            let committed =
                SensorWorkloadRepository::find_assignment(observer, previous.workload_id)
                    .await?
                    .context("committed assignment was not visible")?;
            ensure!(committed.generation == previous.generation + 1);
            ensure!(committed.worker == Some(worker.id));
            ensure!(committed.worker_instance == Some(manager.inner.worker_instance));

            let deadline = Instant::now() + Duration::from_secs(2);
            let (stopped, admitted) = timeout_at(deadline + Duration::from_millis(150), async {
                tokio::join!(manager.stop(deadline), &mut admission)
            })
            .await
            .context("shutdown and recovery exceeded the shared cutoff")?;
            ensure!(
                stopped.is_err(),
                "shutdown should report the interrupted lifecycle"
            );
            ensure!(admitted
                .unwrap_err()
                .to_string()
                .contains("commit timed out"));
            ensure!(
                !manager
                    .inner
                    .stopped_sensor_cleanup
                    .failed
                    .load(Ordering::Acquire),
                "the exact release was not acknowledged"
            );
            let released =
                SensorWorkloadRepository::find_assignment(observer, previous.workload_id)
                    .await?
                    .context("released assignment was not visible")?;
            ensure!(released.generation == committed.generation);
            ensure!(released.worker.is_none() && released.worker_instance.is_none());
            ensure!(SensorWorkloadRepository::is_current_fence(observer, unrelated).await?);
            // The manager may already have disposed of the held connection.
            let _ = held.decide(Decision::Disconnect);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        relay.release_holds();
        let relay_result = relay.shutdown().await;
        pool.close().await;
        let stopped = fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(5))
            .await;
        fixture.database.cleanup().await.unwrap();
        case.unwrap();
        stopped.unwrap();
        assert_eq!(relay_result.unwrap().held, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_deadline_bounds_a_blocked_admission_commit() {
        let fixture = shutdown_fixture(4, 2).await;
        let (running, running_fence) = fixture.assignments[0];
        let (starting, starting_fence) = fixture.assignments[1];
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        manager.stop_sensor(starting).await.unwrap();
        enable_fixture_callback_demand(&fixture, starting).await;
        // The deferred trigger runs at COMMIT, after preparation has
        // returned the new fence. Releasing the fixture lock allows the
        // database to finish the commit after the manager cutoff.
        sqlx::raw_sql(
            "CREATE FUNCTION block_fixture_admission_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF NEW.generation > OLD.generation THEN
                     PERFORM pg_advisory_xact_lock(271839);
                 END IF;
                 RETURN NEW;
             END $$;
             CREATE CONSTRAINT TRIGGER block_fixture_admission_commit
                 AFTER UPDATE ON sensor_workload_assignment
                 DEFERRABLE INITIALLY DEFERRED
                 FOR EACH ROW EXECUTE FUNCTION block_fixture_admission_commit();",
        )
        .execute(pool)
        .await
        .unwrap();
        let mut blocker = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(271839)")
            .execute(&mut *blocker)
            .await
            .unwrap();

        let shutdown = manager.inner.shutdown.lock().await.clone();
        let mut admission = Box::pin(async {
            let _lifecycle = manager.inner.lifecycle_gate.read().await;
            manager.acquire_sensor_workload(starting, &shutdown).await
        });
        let blocked = tokio::select! {
            result = wait_for_blocked_shutdown_query(&mut blocker) => result,
            _ = &mut admission => Err(anyhow!("Sensor admission finished before its blocked COMMIT")),
        };
        let stopped = if blocked.is_ok() {
            let deadline = Instant::now() + Duration::from_millis(500);
            manager.begin_shutdown(deadline);
            shutdown.cancel();
            Some(
                timeout_at(deadline + Duration::from_millis(150), async {
                    tokio::join!(manager.stop(deadline), &mut admission)
                })
                .await,
            )
        } else {
            None
        };
        drop(admission);
        blocker.rollback().await.unwrap();
        let running_assignment =
            SensorWorkloadRepository::find_assignment(pool, running_fence.workload_id).await;
        // Wait for the original transaction to release the worker row it
        // locked before preparing the admission.
        let mut observer = pool.begin().await.unwrap();
        WorkerRepository::find_registration_for_share(&mut observer, fixture.worker_id)
            .await
            .unwrap();
        let starting_assignment =
            SensorWorkloadRepository::find_assignment(pool, starting_fence.workload_id).await;
        let observed: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *observer)
            .await
            .unwrap();
        observer.commit().await.unwrap();
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, running, fixture.worker_id)
                .await;
        fixture.database.cleanup().await.unwrap();

        blocked.unwrap();
        let (drain, admission) = stopped
            .unwrap()
            .expect("startup and drain exceeded the shared cutoff");
        assert!(admission
            .unwrap_err()
            .to_string()
            .contains("commit timed out"));
        assert!(drain.is_err());
        assert!(running_assignment.unwrap().unwrap().worker.is_none());
        let starting_assignment = starting_assignment.unwrap().unwrap();
        assert_eq!(starting_assignment.worker, Some(starting_fence.worker_id));
        assert!(starting_assignment.generation > starting_fence.generation);
        assert!(
            starting_assignment.lease_expires_at.unwrap()
                <= observed + chrono::Duration::seconds(SENSOR_WORKLOAD_STARTUP_LEASE_SECONDS)
        );
        assert_eq!(
            process.unwrap().unwrap().status,
            SensorProcessStatus::Stopped
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacement_cannot_advance_an_unconfirmed_process_group() {
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor_id, fence) = fixture.assignments[0];
        let (sensor, mut child) = {
            let mut instances = fixture.manager.inner.sensors.write().await;
            let instance = instances.get_mut(&sensor_id).unwrap();
            instance.process_group = Arc::new(SensorProcessGroup::new(None));
            (
                instance.sensor.clone(),
                instance.child_process.take().unwrap(),
            )
        };
        terminate_sensor_child(&mut child, &sensor.r#ref)
            .await
            .unwrap();
        *fixture.manager.inner.running.write().await = true;
        assert!(fixture.manager.start_sensor(sensor, false).await.is_err());
        assert!(
            SensorWorkloadRepository::is_current_fence(fixture.database.pool(), fence)
                .await
                .unwrap()
        );
        assert!(fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .is_err());
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn confirmed_stop_clears_only_its_own_restart_block() {
        let fixture = shutdown_fixture(2, 1).await;
        let (sensor_id, _) = fixture.assignments[0];
        let mut instance = fixture
            .manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor_id)
            .unwrap();
        let group = instance.process_group.clone();
        let manager = &fixture.manager;
        manager
            .record_unconfirmed_teardown(&instance.sensor, &group, &anyhow!("test blocker"))
            .await;
        let other = Arc::new(SensorProcessGroup::new(None));
        manager.clear_confirmed_teardown(sensor_id, &other).await;
        assert!(manager
            .inner
            .unconfirmed_teardown
            .lock()
            .await
            .contains_key(&sensor_id));
        manager
            .stop_owned_sensor(&mut instance, None)
            .await
            .unwrap();
        assert!(!manager
            .inner
            .unconfirmed_teardown
            .lock()
            .await
            .contains_key(&sensor_id));
        manager.finish_targeted_sensor_stop(instance).await.unwrap();
        manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopped_and_failed_state_writes_preserve_a_replacement_workload() {
        use attune_common::{
            models::{WorkerRole, WorkerType},
            repositories::{
                runtime::CreateWorkerInput, sensor_workload::AcquireSensorWorkloadOutcome,
            },
        };

        let fixture = shutdown_fixture(1, 1).await;
        let pool = fixture.database.pool();
        let (sensor, old_fence) = fixture.assignments[0];
        let mut instance = fixture
            .manager
            .inner
            .sensors
            .write()
            .await
            .remove(&sensor)
            .unwrap();
        let cleanup = StoppedSensorCleanup::default();
        instance
            .stop(&cleanup, Instant::now() + SENSOR_LOG_DRAIN_TIMEOUT)
            .await
            .unwrap();
        cleanup.tasks.close();
        cleanup.tasks.wait().await;
        assert!(SensorWorkloadRepository::release(pool, old_fence)
            .await
            .unwrap());
        let AcquireSensorWorkloadOutcome::Acquired(lease) =
            SensorWorkloadRepository::acquire_or_renew(
                pool,
                AcquireSensorWorkloadInput {
                    sensor_id: sensor,
                    worker_id: old_fence.worker_id,
                    worker_instance: uuid::Uuid::new_v4(),
                    lease_seconds: 60,
                },
            )
            .await
            .unwrap()
        else {
            panic!("replacement lease unavailable")
        };
        let replacement = SensorWorkloadRepository::begin_process(pool, lease)
            .await
            .unwrap()
            .unwrap();
        let replacement_pid = 42;
        let previous_process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert!(fixture
            .manager
            .persist_sensor_process_started(&instance.sensor, old_fence, Some(7), true)
            .await
            .is_err());
        assert!(fixture
            .manager
            .persist_sensor_process_stopped(&instance.sensor, old_fence, None)
            .await
            .is_err());
        assert!(SensorProcessRepository::mark_failed_or_backoff(
            pool,
            MarkSensorProcessFailedInput {
                sensor,
                worker: old_fence.worker_id,
                status: SensorProcessStatus::Backoff,
                exit_code: Some(1),
                signal: None,
                stopped_at: None,
                stderr_excerpt: None,
                active_rule_count: 1,
                next_restart_at: Some(Utc::now()),
                workload_fence: Some(old_fence),
            },
        )
        .await
        .unwrap()
        .is_none());
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(process.status, previous_process.status);
        assert_eq!(process.last_stopped_at, previous_process.last_stopped_at);
        assert_eq!(process.updated, previous_process.updated);

        // Expire the same-worker replacement before it has written a process
        // row. Its retained assignment must not strand the departed PID.
        sqlx::query(
            "UPDATE sensor_workload_assignment
             SET lease_expires_at = clock_timestamp() - INTERVAL '1 second'
             WHERE workload = $1 AND generation = $2",
        )
        .bind(replacement.workload_id)
        .bind(replacement.generation)
        .execute(pool)
        .await
        .unwrap();
        let stopped_after_expiry = fixture
            .manager
            .persist_sensor_process_stopped(&instance.sensor, old_fence, None)
            .await;
        let repaired =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await;

        let AcquireSensorWorkloadOutcome::Acquired(lease) =
            SensorWorkloadRepository::acquire_or_renew(
                pool,
                AcquireSensorWorkloadInput {
                    sensor_id: sensor,
                    worker_id: replacement.worker_id,
                    worker_instance: replacement.worker_instance,
                    lease_seconds: 60,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expired replacement lease was not reacquired");
        };
        let replacement = SensorWorkloadRepository::begin_process(pool, lease)
            .await
            .unwrap()
            .unwrap();
        fixture
            .manager
            .persist_sensor_process_started(
                &instance.sensor,
                replacement.fence(),
                Some(replacement_pid),
                false,
            )
            .await
            .unwrap();
        fixture
            .manager
            .persist_sensor_process_stopped(&instance.sensor, old_fence, None)
            .await
            .unwrap();
        assert!(SensorProcessRepository::record_alerted(
            pool,
            RecordSensorProcessAlertedInput {
                sensor,
                worker: fixture.worker_id,
                failure_count: 3,
                alerted_at: None,
                process_meta: previous_process.meta,
            }
        )
        .await
        .unwrap()
        .is_none());
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(process.status, SensorProcessStatus::Running);
        assert_eq!(process.pid, Some(replacement_pid as i32));
        assert_eq!(process.last_alerted_failure_count, 0);
        assert!(SensorWorkloadRepository::release(pool, replacement.fence())
            .await
            .unwrap());
        let worker_instance = uuid::Uuid::new_v4();
        let other_worker = WorkerRepository::register_incarnation(
            pool,
            CreateWorkerInput {
                name: "shutdown-other-worker".into(),
                worker_type: WorkerType::Local,
                runtime: None,
                host: None,
                port: None,
                status: None,
                capabilities: None,
                meta: None,
            },
            WorkerRole::Sensor,
            worker_instance,
        )
        .await
        .unwrap();
        let AcquireSensorWorkloadOutcome::Acquired(lease) =
            SensorWorkloadRepository::acquire_or_renew(
                pool,
                AcquireSensorWorkloadInput {
                    sensor_id: sensor,
                    worker_id: other_worker.id,
                    worker_instance,
                    lease_seconds: 60,
                },
            )
            .await
            .unwrap()
        else {
            panic!("other worker did not acquire the released workload");
        };
        let takeover = SensorWorkloadRepository::begin_process(pool, lease)
            .await
            .unwrap()
            .unwrap();
        let takeover_pid = 43;
        fixture
            .manager
            .persist_sensor_process_started(
                &instance.sensor,
                takeover.fence(),
                Some(takeover_pid),
                false,
            )
            .await
            .unwrap();
        let backoff = fixture
            .manager
            .persist_sensor_backoff(
                MarkSensorProcessFailedInput {
                    sensor,
                    worker: fixture.worker_id,
                    status: SensorProcessStatus::Backoff,
                    exit_code: Some(1),
                    signal: None,
                    stopped_at: None,
                    stderr_excerpt: None,
                    active_rule_count: 1,
                    next_restart_at: None,
                    workload_fence: Some(replacement.fence()),
                },
                None,
            )
            .await
            .unwrap();
        assert!(backoff.is_none());
        let departed =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(departed.status, SensorProcessStatus::Stopped);
        assert_eq!(departed.pid, None);
        assert_eq!(departed.consecutive_failures, process.consecutive_failures);
        let current =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, other_worker.id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(current.status, SensorProcessStatus::Running);
        assert_eq!(current.pid, Some(takeover_pid as i32));
        assert!(
            SensorWorkloadRepository::is_current_fence(pool, takeover.fence())
                .await
                .unwrap()
        );
        SensorWorkloadRepository::release(pool, takeover.fence())
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
        stopped_after_expiry.unwrap();
        let repaired = repaired.unwrap().unwrap();
        assert_eq!(repaired.status, SensorProcessStatus::Stopped);
        assert_eq!(repaired.pid, None);
        assert_eq!(
            repaired.consecutive_failures,
            previous_process.consecutive_failures
        );
    }

    #[cfg(unix)]
    async fn wait_for_blocked_shutdown_query(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<()> {
        timeout(Duration::from_secs(4), async {
            loop {
                // The owned database has one test-created blocker.
                let blocked: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks
                     WHERE NOT granted AND pid IS NOT NULL
                       AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                )
                .fetch_one(&mut **tx)
                .await?;
                if blocked {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_staged_file_lookup_returns_the_only_pool_slot() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(1, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let (id, _) = fixture.assignments[0];
        let (sensor, workload) = {
            let sensors = manager.inner.sensors.read().await;
            (sensors[&id].sensor.clone(), sensors[&id].workload.clone())
        };
        let options = (*pool.connect_options()).clone().options([(
            "search_path",
            format!("{},public", fixture.database.schema()),
        )]);
        let mut blocker = sqlx::PgConnection::connect_with(&options).await.unwrap();
        let mut locked = blocker.begin().await.unwrap();
        sqlx::query("LOCK TABLE artifact_version IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *locked)
            .await
            .unwrap();
        let mut lookup = Box::pin(manager.attempt_staged_sensor_files(
            &sensor,
            &workload,
            None,
            ArtifactBodyState::Pending,
            true,
        ));
        let blocked = tokio::select! {
            result = &mut lookup => Err(anyhow!("Staged file lookup returned before blocking: {result:?}")),
            ready = wait_for_blocked_shutdown_query(&mut locked) => ready,
        };
        drop(lookup);
        let slot = timeout(Duration::from_secs(2), pool.acquire()).await;
        locked.rollback().await.unwrap();
        blocker.close().await.unwrap();
        let available = slot.is_ok_and(|acquired| acquired.is_ok());
        let stopped = manager.stop(Instant::now() + Duration::from_secs(5)).await;
        fixture.database.cleanup().await.unwrap();
        blocked.unwrap();
        assert!(available, "dropping the lookup must free its pool slot");
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drain_reclaims_the_pool_slot_from_a_blocked_metrics_query() {
        use sqlx::Connection;

        let fixture = shutdown_fixture(1, 1).await;
        let manager = &fixture.manager;
        let pool = fixture.database.pool();
        let options = (*pool.connect_options()).clone().options([(
            "search_path",
            format!("{},public", fixture.database.schema()),
        )]);
        let mut blocker = sqlx::PgConnection::connect_with(&options).await.unwrap();
        let mut lock = blocker.begin().await.unwrap();
        sqlx::query("LOCK TABLE rule IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *lock)
            .await
            .unwrap();
        let cancellation = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        let outcome = {
            let mut metrics = Box::pin(manager.activity_metrics(&cancellation, deadline));
            tokio::select! {
                _ = &mut metrics => Err(anyhow!("Metrics query finished before waiting for the table lock")),
                waiting = wait_for_blocked_shutdown_query(&mut lock) => match waiting {
                    Ok(()) => {
                        manager.begin_shutdown(deadline);
                        let metrics = timeout(Duration::from_secs(2), metrics).await;
                        let slot = timeout(Duration::from_secs(2), sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(pool)).await;
                        Ok((metrics, slot))
                    }
                    Err(error) => Err(error),
                }
            }
        };
        lock.rollback().await.unwrap();
        blocker.close().await.unwrap();
        let stopped = manager.stop(deadline).await;
        fixture.database.cleanup().await.unwrap();

        let (metrics, slot) = outcome.unwrap();
        assert!(metrics.unwrap().unwrap().is_none());
        assert_eq!(slot.unwrap().unwrap(), 1);
        stopped.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_blocked_renewal_restores_the_available_pool_slot() {
        use attune_common::models::{WorkerRole, WorkerType};
        use attune_common::repositories::runtime::CreateWorkerInput;

        let fixture = shutdown_fixture(2, 1).await;
        let pool = fixture.database.pool();
        let (sensor, fence) = fixture.assignments[0];
        let mut blocker = pool.begin().await.unwrap();
        WorkerRepository::register_incarnation(
            &mut *blocker,
            CreateWorkerInput {
                name: "shutdown-manager".into(),
                worker_type: WorkerType::Local,
                runtime: None,
                host: None,
                port: None,
                status: None,
                capabilities: None,
                meta: None,
            },
            WorkerRole::Sensor,
            fence.worker_instance,
        )
        .await
        .unwrap();
        let cancel = CancellationToken::new();
        let task = {
            let cancel = cancel.clone();
            let pool = pool.clone();
            tokio::spawn(async move {
                cancel
                    .run_until_cancelled(SensorWorkloadAdmissionRepository::renew(
                        &pool,
                        sensor,
                        SensorWorkloadLeaseInput {
                            fence,
                            lease_seconds: SENSOR_WORKLOAD_LEASE_SECONDS,
                        },
                    ))
                    .await
            })
        };
        let blocked = wait_for_blocked_shutdown_query(&mut blocker).await;
        cancel.cancel();
        assert!(task.await.unwrap().is_none());
        let available = timeout(Duration::from_secs(2), pool.acquire()).await;
        blocker.rollback().await.unwrap();
        blocked.unwrap();
        drop(
            available
                .expect("cancelled renewal must free the pool slot")
                .unwrap(),
        );
        fixture
            .manager
            .stop(Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        fixture.database.cleanup().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_takes_over_an_inflight_targeted_stop_write() {
        let fixture = shutdown_fixture(3, 1).await;
        let pool = fixture.database.pool();
        let (sensor, fence) = fixture.assignments[0];
        let mut blocker = pool.begin().await.unwrap();
        SensorProcessRepository::mark_stopped(
            &mut *blocker,
            MarkSensorProcessStoppedInput {
                sensor,
                worker: fence.worker_id,
                stopped_at: None,
                active_rule_count: None,
                workload_fence: Some(fence),
            },
        )
        .await
        .unwrap()
        .unwrap();
        let manager = fixture.manager.clone();
        let mut targeted = tokio::spawn(async move { manager.stop_sensor(sensor).await });
        let blocked = wait_for_blocked_shutdown_query(&mut blocker).await;
        let manager = fixture.manager.clone();
        let shutdown =
            tokio::spawn(
                async move { manager.stop(Instant::now() + Duration::from_secs(10)).await },
            );
        let targeted_result = timeout(Duration::from_secs(3), &mut targeted).await;
        blocker.rollback().await.unwrap();
        if targeted_result.is_err() {
            targeted.await.unwrap().unwrap();
        }
        shutdown.await.unwrap().unwrap();
        blocked.unwrap();
        targeted_result
            .expect("targeted stop must hand off while its former write is blocked")
            .unwrap()
            .unwrap();
        assert!(!SensorWorkloadRepository::is_current_fence(pool, fence)
            .await
            .unwrap());
        let process =
            SensorProcessRepository::find_by_sensor_and_worker(pool, sensor, fixture.worker_id)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(process.status, SensorProcessStatus::Stopped);
        fixture.database.cleanup().await.unwrap();
    }

    #[test]
    fn test_sensor_restart_backoff_delay_sequence_and_cap() {
        let cases = [
            (-1, 5),
            (0, 5),
            (1, 5),
            (2, 10),
            (3, 20),
            (4, 40),
            (5, 80),
            (6, 160),
            (7, 300),
            (8, 300),
            (100, 300),
        ];

        for (failure_count, expected_secs) in cases {
            assert_eq!(
                sensor_restart_backoff_delay(failure_count),
                Duration::from_secs(expected_secs),
                "failure_count={failure_count}"
            );
        }
    }

    #[tokio::test]
    async fn lifecycle_reconciliation_retries_are_bounded() {
        let attempts = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let observed = attempts.clone();

        let error = retry_lifecycle_reconciliation(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async { Err(anyhow!("transient reconciliation failure")) }
        })
        .await
        .expect_err("reconciliation should stop after its retry budget");

        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(error
            .to_string()
            .contains("transient reconciliation failure"));
    }

    #[test]
    fn test_sensor_token_rotation_delay_uses_eighty_percent_of_remaining_lifetime() {
        let now = Utc::now();
        let expires_at = now + chrono::Duration::seconds(100);

        assert_eq!(
            sensor_token_rotation_delay(now, expires_at),
            Duration::from_secs(80)
        );
        assert_eq!(
            sensor_token_rotation_delay(now, now - chrono::Duration::seconds(1)),
            Duration::ZERO
        );
    }

    #[test]
    fn test_sensor_token_rotation_retry_delay_backs_off_and_stays_before_expiry() {
        assert_eq!(
            sensor_token_rotation_retry_delay(0, Duration::from_secs(120)),
            Duration::from_secs(5)
        );
        assert_eq!(
            sensor_token_rotation_retry_delay(10, Duration::from_secs(120)),
            SENSOR_TOKEN_ROTATION_RETRY_MAX_DELAY
        );
        assert_eq!(
            sensor_token_rotation_retry_delay(10, Duration::from_secs(3)),
            Duration::from_secs(3)
        );
    }

    #[test]
    fn test_parse_sensor_token_expiry_requires_rfc3339() {
        assert!(parse_sensor_token_expiry("2030-01-01T00:00:00Z").is_ok());
        assert!(parse_sensor_token_expiry("tomorrow").is_err());
    }

    #[tokio::test]
    async fn test_sensor_token_rotation_cancel_is_persistent() {
        let rotation = SensorTokenRotation::default();
        rotation.cancel();

        assert!(rotation.is_cancelled());
        tokio::time::timeout(Duration::from_millis(10), rotation.cancellation.cancelled())
            .await
            .expect("cancellation should remain observable before the waiter starts");
    }

    #[test]
    fn test_stale_identity_cannot_remove_replacement_instance() {
        struct TestInstance {
            identity: Arc<SensorTokenRotation>,
        }

        let stale = Arc::new(SensorTokenRotation::default());
        let current = Arc::new(SensorTokenRotation::default());
        let mut instances = HashMap::from([(
            42,
            TestInstance {
                identity: current.clone(),
            },
        )]);

        assert!(remove_if_identity(&mut instances, 42, &stale, |instance| {
            &instance.identity
        })
        .is_none());
        assert!(Arc::ptr_eq(
            &instances.get(&42).expect("replacement remains").identity,
            &current
        ));
        assert!(
            remove_if_identity(&mut instances, 42, &current, |instance| {
                &instance.identity
            })
            .is_some()
        );
        assert!(!instances.contains_key(&42));
    }

    #[test]
    fn test_sensor_token_scope_snapshot_detects_trigger_authority_change() {
        let provisioned = SensorTokenScope {
            sensor_ref: "core.timer_sensor".to_string(),
            pack_ref: "core".to_string(),
            trigger_types: vec!["core.timer".to_string()],
            permission_set_refs: vec!["cache-reader".to_string()],
            workload_fence: test_owned_workload().fence(),
        };
        let mut current = provisioned.clone();
        current.trigger_types.push("core.timer_v2".to_string());

        assert_ne!(provisioned, current);
    }

    #[test]
    fn test_active_rule_count_i32_clamps_values() {
        assert_eq!(active_rule_count_i32(-1), 0);
        assert_eq!(active_rule_count_i32(0), 0);
        assert_eq!(active_rule_count_i32(42), 42);
        assert_eq!(active_rule_count_i32(i32::MAX as i64), i32::MAX);
        assert_eq!(active_rule_count_i32(i32::MAX as i64 + 1), i32::MAX);
        assert_eq!(active_rule_count_i32(i64::MAX), i32::MAX);
    }

    #[test]
    fn test_collect_sensor_token_trigger_types_includes_disabled_and_deduplicates() {
        let triggers = vec![
            test_trigger("core.intervaltimer", true),
            test_trigger("core.crontimer", false),
            test_trigger(" core.intervaltimer ", false),
            test_trigger("", true),
        ];

        assert_eq!(
            collect_sensor_token_trigger_types(&triggers),
            vec![
                "core.crontimer".to_string(),
                "core.intervaltimer".to_string()
            ]
        );
    }

    #[test]
    fn test_collect_sensor_token_permission_set_refs_is_explicit_and_canonical() {
        let config = serde_json::json!({
            "cache_permission_set_refs": [
                "salesforce.cache_writer",
                " standard ",
                "salesforce.cache_writer"
            ]
        });

        assert_eq!(
            collect_sensor_token_permission_set_refs("salesforce.sensor", Some(&config)).unwrap(),
            vec![
                "salesforce.cache_writer".to_string(),
                "standard".to_string()
            ]
        );
        assert!(
            collect_sensor_token_permission_set_refs("salesforce.sensor", None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_collect_sensor_token_permission_set_refs_rejects_ambient_strings() {
        let config = serde_json::json!({
            "cache_permission_set_refs": "standard"
        });

        let error = collect_sensor_token_permission_set_refs("salesforce.sensor", Some(&config))
            .unwrap_err();
        assert!(error.to_string().contains("array of strings"));

        let unrelated = serde_json::json!({
            "permission_set_refs": ["standard"]
        });
        assert!(
            collect_sensor_token_permission_set_refs("salesforce.sensor", Some(&unrelated))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn test_duration_to_chrono_converts_and_falls_back_on_overflow() {
        assert_eq!(
            duration_to_chrono(Duration::from_millis(1_500)),
            chrono::Duration::milliseconds(1_500)
        );
        assert_eq!(
            duration_to_chrono(Duration::MAX),
            chrono::Duration::seconds(SENSOR_RESTART_MAX_DELAY.as_secs() as i64)
        );
    }

    #[test]
    fn test_runtime_setup_failure_excludes_stderr_content() {
        let stderr = b"password=credential-that-must-not-be-logged";
        let error = runtime_setup_failure("dependency installation", 17, stderr).to_string();

        assert_eq!(
            error,
            format!(
                "Runtime dependency installation failed (exit 17, stderr_bytes={})",
                stderr.len()
            )
        );
        assert!(!error.contains("credential-that-must-not-be-logged"));
    }

    #[tokio::test]
    async fn test_runtime_dependency_install_uses_created_environment_interpreter() {
        let test_dir = test_workspace_path("runtime-dependency-interpreter");
        let pack_dir = test_dir.join("pack");
        let env_dir = test_dir.join("runtime");
        fs::create_dir_all(&pack_dir).await.unwrap();
        fs::write(pack_dir.join("requirements.txt"), "test-dependency\n")
            .await
            .unwrap();

        let exec_config: RuntimeExecutionConfig = serde_json::from_value(serde_json::json!({
            "interpreter": {"binary": "/bin/false"},
            "environment": {
                "env_type": "test",
                "dir_name": ".runtime",
                "create_command": [
                    "/bin/sh",
                    "-c",
                    "mkdir -p \"$1/bin\" && cp /bin/true \"$1/bin/runtime\"",
                    "sh",
                    "{env_dir}"
                ],
                "interpreter_path": "{env_dir}/bin/runtime"
            },
            "dependencies": {
                "manifest_file": "requirements.txt",
                "install_command": ["{interpreter}"]
            }
        }))
        .unwrap();

        SensorManager::ensure_runtime_environment_in_place(
            &exec_config,
            &pack_dir,
            &env_dir,
            &Default::default(),
            &mut None,
        )
        .await
        .unwrap();

        assert!(env_dir.join(".attune_sensor_deps_installed").exists());
        fs::remove_dir_all(&test_dir).await.unwrap();
    }

    #[tokio::test]
    async fn test_read_sensor_stderr_excerpt_returns_none_for_missing_or_empty_logs() {
        let artifacts_dir = test_workspace_path("stderr-empty");
        let sensor_dir = artifacts_dir.join("sensors").join("core.test_sensor");
        fs::create_dir_all(&sensor_dir).await.unwrap();

        assert_eq!(
            read_sensor_stderr_excerpt_from_artifacts_dir(&artifacts_dir, "missing.sensor").await,
            None
        );

        fs::write(sensor_dir.join("stderr.log"), "\n\n")
            .await
            .unwrap();
        assert_eq!(
            read_sensor_stderr_excerpt_from_artifacts_dir(&artifacts_dir, "core.test_sensor").await,
            None
        );

        fs::remove_dir_all(&artifacts_dir).await.unwrap();
    }

    #[tokio::test]
    async fn test_read_sensor_stderr_excerpt_keeps_recent_lines() {
        let artifacts_dir = test_workspace_path("stderr-lines");
        let sensor_dir = artifacts_dir.join("sensors").join("core.test_sensor");
        fs::create_dir_all(&sensor_dir).await.unwrap();
        let log = (1..=100)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(sensor_dir.join("stderr.log"), log).await.unwrap();

        let excerpt =
            read_sensor_stderr_excerpt_from_artifacts_dir(&artifacts_dir, "core.test_sensor")
                .await
                .expect("stderr excerpt should be available");
        let lines = excerpt.lines().collect::<Vec<_>>();

        assert_eq!(lines.len(), STDERR_EXCERPT_MAX_LINES);
        assert_eq!(lines.first(), Some(&"line-21"));
        assert_eq!(lines.last(), Some(&"line-100"));
        assert!(!excerpt.starts_with('…'));

        fs::remove_dir_all(&artifacts_dir).await.unwrap();
    }

    #[tokio::test]
    async fn test_read_sensor_stderr_excerpt_marks_truncated_byte_window() {
        let artifacts_dir = test_workspace_path("stderr-truncated");
        let sensor_dir = artifacts_dir.join("sensors").join("core.test_sensor");
        fs::create_dir_all(&sensor_dir).await.unwrap();
        let log = (1..=200)
            .map(|i| format!("line-{i:03}: {}", "x".repeat(120)))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(sensor_dir.join("stderr.log"), log).await.unwrap();

        let excerpt =
            read_sensor_stderr_excerpt_from_artifacts_dir(&artifacts_dir, "core.test_sensor")
                .await
                .expect("stderr excerpt should be available");
        let lines = excerpt.lines().collect::<Vec<_>>();

        assert!(excerpt.starts_with("…\n"));
        assert!(lines.len() <= STDERR_EXCERPT_MAX_LINES + 1);
        let expected_last_line = format!("line-200: {}", "x".repeat(120));
        assert_eq!(lines.last().copied(), Some(expected_last_line.as_str()));

        fs::remove_dir_all(&artifacts_dir).await.unwrap();
    }

    #[test]
    fn test_apply_runtime_env_vars_prepends_to_existing_command_env() {
        let mut env_vars = HashMap::new();
        env_vars.insert(
            "PYTHONPATH".to_string(),
            RuntimeEnvVarConfig::Spec(RuntimeEnvVarSpec {
                value: "{pack_dir}/lib".to_string(),
                operation: RuntimeEnvVarOperation::Prepend,
                separator: ":".to_string(),
            }),
        );
        env_vars.insert(
            "ATTUNE_API_TOKEN".to_string(),
            RuntimeEnvVarConfig::Spec(RuntimeEnvVarSpec {
                value: "runtime-config-token".to_string(),
                operation: RuntimeEnvVarOperation::Set,
                separator: ":".to_string(),
            }),
        );

        let exec_config = RuntimeExecutionConfig {
            env_vars,
            ..RuntimeExecutionConfig::default()
        };

        let mut cmd = Command::new("python3");
        cmd.env("PYTHONPATH", "/existing/pythonpath")
            .env("ATTUNE_API_TOKEN", "signed-sensor-token");

        apply_runtime_env_vars(
            &mut cmd,
            &exec_config,
            std::path::Path::new("/packs/testpack"),
            None,
        );

        let resolved = cmd
            .as_std()
            .get_envs()
            .find_map(|(key, value)| {
                if key == "PYTHONPATH" {
                    value.map(|value| value.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .expect("PYTHONPATH should be set");

        assert_eq!(resolved, "/packs/testpack/lib:/existing/pythonpath");
        let token = cmd
            .as_std()
            .get_envs()
            .find_map(|(key, value)| {
                if key == "ATTUNE_API_TOKEN" {
                    value.map(|value| value.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .expect("managed sensor token should remain set");
        assert_eq!(token, "signed-sensor-token");
    }

    #[test]
    fn test_managed_sensor_env_propagates_insecure_notifier_opt_in() {
        let mut cmd = Command::new("sensor");

        apply_notifier_env(&mut cmd, "ws://notifier:8081/ws", true); // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Unit test for explicit insecure opt-in propagation.

        assert_eq!(
            existing_command_env(&cmd, "ATTUNE_NOTIFIER_WS_URL").as_deref(),
            Some("ws://notifier:8081/ws") // nosemgrep: javascript.lang.security.detect-insecure-websocket.detect-insecure-websocket -- Assertion for explicit insecure opt-in propagation.
        );
        assert_eq!(
            existing_command_env(&cmd, "ATTUNE_ALLOW_INSECURE_NOTIFIER_WS").as_deref(),
            Some("true")
        );
    }

    #[tokio::test]
    async fn recipe_sensor_preserves_bootstrap_and_cleans_generation_after_stop() {
        let test_dir = test_workspace_path("sensor-recipe-stop");
        fs::create_dir_all(&test_dir).await.unwrap();
        let script = test_dir.join("sensor-stop.sh");
        fs::write(&script, "#!/bin/sh\ntest \"$ATTUNE_API_TOKEN\" = scoped-sensor-token || exit 91\nbootstrap=$(cat)\ntest \"$bootstrap\" = '{\"config\":{}}' || exit 92\nprintf 'ready\\n'\nexec sleep 30\n")
            .await
            .unwrap();

        #[cfg(unix)]
        let mut perms = fs::metadata(&script).await.unwrap().permissions();
        #[cfg(not(unix))]
        let perms = fs::metadata(&script).await.unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o755);
        }
        fs::set_permissions(&script, perms).await.unwrap();

        let recipe: attune_common::runtime_lifecycle::RuntimeRecipe = serde_json::from_value(serde_json::json!({
            "tools":[{"name":"fixture","binaries":["/bin/sh"],"args":["-c","test -z \"${ATTUNE_API_TOKEN+x}\" && printf 1"],"version_pattern":"(?<version>1)","primary":true}],
            "launch":{"command":["{tool_fixture}","{source_file}"]}
        })).unwrap();
        let environment = ChildProcessEnvironment::from_parent(
            [
                (
                    "ATTUNE_RUNTIME_RECIPE_DIGESTS".into(),
                    recipe.digest().unwrap().into(),
                ),
                ("ATTUNE_API_TOKEN".into(), "manager-secret-fixture".into()),
            ],
            &[],
        )
        .unwrap();
        let target = recipe
            .prepare(
                &test_dir,
                attune_common::runtime_lifecycle::RuntimeSource::File(&script),
                &test_dir.parent().unwrap().join(format!(
                    "sensor-recipe-generations-{}",
                    uuid::Uuid::new_v4()
                )),
                &environment,
            )
            .await
            .unwrap();
        let generation = target.generation.clone();
        let generations = generation.parent().unwrap().to_owned();
        let mut cmd = build_recipe_sensor_command(&target, &environment);
        cmd.env("ATTUNE_API_TOKEN", "scoped-sensor-token")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_sensor_process(&mut cmd).unwrap();

        let mut child = cmd.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (ready, readiness) = tokio::sync::oneshot::channel();
        let stdout_handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            assert_eq!(reader.next_line().await.unwrap().as_deref(), Some("ready"));
            let _ = ready.send(());
            while let Ok(Some(_)) = reader.next_line().await {}
            Ok(())
        });
        let stderr_handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(_)) = reader.next_line().await {}
            Ok(())
        });

        deliver_sensor_bootstrap(&mut child, br#"{"config":{}}"#, Duration::from_secs(5))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), readiness)
            .await
            .unwrap()
            .unwrap();
        let snapshot_updated = chrono::Utc::now();
        let definition_updated = snapshot_updated + chrono::Duration::minutes(1);
        let test_sensor = test_stoppable_sensor(snapshot_updated);

        let mut instance = SensorInstance::new_standalone(
            test_sensor,
            child,
            Some((stdout_handle, stderr_handle)),
            (
                Utc::now() + chrono::Duration::hours(1),
                Arc::new(ApiTransport::new("http://localhost", "fixture", "/tmp").unwrap()),
            ),
            test_owned_workload(),
            SensorLaunchRevision {
                definition_updated,
                release: 1,
                metadata_revision: None,
            },
        );
        instance.prepared_target = Some(target);
        assert_eq!(
            instance.launch_revision.definition_updated,
            definition_updated
        );
        assert_ne!(
            instance.sensor.updated,
            instance.launch_revision.definition_updated
        );
        let cleanup = StoppedSensorCleanup::default();
        instance
            .stop(&cleanup, Instant::now() + SENSOR_LOG_DRAIN_TIMEOUT)
            .await
            .unwrap();
        cleanup.tasks.close();
        cleanup.tasks.wait().await;

        assert!(instance.stdout_handle.is_none());
        assert!(instance.stderr_handle.is_none());
        let status = instance.child_process.as_mut().unwrap().try_wait().unwrap();
        assert!(
            status.is_some(),
            "child process should be reaped after stop()"
        );

        assert!(
            !generation.exists(),
            "Recipe generation survived confirmed sensor shutdown"
        );
        fs::remove_dir_all(generations).await.unwrap();
        fs::remove_dir_all(&test_dir).await.unwrap();
    }

    fn test_stoppable_sensor(snapshot_updated: DateTime<Utc>) -> attune_common::models::Sensor {
        attune_common::models::Sensor {
            id: 0,
            r#ref: "test.sensor".to_string(),
            pack: None,
            pack_ref: None,
            label: "Test Sensor".to_string(),
            description: None,
            entrypoint: "test.sh".to_string(),
            runtime: 0,
            runtime_ref: "core.shell".to_string(),
            runtime_version_constraint: None,
            enabled: true,
            enabled_override: None,
            param_schema: None,
            config: None,
            worker_selector: serde_json::json!({}),
            worker_tolerations: serde_json::json!([]),
            worker_affinity: serde_json::json!({}),
            artifact_retention_policy: None,
            artifact_retention_limit: None,
            log_retention_policy: None,
            log_retention_limit: None,
            retired_at: None,
            created: chrono::Utc::now(),
            updated: snapshot_updated,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_sensor_instance_stop_reaps_child_process() {
        let test_dir = test_workspace_path("sensor-stop");
        fs::create_dir_all(&test_dir).await.unwrap();
        let script = test_dir.join("sensor-stop.sh");
        fs::write(
            &script,
            "#!/bin/sh\ntrap '' TERM\nsleep 30 &\nprintf '%s\\n' \"$!\"\nwait\n",
        )
        .await
        .unwrap();

        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script).await.unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).await.unwrap();

        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_sensor_process(&mut cmd).unwrap();

        let mut child = cmd.spawn().unwrap();
        let group = child.id().unwrap() as i32;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (ready, descendant_ready) = tokio::sync::oneshot::channel();
        let stdout_handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            if let Some(pid) = reader.next_line().await? {
                let _ = ready.send(pid.parse::<i32>()?);
            }
            while let Ok(Some(_)) = reader.next_line().await {}
            Ok(())
        });
        let stderr_handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(_)) = reader.next_line().await {}
            Ok(())
        });

        let snapshot_updated = chrono::Utc::now();
        let definition_updated = snapshot_updated + chrono::Duration::minutes(1);
        let test_sensor = test_stoppable_sensor(snapshot_updated);

        let mut instance = SensorInstance::new_standalone(
            test_sensor,
            child,
            Some((stdout_handle, stderr_handle)),
            (
                Utc::now() + chrono::Duration::hours(1),
                Arc::new(ApiTransport::new("http://localhost", "fixture", "/tmp").unwrap()),
            ),
            test_owned_workload(),
            SensorLaunchRevision {
                definition_updated,
                release: 1,
                metadata_revision: None,
            },
        );
        assert_eq!(
            instance.launch_revision.definition_updated,
            definition_updated
        );
        assert_ne!(
            instance.sensor.updated,
            instance.launch_revision.definition_updated
        );
        let renewal = instance.workload_renewal.clone();
        let (ready, recovery_started) = tokio::sync::oneshot::channel();
        let (lifetime, recovery_finished) = tokio::sync::oneshot::channel::<()>();
        instance.staged_file_recovery = Some(tokio::spawn(async move {
            ready.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(lifetime);
        }));
        recovery_started.await.unwrap();
        let descendant_group = timeout(Duration::from_secs(5), descendant_ready)
            .await
            .ok()
            .and_then(Result::ok)
            .filter(|pid| *pid > 0)
            .map(|pid| unsafe { libc::getpgid(pid) });
        instance.cancel_token_rotation();
        let cleanup = StoppedSensorCleanup::default();
        instance
            .stop(&cleanup, Instant::now() + SENSOR_LOG_DRAIN_TIMEOUT)
            .await
            .unwrap();
        cleanup.tasks.close();
        cleanup.tasks.wait().await;
        assert_eq!(
            descendant_group,
            Some(group),
            "fixture descendant did not join the process group before teardown"
        );
        assert!(!renewal.is_cancelled());
        assert!(instance.staged_file_recovery.is_none());
        assert!(recovery_finished.await.is_err());

        assert!(instance.stdout_handle.is_none());
        assert!(instance.stderr_handle.is_none());
        let status = instance.child_process.as_mut().unwrap().try_wait().unwrap();
        assert!(
            status.is_some(),
            "child process should be reaped after stop()"
        );
        drop(instance);
        assert!(renewal.is_cancelled());

        fs::remove_dir_all(&test_dir).await.unwrap();
    }
}
