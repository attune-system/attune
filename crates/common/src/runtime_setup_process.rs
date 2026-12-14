//! Process-tree ownership and bounded output drain for runtime setup commands.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::process::{ExitStatus, Output, Stdio};
#[cfg(windows)]
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep_until, timeout, timeout_at, Instant};
use tokio_util::sync::CancellationToken;

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(1);

/// Capture a short-lived probe while retaining teardown ownership on timeout
/// or cancellation. The probe's deadline excludes the bounded cleanup.
pub(crate) async fn probe_output(command: Command, budget: Duration) -> io::Result<Output> {
    let deadline = Instant::now() + budget;
    let tree = SetupProcessTree::spawn(command)?;
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let owner =
        tokio::spawn(async move { tree.collect_output(&cancellation, Some(deadline)).await });
    let (output, exit) = owner.await.map_err(io::Error::other)?;
    if !exit.shutdown_confirmed() {
        return Err(io::Error::other(
            "Runtime probe process-tree shutdown could not be confirmed",
        ));
    }
    output
}

fn probe_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Runtime probe timed out")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupProcessExit {
    /// The leader exited, all descendants stopped, and the pipes drained.
    Natural,
    /// The leader was terminated by a signal and the process tree finished.
    Signaled,
    /// Normal completion failed, but teardown confirmed shutdown.
    Forced,
    /// Teardown could not confirm shutdown or drain the pipes.
    Unconfirmed,
}

impl SetupProcessExit {
    pub fn shutdown_confirmed(self) -> bool {
        self != Self::Unconfirmed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionLeaderState {
    Exited,
    Cancelled,
    TimedOut,
}

pub struct SetupProcessTree {
    #[cfg(unix)]
    group: Option<libc::pid_t>,
    #[cfg(windows)]
    job: Arc<crate::runtime_windows_process::WindowsProcessTree>,
    child: Child,
    reaped_and_drained: watch::Sender<bool>,
}

/// Retained observation of an owned setup tree after teardown has started.
/// It cannot signal a process group or job.
pub struct SetupExitObserver {
    #[cfg(unix)]
    group: Option<libc::pid_t>,
    #[cfg(windows)]
    job: Arc<crate::runtime_windows_process::WindowsProcessTree>,
    reaped_and_drained: watch::Receiver<bool>,
}

impl SetupExitObserver {
    pub fn is_stopped(&self) -> bool {
        if !*self.reaped_and_drained.borrow() {
            return false;
        }
        #[cfg(unix)]
        return unix_group_is_stopped(self.group).unwrap_or(false);
        #[cfg(windows)]
        return self.job.is_stopped().unwrap_or(false);
        #[cfg(not(any(unix, windows)))]
        false
    }
}

impl SetupProcessTree {
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self::spawn_streaming(&mut command)
    }

    /// Start a command whose caller configured the standard I/O streams.
    pub fn spawn_streaming(command: &mut Command) -> io::Result<Self> {
        // On Unix this owner controls signaling and reaping.
        command.kill_on_drop(!cfg!(unix));
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(not(windows))]
        let child = command.spawn()?;
        #[cfg(windows)]
        let (child, job) =
            crate::runtime_windows_process::WindowsProcessTree::spawn_suspended_setup(command)?;

        Ok(Self {
            #[cfg(unix)]
            group: Some(
                child
                    .id()
                    .and_then(|pid| libc::pid_t::try_from(pid).ok())
                    .filter(|pid| *pid > 1)
                    .ok_or_else(|| io::Error::other("No setup process group"))?,
            ),
            #[cfg(windows)]
            job: Arc::new(job),
            child,
            reaped_and_drained: watch::channel(false).0,
        })
    }

    pub fn exit_observer(&self) -> SetupExitObserver {
        SetupExitObserver {
            #[cfg(unix)]
            group: self.group,
            #[cfg(windows)]
            job: self.job.clone(),
            reaped_and_drained: self.reaped_and_drained.subscribe(),
        }
    }

    pub fn leader_pid(&self) -> Option<u32> {
        self.child.id()
    }

