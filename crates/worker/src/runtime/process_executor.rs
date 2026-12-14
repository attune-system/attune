//! Shared Process Executor
//!
//! Provides common subprocess execution infrastructure used by all runtime
//! implementations. Handles streaming stdout/stderr capture, bounded log
//! collection, timeout management, stdin parameter delivery, and
//! output format parsing.
//!
//! ## Cancellation Support
//!
//! When a `CancellationToken` is provided, the executor monitors it alongside
//! the running process. On cancellation:
//! 1. SIGTERM is sent to the process immediately
//! 2. After a 10-second grace period, SIGKILL is sent as a last resort

use super::{
    action_output_mirror::{
        action_output_requires_delayed_mirror, safe_action_output_mirror,
        ActionOutputMirrorDecision, ActionOutputMirrorInput,
    },
    parameter_passing, BoundedLogFileWriter, BoundedLogResult, BoundedLogWriter, ExecutionResult,
    OutputFormat, RuntimeError, RuntimeResult,
};
use attune_common::output_policy::{
    OutputPolicy, OutputVisibility, ResolvedOutputPolicy, StdoutPolicy,
};
use attune_common::runtime_log_mirror::{RuntimeLogMirror, RuntimeLogSource, RuntimeLogStream};
use attune_common::runtime_paths::{RuntimeEnvironmentExecution, RuntimeEnvironmentReader};
use attune_common::runtime_setup_process::{ActionLeaderState, SetupProcessTree};
#[cfg(windows)]
use attune_common::runtime_windows_process::{resume_suspended_setup_thread, WindowsProcessTree};
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tokio::io::{AsyncBufRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::oneshot;
use tokio::time::{timeout, Duration, Instant as TokioInstant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn, Instrument};

tokio::task_local! {
    static RUNTIME_TASKS: tokio_util::task::TaskTracker;
}

pub(crate) async fn track_runtime_tasks<F: Future>(
    tracker: tokio_util::task::TaskTracker,
    future: F,
) -> F::Output {
    RUNTIME_TASKS.scope(tracker, future).await
}

pub(crate) fn spawn_runtime_task<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // Direct runtime callers own their capture joins. Worker/agent executions
    // additionally retain them across forced cancellation of the parent task.
    let tracker = RUNTIME_TASKS.try_with(Clone::clone).ok();
    match tracker {
        Some(tracker) => tracker.spawn(future),
        None => tokio::spawn(future),
    }
}

const POST_EXIT_PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

const ETXTBSY_RETRY_ATTEMPTS: usize = 5;
const ETXTBSY_RETRY_DELAY_MS: u64 = 25;

struct CapturedOutput {
    writer: BoundedLogWriter,
    logs_incomplete: bool,
    seal_error: Option<attune_common::Error>,
    mirror_source: Option<RuntimeLogSource>,
    inline: bool,
}

/// Pipe capture and remote log settlement have distinct ownership boundaries.
/// This remains owned by the tracked capture task until delivery is settled;
/// returning it is not a durable handoff or authority to complete an execution.
struct CapturedPipe {
    writer: BoundedLogWriter,
    file: Option<BoundedLogFileWriter>,
    upload_task: Option<attune_common::log_stream::LogWriterTask>,
    logs_incomplete: bool,
    mirror_source: Option<RuntimeLogSource>,
    inline_pending: bool,
    result_path: Option<Arc<OnceLock<PathBuf>>>,
}

impl CapturedPipe {
    fn can_inline(&self) -> bool {
        self.inline_pending && !self.logs_incomplete && !self.writer.bytes().is_empty()
    }

    async fn stdout_needs_artifact(
        bytes: &[u8],
        fits_result: impl Future<Output = bool>,
        cancel: &CancellationToken,
    ) -> bool {
        if bytes.contains(&0) || std::str::from_utf8(bytes).is_err() {
            // These bytes require an artifact even while reserved-runtime
            // cleanup is still confirming the process outcome.
            return true;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            fits = fits_result => !fits,
        }
    }

    async fn settle_stdout(&mut self, fallback: bool, cancel: &CancellationToken) {
        let prefix = self.writer.bytes();
        if !self.inline_pending || prefix.is_empty() || self.logs_incomplete {
            return;
        }
        if cancel.is_cancelled() {
            self.logs_incomplete = true;
            return;
        }
        if !fallback {
            return;
        }

        self.inline_pending = false;
        let Some(log) = self.file.as_mut() else {
            self.logs_incomplete = true;
            return;
        };
        let written = tokio::select! {
            _ = cancel.cancelled() => false,
            result = log.write_all(prefix) => result.is_ok(),
        };
        self.upload_task = log.task_handle();
        if !written {
            self.logs_incomplete = true;
            self.file = None;
        }
    }

    async fn finish_delivery(
        self,
        cancel: CancellationToken,
        stream: RuntimeLogStream,
    ) -> CapturedOutput {
        let Self {
            writer,
            file,
            upload_task,
            mut logs_incomplete,
            mirror_source,
            inline_pending,
            result_path: _,
        } = self;
        let inline = inline_pending && !writer.bytes().is_empty() && !cancel.is_cancelled();
        let seal_error = if let Some(log) = file {
            let started = TokioInstant::now();
            tokio::select! {
                result = log.seal() => {
                    info!(stream = stream.as_str(), elapsed_ms = started.elapsed().as_millis() as u64,
                        success = result.is_ok(), "Runtime log capture seal finished");
                    result.err()
                },
                _ = cancel.cancelled() => {
                    logs_incomplete = true;
                    None
                }
            }
        } else {
            None
        };
        let seal_error = if let Some(task) = upload_task {
            match task.abort_and_join().await {
                Ok(()) => seal_error,
                Err(error) => {
                    logs_incomplete = true;
                    Some(error)
                }
            }
        } else {
            seal_error
        };
        CapturedOutput {
            writer,
            logs_incomplete,
            seal_error,
            mirror_source,
            inline: inline && !logs_incomplete,
        }
    }
}

struct ProcessOutcome {
    exit_code: i32,
    wait_error: Option<String>,
}

impl ProcessOutcome {
    fn from_status(status: &io::Result<std::process::ExitStatus>) -> Self {
        match status {
            Ok(status) => Self {
                exit_code: status.code().unwrap_or(-1),
                wait_error: None,
            },
            Err(error) => Self {
                exit_code: -1,
                wait_error: Some(format!("Process wait failed: {error}")),
            },
        }
    }

    fn error(&self, stdin_error: Option<&str>, stderr: &str, duration_ms: u64) -> Option<String> {
        if let Some(error) = &self.wait_error {
            return Some(error.clone());
        }
        if let Some(error) = stdin_error {
            let broken_pipe = error.contains("Broken pipe") || error.contains("os error 32");
            return (!(broken_pipe && duration_ms < 500 && self.exit_code == 0))
                .then(|| error.to_owned());
        }
        if self.exit_code == 0 {
            return None;
        }
        Some(if stderr.is_empty() {
            format!("Command exited with code {}", self.exit_code)
        } else if stderr.lines().count() > 5 {
            stderr.lines().last().unwrap_or("").to_owned()
        } else {
            stderr.to_owned()
        })
    }

    fn parse(&self, stdout: &str, format: OutputFormat) -> Option<serde_json::Value> {
        (self.exit_code == 0)
            .then(|| parse_output(stdout, format))
            .flatten()
    }
}

#[allow(clippy::too_many_arguments)]
fn fits_inline_result(
    stdout: &[u8],
    stderr_capture: BoundedLogResult,
    stderr_path: Option<&PathBuf>,
    outcome: &ProcessOutcome,
    stdin_error: Option<&str>,
    duration_ms: u64,
    format: OutputFormat,
    policy: ResolvedOutputPolicy,
    schema: Option<&attune_common::value_schema::Contract>,
) -> bool {
    use attune_common::output_classification::{
        classify_action_output, output_fits_result_envelope, output_is_jsonb_compatible,
    };

    let Ok(stdout) = std::str::from_utf8(stdout) else {
        return false;
    };
    let mut candidate = ExecutionResult::success(
        stdout.to_owned(),
        outcome.parse(stdout, format),
        duration_ms,
    );
    candidate.exit_code = outcome.exit_code;
    candidate.error = outcome.error(stdin_error, &stderr_capture.content, duration_ms);
    candidate.stderr = stderr_capture.content;
    candidate.stderr_truncated = stderr_capture.truncated;
    candidate.stderr_bytes_truncated = stderr_capture.bytes_truncated;
    candidate.stdout_inline = true;
    let mut envelope = crate::executor::process_result_envelope(
        &candidate,
        candidate.is_success(),
        stderr_path,
        Some((false, !candidate.stderr.is_empty())),
    );
    // Reserve the terminal metadata needed if stderr delivery fails after EOF.
    let stderr_state = envelope["runtime_log_capture"]["stderr"].clone();
    envelope["runtime_log_capture"]["stderr"] = serde_json::json!("incomplete");
    envelope["logs_incomplete"] = serde_json::json!(true);
    if !output_fits_result_envelope(&envelope) || !output_is_jsonb_compatible(&envelope) {
        return false;
    }
    envelope["runtime_log_capture"]["stderr"] = stderr_state;
    envelope
        .as_object_mut()
        .expect("process result object")
        .remove("logs_incomplete");
    classify_action_output(
        envelope,
        schema,
        format,
        policy,
        1,
        &attune_common::secret_provenance::SecretProvenance::default(),
    )
    .is_ok_and(|classified| output_is_jsonb_compatible(&classified.public_result))
}

#[derive(Clone, Copy)]
enum ExecutionInterrupt {
    Cancelled,
    TimedOut,
}

async fn await_execution<F>(
    future: F,
    cancel_token: Option<&CancellationToken>,
    deadline: Option<TokioInstant>,
) -> Result<F::Output, ExecutionInterrupt>
where
    F: Future,
{
    tokio::pin!(future);
    match (cancel_token, deadline) {
        (Some(token), Some(deadline)) => tokio::select! {
            biased;
            result = &mut future => Ok(result),
            _ = token.cancelled() => Err(ExecutionInterrupt::Cancelled),
            _ = tokio::time::sleep_until(deadline) => Err(ExecutionInterrupt::TimedOut),
        },
        (Some(token), None) => tokio::select! {
            biased;
            result = &mut future => Ok(result),
            _ = token.cancelled() => Err(ExecutionInterrupt::Cancelled),
        },
        (None, Some(deadline)) => tokio::select! {
            biased;
            result = &mut future => Ok(result),
            _ = tokio::time::sleep_until(deadline) => Err(ExecutionInterrupt::TimedOut),
        },
        (None, None) => Ok(future.await),
    }
}

async fn write_parameters_to_stdin(
    mut stdin: ChildStdin,
    parameters_stdin: Option<&str>,
) -> Option<String> {
    let mut error = None;
    if let Some(params_data) = parameters_stdin {
        if let Err(e) = stdin.write_all(params_data.as_bytes()).await {
            error = Some(format!("Failed to write parameters to stdin: {e}"));
        } else if let Err(e) = stdin.write_all(b"\n").await {
            error = Some(format!("Failed to write newline to stdin: {e}"));
        }
    }
    drop(stdin);
    error
}

#[cfg(test)]
async fn capture_output<R>(
    reader: R,
    writer: BoundedLogWriter,
    file: Option<BoundedLogFileWriter>,
    cancel: CancellationToken,
    pipe_drain: CancellationToken,
    stream: RuntimeLogStream,
    live_mirror: bool,
) -> CapturedOutput
where
    R: AsyncBufRead + Unpin,
{
    capture_pipe(
        reader,
        writer,
        file,
        cancel.clone(),
        pipe_drain,
        stream,
        live_mirror,
    )
    .await
    .finish_delivery(cancel, stream)
    .await
}

