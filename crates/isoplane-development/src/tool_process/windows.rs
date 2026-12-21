use super::{cleanup_deadline, Descendants};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use win32job::{ExtendedLimitInfo, Job};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    JobObjectAssociateCompletionPortInformation, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
};
use windows_sys::Win32::System::Threading::{
    OpenThread, ResumeThread, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};

pub(super) struct Group {
    job: Job,
    port: OwnedHandle,
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: callers transfer a newly created, valid Win32 handle exactly once.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn create_job() -> io::Result<(Job, OwnedHandle)> {
    let mut limits = ExtendedLimitInfo::new();
    limits.limit_kill_on_job_close();
    let job = Job::create_with_limit_info(&limits).map_err(io::Error::other)?;
    // SAFETY: INVALID_HANDLE_VALUE creates a new completion port without attaching a file.
    let port =
        owned(unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) })?;
    let association = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
        CompletionKey: std::ptr::null_mut(),
        CompletionPort: port.as_raw_handle(),
    };
    // SAFETY: both owned handles remain alive and the information buffer has the specified size.
    if unsafe {
        SetInformationJobObject(
            job.handle() as HANDLE,
            JobObjectAssociateCompletionPortInformation,
            (&association as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
            std::mem::size_of_val(&association) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((job, port))
}

fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: this requests a new read-only snapshot of system threads.
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    // SAFETY: entry is writable, correctly sized storage; snapshot is an owned thread snapshot.
    if unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } == 0 {
        return Err(io::Error::last_os_error());
    }
    loop {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: the still-suspended child owns this thread; the child handle prevents PID reuse.
            let thread =
                owned(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) })?;
            // SAFETY: thread is an owned handle with suspend/resume access to the child thread.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        // SAFETY: the same correctly sized buffer and owned snapshot remain alive.
        if unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } == 0 {
            let error = io::Error::last_os_error();
            return Err(
                if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    io::Error::other("the suspended child has no thread to resume")
                } else {
                    error
                },
            );
        }
    }
}

impl Group {
    pub(super) fn spawn(mut command: Command) -> io::Result<(Child, Self)> {
        let (job, port) = create_job()?;
        let mut child = command.creation_flags(CREATE_SUSPENDED).spawn()?;
        if let Err(error) = job
            .assign_process(child.as_raw_handle() as isize)
            .map_err(io::Error::other)
            .and_then(|()| resume(child.id()))
        {
            child.kill()?;
            child.wait()?;
            return Err(error);
        }
        Ok((child, Self { job, port }))
    }

    pub(super) fn terminate(&self) -> io::Result<()> {
        // SAFETY: the owned job is alive, identifies only this process tree, and can be cancelled concurrently with wait.
        if unsafe { TerminateJobObject(self.job.handle() as HANDLE, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn wait_for_descendants(&self, grace: Duration) -> io::Result<Descendants> {
        let deadline = cleanup_deadline(grace)?;
        while !self
            .job
            .query_process_id_list()
            .map_err(io::Error::other)?
            .is_empty()
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Descendants::Survived);
            }
            let mut code = 0;
            let mut key = 0;
            let mut overlapped = std::ptr::null_mut();
            let timeout = remaining.as_millis().clamp(1, (u32::MAX - 1) as u128) as u32;
            // SAFETY: port and all writable output buffers remain alive throughout this blocking call.
            if unsafe {
                GetQueuedCompletionStatus(
                    self.port.as_raw_handle(),
                    &mut code,
                    &mut key,
                    &mut overlapped,
                    timeout,
                )
            } == 0
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(WAIT_TIMEOUT as i32) {
                    return Err(error);
                }
            }
        }
        Ok(Descendants::Exited)
    }

    pub(super) fn reap(
        &self,
        child: &mut Child,
        grace: Duration,
    ) -> io::Result<(ExitStatus, Descendants)> {
        let status = child.wait()?;
        let descendants = self.wait_for_descendants(grace)?;
        if matches!(descendants, Descendants::Survived) {
            self.terminate()?;
            if matches!(
                self.wait_for_descendants(Duration::from_secs(30))?,
                Descendants::Survived
            ) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "owned Windows processes did not terminate",
                ));
            }
        }
        Ok((status, descendants))
    }
}