    #[cfg(unix)]
    fn terminate_group(&mut self) {
        if let Some(group) = self.group.take() {
            // Only signal while the unreaped child still owns this group ID.
            if unix_leader_exited(group).is_ok() {
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
        }
    }

    fn resume(&self, deadline: Option<tokio::time::Instant>) -> io::Result<bool> {
        #[cfg(windows)]
        {
            if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
                return Ok(false);
            }
            crate::runtime_windows_process::resume_suspended_setup_thread(
                self.child
                    .id()
                    .ok_or_else(|| io::Error::other("No suspended setup process ID"))?,
                deadline,
            )
        }
        #[cfg(not(windows))]
        {
            let _ = deadline;
            Ok(true)
        }
    }

    async fn reap_leader(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        {
            // Retire signal authority before handing the child to wait().
            self.group = None;
        }
        timeout(SHUTDOWN_BUDGET, self.child.wait())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Setup leader did not exit"))?
    }

    async fn settle_tree(
        &mut self,
        #[cfg(unix)] group: Option<libc::pid_t>,
        terminate: bool,
    ) -> (io::Result<ExitStatus>, bool) {
        #[cfg(windows)]
        let stopped = if terminate {
            match self.job.stop_setup().await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(%error, "Failed to confirm Windows runtime process shutdown");
                    false
                }
            }
        } else {
            self.job.is_stopped().unwrap_or(false)
        };
        #[cfg(unix)]
        if terminate {
            self.terminate_group();
        }
        let status = self.reap_leader().await;
        #[cfg(unix)]
        let stopped = timeout(
            SHUTDOWN_BUDGET,
            wait_until_stopped(|| unix_group_is_stopped(group)),
        )
        .await
        .is_ok_and(|result| result.is_ok());
        #[cfg(not(any(unix, windows)))]
        let stopped = false;
        (status, stopped)
    }

    pub fn take_stdio(
        &mut self,
    ) -> (
        Option<tokio::process::ChildStdin>,
        tokio::process::ChildStdout,
        tokio::process::ChildStderr,
    ) {
        (
            self.child.stdin.take(),
            self.child.stdout.take().expect("stdout not captured"),
            self.child.stderr.take().expect("stderr not captured"),
        )
    }

    /// Stop the owned tree when the action ends. Keep output capture with the
    /// caller and report shutdown separately from the leader's exit status.
    pub async fn finish_action(
        mut self,
        cancellation: &CancellationToken,
        deadline: Option<tokio::time::Instant>,
        report_leader: impl FnOnce(ActionLeaderState),
    ) -> (io::Result<ExitStatus>, bool) {
        #[cfg(unix)]
        let group = self.group;
        let observed = async {
            if cancellation.is_cancelled() {
                return Ok(ActionLeaderState::Cancelled);
            }
            if !self.resume(deadline)? {
                return Ok(ActionLeaderState::TimedOut);
            }
            observe_action_leader(&mut self, cancellation, deadline).await
        }
        .await;
        let state = observed
            .as_ref()
            .copied()
            .unwrap_or(ActionLeaderState::Exited);
        report_leader(state);
        #[cfg(unix)]
        if state != ActionLeaderState::Exited {
            if let Some(group) = group.filter(|group| unix_leader_exited(*group).is_ok()) {
                unsafe { libc::kill(-group, libc::SIGTERM) };
                let _ = timeout(Duration::from_secs(10), self.wait_for_leader()).await;
            }
        }
        let (status, stopped) = self
            .settle_tree(
                #[cfg(unix)]
                group,
                true,
            )
            .await;
        let confirmed = status.is_ok() && stopped;
        (observed.and(status), confirmed)
    }

    pub async fn collect(
        self,
        cancellation: &CancellationToken,
    ) -> (io::Result<Output>, SetupProcessExit) {
        self.collect_output(cancellation, None).await
    }

    async fn collect_output(
        mut self,
        cancellation: &CancellationToken,
        probe_deadline: Option<Instant>,
    ) -> (io::Result<Output>, SetupProcessExit) {
        #[cfg(unix)]
        let group = self.group;
        let cancelled = cancellation.cancelled();
        tokio::pin!(cancelled);

        let mut stdout = self.child.stdout.take().expect("setup stdout is piped");
        let mut stderr = self.child.stderr.take().expect("setup stderr is piped");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let (report_read_error, mut read_errors) = mpsc::channel(2);
        let mut stdout_drained = None;
        let mut stderr_drained = None;
        let mut capture = Box::pin(async {
            tokio::join!(
                async {
                    stdout_drained = Some(
                        capture_setup_pipe(stdout.read_to_end(&mut out), &report_read_error).await,
                    );
                },
                async {
                    stderr_drained = Some(
                        capture_setup_pipe(stderr.read_to_end(&mut err), &report_read_error).await,
                    );
                },
            );
        });
        let mut capture_finished = false;
        let leader = async {
            if !self.resume(probe_deadline)? {
                return Err(probe_timeout());
            }
            tokio::select! {
                status = self.wait_for_leader() => status,
                result = wait_for_setup_capture(capture.as_mut(), &mut read_errors, &mut capture_finished) => {
                    result?;
                    self.wait_for_leader().await
                }
            }
        };
        let leader = tokio::select! {
            biased;
            _ = &mut cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "Runtime setup cancelled")),
            status = leader => status,
            _ = async {
                match probe_deadline {
                    Some(deadline) => sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => Err(probe_timeout()),
        };

        // Probe descendants can produce output until the original deadline.
        // Setup commands keep their short grace period for pipes and peers.
        let completion = if leader.is_ok() {
            let deadline = probe_deadline.unwrap_or_else(|| Instant::now() + SHUTDOWN_BUDGET);
            tokio::select! {
                biased;
                _ = &mut cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "Runtime setup cancelled")),
                result = timeout_at(deadline, async {
                    if !capture_finished {
                        wait_for_setup_capture(capture.as_mut(), &mut read_errors, &mut capture_finished).await?;
                    }
                    if probe_deadline.is_none() {
                        #[cfg(unix)]
                        wait_until_stopped(|| unix_group_has_no_peers(group)).await?;
                        #[cfg(windows)]
                        wait_until_stopped(|| self.job.is_stopped()).await?;
                    }
                    Ok(())
                }) => result.unwrap_or_else(|_| Err(if probe_deadline.is_some() {
                    probe_timeout()
                } else {
                    io::Error::new(io::ErrorKind::TimedOut, "Runtime setup did not finish before process-tree teardown")
                })),
            }
        } else {
            Err(io::Error::other("Setup leader did not complete"))
        };

        let (status, stopped) = self
            .settle_tree(
                #[cfg(unix)]
                group,
                probe_deadline.is_some() || completion.is_err(),
            )
            .await;

        if !capture_finished {
            let _ = timeout(SHUTDOWN_BUDGET, capture.as_mut()).await;
        }
        drop(capture);
        // A capture error fails setup. A pipe still awaiting completion can
        // also indicate a live process outside the group or job.
        let leader_reaped = status.is_ok();
        let reaped_and_drained =
            leader_reaped && stdout_drained == Some(true) && stderr_drained == Some(true);
        self.reaped_and_drained.send_replace(reaped_and_drained);
        let retry_job_stop = cfg!(windows) && !stopped;
        if (!reaped_and_drained || retry_job_stop) && self.reaped_and_drained.receiver_count() != 0
        {
            // The observer keeps its quarantine while the owned leader and
            // pipes settle. The foreground retains bytes already captured.
            // The deferred drain discards further output and has no signal
            // authority over the retired Unix group ID.
            tokio::spawn(async move {
                #[cfg(windows)]
                let settle_job = async {
                    if retry_job_stop {
                        while self.job.stop_setup().await.is_err() {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                };
                #[cfg(not(windows))]
                let settle_job = std::future::ready(());
                let settle = async {
                    let (reaped, stdout, stderr, ()) = tokio::join!(
                        async { leader_reaped || self.child.wait().await.is_ok() },
                        confirm_setup_pipe_eof(&mut stdout, stdout_drained),
                        confirm_setup_pipe_eof(&mut stderr, stderr_drained),
                        settle_job,
                    );
                    reaped && stdout && stderr
                };
                tokio::select! {
                    () = self.reaped_and_drained.closed() => {},
                    confirmed = settle => {
                        self.reaped_and_drained.send_replace(confirmed);
                    }
                }
            });
        }
        let shutdown_confirmed = reaped_and_drained && stopped;
        let exit = if !shutdown_confirmed {
            SetupProcessExit::Unconfirmed
        } else if completion.is_err() {
            SetupProcessExit::Forced
        } else if status.as_ref().is_ok_and(|status| status.code().is_none()) {
            SetupProcessExit::Signaled
        } else {
            SetupProcessExit::Natural
        };
        // Preserve a known installer exit code even if forced teardown had to
        // finish the job, but never turn a forced stop into a successful setup.
        let result = leader.and(status).and_then(|status| {
            if probe_deadline.is_some() || status.success() {
                completion?;
                if !shutdown_confirmed {
                    return Err(io::Error::other(
                        "Setup process-tree shutdown could not be confirmed",
                    ));
                }
            }
            Ok(Output {
                status,
                stdout: out,
                stderr: err,
            })
        });
        (result, exit)
    }
}

