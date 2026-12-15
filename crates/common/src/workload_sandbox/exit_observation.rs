//! Observe the exit of Bubblewrap's PID namespace init through its kernel handle.
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

#[cfg(target_os = "linux")]
pub struct WorkloadExit {
    info: tokio::net::unix::pipe::Receiver,
    // Closing this pipe releases Bubblewrap's one-byte startup read.
    _release: tokio::net::unix::pipe::Sender,
}

#[cfg(not(target_os = "linux"))]
pub enum WorkloadExit {}

impl WorkloadExit {
    #[cfg(target_os = "linux")]
    pub(super) fn prepare(
        command: &mut std::process::Command,
    ) -> std::io::Result<(Self, [OwnedFd; 2])> {
        use tokio::net::unix::pipe::pipe;
        let (info_writer, info) = pipe()?;
        let (release, gate) = pipe()?;
        let info_writer = info_writer.into_blocking_fd()?;
        let gate = gate.into_blocking_fd()?;
        command
            .arg("--info-fd")
            .arg(info_writer.as_raw_fd().to_string())
            .arg("--block-fd")
            .arg(gate.as_raw_fd().to_string());
        Ok((
            Self {
                info,
                _release: release,
            },
            [info_writer, gate],
        ))
    }

    #[cfg(target_os = "linux")]
    pub async fn observe(mut self, launcher: u32) -> Option<tokio::io::unix::AsyncFd<OwnedFd>> {
        use tokio::io::AsyncReadExt;
        #[derive(serde::Deserialize)]
        struct Info {
            #[serde(rename = "child-pid")]
            pid: libc::pid_t,
        }
        let mut info = Vec::new();
        let mut input = (&mut self.info).take(4096);
        let pid = loop {
            if input.read_buf(&mut info).await.ok()? == 0 {
                return None;
            }
            match serde_json::from_slice::<Info>(&info) {
                Ok(info) if info.pid > 1 => break info.pid,
                Err(error) if error.is_eof() => continue,
                _ => return None,
            }
        };
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, libc::O_NONBLOCK) };
        if fd < 0 {
            return None;
        }
        // SAFETY: successful pidfd_open returns a newly owned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as _) };
        // The launcher is still unreaped and the workload is behind the gate.
        // Check the reported PID before allowing code to run.
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"))?;
        let namespace_pids = status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"))?;
        if parent.trim().parse::<u32>().ok()? != launcher
            || namespace_pids.split_whitespace().last() != Some("1")
        {
            return None;
        }
        // SAFETY: OwnedFd keeps the same descriptor alive during registration.
        unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
        }
        .ok()
    }
}
