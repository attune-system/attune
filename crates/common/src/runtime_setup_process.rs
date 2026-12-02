//! Process-tree ownership and bounded output drain for runtime setup commands.

use std::io;
use std::process::{Output, Stdio};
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
    group: Option<u32>,
    #[cfg(windows)]
    job: crate::runtime_windows_process::WindowsProcessTree,
}

impl SetupProcessTree {
    pub fn spawn(mut command: Command) -> io::Result<(Child, Self)> {
        command
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        command.process_group(0);
        #[cfg(not(windows))]
        let child = command.spawn()?;
        #[cfg(windows)]
        let (child, job) =
            crate::runtime_windows_process::WindowsProcessTree::spawn_suspended_setup(
                &mut command,
            )?;

        let tree = Self {
            #[cfg(unix)]
            group: Some(
                child
                    .id()
                    .ok_or_else(|| io::Error::other("No setup process group"))?,
            ),
            #[cfg(windows)]
            job,
        };
        Ok((child, tree))
    }

    #[cfg(unix)]
    fn group(&self) -> Option<u32> {
        self.group
            .filter(|group| *group > 1 && *group <= i32::MAX as u32)
    }

    fn terminate(&self) {
        #[cfg(unix)]
        if let Some(group) = self.group() {
            unsafe { libc::kill(-(group as i32), libc::SIGKILL) };
        }
        #[cfg(windows)]
        self.job.terminate();
    }

    fn is_stopped(&self) -> io::Result<bool> {
        #[cfg(unix)]
        {
            let Some(group) = self.group() else {
                return Err(io::Error::other(
                    "Setup process group ownership is unconfirmed",
                ));
            };
            if unsafe { libc::kill(-(group as i32), 0) } == 0 {
                return Ok(false);
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(true),
                Some(libc::EPERM) => Ok(false),
                _ => Err(error),
            }
        }
        #[cfg(windows)]
        return self.job.is_stopped();
        #[cfg(not(any(unix, windows)))]
        Err(io::Error::other(
            "Setup process tree supervision is unavailable",
        ))
    }

    async fn stop(&mut self) -> bool {
        #[cfg(unix)]
        {
            let stopped = crate::runtime_lifecycle::stop_owned_process_group(self.group())
                .await
                .is_ok();
            if stopped {
                // The pipes may still be open after the owned group stops.
                // Retire its number before any further await or drop.
                self.group = None;
            }
            stopped
        }
        #[cfg(windows)]
        return self.job.stop_setup().await.is_ok();
        #[cfg(not(any(unix, windows)))]
        false
    }

    pub async fn collect(
        &mut self,
        child: &mut Child,
        cancellation: &CancellationToken,
    ) -> (io::Result<Output>, SetupProcessExit) {
        let cancelled = cancellation.cancelled();
        tokio::pin!(cancelled);

        let mut stdout = child.stdout.take().expect("setup stdout is piped");
        let mut stderr = child.stderr.take().expect("setup stderr is piped");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut capture = Box::pin(async {
            tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))
        });
        let mut capture_finished = false;
        let mut drained = false;
        let leader = async {
            #[cfg(windows)]
            crate::runtime_windows_process::resume_suspended_setup_thread(
                child
                    .id()
                    .ok_or_else(|| io::Error::other("No suspended setup process ID"))?,
            )?;
            tokio::select! {
                status = child.wait() => status,
                result = &mut capture => {
                    capture_finished = true;
                    result?;
                    drained = true;
                    child.wait().await
                }
            }
        };
        let status = tokio::select! {
            biased;
            _ = &mut cancelled => Err(io::Error::new(io::ErrorKind::Interrupted, "Runtime setup cancelled")),
            status = leader => status,
        };

        // Observe the leader independently of EOF. Give remaining work a short
        // chance to finish normally, including descendants that retain a pipe.
        let completion = if status.is_ok() {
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
                    while !self.is_stopped()? {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok(())
                }) => result.unwrap_or_else(|_| Err(io::Error::new(
                    io::ErrorKind::TimedOut, "Runtime setup did not finish before process-tree teardown",
                ))),
            }
        } else {
            Err(io::Error::other("Setup leader did not complete"))
        };

        let exit = if completion.is_ok() {
            if status.as_ref().is_ok_and(|status| status.code().is_none()) {
                SetupProcessExit::Signaled
            } else {
                SetupProcessExit::Natural
            }
        } else {
            if status.is_err() {
                self.terminate();
                let _ = child.start_kill();
            }
            let reaped = status.is_ok()
                || timeout(SHUTDOWN_BUDGET, child.wait())
                    .await
                    .is_ok_and(|result| result.is_ok());
            let stopped = self.stop().await;
            if !capture_finished {
                drained = timeout(SHUTDOWN_BUDGET, capture.as_mut())
                    .await
                    .is_ok_and(|result| result.is_ok());
            }
            if stopped && reaped && drained {
                SetupProcessExit::Forced
            } else {
                SetupProcessExit::Unconfirmed
            }
        };
        #[cfg(unix)]
        if exit.shutdown_confirmed() {
            self.group = None;
        }
        drop(capture);
        // Preserve a known installer exit code even if forced teardown had to
        // finish the job, but never turn a forced stop into a successful setup.
        let result = status.and_then(|status| {
            if status.success() {
                completion?;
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