trait LeaderExit {
    fn wait_for_leader(&mut self) -> impl Future<Output = io::Result<()>> + Send;
    fn leader_has_exited(&mut self) -> io::Result<bool>;
}

impl LeaderExit for SetupProcessTree {
    async fn wait_for_leader(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            wait_for_unix_child_exit(&self.child).await
        }
        #[cfg(not(unix))]
        self.child.wait().await.map(|_| ())
    }

    fn leader_has_exited(&mut self) -> io::Result<bool> {
        #[cfg(unix)]
        return unix_leader_exited(
            self.group
                .ok_or_else(|| io::Error::other("No setup process group"))?,
        );
        #[cfg(not(unix))]
        return self.child.try_wait().map(|status| status.is_some());
    }
}

/// Observe exit without reaping the owned leader or releasing its process group ID.
#[cfg(unix)]
pub fn unix_child_has_exited(child: &Child) -> io::Result<bool> {
    match child.id() {
        Some(pid) => unix_leader_exited(
            libc::pid_t::try_from(pid)
                .ok()
                .filter(|pid| *pid > 1)
                .ok_or_else(|| io::Error::other("No owned child PID"))?,
        ),
        None => Ok(true),
    }
}

#[cfg(unix)]
pub async fn wait_for_unix_child_exit(child: &Child) -> io::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};

    // Subscribe before inspecting the child. Signals can coalesce.
    let mut child_exit = signal(SignalKind::child())?;
    while !unix_child_has_exited(child)? {
        child_exit
            .recv()
            .await
            .ok_or_else(|| io::Error::other("Child process exit notifications stopped"))?;
    }
    Ok(())
}

