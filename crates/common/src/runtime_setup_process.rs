//! Process-tree ownership and bounded output drain for runtime setup commands.

use std::io;
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const SHUTDOWN_BUDGET: Duration = Duration::from_secs(1);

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

pub struct SetupProcessTree {
    #[cfg(unix)]
    group: Option<libc::pid_t>,
    #[cfg(windows)]
    job: crate::runtime_windows_process::WindowsProcessTree,
    child: Child,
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
            job,
            child,
        })
    }

    fn terminate(&mut self) {
        #[cfg(unix)]
        if let Some(group) = self.group.take() {
            // Only signal while the unreaped child still owns this group ID.
            if unix_leader_exited(group).is_ok() {
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
        }
        #[cfg(windows)]
        self.job.terminate();
    }

    fn resume(&self) -> io::Result<()> {
        #[cfg(windows)]
        crate::runtime_windows_process::resume_suspended_setup_thread(
            self.child
                .id()
                .ok_or_else(|| io::Error::other("No suspended setup process ID"))?,
        )?;
        Ok(())
    }

    async fn wait_for_leader(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            let group = self
                .group
                .ok_or_else(|| io::Error::other("No setup process group"))?;
            while !unix_leader_exited(group)? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        }
        #[cfg(not(unix))]
        self.child.wait().await.map(|_| ())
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

    async fn confirm_tree_stopped(&self, #[cfg(unix)] group: Option<libc::pid_t>) -> bool {
        #[cfg(unix)]
        {
            timeout(
                SHUTDOWN_BUDGET,
                wait_until_stopped(|| unix_group_is_gone(group)),
            )
            .await
            .is_ok_and(|result| result.is_ok())
        }
        #[cfg(windows)]
        return self.job.stop_setup().await.is_ok();
        #[cfg(not(any(unix, windows)))]
        false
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
    ) -> (io::Result<ExitStatus>, bool) {
        #[cfg(unix)]
        let group = self.group;
        let observed = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                #[cfg(unix)]
                if let Some(group) = group.filter(|group| unix_leader_exited(*group).is_ok()) {
                    unsafe { libc::kill(-group, libc::SIGTERM) };
                    let _ = timeout(Duration::from_secs(10), self.wait_for_leader()).await;
                }
                Ok(())
            }
            result = async {
                self.resume()?;
                self.wait_for_leader().await
            } => result,
        };
        self.terminate();
        let status = self.reap_leader().await;
        let stopped = self
            .confirm_tree_stopped(
                #[cfg(unix)]
                group,
            )
            .await;
        let confirmed = status.is_ok() && stopped;
        (observed.and(status), confirmed)
    }

    pub async fn collect(
        mut self,
        cancellation: &CancellationToken,
    ) -> (io::Result<Output>, SetupProcessExit) {
        #[cfg(unix)]
        let group = self.group;
        let cancelled = cancellation.cancelled();
        tokio::pin!(cancelled);

        let mut stdout = self.child.stdout.take().expect("setup stdout is piped");
        let mut stderr = self.child.stderr.take().expect("setup stderr is piped");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut capture = Box::pin(async {
            tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))
        });
        let mut capture_finished = false;
        let mut drained = false;
        let leader = async {
            self.resume()?;
            tokio::select! {
                status = self.wait_for_leader() => status,
                result = &mut capture => {
                    capture_finished = true;
                    result?;
                    drained = true;
                    self.wait_for_leader().await
                }
            }
        };
        let leader = tokio::select! {
            biased;
            _ = &mut cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "Runtime setup cancelled")),
            status = leader => status,
        };

        // Observe the leader independently of EOF. Give remaining work a short
        // chance to finish normally, including descendants that retain a pipe.
        let completion = if leader.is_ok() {
            tokio::select! {
                biased;
                _ = &mut cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "Runtime setup cancelled")),
                result = timeout(SHUTDOWN_BUDGET, async {
                    if !capture_finished {
                        let output = capture.as_mut().await;
                        capture_finished = true;
                        output?;
                        drained = true;
                    }
                    #[cfg(unix)]
                    wait_until_stopped(|| unix_group_has_no_peers(group)).await?;
                    #[cfg(windows)]
                    wait_until_stopped(|| self.job.is_stopped()).await?;
                    Ok(())
                }) => result.unwrap_or_else(|_| Err(io::Error::new(
                    io::ErrorKind::TimedOut, "Runtime setup did not finish before process-tree teardown",
                ))),
            }
        } else {
            Err(io::Error::other("Setup leader did not complete"))
        };

        if completion.is_err() {
            self.terminate();
        }
        let status = self.reap_leader().await;
        let stopped = self
            .confirm_tree_stopped(
                #[cfg(unix)]
                group,
            )
            .await;

        if !capture_finished {
            drained = timeout(SHUTDOWN_BUDGET, capture.as_mut())
                .await
                .is_ok_and(|result| result.is_ok());
        }
        let shutdown_confirmed = status.is_ok() && stopped && drained;
        let exit = if !shutdown_confirmed {
            SetupProcessExit::Unconfirmed
        } else if completion.is_err() {
            SetupProcessExit::Forced
        } else if status.as_ref().is_ok_and(|status| status.code().is_none()) {
            SetupProcessExit::Signaled
        } else {
            SetupProcessExit::Natural
        };
        drop(capture);
        // Preserve a known installer exit code even if forced teardown had to
        // finish the job, but never turn a forced stop into a successful setup.
        let result = leader.and(status).and_then(|status| {
            if status.success() {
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

impl Drop for SetupProcessTree {
    fn drop(&mut self) {
        #[cfg(unix)]
        self.terminate();
        // The Windows job closes on drop and terminates any remaining members.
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
fn unix_group_is_gone(group: Option<libc::pid_t>) -> io::Result<bool> {
    let group = group.ok_or_else(|| io::Error::other("No setup process group"))?;
    // After reaping, only observe the numerical group. Its identity can change
    // and an ambiguous result must keep the environment unavailable.
    if unsafe { libc::kill(-group, 0) } == 0 {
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
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        if pid != group && unsafe { libc::getpgid(pid) } == group {
            return Ok(false);
        }
    }
    Ok(true)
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
