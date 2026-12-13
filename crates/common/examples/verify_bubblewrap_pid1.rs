//! Exercise the sandbox supervisor in an isolated Linux PID namespace.

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use anyhow::ensure;
    use attune_common::workload_sandbox::{reap_workload_orphans_as_pid1, WorkloadSandbox};
    use std::process::{self, Command};
    use std::time::{Duration, Instant};

    if std::env::args().nth(1).as_deref() != Some("--in-namespace") {
        let status = Command::new("timeout")
            .args([
                "--kill-after=2s",
                "20s",
                "unshare",
                "--user",
                "--map-root-user",
                "--pid",
                "--fork",
                "--mount-proc",
                "--kill-child",
            ])
            .arg(std::env::current_exe()?)
            .arg("--in-namespace")
            .env("ATTUNE_WORKLOAD_SANDBOX", "bubblewrap")
            .status()?;
        ensure!(status.code() == Some(42), "PID 1 probe returned {status}");
        println!("64 sandboxes preserved their exit status and left no adopted children");
        println!("PID 1 forwarded SIGTERM and propagated the service's exit status");
        return Ok(());
    }

    attune_common::parent_process_protection::protect_service_parent()?;
    reap_workload_orphans_as_pid1()?;
    let pid = process::id();
    // SAFETY: getppid has no pointer arguments or caller requirements.
    ensure!(
        pid != 1 && unsafe { libc::getppid() } == 1,
        "the probe must run as a child of the PID 1 supervisor"
    );
    ensure!(
        std::fs::read_link("/proc/1/exe")? == std::env::current_exe()?,
        "PID 1 must be the probe's supervisor"
    );

    for (script, expected) in [("exit 0", 0), ("exit 23", 23)]
        .into_iter()
        .cycle()
        .take(64)
    {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).env_clear();
        let status = WorkloadSandbox::Bubblewrap.wrap(command, &[])?.status()?;
        ensure!(
            status.code() == Some(expected),
            "sandbox returned {status}, expected {expected}"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let children = std::fs::read_to_string("/proc/1/task/1/children")?;
        if children.trim().parse::<u32>() == Ok(pid) {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "PID 1 still has children besides the service: {children}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    extern "C" fn on_term(_: libc::c_int) {
        // SAFETY: _exit is async-signal-safe.
        unsafe { libc::_exit(42) }
    }

    // SAFETY: on_term has the required signal handler signature. PID 1 is
    // the supervisor of this isolated PID namespace, as checked above.
    unsafe {
        ensure!(
            libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t)
                != libc::SIG_ERR,
            "could not register the probe's SIGTERM handler"
        );
        ensure!(libc::kill(1, libc::SIGTERM) == 0, "could not signal PID 1");
        loop {
            libc::pause();
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("the PID 1 probe requires Linux")
}