async fn capture_pipe<R>(
    mut reader: R,
    mut writer: BoundedLogWriter,
    mut file: Option<BoundedLogFileWriter>,
    cancel: CancellationToken,
    pipe_drain: CancellationToken,
    stream: RuntimeLogStream,
    live_mirror: bool,
) -> CapturedPipe
where
    R: AsyncBufRead + Unpin,
{
    let mut buffer = vec![0_u8; 64 * 1024];
    let result_path = file.as_ref().and_then(BoundedLogFileWriter::result_path);
    let mirror_source = file.as_ref().and_then(|log| log.mirror_source().cloned());
    let mut mirror = if live_mirror {
        file.as_ref().and_then(|log| {
            log.mirror_source()
                .cloned()
                .map(|source| RuntimeLogMirror::new(source, stream, Some(log.max_bytes() as u64)))
        })
    } else {
        None
    };
    let mut logs_incomplete = false;
    let mut task = file.as_ref().and_then(BoundedLogFileWriter::task_handle);
    let inline_limit = file
        .as_ref()
        .map_or(0, BoundedLogFileWriter::inline_threshold)
        .min(writer.data_limit());
    let mut inline_pending = inline_limit > 0;
    loop {
        let read = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                logs_incomplete = true;
                file = None;
                break;
            }
            result = reader.read(&mut buffer) => result,
            _ = pipe_drain.cancelled() => {
                logs_incomplete = true;
                file = None;
                break;
            }
        };
        match read {
            Ok(0) => break,
            Ok(read) => {
                let bytes = &buffer[..read];
                let prior = writer.bytes().len();
                if writer.write_all(bytes).await.is_err() {
                    logs_incomplete = true;
                    break;
                }
                if let Some(active_mirror) = mirror.as_mut() {
                    if let Err(error) = active_mirror.push(bytes) {
                        warn!(%error, stream = stream.as_str(), "Failed to mirror runtime log output");
                        mirror = None;
                    }
                }
                if let Some(log) = file.as_mut() {
                    let replay = if inline_pending {
                        if read <= inline_limit - prior {
                            continue;
                        }
                        inline_pending = false;
                        &writer.bytes()[..prior]
                    } else {
                        &[]
                    };
                    let write = tokio::select! {
                        result = async {
                            log.write_all(replay).await?;
                            log.write_all(bytes).await
                        } => Some(result),
                        _ = cancel.cancelled() => None,
                    };
                    if task.is_none() {
                        task = log.task_handle();
                    }
                    match write {
                        Some(Ok(())) => {}
                        Some(Err(_)) => {
                            // Storage failure must not close the process pipe or
                            // discard its remaining structured result. Keep draining
                            // bounded output, but never seal an uploaded prefix.
                            logs_incomplete = true;
                            file = None;
                        }
                        None => {
                            logs_incomplete = true;
                            file = None;
                            break;
                        }
                    }
                }
            }
            Err(_) => {
                logs_incomplete = true;
                break;
            }
        }
    }

    if let Some(mirror) = mirror.as_mut() {
        if let Err(error) = mirror.finish() {
            warn!(%error, stream = stream.as_str(), "Failed to finish mirrored runtime log output");
        }
    }

    CapturedPipe {
        writer,
        file,
        upload_task: task,
        logs_incomplete,
        mirror_source,
        inline_pending,
        result_path,
    }
}