async fn observe_action_leader(
    leader: &mut impl LeaderExit,
    cancellation: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> io::Result<ActionLeaderState> {
    tokio::select! {
        biased;
        result = leader.wait_for_leader() => result.map(|()| ActionLeaderState::Exited),
        _ = cancellation.cancelled() => Ok(ActionLeaderState::Cancelled),
        _ = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        } => {
            // Prefer an observable exit at the deadline boundary,
            // even if its notification has yet to reach our task.
            if leader.leader_has_exited()? {
                Ok(ActionLeaderState::Exited)
            } else {
                Ok(ActionLeaderState::TimedOut)
            }
        },
    }
}

async fn capture_setup_pipe(
    read: impl Future<Output = io::Result<usize>>,
    errors: &mpsc::Sender<io::Error>,
) -> bool {
    match read.await {
        Ok(_) => true,
        Err(error) => {
            let _ = errors.try_send(error);
            false
        }
    }
}

async fn confirm_setup_pipe_eof(
    pipe: &mut (impl tokio::io::AsyncRead + Unpin),
    drained: Option<bool>,
) -> bool {
    // A failed capture preserved the original setup error. Retry the read
    // for teardown alone and hold the fence if EOF remains unconfirmed.
    drained == Some(true) || tokio::io::copy(pipe, &mut tokio::io::sink()).await.is_ok()
}

