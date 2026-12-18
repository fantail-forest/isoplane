//! Loan the launch inputs to one command and transfer the started process once.
use super::{boundary, output, record, NativeResult};
use crate::tool_process::ProcessTree;
use crate::tool_process::{RunningTool, ToolCommand};
use std::ffi::c_void;

use super::values::{NativeSetting, NativeText};

/// The build-tool process to start and own, as the managed owner lends it for the call.
#[repr(C)]
pub struct NativeProcessStart {
    pub executable: NativeText,
    pub arguments: *const NativeText,
    pub arguments_length: usize,
    pub directory: NativeText,
    /// The child's whole environment; it inherits nothing.
    pub environment: *const NativeSetting,
    pub environment_length: usize,
    pub capture_output: bool,
    pub capture_errors: bool,
    /// How long descendants may outlive the leader before its group is killed.
    pub cleanup_grace_ms: u64,
}

impl NativeProcessStart {
    /// # Safety
    /// Every text and both arrays are readable for their lengths for this call.
    unsafe fn read(&self) -> Result<ToolCommand, super::error::Error> {
        // SAFETY: forwarded from the caller.
        unsafe {
            Ok(ToolCommand {
                executable: self.executable.read()?.into(),
                arguments: super::values::lent(self.arguments, self.arguments_length)?
                    .iter()
                    .map(|argument| argument.read().map(String::from))
                    .collect::<Result<_, _>>()?,
                directory: self.directory.read()?.into(),
                environment: super::values::settings(self.environment, self.environment_length)?,
                capture_output: self.capture_output,
                capture_errors: self.capture_errors,
                cleanup_grace: std::time::Duration::from_millis(self.cleanup_grace_ms),
            })
        }
    }
}

/// A started process, whose pipe ends the managed owner now closes.
#[repr(C)]
pub struct NativeProcessStarted {
    /// The owner to pass to the wait, stop and free entry points.
    pub handle: *mut c_void,
    pub pid: u32,
    /// The operating system's descriptor or handle for the child's standard input.
    pub stdin: i64,
    /// The descriptor or handle for captured standard output, or -1 when it is not captured.
    pub stdout: i64,
    /// The descriptor or handle for captured standard error, or -1 when it is not captured.
    pub stderr: i64,
}

impl From<RunningTool> for NativeProcessStarted {
    fn from(tool: RunningTool) -> Self {
        #[cfg(unix)]
        fn pipe(stream: impl std::os::fd::IntoRawFd) -> i64 {
            stream.into_raw_fd().into()
        }
        #[cfg(windows)]
        fn pipe(stream: impl std::os::windows::io::IntoRawHandle) -> i64 {
            stream.into_raw_handle() as isize as i64
        }
        Self {
            handle: Box::into_raw(Box::new(tool.tree)).cast(),
            pid: tool.pid,
            stdin: pipe(tool.stdin),
            stdout: tool.stdout.map_or(-1, pipe),
            stderr: tool.stderr.map_or(-1, pipe),
        }
    }
}
/// Launches an owned build-tool process group and transfers its pipe descriptors.
///
/// # Safety
/// The settings stay pinned and readable, and `started` writable, for this call. The
/// managed owner closes every returned descriptor and joins the wait call before
/// freeing the handle.
#[no_mangle]
pub unsafe extern "C" fn isoplane_process_start(
    settings: *const NativeProcessStart,
    started: *mut NativeProcessStarted,
) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed caller pins the settings and the report's storage.
        let (settings, started) = unsafe { (record(settings)?.read()?, output(started)?) };
        started.write(settings.start()?.into());
        Ok(())
    })
}

/// Waits for an owned process, cleans its group before reaping the leader, and
/// writes its exit code to `exit_code`.
///
/// # Safety
/// The handle comes from process_start, remains alive, and has exactly one waiter.
/// `exit_code` is writable for the call.
#[no_mangle]
pub unsafe extern "C" fn isoplane_process_wait(
    handle: *mut c_void,
    exit_code: *mut i32,
) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed owner retains the process and the report's storage until this call finishes.
        let (process, exit_code) =
            unsafe { (record(handle.cast::<ProcessTree>())?, output(exit_code)?) };
        exit_code.write(process.wait()?);
        Ok(())
    })
}

/// Terminates an unreaped owned process group, without affecting other sessions.
///
/// # Safety
/// The handle comes from process_start and remains alive for the call.
#[no_mangle]
pub unsafe extern "C" fn isoplane_process_stop(handle: *mut c_void) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed owner retains the process during cancellation.
        let process = unsafe { record(handle.cast::<ProcessTree>())? };
        process.terminate()?;
        Ok(())
    })
}

/// Releases the process after its wait and all other calls have returned.
///
/// # Safety
/// The handle is unchanged, exclusively owned, and freed exactly once.
#[no_mangle]
pub unsafe extern "C" fn isoplane_process_free(handle: *mut c_void) {
    // SAFETY: the managed owner joins the waiter before transferring sole ownership.
    unsafe { drop(Box::from_raw(handle.cast::<ProcessTree>())) };
}