/// Execute a subprocess command with streaming output capture.
///
/// This is the core execution function used by all runtime implementations.
/// It handles:
/// - Spawning the process with piped I/O
/// - Writing parameters (with secrets merged in) to stdin
/// - Streaming stdout/stderr with bounded log collection
/// - Timeout management
/// - Output format parsing (JSON, YAML, JSONL, text)
///
/// # Arguments
/// * `cmd` - Pre-configured `Command` (interpreter, args, env vars, working dir already set)
/// * `secrets` - Deprecated/unused — secrets are now merged into parameters by the caller
/// * `parameters_stdin` - Optional parameter data (including secrets) to write to stdin
/// * `timeout_secs` - Optional execution timeout in seconds
/// * `max_stdout_bytes` - Maximum stdout size before truncation
/// * `max_stderr_bytes` - Maximum stderr size before truncation
/// * `output_format` - How to parse stdout (Text, Json, Yaml, Jsonl)
pub async fn execute_streaming(
    cmd: Command,
    _secrets: &HashMap<String, serde_json::Value>,
    parameters_stdin: Option<&str>,
    timeout_secs: Option<u64>,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    output_format: OutputFormat,
) -> RuntimeResult<ExecutionResult> {
    execute_streaming_cancellable(
        cmd,
        _secrets,
        parameters_stdin,
        timeout_secs,
        max_stdout_bytes,
        max_stderr_bytes,
        output_format,
        ResolvedOutputPolicy::default(),
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
}

/// Execute a subprocess command with streaming output capture and optional cancellation.
///
/// This is the core execution function used by all runtime implementations.
/// It handles:
/// - Spawning the process with piped I/O
/// - Writing parameters (with secrets merged in) to stdin
/// - Streaming stdout/stderr with bounded log collection
/// - Timeout management
/// - Prompt cancellation via SIGTERM → SIGKILL escalation
/// - Output format parsing (JSON, YAML, JSONL, text)
///
/// # Arguments
/// * `cmd` - Pre-configured `Command` (interpreter, args, env vars, working dir already set)
/// * `secrets` - Deprecated/unused — secrets are now merged into parameters by the caller
/// * `parameters_stdin` - Optional parameter data (including secrets) to write to stdin
/// * `timeout_secs` - Optional execution timeout in seconds
/// * `max_stdout_bytes` - Maximum stdout size before truncation
/// * `max_stderr_bytes` - Maximum stderr size before truncation
/// * `output_format` - How to parse stdout (Text, Json, Yaml, Jsonl)
/// * `cancel_token` - Optional cancellation token for graceful process termination
#[allow(clippy::too_many_arguments)]
pub async fn execute_streaming_cancellable(
    cmd: Command,
    _secrets: &HashMap<String, serde_json::Value>,
    parameters_stdin: Option<&str>,
    timeout_secs: Option<u64>,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    output_format: OutputFormat,
    output_policy: ResolvedOutputPolicy,
    out_schema: Option<&attune_common::value_schema::Contract>,
    cancel_token: Option<CancellationToken>,
    _stdout_log_path: Option<&Path>,
    _stderr_log_path: Option<&Path>,
    stdout_log_writer: Option<BoundedLogFileWriter>,
    stderr_log_writer: Option<BoundedLogFileWriter>,
) -> RuntimeResult<ExecutionResult> {
    execute_streaming_with_ownership(
        cmd,
        _secrets,
        parameters_stdin,
        timeout_secs,
        max_stdout_bytes,
        max_stderr_bytes,
        output_format,
        output_policy,
        out_schema,
        cancel_token,
        _stdout_log_path,
        _stderr_log_path,
        stdout_log_writer,
        stderr_log_writer,
        false,
        false,
        None,
        None,
        None,
    )
    .await
}

/// Recipe generations may be removed only after their entire owned process group exits.
#[allow(clippy::too_many_arguments)]
pub async fn execute_streaming_recipe(
    cmd: Command,
    _secrets: &HashMap<String, serde_json::Value>,
    parameters_stdin: Option<&str>,
    deadline: TokioInstant,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    output_format: OutputFormat,
    output_policy: ResolvedOutputPolicy,
    out_schema: Option<&attune_common::value_schema::Contract>,
    cancel_token: Option<CancellationToken>,
    _stdout_log_path: Option<&Path>,
    _stderr_log_path: Option<&Path>,
    stdout_log_writer: Option<BoundedLogFileWriter>,
    stderr_log_writer: Option<BoundedLogFileWriter>,
) -> RuntimeResult<ExecutionResult> {
    let remaining = deadline.saturating_duration_since(TokioInstant::now());
    let timeout_secs = Some(
        remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() > 0)),
    );
    execute_streaming_with_ownership(
        cmd,
        _secrets,
        parameters_stdin,
        timeout_secs,
        max_stdout_bytes,
        max_stderr_bytes,
        output_format,
        output_policy,
        out_schema,
        cancel_token,
        _stdout_log_path,
        _stderr_log_path,
        stdout_log_writer,
        stderr_log_writer,
        true,
        false,
        None,
        None,
        Some(deadline),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_streaming_with_ownership(
    mut cmd: Command,
    _secrets: &HashMap<String, serde_json::Value>,
    parameters_stdin: Option<&str>,
    timeout_secs: Option<u64>,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    output_format: OutputFormat,
    output_policy: ResolvedOutputPolicy,
    out_schema: Option<&attune_common::value_schema::Contract>,
    cancel_token: Option<CancellationToken>,
    _stdout_log_path: Option<&Path>,
    _stderr_log_path: Option<&Path>,
    stdout_log_writer: Option<BoundedLogFileWriter>,
    stderr_log_writer: Option<BoundedLogFileWriter>,
    require_group_exit: bool,
    observe_prelaunch: bool,
    mut sandbox_exit: Option<attune_common::workload_sandbox::WorkloadExit>,
    environment_reader: Option<RuntimeEnvironmentReader>,
    deadline_override: Option<TokioInstant>,
) -> RuntimeResult<ExecutionResult> {
    let start = Instant::now();
    // Reject a mismatched executable policy before any child output can escape.
    OutputPolicy {
        stdout: Some(output_policy.stdout),
        stderr: Some(output_policy.stderr),
        error: Some(output_policy.error),
    }
    .resolve(out_schema, output_format)
    .map_err(|error| RuntimeError::InvalidAction(error.to_string()))?;
    let delay_action_mirror = action_output_requires_delayed_mirror(output_policy);
    let execution_deadline = deadline_override.or_else(|| {
        timeout_secs
            .and_then(|seconds| TokioInstant::now().checked_add(Duration::from_secs(seconds)))
    });
    let log_finalization_timeout_ms = stdout_log_writer
        .as_ref()
        .map(BoundedLogFileWriter::finalization_timeout_ms)
        .into_iter()
        .chain(
            stderr_log_writer
                .as_ref()
                .map(BoundedLogFileWriter::finalization_timeout_ms),
        )
        .max()
        .unwrap_or(1_000);

    // Recipe invocations without a reserved environment retain the stricter
    // group-absence check before their generation may be deleted.
    let use_process_tree = environment_reader.is_some() || (cfg!(unix) && !require_group_exit);
    if !use_process_tree {
        configure_child_process(&mut cmd)?;
    }
    let mut environment_use = environment_reader
        .map(RuntimeEnvironmentReader::reserve_execution)
        .transpose()
        .map_err(|error| RuntimeError::SetupError(error.to_string()))?;

    // Spawn process with piped I/O. Native executables can briefly return
    // ETXTBSY after installation, so keep the existing bounded retry here.
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let interrupted = |reason| {
        let (message, timed_out) = match reason {
            ExecutionInterrupt::Cancelled => ("Execution cancelled".to_string(), false),
            ExecutionInterrupt::TimedOut => (
                timeout_secs
                    .map(|seconds| format!("Execution timed out after {seconds} seconds"))
                    .unwrap_or_else(|| "Execution deadline exceeded".to_string()),
                true,
            ),
        };
        let mut result = ExecutionResult::failure(
            -1,
            String::new(),
            message,
            start.elapsed().as_millis() as u64,
        );
        result.timed_out = timed_out;
        result.workload_stop = observe_prelaunch.then_some(super::WorkloadStop::BeforeLaunch);
        result
    };
    let mut attempt = 0;
    let StreamingAction {
        mut process,
        stdin,
        stdout,
        stderr,
        exit_confirmation,
    } = loop {
        if cancel_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Ok(interrupted(ExecutionInterrupt::Cancelled));
        }
        if execution_deadline.is_some_and(|deadline| deadline <= TokioInstant::now()) {
            return Ok(interrupted(ExecutionInterrupt::TimedOut));
        }
        attempt += 1;
        match StreamingAction::spawn(
            &mut cmd,
            &mut environment_use,
            cancel_token.as_ref(),
            execution_deadline,
            use_process_tree,
            &mut sandbox_exit,
        ) {
            Ok(process) => break process,
            Err(error) if error.raw_os_error() == Some(26) && attempt < ETXTBSY_RETRY_ATTEMPTS => {
                if let Err(reason) = await_execution(
                    tokio::time::sleep(Duration::from_millis(ETXTBSY_RETRY_DELAY_MS)),
                    cancel_token.as_ref(),
                    execution_deadline,
                )
                .await
                {
                    return Ok(interrupted(reason));
                }
            }
            Err(error) => return Err(error.into()),
        }
    };

    #[cfg(unix)]
    let mut process_group_guard = KillProcessGroupOnDrop(match &process {
        ActionProcess::Direct { child, .. } => child.id(),
        ActionProcess::Owned { .. } => None,
    });

    // Create bounded writers
    let stdout_writer = BoundedLogWriter::new_stdout(max_stdout_bytes);
    let stderr_writer = BoundedLogWriter::new_stderr(max_stderr_bytes);

    // Create buffered readers
    let stdout_reader = BufReader::new(stdout);
    let stderr_reader = BufReader::new(stderr);
    let output_cancel = CancellationToken::new();
    let _capture_cancel = output_cancel.clone().drop_guard();
    let pipe_drain = CancellationToken::new();
    let stdout_cancel = output_cancel.clone();
    let stderr_cancel = output_cancel.clone();

    let stdout_task = spawn_runtime_task(
        capture_pipe(
            stdout_reader,
            stdout_writer,
            stdout_log_writer,
            stdout_cancel,
            pipe_drain.clone(),
            RuntimeLogStream::Stdout,
            output_policy.stdout == StdoutPolicy::Public,
        )
        .instrument(tracing::debug_span!(
            "runtime_log_capture",
            stream = "stdout"
        )),
    );
    let stderr_task = spawn_runtime_task(
        capture_pipe(
            stderr_reader,
            stderr_writer,
            stderr_log_writer,
            stderr_cancel,
            pipe_drain.clone(),
            RuntimeLogStream::Stderr,
            output_policy.stderr == OutputVisibility::Public,
        )
        .instrument(tracing::debug_span!(
            "runtime_log_capture",
            stream = "stderr"
        )),
    );

    // Stdin delivery is part of the action's execution budget. Output capture
    // starts first so a child that writes before reading stdin cannot deadlock.
    let stdin_result = if let Some(stdin) = stdin {
        await_execution(
            write_parameters_to_stdin(stdin, parameters_stdin),
            cancel_token.as_ref(),
            execution_deadline,
        )
        .await
    } else {
        Ok(None)
    };

    // After the leader reports, log delivery can begin while the owner
    // settles the tree and retains any reserved environment reader.
    let (settlement, leader_finished_at, mut was_cancelled, was_timed_out, stdin_write_error) =
        if let ActionProcess::Owned {
            leader,
            owner,
            cancellation,
        } = &mut process
        {
            let ((state, observed_at), stdin_write_error) =
                observe_owned_action(leader, cancellation, stdin_result).await;
            (
                ActionSettlement::Owned(owner),
                Some(observed_at),
                state == ActionLeaderState::Cancelled,
                state == ActionLeaderState::TimedOut,
                stdin_write_error,
            )
        } else {
            let (status, was_cancelled, was_timed_out, stdin_write_error) = match stdin_result {
                Ok(stdin_write_error) => {
                    match await_execution(process.wait(), cancel_token.as_ref(), execution_deadline)
                        .await
                    {
                        Ok(result) => (result, false, false, stdin_write_error),
                        Err(ExecutionInterrupt::Cancelled) => {
                            output_cancel.cancel();
                            (
                                process.terminate_and_wait("cancel").await,
                                true,
                                false,
                                stdin_write_error,
                            )
                        }
                        Err(ExecutionInterrupt::TimedOut) => {
                            output_cancel.cancel();
                            warn!(
                                "Process timed out after {} seconds, terminating",
                                timeout_secs.unwrap()
                            );
                            (
                                process.terminate_and_wait("timeout").await,
                                false,
                                true,
                                stdin_write_error,
                            )
                        }
                    }
                }
                Err(interrupt) => {
                    output_cancel.cancel();
                    let (was_cancelled, was_timed_out, reason) = match interrupt {
                        ExecutionInterrupt::Cancelled => (true, false, "cancel"),
                        ExecutionInterrupt::TimedOut => {
                            warn!("Process timed out during stdin delivery");
                            (false, true, "timeout")
                        }
                    };
                    (
                        process.terminate_and_wait(reason).await,
                        was_cancelled,
                        was_timed_out,
                        None,
                    )
                }
            };
            (
                ActionSettlement::Direct(status),
                None,
                was_cancelled,
                was_timed_out,
                stdin_write_error,
            )
        };
    let wait_elapsed = start.elapsed();
    // Freeze process timing at leader exit, before teardown or log settlement.
    let process_duration = leader_finished_at
        .map(|observed_at| observed_at.saturating_duration_since(start))
        .unwrap_or(wait_elapsed);
    let duration_ms = process_duration.as_millis() as u64;
    let process_wait_elapsed_us = wait_elapsed.as_micros() as u64;
    info!(
        duration_ms,
        cancelled = was_cancelled,
        timed_out = was_timed_out,
        "Process wait finished"
    );
    let settlement_started = Instant::now();
    tracing::debug!(
        phase = "process_wait",
        elapsed_us = process_wait_elapsed_us,
        "Worker lifecycle phase"
    );
    let (report_exit, exit_status) = oneshot::channel();
    let output_results = async {
        let (stdout, stderr) = tokio::join!(stdout_task, stderr_task);
        let mut stdout = stdout.map_err(|error| {
            RuntimeError::ExecutionFailed(format!("stdout task failed: {error}"))
        })?;
        let stderr = stderr.map_err(|error| {
            RuntimeError::ExecutionFailed(format!("stderr task failed: {error}"))
        })?;
        let stderr_preview = stdout
            .can_inline()
            .then(|| (stderr.writer.snapshot(), stderr.result_path.clone()));
        let stdout = async {
            if let Some((stderr_capture, stderr_path)) = stderr_preview {
                let stdout_bytes = stdout.writer.bytes();
                let fallback = CapturedPipe::stdout_needs_artifact(
                    stdout_bytes,
                    async {
                        exit_status.await.is_ok_and(|outcome| {
                            fits_inline_result(
                                stdout_bytes,
                                stderr_capture,
                                stderr_path.as_deref().and_then(OnceLock::get),
                                &outcome,
                                stdin_write_error.as_deref(),
                                duration_ms,
                                output_format,
                                output_policy,
                                out_schema,
                            )
                        })
                    },
                    &output_cancel,
                )
                .await;
                stdout.settle_stdout(fallback, &output_cancel).await;
            }
            stdout
                .finish_delivery(output_cancel.clone(), RuntimeLogStream::Stdout)
                .await
        };
        // Capture can finish at EOF before child wait. Accept durable custody
        // only now, so an early-closed pipe cannot consume its delivery deadline
        // while the process is still running.
        let (stdout, stderr) = tokio::join!(
            stdout,
            stderr.finish_delivery(output_cancel.clone(), RuntimeLogStream::Stderr),
        );
        Ok::<_, RuntimeError>((stdout, stderr))
    };
    tokio::pin!(output_results);
    let mut logs_incomplete = false;
    let finalization_started = TokioInstant::now();
    let finalize_logs = async {
        let outputs = if was_cancelled || was_timed_out {
            output_cancel.cancel();
            output_results.await
        } else {
            let finalization_deadline = TokioInstant::now()
                .checked_add(Duration::from_millis(log_finalization_timeout_ms))
                .unwrap_or_else(TokioInstant::now);
            let effective_deadline = execution_deadline
                .map(|deadline| deadline.min(finalization_deadline))
                .unwrap_or(finalization_deadline);
            let drain_deadline = finalization_started + POST_EXIT_PIPE_DRAIN_TIMEOUT;
            let mut drain_expired = false;
            loop {
                tokio::select! {
                    result = &mut output_results => break result,
                    _ = tokio::time::sleep_until(drain_deadline), if !drain_expired => {
                        drain_expired = true;
                        pipe_drain.cancel();
                    },
                    _ = async {
                        if let Some(token) = cancel_token.as_ref() {
                            token.cancelled().await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        was_cancelled = true;
                        logs_incomplete = true;
                        output_cancel.cancel();
                        break output_results.await
                    }
                    _ = tokio::time::sleep_until(effective_deadline) => {
                        // The process has already exited. A delivery deadline cannot
                        // retroactively turn its successful exit into a runtime timeout.
                        let action_deadline_reached = execution_deadline.is_some_and(|deadline| deadline <= effective_deadline);
                        logs_incomplete = true;
                        warn!(budget_ms = log_finalization_timeout_ms, action_deadline_reached,
                            "Runtime log finalization deadline exceeded; remote outcome may be unknown");
                        output_cancel.cancel();
                        break output_results.await
                    }
                }
            }
        };
        (outputs, finalization_started.elapsed())
    };
    let (wait_result, (outputs, finalization_elapsed)) = settlement
        .finish_with_logs(Some(report_exit), finalize_logs)
        .await;
    let contained_process_stopped = match exit_confirmation {
        Some(confirmation) => confirmation.await.unwrap_or(false),
        None => false,
    };
    let workload_stop = contained_process_stopped.then_some(super::WorkloadStop::ContainedExit);
    let (stdout_output, stderr_output) = outputs.map_err(|error| {
        if contained_process_stopped {
            RuntimeError::AfterContainedExit(Box::new(error))
        } else {
            error
        }
    })?;
    info!(
        elapsed_ms = finalization_elapsed.as_millis() as u64,
        budget_ms = log_finalization_timeout_ms,
        interrupted = logs_incomplete,
        stdout_incomplete = stdout_output.logs_incomplete,
        stderr_incomplete = stderr_output.logs_incomplete,
        stdout_seal_failed = stdout_output.seal_error.is_some(),
        stderr_seal_failed = stderr_output.seal_error.is_some(),
        "Runtime log finalization finished"
    );
    let stdout_incomplete = stdout_output.logs_incomplete
        || stdout_output.seal_error.is_some()
        || (stdout_output.inline && (was_cancelled || was_timed_out));
    let stderr_incomplete = stderr_output.logs_incomplete || stderr_output.seal_error.is_some();
    logs_incomplete |= stdout_incomplete || stderr_incomplete;
    for (stream, failed) in [
        ("stdout", stdout_output.seal_error.is_some()),
        ("stderr", stderr_output.seal_error.is_some()),
    ] {
        if failed {
            warn!(
                stream,
                "Runtime log sealing failed; process exit status is unchanged"
            );
        }
    }

    // Get results from bounded writers
    let stdout_result = stdout_output.writer.into_result();
    let stderr_result = stderr_output.writer.into_result();

    if delay_action_mirror {
        match safe_action_output_mirror(ActionOutputMirrorInput {
            stdout: &stdout_result.content,
            stderr: &stderr_result.content,
            output_format,
            output_policy,
            out_schema,
            stdout_truncated: stdout_result.truncated,
            logs_incomplete: stdout_output.logs_incomplete,
            mirror_stdout: stdout_output.mirror_source.is_some(),
            // Public stderr was mirrored live; protected stderr never mirrors.
            mirror_stderr: false,
        }) {
            ActionOutputMirrorDecision::Delayed(content) => {
                if let (Some(source), Some(stdout)) =
                    (stdout_output.mirror_source, content.stdout)
                {
                    mirror_delayed_action_output(source, RuntimeLogStream::Stdout, &stdout);
                }
                if let (Some(source), Some(stderr)) =
                    (stderr_output.mirror_source, content.stderr)
                {
                    mirror_delayed_action_output(source, RuntimeLogStream::Stderr, &stderr);
                }
            }
            ActionOutputMirrorDecision::Suppressed(reason) => warn!(
                reason = reason.as_str(),
                "Suppressed action runtime log mirroring because secret output could not be masked safely"
            ),
            ActionOutputMirrorDecision::Live => {}
        }
    }

    // Handle process wait result
    tracing::debug!(
        phase = "log_capture_settlement",
        elapsed_us = settlement_started.elapsed().as_micros() as u64,
        "Worker lifecycle phase"
    );
    let outcome = ProcessOutcome::from_status(&wait_result);
    let exit_code = outcome.exit_code;
    if let Some(error) = &outcome.wait_error {
        warn!(%error, "Process wait failed but captured output");
    }

    // A leader exiting does not release ownership of its remaining process
    // group. Retain the guard through log finalization so cancellation, failed
    // capture or abort cannot leave a pipe-holding descendant behind. Preserve
    // normal, fully captured completion semantics by disarming only here.
    if require_group_exit {
        #[cfg(unix)]
        {
            let group = process_group_guard.0.take();
            attune_common::runtime_lifecycle::stop_owned_process_group(group)
                .await
                .map_err(|error| RuntimeError::CleanupError(error.to_string()))?;
        }
        #[cfg(not(unix))]
        return Err(RuntimeError::CleanupError(
            "Recipe process-tree teardown is unavailable on this platform".into(),
        ));
    } else {
        #[cfg(unix)]
        if !was_cancelled && !was_timed_out && !logs_incomplete && outcome.wait_error.is_none() {
            process_group_guard.0 = None;
        }
    }

    if was_timed_out {
        return Ok(ExecutionResult {
            exit_code: -1,
            stdout: stdout_result.content.clone(),
            stderr: stderr_result.content.clone(),
            result: None,
            duration_ms,
            error: Some(format!(
                "Execution timed out after {} seconds",
                timeout_secs.unwrap()
            )),
            stdout_truncated: stdout_result.truncated,
            stderr_truncated: stderr_result.truncated,
            stdout_bytes_truncated: stdout_result.bytes_truncated,
            stderr_bytes_truncated: stderr_result.bytes_truncated,
            timed_out: true,
            logs_incomplete,
            log_capture_incomplete: Some((stdout_incomplete, stderr_incomplete)),
            stdout_inline: false,
            workload_stop,
        });
    }

    // If the process was cancelled, return a specific result
    if was_cancelled {
        return Ok(ExecutionResult {
            exit_code,
            stdout: stdout_result.content.clone(),
            stderr: stderr_result.content.clone(),
            result: None,
            duration_ms,
            error: Some("Execution cancelled".to_string()),
            stdout_truncated: stdout_result.truncated,
            stderr_truncated: stderr_result.truncated,
            stdout_bytes_truncated: stdout_result.bytes_truncated,
            stderr_bytes_truncated: stderr_result.bytes_truncated,
            timed_out: false,
            logs_incomplete,
            log_capture_incomplete: Some((stdout_incomplete, stderr_incomplete)),
            stdout_inline: false,
            workload_stop,
        });
    }

    debug!(
        "Process execution completed: exit_code={}, duration={}ms, stdout_truncated={}, stderr_truncated={}",
        exit_code, duration_ms, stdout_result.truncated, stderr_result.truncated
    );

    let result = outcome.parse(&stdout_result.content, output_format);
    let error = outcome.error(
        stdin_write_error.as_deref(),
        &stderr_result.content,
        duration_ms,
    );

    Ok(ExecutionResult {
        exit_code,
        // Completion classifies the public projection and stores protected raw
        // originals separately; parsing must not discard the original channel.
        stdout: stdout_result.content.clone(),
        stderr: stderr_result.content.clone(),
        result,
        duration_ms,
        error,
        stdout_truncated: stdout_result.truncated,
        stderr_truncated: stderr_result.truncated,
        stdout_bytes_truncated: stdout_result.bytes_truncated,
        stderr_bytes_truncated: stderr_result.bytes_truncated,
        timed_out: false,
        logs_incomplete,
        log_capture_incomplete: Some((stdout_incomplete, stderr_incomplete)),
        stdout_inline: stdout_output.inline,
        workload_stop,
    })
}

fn mirror_delayed_action_output(source: RuntimeLogSource, stream: RuntimeLogStream, content: &str) {
    let mut mirror = RuntimeLogMirror::new(source, stream, None);
    if let Err(error) = mirror
        .push(content.as_bytes())
        .and_then(|()| mirror.finish())
    {
        warn!(%error, stream = stream.as_str(), "Failed to mirror masked action runtime log output");
    }
}

struct StreamingAction {
    process: ActionProcess,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    stderr: ChildStderr,
    exit_confirmation: Option<oneshot::Receiver<bool>>,
}

impl StreamingAction {
    fn spawn(
        command: &mut Command,
        environment_use: &mut Option<RuntimeEnvironmentExecution>,
        cancel_token: Option<&CancellationToken>,
        deadline: Option<TokioInstant>,
        use_process_tree: bool,
        sandbox_exit: &mut Option<attune_common::workload_sandbox::WorkloadExit>,
    ) -> io::Result<Self> {
        if use_process_tree {
            let mut tree = SetupProcessTree::spawn_streaming(command)?;
            let mut environment_use = environment_use.take();
            if let Some(reservation) = environment_use.as_mut() {
                reservation.started();
            }
            let (stdin, stdout, stderr) = tree.take_stdio();
            let cancellation = cancel_token
                .map(CancellationToken::child_token)
                .unwrap_or_default();
            let token = cancellation.clone();
            let (report_leader, leader) = oneshot::channel();
            let watch = sandbox_exit.take();
            let (report_exit, exit_confirmation) = if watch.is_some() {
                let (sender, receiver) = oneshot::channel();
                (Some(sender), Some(receiver))
            } else {
                (None, None)
            };
            let owner = spawn_runtime_task(async move {
                #[cfg(target_os = "linux")]
                let namespace_init = match (watch, tree.leader_pid()) {
                    (Some(watch), Some(launcher)) => tokio::select! {
                        result = tokio::time::timeout(Duration::from_secs(2), watch.observe(launcher)) => result.ok().flatten(),
                        _ = token.cancelled() => None,
                    },
                    _ => None,
                };
                #[cfg(not(target_os = "linux"))]
                let _ = (watch, report_exit);
                let (status, stopped) = tree
                    .finish_action(&token, deadline, |state| {
                        let _ = report_leader.send((state, Instant::now()));
                    })
                    .await;
                #[cfg(target_os = "linux")]
                if let Some(report) = report_exit {
                    let settled = if let Some(init) = namespace_init {
                        tokio::time::timeout(Duration::from_secs(2), init.readable())
                            .await
                            .is_ok_and(|ready| ready.is_ok())
                    } else {
                        false
                    };
                    let _ = report.send(settled);
                }
                if stopped {
                    if let Some(reservation) = environment_use {
                        let cleanup = reservation.confirm_shutdown().map_err(io::Error::other);
                        status.and_then(|status| cleanup.map(|()| status))
                    } else {
                        status
                    }
                } else {
                    warn!("Action process-tree shutdown could not be confirmed");
                    status.and(Err(io::Error::other(
                        "Action process-tree shutdown could not be confirmed",
                    )))
                }
            });
            return Ok(Self {
                process: ActionProcess::Owned {
                    leader,
                    owner,
                    cancellation,
                },
                stdin,
                stdout,
                stderr,
                exit_confirmation,
            });
        }

        #[cfg(windows)]
        let (mut child, tree) = {
            let (child, tree) = WindowsProcessTree::spawn_suspended_setup(command)?;
            let pid = child
                .id()
                .ok_or_else(|| io::Error::other("No suspended action process ID"))?;
            resume_suspended_setup_thread(pid, None)?;
            (child, tree)
        };
        #[cfg(not(windows))]
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout not captured");
        let stderr = child.stderr.take().expect("stderr not captured");
        Ok(Self {
            process: ActionProcess::Direct {
                child: Box::new(child),
                #[cfg(windows)]
                tree,
            },
            stdin,
            stdout,
            stderr,
            exit_confirmation: None,
        })
    }
}

type ActionLeaderReport = (ActionLeaderState, Instant);

enum ActionSettlement<'a> {
    Direct(io::Result<std::process::ExitStatus>),
    Owned(&'a mut tokio::task::JoinHandle<io::Result<std::process::ExitStatus>>),
}

impl ActionSettlement<'_> {
    async fn finish_with_logs<T>(
        self,
        report_exit: Option<oneshot::Sender<ProcessOutcome>>,
        finalize_logs: impl Future<Output = T>,
    ) -> (io::Result<std::process::ExitStatus>, T) {
        let wait = async {
            let status = match self {
                Self::Direct(status) => status,
                Self::Owned(owner) => owner.await.map_err(io::Error::other).flatten(),
            };
            if let Some(report) = report_exit {
                let _ = report.send(ProcessOutcome::from_status(&status));
            }
            status
        };
        tokio::join!(wait, finalize_logs)
    }
}