async fn wait_for_setup_capture(
    capture: Pin<&mut impl Future<Output = ()>>,
    errors: &mut mpsc::Receiver<io::Error>,
    finished: &mut bool,
) -> io::Result<()> {
    tokio::select! {
        Some(error) = errors.recv() => Err(error),
        () = capture => {
            *finished = true;
            match errors.try_recv() {
                Ok(error) => Err(error),
                Err(_) => Ok(()),
            }
        }
    }
}

impl Drop for SetupProcessTree {
    fn drop(&mut self) {
        #[cfg(unix)]
        self.terminate_group();
        // An exit observer may still hold the Windows job after this owner
        // drops. Request termination even when that handle stays open.
        #[cfg(windows)]
        if !self.job.is_stopped().unwrap_or(false) {
            self.job.terminate();
        }
    }
}

#[cfg(any(unix, windows))]
async fn wait_until_stopped(mut stopped: impl FnMut() -> io::Result<bool>) -> io::Result<()> {
    while !stopped()? {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

#[cfg(unix)]
fn unix_leader_exited(pid: libc::pid_t) -> io::Result<bool> {
    // WNOWAIT observes status without making the leader's PID reusable.
    loop {
        let mut status = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                status.as_mut_ptr(),
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(unsafe { status.assume_init().si_pid() } != 0);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn unix_group_is_stopped(group: Option<libc::pid_t>) -> io::Result<bool> {
    let group = group.ok_or_else(|| io::Error::other("No setup process group"))?;
    // After reaping, only observe the numerical group. Its identity can change
    // and an ambiguous result must keep the environment unavailable.
    if unsafe { libc::kill(-group, 0) } == 0 {
        #[cfg(target_os = "linux")]
        {
            let (saw_member, stopped) = linux_group_state(group, None)?;
            // Require an observed member while the kernel still reports the
            // group. A partial view can miss processes under a different UID.
            return Ok(saw_member && stopped);
        }
        #[cfg(not(target_os = "linux"))]
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ESRCH) => Ok(true),
        Some(libc::EPERM) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn unix_group_has_no_peers(group: Option<libc::pid_t>) -> io::Result<bool> {
    let group = group.ok_or_else(|| io::Error::other("No setup process group"))?;
    Ok(linux_group_state(group, Some(group))?.1)
}

#[cfg(target_os = "linux")]
fn linux_group_state(
    group: libc::pid_t,
    excluded: Option<libc::pid_t>,
) -> io::Result<(bool, bool)> {
    let mut saw_member = false;
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        if excluded == Some(pid) || unsafe { libc::getpgid(pid) } != group {
            continue;
        }
        let stat = match std::fs::read(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        let (reported_group, zombie) = linux_process_state(&stat)?;
        if reported_group == group {
            saw_member = true;
            if !zombie {
                return Ok((true, false));
            }
        }
    }
    Ok((saw_member, true))
}

#[cfg(target_os = "linux")]
fn linux_process_state(stat: &[u8]) -> io::Result<(libc::pid_t, bool)> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid Linux process state");
    // The command name can contain spaces, parentheses, and non-UTF-8 bytes.
    let end_of_command = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or_else(invalid)?;
    let mut fields = stat[end_of_command + 1..]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let state = fields
        .next()
        .filter(|field| field.len() == 1)
        .ok_or_else(invalid)?;
    let group = fields
        .nth(1)
        .and_then(|field| std::str::from_utf8(field).ok())
        .and_then(|field| field.parse().ok())
        .ok_or_else(invalid)?;
    // num_threads is field 20. A zombie leader can still have live threads.
    let threads = fields
        .nth(14)
        .and_then(|field| std::str::from_utf8(field).ok())
        .and_then(|field| field.parse::<u32>().ok())
        .ok_or_else(invalid)?;
    Ok((group, state == b"Z" && threads == 1))
}

#[cfg(target_os = "macos")]
fn unix_group_has_no_peers(group: Option<libc::pid_t>) -> io::Result<bool> {
    let group = group.ok_or_else(|| io::Error::other("No setup process group"))?;
    let mut pids = [0 as libc::pid_t; 2];
    let (count, errno) = unsafe {
        *libc::__error() = 0;
        let count = libc::proc_listpgrppids(
            group,
            pids.as_mut_ptr().cast(),
            size_of_val(&pids) as libc::c_int,
        );
        (count, *libc::__error())
    };
    if count < 0 || (count == 0 && errno != 0) {
        return Err(io::Error::from_raw_os_error(errno));
    }
    let count = usize::try_from(count).map_err(io::Error::other)?;
    let pids = pids
        .get(..count)
        .ok_or_else(|| io::Error::other("Invalid process group size"))?;
    Ok(pids.iter().all(|pid| *pid == group))
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn unix_group_has_no_peers(_group: Option<libc::pid_t>) -> io::Result<bool> {
    // Still check for surviving group members after reaping the leader.
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn probe_drains_delayed_output_past_the_setup_grace() {
        let delayed_output = || {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", "(sleep 2; printf 1.2.3) & exit 0"]);
            command
        };
        let setup = SetupProcessTree::spawn(delayed_output()).unwrap();
        let cancellation = CancellationToken::new();
        let (probe, (setup, exit)) = tokio::join!(
            probe_output(delayed_output(), Duration::from_secs(10)),
            setup.collect(&cancellation),
        );

        let probe = probe.unwrap();
        assert!(probe.status.success());
        assert_eq!(probe.stdout, b"1.2.3");
        assert_eq!(setup.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(exit, SetupProcessExit::Forced);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn probe_output_deadline_applies_after_the_leader_exits() {
        let mut command = Command::new("/bin/sh");
        // Neither phase exceeds one second alone. They share one probe budget.
        command.args(["-c", "sleep 0.6; (sleep 0.6; printf late) & exit 17"]);
        let error = probe_output(command, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timed_out_probe_reaps_leader_and_stops_descendant() {
        assert_probe_timeout_stops_tree(
            "sleep 5 >/dev/null 2>&1 & printf '%s %s' \"$$\" \"$!\" > \"$1\"; wait",
        )
        .await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timed_out_probe_stops_pipe_holding_descendant_after_leader_exit() {
        // The descendant inherits the probe's output pipes and stays alive
        // beyond both the probe deadline and the bounded teardown window.
        assert_probe_timeout_stops_tree("sleep 10 & printf '%s %s' \"$$\" \"$!\" > \"$1\"; exit 0")
            .await;
    }

    #[cfg(target_os = "linux")]
    async fn assert_probe_timeout_stops_tree(script: &str) {
        let root = tempfile::tempdir().unwrap();
        let pid_path = root.path().join("pids");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script, "probe-fixture"]).arg(&pid_path);

        let result = probe_output(command, Duration::from_secs(1)).await;
        let pids = std::fs::read_to_string(pid_path).unwrap();
        let (leader, descendant) = pids.split_once(' ').unwrap();
        assert!(
            !std::path::Path::new(&format!("/proc/{leader}")).exists(),
            "probe leader was not reaped before returning"
        );
        match std::fs::read(format!("/proc/{descendant}/stat")) {
            Ok(stat) => assert!(
                linux_process_state(&stat).unwrap().1,
                "probe descendant {descendant} was still running after timeout"
            ),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
        }
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn deadline_rechecks_exit_while_notification_is_pending() {
        struct PendingExitNotification(bool);

        impl LeaderExit for PendingExitNotification {
            async fn wait_for_leader(&mut self) -> io::Result<()> {
                std::future::pending().await
            }

            fn leader_has_exited(&mut self) -> io::Result<bool> {
                Ok(self.0)
            }
        }

        for (exited, expected) in [
            (true, ActionLeaderState::Exited),
            (false, ActionLeaderState::TimedOut),
        ] {
            let state = timeout(
                SHUTDOWN_BUDGET,
                observe_action_leader(
                    &mut PendingExitNotification(exited),
                    &CancellationToken::new(),
                    Some(tokio::time::Instant::now()),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(state, expected);
        }
    }

    #[tokio::test]
    async fn setup_capture_reports_first_error_while_other_pipe_is_open() {
        let (report, mut errors) = mpsc::channel(2);
        let (close_pipe, pipe_open) = tokio::sync::oneshot::channel();
        let mut capture = std::pin::pin!(async {
            tokio::join!(
                capture_setup_pipe(
                    async { Err(io::Error::other("stdout read failed")) },
                    &report
                ),
                capture_setup_pipe(
                    async {
                        pipe_open.await.unwrap();
                        Ok(0)
                    },
                    &report
                ),
            );
        });
        let mut finished = false;
        let error = timeout(
            SHUTDOWN_BUDGET,
            wait_for_setup_capture(capture.as_mut(), &mut errors, &mut finished),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.to_string(), "stdout read failed");
        assert!(!finished);
        close_pipe.send(()).unwrap();
        timeout(SHUTDOWN_BUDGET, capture.as_mut()).await.unwrap();
    }

    #[tokio::test]
    async fn setup_teardown_can_confirm_eof_after_one_capture_error() {
        struct PipeWithReadError {
            recover: bool,
            failed: bool,
        }
        impl tokio::io::AsyncRead for PipeWithReadError {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                if self.failed && self.recover {
                    return std::task::Poll::Ready(Ok(()));
                }
                self.failed = true;
                std::task::Poll::Ready(Err(io::Error::other("fixture pipe read error")))
            }
        }
        for recover in [true, false] {
            let mut pipe = PipeWithReadError {
                recover,
                failed: false,
            };
            let (report, mut errors) = mpsc::channel(1);
            let drained = capture_setup_pipe(pipe.read_to_end(&mut Vec::new()), &report).await;
            assert!(!drained);
            assert_eq!(
                errors.try_recv().unwrap().to_string(),
                "fixture pipe read error"
            );
            assert_eq!(
                confirm_setup_pipe_eof(&mut pipe, Some(drained)).await,
                recover
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn setup_observer_recovers_when_a_delayed_pipe_closes() {
        use std::os::fd::AsRawFd;

        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        let tree = SetupProcessTree::spawn(command).unwrap();
        let observer = tree.exit_observer();
        let fd = tree.child.stdout.as_ref().unwrap().as_raw_fd();
        let held_pipe = std::fs::OpenOptions::new()
            .write(true)
            .open(format!("/proc/self/fd/{fd}"))
            .unwrap();
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let collected = timeout(Duration::from_secs(5), tree.collect(&cancellation)).await;
        let stopped_while_open = observer.is_stopped();
        drop(held_pipe);
        let stopped_after_close = timeout(
            SHUTDOWN_BUDGET,
            wait_until_stopped(|| Ok(observer.is_stopped())),
        )
        .await;

        assert_eq!(collected.unwrap().1, SetupProcessExit::Unconfirmed);
        assert!(!stopped_while_open);
        stopped_after_close.unwrap().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_leader_exit_ready_at_deadline_is_not_timed_out() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut tree = SetupProcessTree::spawn(command).unwrap();
        timeout(SHUTDOWN_BUDGET, tree.wait_for_leader())
            .await
            .unwrap()
            .unwrap();

        let mut leader = None;
        let (status, stopped) = tree
            .finish_action(
                &CancellationToken::new(),
                Some(tokio::time::Instant::now()),
                |state| leader = Some(state),
            )
            .await;
        assert_eq!(leader, Some(ActionLeaderState::Exited));
        assert!(status.unwrap().success());
        assert!(stopped);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn leader_exit_remains_waitable_until_group_signal_authority_is_retired() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut tree = SetupProcessTree::spawn(command).unwrap();
        let group = tree.group.unwrap();

        timeout(SHUTDOWN_BUDGET, tree.wait_for_leader())
            .await
            .unwrap()
            .unwrap();
        assert!(unix_leader_exited(group).unwrap());
        assert_eq!(tree.group, Some(group));
        assert!(tree.reap_leader().await.unwrap().success());
        assert!(tree.group.is_none());
        assert_eq!(
            unix_leader_exited(group).unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
