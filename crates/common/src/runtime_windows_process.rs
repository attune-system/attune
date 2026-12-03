//! Windows job ownership for runtime subprocesses.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::{io, sync::OnceLock, time::Duration};
use tokio::{process::Command, time::timeout};
use tracing::warn;

pub struct WindowsProcessTree {
    job: OwnedHandle,
    stopping_members: OnceLock<io::Result<Vec<OwnedHandle>>>,
}

impl WindowsProcessTree {
    pub fn assign(child: &tokio::process::Child) -> io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("No child process handle"))?;
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let handle = job.as_raw_handle();

        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if unsafe { AssignProcessToJobObject(handle, process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            job,
            stopping_members: OnceLock::new(),
        })
    }

    pub fn spawn_suspended_setup(
        command: &mut Command,
    ) -> io::Result<(tokio::process::Child, Self)> {
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

        let child = command
            .kill_on_drop(true)
            .creation_flags(CREATE_SUSPENDED)
            .spawn()?;
        let job = Self::assign(&child)?;
        Ok((child, job))
    }

    fn request_termination(&self) -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn terminate(&self) {
        // Capture once, before termination can retire job accounting entries.
        let _ = self.stopping_members.get_or_init(|| self.process_handles());
        if let Err(error) = self.request_termination() {
            warn!(%error, "Failed to terminate Windows process tree");
        }
    }

    fn active_processes(&self) -> io::Result<u32> {
        use windows_sys::Win32::System::JobObjects::{
            JobObjectBasicAccountingInformation, QueryInformationJobObject,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        };

        let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        if unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                std::ptr::from_mut(&mut accounting).cast(),
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(accounting.ActiveProcesses)
    }

    pub fn is_stopped(&self) -> io::Result<bool> {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        if self.active_processes()? != 0 {
            return Ok(false);
        }
        if let Some(processes) = self.stopping_members.get() {
            let processes = processes
                .as_ref()
                .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
            for process in processes {
                match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
                    WAIT_OBJECT_0 => {}
                    WAIT_TIMEOUT => return Ok(false),
                    _ => return Err(io::Error::last_os_error()),
                }
            }
        }
        Ok(true)
    }

    fn process_ids(&self) -> io::Result<Vec<u32>> {
        use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA};
        use windows_sys::Win32::System::JobObjects::{
            JobObjectBasicProcessIdList, QueryInformationJobObject, JOBOBJECT_BASIC_PROCESS_ID_LIST,
        };

        // The fixed header is followed by an array of pointer-sized process IDs.
        let header = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
        let word = size_of::<usize>();
        let mut capacity = 8u32;
        loop {
            let bytes = capacity
                .checked_mul(word as u32)
                .and_then(|bytes| bytes.checked_add(header as u32))
                .ok_or_else(|| io::Error::other("Setup job process list is too large"))?;
            let mut buffer = vec![0usize; bytes as usize / word];
            let list = buffer
                .as_mut_ptr()
                .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
            let queried = unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicProcessIdList,
                    list.cast(),
                    bytes,
                    std::ptr::null_mut(),
                )
            };
            if queried == 0 {
                let error = io::Error::last_os_error();
                if !matches!(
                    error.raw_os_error().map(|code| code as u32),
                    Some(ERROR_MORE_DATA | ERROR_INSUFFICIENT_BUFFER)
                ) {
                    return Err(error);
                }
            } else {
                let count = unsafe { (*list).NumberOfProcessIdsInList };
                let assigned = unsafe { (*list).NumberOfAssignedProcesses };
                if count == assigned && count <= capacity {
                    let first = header / word;
                    return buffer[first..first + count as usize]
                        .iter()
                        .map(|pid| u32::try_from(*pid).map_err(io::Error::other))
                        .collect();
                }
            }
            capacity = capacity
                .checked_mul(2)
                .ok_or_else(|| io::Error::other("Setup job process list is too large"))?;
        }
    }

    fn process_handles(&self) -> io::Result<Vec<OwnedHandle>> {
        use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        };

        let mut processes = Vec::new();
        for pid in self.process_ids()? {
            let process = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                    0,
                    pid,
                )
            };
            if process.is_null() {
                let error = io::Error::last_os_error();
                // A process can exit and lose its PID after the job query.
                if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                    continue;
                }
                return Err(error);
            }
            let process = unsafe { OwnedHandle::from_raw_handle(process) };
            let mut belongs_to_job = 0;
            if unsafe {
                IsProcessInJob(
                    process.as_raw_handle(),
                    self.job.as_raw_handle(),
                    &mut belongs_to_job,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if belongs_to_job != 0 {
                processes.push(process);
            }
        }
        Ok(processes)
    }

    pub async fn stop_setup(&self) -> io::Result<()> {
        // Job accounting can retire a process before its handle is signaled.
        // Keep handles to job members before requesting termination.
        let _ = self.stopping_members.get_or_init(|| self.process_handles());
        if !self.is_stopped().is_ok_and(|stopped| stopped) {
            self.request_termination()?;
        }
        timeout(Duration::from_secs(1), async {
            loop {
                if self.is_stopped()? {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Setup job process exit could not be confirmed",
            )
        })?
    }
}

pub fn resume_suspended_setup_thread(
    pid: u32,
    deadline: Option<tokio::time::Instant>,
) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessIdOfThread, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
        THREAD_SUSPEND_RESUME,
    };

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    let mut primary = None;
    while found != 0 {
        if entry.th32OwnerProcessID == pid && primary.replace(entry.th32ThreadID).is_some() {
            return Err(io::Error::other(
                "Suspended setup process has multiple threads",
            ));
        }
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(error);
    }
    let primary = primary.ok_or_else(|| io::Error::other("No suspended setup thread"))?;
    let thread = unsafe {
        OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
            0,
            primary,
        )
    };
    if thread.is_null() {
        return Err(io::Error::last_os_error());
    }
    let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
    if unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } != pid {
        return Err(io::Error::other(
            "Suspended setup thread does not belong to the process",
        ));
    }
    // Thread enumeration can itself take time after the owner starts.
    if deadline.is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
        return Ok(false);
    }
    match unsafe { ResumeThread(thread.as_raw_handle()) } {
        1 => Ok(true),
        u32::MAX => Err(io::Error::last_os_error()),
        _ => Err(io::Error::other("Unexpected setup thread suspension count")),
    }
}