enum ActionProcess {
    Direct {
        child: Box<Child>,
        #[cfg(windows)]
        tree: WindowsProcessTree,
    },
    Owned {
        leader: oneshot::Receiver<ActionLeaderReport>,
        owner: tokio::task::JoinHandle<io::Result<std::process::ExitStatus>>,
        cancellation: CancellationToken,
    },
}

async fn observe_owned_action(
    leader: &mut oneshot::Receiver<ActionLeaderReport>,
    cancellation: &CancellationToken,
    stdin_result: Result<Option<String>, ExecutionInterrupt>,
) -> (ActionLeaderReport, Option<String>) {
    let (stdin_write_error, interrupted) = match stdin_result {
        Ok(error) => (error, None),
        Err(reason) => {
            cancellation.cancel();
            let state = match reason {
                ExecutionInterrupt::Cancelled => ActionLeaderState::Cancelled,
                ExecutionInterrupt::TimedOut => ActionLeaderState::TimedOut,
            };
            (None, Some((state, Instant::now())))
        }
    };
    let report = leader
        .await
        .unwrap_or_else(|_| (ActionLeaderState::Exited, Instant::now()));
    (interrupted.unwrap_or(report), stdin_write_error)
}

impl ActionProcess {
    async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        match self {
            Self::Direct { child, .. } => child.wait().await,
            Self::Owned { owner, .. } => owner.await.map_err(io::Error::other)?,
        }
    }

    async fn terminate_and_wait(&mut self, reason: &str) -> io::Result<std::process::ExitStatus> {
        match self {
            Self::Direct {
                child,
                #[cfg(windows)]
                tree,
            } => {
                #[cfg(windows)]
                tree.terminate();
                terminate_process(child, reason);
                wait_for_terminated_child(child).await
            }
            Self::Owned { cancellation, .. } => {
                cancellation.cancel();
                self.wait().await
            }
        }
    }
}

impl Drop for ActionProcess {
    fn drop(&mut self) {
        if let Self::Owned { cancellation, .. } = self {
            // The tracked owner retains the child and any environment reservation.
            cancellation.cancel();
        }
    }
}

/// Parse stdout content according to the specified output format.
pub(crate) fn configure_child_process(cmd: &mut Command) -> io::Result<()> {
    #[cfg(unix)]
    {
        // Run each action in its own process group so cancellation and timeout
        // can terminate shell wrappers and any children they spawned.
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

#[cfg(unix)]
struct KillProcessGroupOnDrop(Option<u32>);

#[cfg(unix)]
impl Drop for KillProcessGroupOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_process_group_or_process(pid, KILL_SIGNAL);
        }
    }
}

pub(crate) type SetupProcessCompletion = tokio::sync::oneshot::Receiver<bool>;

struct CancelSetupOnDrop {
    cancelled: CancellationToken,
    armed: bool,
}

impl Drop for CancelSetupOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.cancel();
        }
    }
}

/// Run setup/install commands with a tracked owner that can reap the process
/// after its caller is cancelled. A cleanup receipt also covers descendants.
pub(crate) async fn run_command_output_owned(
    command: Command,
    cleanup_receipt: Option<&mut Option<SetupProcessCompletion>>,
) -> io::Result<std::process::Output> {
    let tree = SetupProcessTree::spawn(command)?;
    let (finished, receipt) = tokio::sync::oneshot::channel();
    if let Some(cleanup_receipt) = cleanup_receipt {
        *cleanup_receipt = Some(receipt);
    }
    let cancelled = CancellationToken::new();
    let mut cancel_on_drop = CancelSetupOnDrop {
        cancelled: cancelled.clone(),
        armed: true,
    };

    let owner = spawn_runtime_task(async move {
        let (result, exit) = tree.collect(&cancelled).await;
        let _ = finished.send(exit.shutdown_confirmed());
        result
    });
    let result = owner.await.map_err(io::Error::other);
    cancel_on_drop.armed = false;
    result?
}

pub(crate) async fn wait_for_terminated_child(
    child: &mut tokio::process::Child,
) -> io::Result<std::process::ExitStatus> {
    // Capture the process-group leader before wait() reaps it and clears id().
    // A shell wrapper may exit on SIGTERM while a descendant ignores it.
    #[cfg(unix)]
    let process_group_id = child.id();

    let wait_result = timeout(std::time::Duration::from_secs(10), child.wait()).await;
    #[cfg(unix)]
    if let Some(pid) = process_group_id {
        // Always escalate after the graceful wait. Signalling a vanished group
        // is harmless; signalling a surviving group prevents orphaned children
        // even when the direct child exited promptly.
        kill_process_group_or_process(pid, KILL_SIGNAL);
    }

    match wait_result {
        Ok(status) => status,
        Err(_) => {
            warn!("Process did not exit after SIGTERM + 10s, sending SIGKILL");
            #[cfg(windows)]
            if let Err(error) = child.start_kill() {
                warn!("Failed to kill timed-out process: {}", error);
            }
            child.wait().await
        }
    }
}

pub(crate) fn terminate_process(child: &mut tokio::process::Child, reason: &str) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            info!("Sending SIGTERM to {} process group {}", reason, pid);
            kill_process_group_or_process(pid, TERM_SIGNAL);
        } else {
            warn!("Unable to terminate {} process: PID is unavailable", reason);
        }
    }
    #[cfg(windows)]
    {
        info!("Terminating process ({})", reason);
        if let Err(error) = child.start_kill() {
            warn!("Failed to terminate process ({}): {}", reason, error);
        }
    }
}

#[cfg(unix)]
fn kill_process_group_or_process(pid: u32, signal: i32) {
    #[cfg(unix)]
    {
        // Negative PID targets the process group created with setpgid(0, 0).
        let pgid = -(pid as i32);
        // Safety: we only signal processes we spawned.
        let rc = unsafe { libc::kill(pgid, signal) };
        if rc == 0 {
            return;
        }

        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return;
        }
        warn!(
            "Failed to signal process group {} with signal {}: {}. Falling back to PID {}",
            pid, signal, err, pid
        );

        // Safety: fallback to the direct child PID
        unsafe {
            libc::kill(pid as i32, signal);
        }
    }

    #[cfg(windows)]
    {
        let _ = pid;
        let _ = signal;
        // Process groups / signals not supported on Windows in the same way;
        // process termination is handled by Child::kill / timeout mechanism.
    }
}

