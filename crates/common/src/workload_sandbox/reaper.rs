use std::io;
use std::mem::MaybeUninit;
use std::os::unix::process::CommandExt;
use std::process::{self, Command};

const FORWARDED_SIGNALS: [libc::c_int; 6] = [
    libc::SIGTERM,
    libc::SIGINT,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

pub(super) fn supervise() -> io::Result<()> {
    let mut args = std::env::args_os();
    let name = args.next();
    let mut service = Command::new(std::env::current_exe()?);
    if let Some(name) = name {
        service.arg0(name);
    }
    service.args(args);

    // Block before spawning so neither a child exit nor an early shutdown
    // signal is lost between spawn and the supervisor's wait loop.
    let (signals, original_mask) = block_signals()?;
    install_signal_handlers()?;
    // SAFETY: The hook only calls an async-signal-safe syscall and returns its
    // error. The exec'ed service must start with the original signal mask.
    unsafe {
        service.pre_exec(move || {
            check_syscall(libc::sigprocmask(
                libc::SIG_SETMASK,
                &original_mask,
                std::ptr::null_mut(),
            ))
        });
    }
    let child_pid = service.spawn()?.id() as libc::pid_t;
    process::exit(wait_for_service(child_pid, &signals)?);
}

fn block_signals() -> io::Result<(libc::sigset_t, libc::sigset_t)> {
    let mut signals = MaybeUninit::uninit();
    let mut original_mask = MaybeUninit::uninit();
    // SAFETY: sigemptyset and sigprocmask initialize their output sets before
    // use. All added signals are valid Linux signal numbers.
    unsafe {
        check_syscall(libc::sigemptyset(signals.as_mut_ptr()))?;
        let mut signals = signals.assume_init();
        for signal in FORWARDED_SIGNALS.into_iter().chain([libc::SIGCHLD]) {
            check_syscall(libc::sigaddset(&mut signals, signal))?;
        }
        check_syscall(libc::sigprocmask(
            libc::SIG_BLOCK,
            &signals,
            original_mask.as_mut_ptr(),
        ))?;
        Ok((signals, original_mask.assume_init()))
    }
}

fn install_signal_handlers() -> io::Result<()> {
    extern "C" fn handler(_: libc::c_int) {}

    // PID namespace init needs a caught disposition for namespace peers to
    // signal it. The mask keeps delivery synchronous through sigwait.
    // SAFETY: Zero initializes sigaction's flags/restorer. sigemptyset
    // initializes its signal mask and handler has the required C signature.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        check_syscall(libc::sigemptyset(&mut action.sa_mask))?;
        action.sa_sigaction = handler as *const () as libc::sighandler_t;
        for signal in FORWARDED_SIGNALS.into_iter().chain([libc::SIGCHLD]) {
            check_syscall(libc::sigaction(signal, &action, std::ptr::null_mut()))?;
        }
        Ok(())
    }
}

fn wait_for_service(child_pid: libc::pid_t, signals: &libc::sigset_t) -> io::Result<i32> {
    loop {
        let mut status = 0;
        // SAFETY: The supervisor owns its direct and adopted children. The
        // service is in a separate process and waits for its own children.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid == child_pid {
            return Ok(if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                128 + libc::WTERMSIG(status)
            });
        }
        if pid == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if pid != 0 {
            continue;
        }

        let mut signal = 0;
        // SAFETY: signals is initialized and blocked on this thread. The
        // service PID stays reserved until this process reaps it.
        unsafe {
            let result = libc::sigwait(signals, &mut signal);
            if result != 0 {
                return Err(io::Error::from_raw_os_error(result));
            }
            if signal != libc::SIGCHLD && libc::kill(child_pid, signal) == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
        }
    }
}

fn check_syscall(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