fn parse_output(stdout: &str, format: OutputFormat) -> Option<serde_json::Value> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }

    match format {
        OutputFormat::Text => {
            // No parsing - text output is captured in stdout field
            None
        }
        OutputFormat::Json => {
            // Try to parse full stdout as JSON first (handles multi-line JSON),
            // then fall back to last line only (for scripts that log before output)
            serde_json::from_str(trimmed).ok().or_else(|| {
                trimmed
                    .lines()
                    .last()
                    .and_then(|line| serde_json::from_str(line).ok())
            })
        }
        OutputFormat::Yaml => {
            // Try to parse stdout as YAML
            serde_yaml_ng::from_str(trimmed).ok()
        }
        OutputFormat::Jsonl => {
            // Parse each line as JSON and collect into array
            let mut items = Vec::new();
            for line in trimmed.lines() {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                    items.push(value);
                }
            }
            if items.is_empty() {
                None
            } else {
                Some(serde_json::Value::Array(items))
            }
        }
    }
}

/// Build a `Command` for executing an action script with the given interpreter.
///
/// This configures the command with:
/// - The interpreter binary and any additional args
/// - The action file path as the final argument
/// - Environment variables from the execution context
/// - Working directory (pack directory)
///
/// # Arguments
/// * `interpreter` - Path to the interpreter binary
/// * `interpreter_args` - Additional args before the action file
/// * `action_file` - Path to the action script file
/// * `working_dir` - Working directory for the process (typically the pack dir)
/// * `env_vars` - Environment variables to set
pub fn build_action_command(
    interpreter: &Path,
    interpreter_args: &[String],
    action_file: &Path,
    working_dir: Option<&Path>,
    env_vars: &HashMap<String, String>,
    child_environment: &attune_common::child_process_environment::ChildProcessEnvironment,
) -> Command {
    let mut cmd = Command::new(interpreter);

    // Add interpreter args (e.g., "-u" for unbuffered Python)
    for arg in interpreter_args {
        cmd.arg(arg);
    }

    // Add the action file as the last argument
    cmd.arg(action_file);

    // Set working directory
    if let Some(dir) = working_dir {
        if dir.exists() {
            cmd.current_dir(dir);
        }
    }

    parameter_passing::apply_runtime_environment(&mut cmd, env_vars, child_environment);

    cmd
}

/// Build a `Command` for executing inline code with the given interpreter.
///
/// This is used for ad-hoc/inline actions where code is passed as a string
/// rather than a file path.
///
/// # Arguments
/// * `interpreter` - Path to the interpreter binary
/// * `code` - The inline code to execute
/// * `env_vars` - Environment variables to set
pub fn build_inline_command(
    interpreter: &Path,
    code: &str,
    env_vars: &HashMap<String, String>,
    child_environment: &attune_common::child_process_environment::ChildProcessEnvironment,
) -> Command {
    let mut cmd = Command::new(interpreter);

    // Pass code via -c flag (works for bash, python, etc.)
    cmd.arg("-c").arg(code);

    parameter_passing::apply_runtime_environment(&mut cmd, env_vars, child_environment);

    cmd
}

#[cfg(unix)]
const KILL_SIGNAL: i32 = libc::SIGKILL;
#[cfg(unix)]
const TERM_SIGNAL: i32 = libc::SIGTERM;

#[cfg(all(test, windows))]
#[tokio::test]
async fn windows_setup_fast_command_reports_output_and_confirmed_job_shutdown() {
    let mut command = Command::new("cmd.exe");
    command.args(["/d", "/c", "echo setup-complete"]);
    let mut receipt = None;
    let output = timeout(
        Duration::from_secs(15),
        run_command_output_owned(command, Some(&mut receipt)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "setup-complete"
    );
    assert!(receipt.unwrap().await.unwrap());
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn windows_setup_expired_reserved_action_is_never_resumed() {
    let mut command = Command::new("cmd.exe");
    command.args(["/d", "/c", "exit 37"]);
    let tree = SetupProcessTree::spawn(command).unwrap();
    let mut leader = None;
    let (status, stopped) = timeout(
        Duration::from_secs(15),
        tree.finish_action(
            &CancellationToken::new(),
            Some(TokioInstant::now() - Duration::from_millis(1)),
            |state| leader = Some(state),
        ),
    )
    .await
    .unwrap();
    assert_eq!(leader, Some(ActionLeaderState::TimedOut));
    assert!(stopped);
    assert_eq!(status.unwrap().code(), Some(1));
}

#[cfg(all(test, windows))]
const WINDOWS_SETUP_FIXTURE_DIR: &str = "ATTUNE_WINDOWS_SETUP_FIXTURE_DIR";

#[cfg(all(test, windows))]
const WINDOWS_SETUP_FIXTURE_DESCENDANT: &str = "ATTUNE_WINDOWS_SETUP_FIXTURE_DESCENDANT";

#[cfg(all(test, windows))]
const WINDOWS_SETUP_FIXTURE_KEEP_STDOUT: &str = "ATTUNE_WINDOWS_SETUP_FIXTURE_KEEP_STDOUT";

#[cfg(all(test, windows))]
#[test]
fn windows_setup_child_fixture() {
    let Some(root) = std::env::var_os(WINDOWS_SETUP_FIXTURE_DIR) else {
        return;
    };
    if std::env::var_os(WINDOWS_SETUP_FIXTURE_DESCENDANT).is_some() {
        std::thread::sleep(Duration::from_secs(30));
        return;
    }

    let root = Path::new(&root);
    let stdout = if std::env::var_os(WINDOWS_SETUP_FIXTURE_KEEP_STDOUT).is_some() {
        std::process::Stdio::inherit()
    } else {
        std::process::Stdio::null()
    };
    let mut descendant = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::process_executor::windows_setup_child_fixture",
        ])
        .env(WINDOWS_SETUP_FIXTURE_DESCENDANT, "1")
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let release = root.join("release");
    let deadline = Instant::now() + Duration::from_secs(10);
    let announce = std::fs::write(root.join("pid"), descendant.id().to_string());
    if announce.is_ok() {
        while !release.is_file() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if release.is_file() {
            // The parent test holds a handle to this descendant and can check
            // that the setup owner has stopped it before returning a receipt.
            std::process::exit(0);
        }
    }

    let _ = descendant.kill();
    let _ = descendant.wait();
    panic!("Could not synchronize with the setup test");
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn windows_setup_receipt_waits_until_descendant_exits() {
    for inherit_stdout in [false, true] {
        check_windows_setup_descendant(inherit_stdout).await;
    }
}

#[cfg(all(test, windows))]
async fn check_windows_setup_descendant(inherit_stdout: bool) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    let root = tempfile::tempdir().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "runtime::process_executor::windows_setup_child_fixture",
        ])
        .env(WINDOWS_SETUP_FIXTURE_DIR, root.path())
        .env_remove(WINDOWS_SETUP_FIXTURE_DESCENDANT);
    command.env_remove(WINDOWS_SETUP_FIXTURE_KEEP_STDOUT);
    if inherit_stdout {
        command.env(WINDOWS_SETUP_FIXTURE_KEEP_STDOUT, "1");
    }
    let mut receipt = None;
    let observe_descendant = async {
        let handle = timeout(Duration::from_secs(5), async {
            let pid = loop {
                if let Ok(value) = std::fs::read_to_string(root.path().join("pid")) {
                    if let Ok(pid) = value.parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
            if unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } != WAIT_TIMEOUT {
                return Err(io::Error::other("Fixture descendant was not running"));
            }
            Ok(handle)
        })
        .await;
        std::fs::write(root.path().join("release"), b"").unwrap();
        handle
    };
    let (output, descendant) = tokio::join!(
        timeout(
            Duration::from_secs(15),
            run_command_output_owned(command, Some(&mut receipt))
        ),
        observe_descendant,
    );
    let error = output.unwrap().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    let descendant = descendant.unwrap().unwrap();
    assert!(receipt.unwrap().await.unwrap());
    assert_eq!(
        unsafe { WaitForSingleObject(descendant.as_raw_handle(), 0) },
        WAIT_OBJECT_0,
        "descendant still running after receipt (inherited stdout: {inherit_stdout})"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use tempfile::NamedTempFile;
    #[cfg(unix)]
    use tokio::fs;
    use tokio::sync::Notify;
    use tokio::time::{sleep, Duration};

    #[tokio::test]
    async fn reserved_action_leader_exit_allows_delivery_before_cleanup() {
        let (report, mut leader) = oneshot::channel();
        let (release, finish_cleanup) = oneshot::channel();
        let mut owner = tokio::spawn(async {
            let () = finish_cleanup.await.unwrap();
            Err(io::Error::other("could not confirm shutdown"))
        });
        let cancellation = CancellationToken::new();
        let observed_at = Instant::now();
        report
            .send((ActionLeaderState::Exited, observed_at))
            .unwrap();
        let (report, stdin_error) = timeout(
            Duration::from_secs(1),
            observe_owned_action(&mut leader, &cancellation, Ok(None)),
        )
        .await
        .unwrap();
        assert_eq!(report, (ActionLeaderState::Exited, observed_at));
        assert!(stdin_error.is_none());
        assert!(!cancellation.is_cancelled());
        assert!(!owner.is_finished());

        // Delivery releases the synthetic cleanup barrier. Waiting for the
        // owner first would leave delivery blocked until the test deadline.
        let (status, sealed) = timeout(
            Duration::from_secs(1),
            ActionSettlement::Owned(&mut owner).finish_with_logs(None, async {
                release.send(()).unwrap();
                true
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            status.unwrap_err().to_string(),
            "could not confirm shutdown"
        );
        assert!(sealed);
    }

    #[tokio::test]
    async fn reserved_action_stdin_timeout_overrides_leader_exit() {
        let (report, mut leader) = oneshot::channel();
        let cancellation = CancellationToken::new();
        report
            .send((ActionLeaderState::Exited, Instant::now()))
            .unwrap();

        let ((state, _), stdin_error) = observe_owned_action(
            &mut leader,
            &cancellation,
            Err(ExecutionInterrupt::TimedOut),
        )
        .await;
        assert_eq!(state, ActionLeaderState::TimedOut);
        assert!(stdin_error.is_none());
        assert!(cancellation.is_cancelled());
    }

    #[tokio::test]
    async fn invalid_stdout_is_delivered_before_reserved_cleanup_confirms_exit() {
        let (release, finish_cleanup) = oneshot::channel();
        let mut owner = tokio::spawn(async {
            let () = finish_cleanup.await.unwrap();
            Err(io::Error::other("cleanup did not confirm exit"))
        });
        let (report_exit, exit_status) = oneshot::channel();
        let transport = Arc::new(HangingLogTransport {
            recorded: Some(Mutex::new(Vec::new())),
            ..Default::default()
        });
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let file = BoundedLogFileWriter::from_segmented_writer(
            attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 1, config)
                .unwrap(),
            1024,
            true,
        )
        .with_inline_threshold(64);
        let cancel = CancellationToken::new();
        let mut capture = capture_pipe(
            BufReader::new(&b"invalid \xff"[..]),
            BoundedLogWriter::new_stdout(1024),
            Some(file),
            cancel.clone(),
            CancellationToken::new(),
            RuntimeLogStream::Stdout,
            false,
        )
        .await;
        let settle =
            ActionSettlement::Owned(&mut owner).finish_with_logs(Some(report_exit), async {
                let fallback = CapturedPipe::stdout_needs_artifact(
                    capture.writer.bytes(),
                    async {
                        let _ = exit_status.await;
                        false
                    },
                    &cancel,
                )
                .await;
                capture.settle_stdout(fallback, &cancel).await;
                let captured = capture
                    .finish_delivery(cancel, RuntimeLogStream::Stdout)
                    .await;
                release.send(()).unwrap();
                captured
            });
        let (status, captured) = timeout(Duration::from_secs(5), settle).await.unwrap();
        assert!(status.is_err());
        assert!(!captured.inline);
        assert!(!captured.logs_incomplete);
        assert_eq!(
            transport
                .recorded
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .as_slice(),
            b"invalid \xff"
        );
    }

    #[derive(Debug, Default)]
    struct HangingLogTransport {
        active: AtomicUsize,
        started: Notify,
        commit_delay: Option<Duration>,
        seal_delay: Option<Duration>,
        sealed: AtomicUsize,
        seal_denied: bool,
        commit_release: Option<Arc<tokio::sync::Semaphore>>,
        recorded: Option<Mutex<Vec<u8>>>,
    }

    struct ActiveCommit<'a>(&'a AtomicUsize);

    impl Drop for ActiveCommit<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl attune_common::artifact_transport::ArtifactFileTransport for HangingLogTransport {
        async fn write_file(
            &self,
            _: &str,
            _: &[u8],
            _: Option<&str>,
        ) -> attune_common::Result<()> {
            unreachable!()
        }
        async fn append_log_file(&self, _: &str, bytes: &[u8]) -> attune_common::Result<()> {
            if let Some(recorded) = &self.recorded {
                recorded.lock().unwrap().extend_from_slice(bytes);
                return Ok(());
            }
            self.started.notify_one();
            Err(attune_common::Error::PermissionDenied(
                "injected append denial".into(),
            ))
        }
        async fn file_exists(&self, _: &str) -> attune_common::Result<bool> {
            unreachable!()
        }
        async fn file_size(&self, _: &str) -> attune_common::Result<Option<u64>> {
            unreachable!()
        }
        async fn delete_file(&self, _: &str) -> attune_common::Result<()> {
            unreachable!()
        }
        async fn commit_log_segment(
            &self,
            _: i64,
            _: i64,
            bytes: &[u8],
        ) -> attune_common::Result<()> {
            if let Some(recorded) = &self.recorded {
                recorded.lock().unwrap().extend_from_slice(bytes);
                return Ok(());
            }
            self.active.fetch_add(1, Ordering::SeqCst);
            let _active = ActiveCommit(&self.active);
            self.started.notify_one();
            if let Some(release) = &self.commit_release {
                release.acquire().await.unwrap().forget();
                return Ok(());
            }
            match self.commit_delay {
                Some(delay) => {
                    sleep(delay).await;
                    Ok(())
                }
                None => std::future::pending().await,
            }
        }
        async fn seal_log_stream(&self, _: i64, _: bool) -> attune_common::Result<()> {
            if let Some(delay) = self.seal_delay {
                sleep(delay).await;
            }
            if self.seal_denied {
                return Err(attune_common::Error::PermissionDenied(
                    "injected seal denial".into(),
                ));
            }
            self.sealed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn open_reader(
            &self,
            _: &str,
            _: u64,
        ) -> attune_common::Result<attune_common::artifact_transport::BoxAsyncReader> {
            unreachable!()
        }
        fn transport_mode(&self) -> &'static str {
            "test"
        }
        fn base_dir(&self) -> &str {
            ""
        }
    }

    #[test]
    fn test_parse_output_text() {
        let result = parse_output("hello world", OutputFormat::Text);
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_output_json() {
        let result = parse_output(r#"{"key": "value"}"#, OutputFormat::Json);
        assert!(result.is_some());
        assert_eq!(result.unwrap()["key"], "value");
    }

    #[test]
    fn test_parse_output_json_with_log_prefix() {
        let result = parse_output(
            "some log line\nanother log\n{\"key\": \"value\"}",
            OutputFormat::Json,
        );
        assert!(result.is_some());
        assert_eq!(result.unwrap()["key"], "value");
    }

    #[test]
    fn test_parse_output_jsonl() {
        let result = parse_output("{\"a\": 1}\n{\"b\": 2}\n{\"c\": 3}", OutputFormat::Jsonl);
        assert!(result.is_some());
        let arr = result.unwrap();
        assert_eq!(arr.as_array().unwrap().len(), 3);
    }

    #[test]
    fn test_parse_output_yaml() {
        let result = parse_output("key: value\nother: 42", OutputFormat::Yaml);
        assert!(result.is_some());
        let val = result.unwrap();
        assert_eq!(val["key"], "value");
        assert_eq!(val["other"], 42);
    }

    #[test]
    fn test_parse_output_empty() {
        assert!(parse_output("", OutputFormat::Json).is_none());
        assert!(parse_output("  ", OutputFormat::Yaml).is_none());
        assert!(parse_output("\n", OutputFormat::Jsonl).is_none());
    }

    #[test]
    fn inline_stdout_preflight_uses_the_process_exit_status() {
        let stdout = br#"{"bad":"\u0000"}"#;
        let schema = attune_common::value_schema::compile_inline(
            "fixture.output",
            attune_common::value_schema::SchemaContext::FlatDocument,
            &serde_json::json!({"bad": {"type":"string","secret":true}}),
        )
        .unwrap();
        let policy = attune_common::output_policy::OutputPolicy::default()
            .resolve(Some(&schema), OutputFormat::Json)
            .unwrap();
        for (exit_code, expected) in [(0, false), (2, true)] {
            assert_eq!(
                fits_inline_result(
                    stdout,
                    BoundedLogWriter::new_stderr(1024).snapshot(),
                    Some(&PathBuf::from("fixture.log")),
                    &ProcessOutcome {
                        exit_code,
                        wait_error: None
                    },
                    None,
                    1,
                    OutputFormat::Json,
                    policy,
                    Some(&schema),
                ),
                expected
            );
        }
        assert!(!fits_inline_result(
            br#"{"$attune_secret":true}"#,
            BoundedLogWriter::new_stderr(1024).snapshot(),
            None,
            &ProcessOutcome {
                exit_code: 0,
                wait_error: None
            },
            None,
            1,
            OutputFormat::Json,
            policy,
            Some(&schema),
        ));
    }

    #[tokio::test]
    async fn stdout_inline_threshold_preserves_bytes_on_both_log_backends() {
        use attune_common::log_stream::{SegmentedLogWriter, SharedFileLogWriter};

        for shared in [false, true] {
            for (threshold, bytes, format, output_inline) in [
                (4096, Vec::new(), OutputFormat::Text, false),
                (4096, vec![b'a'; 4095], OutputFormat::Text, true),
                (4096, vec![b'a'; 4096], OutputFormat::Text, true),
                (4096, vec![b'a'; 4097], OutputFormat::Text, false),
                (1048576, vec![b'a'; 1048576], OutputFormat::Text, true),
                (1048576, vec![b'a'; 1048577], OutputFormat::Text, false),
                (4096, "δ".as_bytes().to_vec(), OutputFormat::Text, true),
                (4096, b"\xff\0".to_vec(), OutputFormat::Text, false),
                (
                    4096,
                    br#"{"value":"\u0000"}"#.to_vec(),
                    OutputFormat::Json,
                    false,
                ),
                (0, b"small".to_vec(), OutputFormat::Text, false),
            ] {
                let max_bytes = 2 * 1024 * 1024;
                let storage = Arc::new(HangingLogTransport {
                    recorded: Some(Mutex::new(Vec::new())),
                    ..Default::default()
                });
                let config =
                    attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
                let transport = storage.clone();
                let writer = BoundedLogFileWriter::lazy(
                    move || async move {
                        Ok(if shared {
                            BoundedLogFileWriter::from_shared_file_writer(
                                SharedFileLogWriter::new(
                                    transport,
                                    1,
                                    "fixture.log".into(),
                                    config,
                                ),
                                max_bytes,
                                true,
                                config.finalization_timeout_ms,
                            )
                        } else {
                            BoundedLogFileWriter::from_segmented_writer(
                                SegmentedLogWriter::new(transport, 1, config)?,
                                max_bytes,
                                true,
                            )
                        })
                    },
                    max_bytes,
                    true,
                    config.finalization_timeout_ms,
                    None,
                )
                .with_inline_threshold(threshold);
                let cancel = CancellationToken::new();
                let mut capture = capture_pipe(
                    BufReader::new(bytes.as_slice()),
                    BoundedLogWriter::new_stdout(max_bytes),
                    Some(writer),
                    cancel.clone(),
                    CancellationToken::new(),
                    RuntimeLogStream::Stdout,
                    false,
                )
                .await;
                let stderr = capture_pipe(
                    BufReader::new(&b""[..]),
                    BoundedLogWriter::new_stderr(max_bytes),
                    None,
                    cancel.clone(),
                    CancellationToken::new(),
                    RuntimeLogStream::Stderr,
                    false,
                )
                .await;
                let fallback = capture.can_inline()
                    && !fits_inline_result(
                        capture.writer.bytes(),
                        stderr.writer.snapshot(),
                        None,
                        &ProcessOutcome {
                            exit_code: 0,
                            wait_error: None,
                        },
                        None,
                        0,
                        format,
                        ResolvedOutputPolicy::default(),
                        None,
                    );
                capture.settle_stdout(fallback, &cancel).await;
                let settled = capture
                    .finish_delivery(cancel, RuntimeLogStream::Stdout)
                    .await;
                assert_eq!(settled.inline, output_inline);
                assert!(!settled.logs_incomplete);
                assert!(settled.seal_error.is_none());
                let artifact_expected = !output_inline && !bytes.is_empty();
                assert_eq!(
                    storage.sealed.load(Ordering::SeqCst),
                    usize::from(artifact_expected)
                );
                let stored = storage.recorded.as_ref().unwrap().lock().unwrap();
                assert_eq!(
                    stored.as_slice(),
                    if artifact_expected {
                        bytes.as_slice()
                    } else {
                        &[]
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn test_execute_streaming_simple() {
        let mut cmd = Command::new("/bin/echo");
        cmd.arg("hello world");

        let result = execute_streaming(
            cmd,
            &HashMap::new(),
            None,
            Some(10),
            1024 * 1024,
            1024 * 1024,
            OutputFormat::Text,
        )
        .await
        .unwrap();

        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("hello world"));
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn test_execute_streaming_json_output() {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c").arg(r#"echo '{"status": "ok", "count": 42}'"#);

        let result = execute_streaming(
            cmd,
            &HashMap::new(),
            None,
            Some(10),
            1024 * 1024,
            1024 * 1024,
            OutputFormat::Json,
        )
        .await
        .unwrap();

        assert_eq!(result.exit_code, 0);
        assert!(result.result.is_some());
        let parsed = result.result.unwrap();
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["count"], 42);
    }

    #[tokio::test]
    async fn test_execute_streaming_failure() {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg("-c").arg("echo 'error msg' >&2; exit 1");

        let result = execute_streaming(
            cmd,
            &HashMap::new(),
            None,
            Some(10),
            1024 * 1024,
            1024 * 1024,
            OutputFormat::Text,
        )
        .await
        .unwrap();

        assert_eq!(result.exit_code, 1);
        assert!(result.error.is_some());
        assert!(result.stderr.contains("error msg"));
    }

    #[tokio::test]
    async fn test_build_action_command() {
        let interpreter = Path::new("/usr/bin/python3");
        let args = vec!["-u".to_string()];
        let action_file = Path::new("/opt/attune/packs/mypack/actions/hello.py");
        let mut env = HashMap::new();
        env.insert("ATTUNE_EXEC_ID".to_string(), "123".to_string());

        let cmd = build_action_command(
            interpreter,
            &args,
            action_file,
            None,
            &env,
            &Default::default(),
        );

        // We can't easily inspect Command internals, but at least verify it builds without panic
        let _ = cmd;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_execute_streaming_cancellation_kills_shell_child_process() {
        let script = NamedTempFile::new().unwrap();
        let pid_dir = tempfile::tempdir().unwrap();
        let pid_path = pid_dir.path().join("child.pid");
        fs::write(
            script.path(),
            "#!/bin/sh\ntrap 'exit 0' TERM\nsh -c 'trap \"\" TERM; exec sleep 30' &\necho $! > \"$CHILD_PID_FILE\"\nwait\nprintf 'unexpected completion\\n'\n",
        )
        .await
        .unwrap();

        #[cfg(unix)]
        let mut perms = fs::metadata(script.path()).await.unwrap().permissions();
        #[cfg(not(unix))]
        let perms = fs::metadata(script.path()).await.unwrap().permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o755);
        }
        fs::set_permissions(script.path(), perms).await.unwrap();

        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        let readiness_path = pid_path.clone();
        let cancellation_helper = tokio::spawn(async move {
            let child_pid = timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(contents) = fs::read_to_string(&readiness_path).await {
                        if let Ok(pid) = contents.trim().parse::<i32>() {
                            break pid;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("shell child did not publish readiness");
            trigger.cancel();
            child_pid
        });

        let mut cmd = Command::new("/bin/sh");
        cmd.arg(script.path()).env("CHILD_PID_FILE", &pid_path);

        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            None,
            Some(60),
            1024 * 1024,
            1024 * 1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            Some(cancel_token),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let child_pid = cancellation_helper.await.unwrap();

        assert!(result
            .error
            .as_deref()
            .is_some_and(|e| e.contains("cancelled")));
        assert!(
            result.duration_ms < 5_000,
            "expected prompt cancellation, got {}ms",
            result.duration_ms
        );
        assert!(!result.stdout.contains("unexpected completion"));

        timeout(Duration::from_secs(2), async {
            loop {
                let rc = unsafe { libc::kill(child_pid, 0) };
                if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled descendant process remained alive");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_owned_command_future_kills_term_ignoring_descendant() {
        let pid_dir = tempfile::tempdir().unwrap();
        let pid_path = pid_dir.path().join("descendant.pid");
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(
            "sh -c 'trap \"\" TERM; echo $$ > \"$DESCENDANT_PID_FILE\"; exec sleep 30' & wait",
        );
        command.env("DESCENDANT_PID_FILE", &pid_path);

        let task = tokio::spawn(run_command_output_owned(command, None));
        let descendant_pid = timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(contents) = fs::read_to_string(&pid_path).await {
                    if let Ok(pid) = contents.trim().parse::<i32>() {
                        break pid;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("descendant did not publish readiness");

        task.abort();
        let _ = task.await;

        timeout(Duration::from_secs(2), async {
            loop {
                let rc = unsafe { libc::kill(descendant_pid, 0) };
                if rc == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("owned command descendant remained alive after future cancellation");
    }

    #[tokio::test]
    async fn cancellation_aborts_blocked_log_upload() {
        let transport = Arc::new(HangingLogTransport::default());
        let segmented = attune_common::log_stream::SegmentedLogWriter::new(
            transport.clone(),
            1,
            attune_common::log_stream::SegmentedLogConfig {
                initial_segment_bytes: 1,
                max_segment_bytes: 1,
                flush_interval_ms: 60_000,
                retry_max_attempts: 3,
                retry_attempt_timeout_ms: 60_000,
                retry_initial_backoff_ms: 1,
                retry_max_backoff_ms: 2,
                finalization_timeout_ms: 100,
            },
        )
        .unwrap();
        let stdout_writer = BoundedLogFileWriter::from_segmented_writer(segmented, 1024, true);
        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        let started = transport.clone();
        let cancellation_helper = tokio::spawn(async move {
            started.started.notified().await;
            trigger.cancel();
        });
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf 'x\\n'; sleep 30");

        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            None,
            Some(60),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            Some(cancel_token),
            None,
            None,
            Some(stdout_writer),
            None,
        )
        .await
        .unwrap();
        cancellation_helper.await.unwrap();

        assert!(result
            .error
            .as_deref()
            .is_some_and(|e| e.contains("cancelled")));
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
        assert!(result.duration_ms < 5_000);
        assert!(result.logs_incomplete);
    }

    #[tokio::test]
    async fn cancellation_after_child_exit_aborts_blocked_log_upload() {
        let transport = Arc::new(HangingLogTransport::default());
        let segmented = attune_common::log_stream::SegmentedLogWriter::new(
            transport.clone(),
            2,
            attune_common::log_stream::SegmentedLogConfig {
                initial_segment_bytes: 1,
                max_segment_bytes: 1,
                flush_interval_ms: 60_000,
                retry_max_attempts: 3,
                retry_attempt_timeout_ms: 60_000,
                retry_initial_backoff_ms: 1,
                retry_max_backoff_ms: 2,
                finalization_timeout_ms: 5_000,
            },
        )
        .unwrap();
        let stdout_writer = BoundedLogFileWriter::from_segmented_writer(segmented, 1024, true);
        let cancel_token = CancellationToken::new();
        let trigger = cancel_token.clone();
        let started = transport.clone();
        let cancellation_helper = tokio::spawn(async move {
            started.started.notified().await;
            sleep(Duration::from_millis(50)).await;
            trigger.cancel();
        });
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf 'x\\n'");

        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            None,
            Some(60),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            Some(cancel_token),
            None,
            None,
            Some(stdout_writer),
            None,
        )
        .await
        .unwrap();
        cancellation_helper.await.unwrap();

        assert!(result
            .error
            .as_deref()
            .is_some_and(|error| error.contains("cancelled")));
        assert!(result.logs_incomplete);
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
        assert!(result.duration_ms < 1_000);
    }

    #[tokio::test]
    async fn storage_failure_keeps_draining_the_process_pipe() {
        let transport = Arc::new(HangingLogTransport::default());
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let writer = BoundedLogFileWriter::from_shared_file_writer(
            attune_common::log_stream::SharedFileLogWriter::new(
                transport.clone(),
                7,
                "capture.log".into(),
                config,
            ),
            1024,
            true,
            config.finalization_timeout_ms,
        );
        let (mut pipe, reader) = tokio::io::duplex(128);
        let producer = tokio::spawn(async move {
            pipe.write_all(b"first").await?;
            transport.started.notified().await;
            pipe.write_all(b"second").await?;
            pipe.shutdown().await
        });
        let capture = capture_output(
            BufReader::new(reader),
            BoundedLogWriter::new_stdout(1024),
            Some(writer),
            CancellationToken::new(),
            CancellationToken::new(),
            RuntimeLogStream::Stdout,
            false,
        )
        .await;
        producer.await.unwrap().unwrap();
        assert!(capture.logs_incomplete);
        assert!(capture.seal_error.is_none());
        assert_eq!(capture.writer.into_result().content, "firstsecond");
    }

    #[tokio::test]
    async fn pipe_drain_deadline_stops_idle_reads_but_drains_buffered_output() {
        for closed in [false, true] {
            let (mut pipe, reader) = tokio::io::duplex(128);
            pipe.write_all(b"already buffered").await.unwrap();
            if closed {
                pipe.shutdown().await.unwrap();
            }
            let pipe_drain = CancellationToken::new();
            pipe_drain.cancel();
            let captured = capture_output(
                BufReader::new(reader),
                BoundedLogWriter::new_stdout(1024),
                None,
                CancellationToken::new(),
                pipe_drain,
                RuntimeLogStream::Stdout,
                false,
            )
            .await;
            assert_eq!(captured.writer.into_result().content, "already buffered");
            assert_eq!(captured.logs_incomplete, !closed);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_abort_kills_running_process_and_joins_capture() {
        let transport = Arc::new(HangingLogTransport::default());
        let mut config =
            attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        config.initial_segment_bytes = 1;
        config.max_segment_bytes = 1;
        let writer = BoundedLogFileWriter::from_segmented_writer(
            attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 4, config)
                .unwrap(),
            1024,
            true,
        );
        let root = tempfile::tempdir().unwrap();
        let pid_path = root.path().join("pid");
        let command_path = pid_path.clone();
        let tracker = tokio_util::task::TaskTracker::new();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(track_runtime_tasks(tracker.clone(), async move {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c")
                .arg("printf '%s' \"$$\" > \"$1\"; printf x; sleep 30")
                .arg("shutdown-test")
                .arg(command_path);
            execute_streaming_cancellable(
                cmd,
                &HashMap::new(),
                None,
                Some(60),
                1024,
                1024,
                OutputFormat::Text,
                ResolvedOutputPolicy::default(),
                None,
                None,
                None,
                None,
                Some(writer),
                None,
            )
            .await
        }));
        tokio::time::timeout(Duration::from_secs(5), transport.started.notified())
            .await
            .unwrap();
        let pid = fs::read_to_string(pid_path)
            .await
            .unwrap()
            .parse::<i32>()
            .unwrap();
        tasks.shutdown().await;
        tracker.close();
        tokio::time::timeout(Duration::from_secs(2), tracker.wait())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while unsafe { libc::kill(pid, 0) } == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("forced shutdown left the action process alive");
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn leader_exit_stops_owned_descendant_even_with_complete_output() {
        for mode in ["finish", "cancel", "abort"] {
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            let transport = Arc::new(HangingLogTransport {
                commit_release: Some(release.clone()),
                ..Default::default()
            });
            let mut config =
                attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
            config.initial_segment_bytes = 1;
            config.max_segment_bytes = 1;
            let writer = BoundedLogFileWriter::from_segmented_writer(
                attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 4, config)
                    .unwrap(),
                1024,
                true,
            );
            let root = tempfile::tempdir().unwrap();
            let pid_path = root.path().join("pids");
            let command_path = pid_path.clone();
            let token = CancellationToken::new();
            let action_token = token.clone();
            let tracker = tokio_util::task::TaskTracker::new();
            let mut tasks = tokio::task::JoinSet::new();
            tasks.spawn(track_runtime_tasks(tracker.clone(), async move {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg("sleep 30 >/dev/null 2>&1 & printf '%s %s' \"$$\" \"$!\" > \"$1\"; printf x; exit 0")
                    .arg("shutdown-test")
                    .arg(command_path);
                execute_streaming_cancellable(
                    cmd,
                    &HashMap::new(),
                    None,
                    Some(60),
                    1024,
                    1024,
                    OutputFormat::Text,
                    ResolvedOutputPolicy::default(),
                    None,
                    Some(action_token),
                    None,
                    None,
                    Some(writer),
                    None,
                )
                .await
            }));
            timeout(Duration::from_secs(5), transport.started.notified())
                .await
                .unwrap();
            let pids = fs::read_to_string(pid_path).await.unwrap();
            let pids: Vec<i32> = pids
                .split_whitespace()
                .map(|pid| pid.parse().unwrap())
                .collect();
            let (leader, descendant) = (pids[0], pids[1]);
            // Fallback only: failed assertions must not leave our owned sleeper.
            let _cleanup = KillProcessGroupOnDrop(Some(leader as u32));
            timeout(Duration::from_secs(5), async {
                while unsafe { libc::kill(leader, 0) } == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("leader must exit and be reaped before cancellation");
            if mode == "abort" {
                tasks.shutdown().await;
            } else {
                if mode == "finish" {
                    release.add_permits(1);
                } else {
                    token.cancel();
                }
                let result = timeout(Duration::from_secs(5), tasks.join_next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap()
                    .unwrap();
                if mode == "finish" {
                    assert_eq!(result.exit_code, 0);
                    assert_eq!(result.stdout, "x");
                    assert!(!result.logs_incomplete);
                    assert!(result.error.is_none(), "{:?}", result.error);
                } else {
                    assert!(result.logs_incomplete);
                    assert!(result
                        .error
                        .as_deref()
                        .is_some_and(|e| e.contains("cancelled")));
                }
            }
            tracker.close();
            timeout(Duration::from_secs(5), tracker.wait())
                .await
                .unwrap();
            timeout(Duration::from_secs(5), async {
                loop {
                    match fs::read_to_string(format!("/proc/{descendant}/stat")).await {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                        Ok(stat)
                            if stat
                                .rsplit_once(')')
                                .is_some_and(|(_, tail)| tail.trim_start().starts_with('Z')) =>
                        {
                            break
                        }
                        _ => tokio::task::yield_now().await,
                    }
                }
            })
            .await
            .expect("same-group descendant survived action completion");
            assert_eq!(transport.active.load(Ordering::SeqCst), 0);
            assert_eq!(
                transport.sealed.load(Ordering::SeqCst),
                usize::from(mode == "finish")
            );
            root.close().unwrap();
        }
    }

    #[tokio::test]
    async fn shutdown_drains_successful_finalization_and_joins_forced_upload_cleanup() {
        use crate::service::drain_execution_tasks;
        use tokio::sync::Mutex;
        use tokio::task::JoinSet;
        for mode in ["finish", "cancel", "abort"] {
            let finish = mode == "finish";
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            let transport = Arc::new(HangingLogTransport {
                commit_release: Some(release.clone()),
                ..Default::default()
            });
            let config =
                attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
            let writer = BoundedLogFileWriter::from_segmented_writer(
                attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 4, config)
                    .unwrap(),
                1024,
                true,
            );
            let token = CancellationToken::new();
            let tokens = Mutex::new(HashMap::from([(1, token.clone())]));
            let tracker = tokio_util::task::TaskTracker::new();
            let mut tasks = JoinSet::new();
            let (result_tx, result_rx) = tokio::sync::oneshot::channel();
            tasks.spawn(track_runtime_tasks(tracker.clone(), async move {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c").arg("printf 'shutdown tail'");
                let result = execute_streaming_cancellable(
                    cmd,
                    &HashMap::new(),
                    None,
                    Some(30),
                    1024,
                    1024,
                    OutputFormat::Text,
                    ResolvedOutputPolicy::default(),
                    None,
                    Some(token),
                    None,
                    None,
                    Some(writer),
                    None,
                )
                .await
                .unwrap();
                result_tx.send(result).unwrap();
            }));
            tokio::time::timeout(Duration::from_secs(5), transport.started.notified())
                .await
                .unwrap();
            // The tail is in an actual upload, with the process pipe at EOF.
            // Release it only after polling the production shutdown drain.
            if mode == "abort" {
                tasks.shutdown().await;
                tracker.close();
                tokio::time::timeout(Duration::from_secs(2), tracker.wait())
                    .await
                    .unwrap();
                assert_eq!(transport.active.load(Ordering::SeqCst), 0);
                assert_eq!(transport.sealed.load(Ordering::SeqCst), 0);
                assert!(result_rx.await.is_err());
                continue;
            }
            let shutdown = drain_execution_tasks(
                &mut tasks,
                &tokens,
                if finish {
                    Duration::from_secs(10)
                } else {
                    Duration::from_secs(1)
                },
            );
            tokio::pin!(shutdown);
            let forced = if finish {
                tokio::select! {
                    result = &mut shutdown => panic!("shutdown finished before upload release: {result}"),
                    _ = tokio::task::yield_now() => {}
                }
                release.add_permits(1);
                shutdown.await
            } else {
                shutdown.await
            };
            tracker.close();
            tokio::time::timeout(Duration::from_secs(2), tracker.wait())
                .await
                .unwrap();
            let result = result_rx.await.unwrap();
            assert_eq!(forced, !finish);
            assert_eq!(result.logs_incomplete, !finish);
            assert_eq!(transport.active.load(Ordering::SeqCst), 0);
            assert_eq!(transport.sealed.load(Ordering::SeqCst), usize::from(finish));
            if finish {
                assert_eq!(result.exit_code, 0);
                assert!(result.error.is_none());
            } else {
                assert!(result
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("cancelled")));
            }
        }
    }

    #[tokio::test]
    async fn pipe_capture_finishes_before_remote_delivery_acknowledgement() {
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let transport = Arc::new(HangingLogTransport {
            commit_release: Some(release.clone()),
            ..Default::default()
        });
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let writer = BoundedLogFileWriter::from_segmented_writer(
            attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 4, config)
                .unwrap(),
            1024,
            true,
        );
        let captured = timeout(
            Duration::from_secs(5),
            capture_pipe(
                BufReader::new(&b"tail"[..]),
                BoundedLogWriter::new_stdout(1024),
                Some(writer),
                CancellationToken::new(),
                CancellationToken::new(),
                RuntimeLogStream::Stdout,
                false,
            ),
        )
        .await
        .expect("pipe EOF must not wait for remote acknowledgement");
        assert!(!captured.logs_incomplete);
        assert!(captured.file.is_some());
        assert_eq!(transport.sealed.load(Ordering::SeqCst), 0);
        let delivery = captured.finish_delivery(CancellationToken::new(), RuntimeLogStream::Stdout);
        tokio::pin!(delivery);
        tokio::select! {
            _ = transport.started.notified() => {},
            _ = &mut delivery => panic!("delivery completed before upload acknowledgement"),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("upload did not reach its gate"),
        }
        assert_eq!(transport.active.load(Ordering::SeqCst), 1);
        release.add_permits(1);
        let settled = timeout(Duration::from_secs(5), delivery).await.unwrap();
        assert_eq!(settled.writer.into_result().content, "tail");
        assert!(settled.seal_error.is_none());
        assert!(!settled.logs_incomplete);
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
        assert_eq!(transport.sealed.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn early_pipe_eof_does_not_begin_delivery_before_child_exit() {
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("pipe-closed");
        let child_release = directory.path().join("child-release");
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let transport = Arc::new(HangingLogTransport {
            commit_release: Some(release.clone()),
            ..Default::default()
        });
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let writer = BoundedLogFileWriter::from_segmented_writer(
            attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 4, config)
                .unwrap(),
            1024,
            true,
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf tail; exec 1>&- 2>&-; : >\"$1\"; while [ ! -e \"$2\" ]; do sleep 0.01; done")
            .arg("early-eof").arg(&ready).arg(&child_release);
        let task = tokio::spawn(async move {
            execute_streaming_cancellable(
                cmd,
                &HashMap::new(),
                None,
                Some(10),
                1024,
                1024,
                OutputFormat::Text,
                ResolvedOutputPolicy::default(),
                None,
                None,
                None,
                None,
                Some(writer),
                None,
            )
            .await
        });
        let closed = timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let premature = if closed.is_ok() {
            tokio::select! {
                _ = transport.started.notified() => true,
                _ = tokio::time::sleep(Duration::from_millis(200)) => false,
            }
        } else {
            false
        };
        // Release and join both child and delivery even when the assertion fails.
        std::fs::write(&child_release, b"release").unwrap();
        release.add_permits(1);
        let result = timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        closed.expect("child must reach its explicit closed-pipe barrier");
        assert!(!premature, "EOF must not start custody before child wait");
        assert_eq!(result.exit_code, 0);
        assert!(!result.logs_incomplete);
        assert_eq!(transport.sealed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn default_finalization_budget_allows_slow_final_upload_and_seal() {
        let transport = Arc::new(HangingLogTransport {
            commit_delay: Some(Duration::from_millis(1_200)),
            seal_delay: Some(Duration::from_millis(1_200)),
            ..Default::default()
        });
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let segmented =
            attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 4, config)
                .unwrap();
        let writer = BoundedLogFileWriter::from_segmented_writer(segmented, 1024, true);
        let mut cmd = Command::new("/bin/sh");
        // A fast successful child may close stdin before parameters arrive.
        // Slow logging must not make that BrokenPipe look like a slow failure.
        cmd.arg("-c").arg("exec 0<&-; printf 'tail'");
        let parameters = "x".repeat(1024 * 1024);
        let lifecycle_started = Instant::now();
        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            Some(&parameters),
            Some(10),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            None,
            None,
            None,
            Some(writer),
            None,
        )
        .await
        .unwrap();
        assert!(
            lifecycle_started
                .elapsed()
                .saturating_sub(Duration::from_millis(result.duration_ms))
                >= Duration::from_secs(2),
            "process duration must exclude the delayed upload and seal"
        );
        assert_eq!(result.exit_code, 0);
        assert!(result.error.is_none());
        assert!(!result.logs_incomplete);
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
        assert_eq!(transport.sealed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn seal_failure_preserves_process_success_and_the_other_stream_capture() {
        let transport = Arc::new(HangingLogTransport {
            commit_delay: Some(Duration::ZERO),
            seal_denied: true,
            ..Default::default()
        });
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let writer = BoundedLogFileWriter::from_segmented_writer(
            attune_common::log_stream::SegmentedLogWriter::new(transport, 5, config).unwrap(),
            1024,
            true,
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf 'tail'");
        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            None,
            Some(10),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            None,
            None,
            None,
            Some(writer),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.error.is_none());
        assert!(result.logs_incomplete);
        assert_eq!(result.log_capture_incomplete, Some((true, false)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_during_stderr_delivery_never_reports_drained_stdout_empty() {
        let transport = Arc::new(HangingLogTransport::default());
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let stderr = BoundedLogFileWriter::from_segmented_writer(
            attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 5, config)
                .unwrap(),
            1024,
            false,
        );
        let stdout = BoundedLogFileWriter::lazy(
            || async { panic!("short stdout must remain unallocated") },
            1024,
            true,
            config.finalization_timeout_ms,
            None,
        )
        .with_inline_threshold(64);
        let cancel = CancellationToken::new();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'small stdout'; printf 'stderr delivery' >&2"]);
        let parameters = HashMap::new();
        let execute = execute_streaming_cancellable(
            command,
            &parameters,
            None,
            Some(30),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            Some(cancel.clone()),
            None,
            None,
            Some(stdout),
            Some(stderr),
        );
        let cancel_during_delivery = async {
            tokio::time::timeout(Duration::from_secs(5), transport.started.notified())
                .await
                .unwrap();
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(execute, cancel_during_delivery);
        let result = result.unwrap();
        assert_eq!(result.stdout, "small stdout");
        assert!(!result.stdout_inline);
        assert_eq!(result.log_capture_incomplete, Some((true, true)));
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn action_deadline_after_process_exit_marks_only_logs_incomplete() {
        let transport = Arc::new(HangingLogTransport::default());
        let config = attune_common::config::ArtifactsConfig::default().log_segment_writer_config();
        let writer = BoundedLogFileWriter::from_segmented_writer(
            attune_common::log_stream::SegmentedLogWriter::new(transport.clone(), 6, config)
                .unwrap(),
            1024,
            true,
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf 'tail'");
        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            None,
            Some(1),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            None,
            None,
            None,
            Some(writer),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code, 0);
        assert!(result.error.is_none());
        assert!(!result.timed_out);
        assert!(result.logs_incomplete);
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn post_exit_log_finalization_deadline_is_bounded() {
        let transport = Arc::new(HangingLogTransport::default());
        let segmented = attune_common::log_stream::SegmentedLogWriter::new(
            transport.clone(),
            3,
            attune_common::log_stream::SegmentedLogConfig {
                initial_segment_bytes: 1,
                max_segment_bytes: 1,
                flush_interval_ms: 60_000,
                retry_max_attempts: 3,
                retry_attempt_timeout_ms: 60_000,
                retry_initial_backoff_ms: 1,
                retry_max_backoff_ms: 2,
                finalization_timeout_ms: 25,
            },
        )
        .unwrap();
        let stdout_writer = BoundedLogFileWriter::from_segmented_writer(segmented, 1024, true);
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("printf 'x\\n'");

        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            None,
            Some(60),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            None,
            None,
            None,
            Some(stdout_writer),
            None,
        )
        .await
        .unwrap();

        assert_eq!(result.exit_code, 0);
        assert!(result.error.is_none());
        assert!(result.logs_incomplete);
        assert_eq!(transport.active.load(Ordering::SeqCst), 0);
        assert!(result.duration_ms < 1_000);
    }

    #[tokio::test]
    async fn streaming_execution_does_not_spawn_after_cancellation_or_deadline() {
        for (cancelled, timeout) in [(true, 5), (false, 0)] {
            let token = CancellationToken::new();
            if cancelled {
                token.cancel();
            }
            let command = Command::new("/no-such-attune-test-command");
            let result = execute_streaming_cancellable(
                command,
                &HashMap::new(),
                None,
                Some(timeout),
                1024,
                1024,
                OutputFormat::Text,
                ResolvedOutputPolicy::default(),
                None,
                Some(token),
                None,
                None,
                None,
                None,
            )
            .await
            .expect("a spawn would have failed with a missing executable error");
            assert_eq!(result.timed_out, !cancelled);
            assert!(result.error.is_some());
        }
    }

    #[tokio::test]
    async fn stdin_delivery_and_child_wait_share_one_execution_deadline() {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("sleep 30; read -r input");
        let parameters = "x".repeat(2 * 1024 * 1024);

        let result = execute_streaming_cancellable(
            cmd,
            &HashMap::new(),
            Some(&parameters),
            Some(1),
            1024,
            1024,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

        assert!(result.timed_out);
        assert!(result.duration_ms < 5_000);
    }

    #[tokio::test]
    async fn test_execute_streaming_timeout_terminates_process() {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("sleep 30");

        let result = execute_streaming(
            cmd,
            &HashMap::new(),
            None,
            Some(1),
            1024 * 1024,
            1024 * 1024,
            OutputFormat::Text,
        )
        .await
        .unwrap();

        assert_eq!(result.exit_code, -1);
        assert!(result
            .error
            .as_deref()
            .is_some_and(|e| e.contains("timed out after 1 seconds")));
        assert!(
            result.duration_ms < 7_000,
            "expected timeout termination, got {}ms",
            result.duration_ms
        );
    }
}

#[cfg(all(test, unix))]
mod output_policy_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn structured_execution_retains_bounded_raw_stdout_for_protected_original_storage() {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("printf '%s\\n' '{\"status\":\"ok\",\"token\":\"private-original\"}'");
        let result = execute_streaming_cancellable(
            command,
            &HashMap::new(),
            None,
            Some(5),
            4096,
            4096,
            OutputFormat::Json,
            ResolvedOutputPolicy {
                stdout: StdoutPolicy::Secret,
                stderr: OutputVisibility::Public,
                error: OutputVisibility::Public,
            },
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code, 0);
        assert_eq!(result.result.as_ref().unwrap()["status"], "ok");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.stdout).unwrap(),
            result.result.unwrap()
        );
        assert!(result.stdout.contains("private-original"));
    }

    #[tokio::test]
    async fn secret_parameters_do_not_override_a_public_output_policy() {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("printf 'public summary\\n'; printf 'public diagnostic\\n' >&2");
        let secrets = HashMap::from([("credential".into(), json!("private-input"))]);
        let result = execute_streaming_cancellable(
            command,
            &secrets,
            None,
            Some(5),
            4096,
            4096,
            OutputFormat::Text,
            ResolvedOutputPolicy::default(),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.stdout, "public summary\n");
        assert_eq!(result.stderr, "public diagnostic\n");
        assert_eq!(result.exit_code, 0);
    }

    #[tokio::test]
    async fn invalid_public_policy_is_rejected_before_child_can_publish_output() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("spawned");
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("touch \"$SPAWN_MARKER\"; printf 'should never run\\n'")
            .env("SPAWN_MARKER", &marker);
        let contract = attune_common::value_schema::compile_inline(
            "test.action",
            attune_common::value_schema::SchemaContext::FlatDocument,
            &json!({"token":{"type":"string","secret":true}}),
        )
        .unwrap();
        let result = execute_streaming_cancellable(
            command,
            &HashMap::new(),
            None,
            Some(5),
            4096,
            4096,
            OutputFormat::Json,
            ResolvedOutputPolicy::default(),
            Some(&contract),
            None,
            None,
            None,
            None,
            None,
        )
        .await;
        assert!(matches!(result, Err(RuntimeError::InvalidAction(_))));
        assert!(!marker.exists());
    }
}
