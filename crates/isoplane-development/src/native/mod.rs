//! Native ABI shared by the CLI and test host. Each entry point borrows
//! caller data for one call and translates domain errors here.
mod cache;
mod error;
mod events;
mod process;
mod project;
mod values;

pub use cache::{
    isoplane_runtime_cache_clear, isoplane_runtime_cache_cleared_free,
    isoplane_runtime_cache_inventory, isoplane_runtime_cache_inventory_free,
    isoplane_runtime_prepare,
};
pub use process::{
    isoplane_process_free, isoplane_process_start, isoplane_process_stop, isoplane_process_wait,
};
pub use project::{
    isoplane_session_create, isoplane_session_free, isoplane_session_reload, isoplane_session_run,
    isoplane_session_stop,
};
use std::mem::MaybeUninit;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Version of the native entry points and the records they exchange.
pub const ABI_VERSION: u32 = 6;

/// Outcome of a native operation.
#[repr(C)]
pub enum NativeStatus {
    /// The operation succeeded.
    Success,
    /// The supplied input could not be read.
    InvalidInput,
    /// An owned build-tool process could not be started, waited for or stopped.
    ProcessError,
    /// A native operation failed, or an unexpected panic was contained.
    InternalError,
}

/// An operation's outcome and, when it failed, its UTF-8 error message,
/// released once with `isoplane_result_free`.
#[repr(C)]
pub struct NativeResult {
    /// Whether the operation succeeded, and if not, how it failed.
    pub status: NativeStatus,
    /// Read-only error message allocated by this library; empty on success.
    pub data: *mut u8,
    /// Error message length in bytes.
    pub length: usize,
}

impl NativeResult {
    fn new(status: NativeStatus, payload: Vec<u8>) -> Self {
        let mut payload = payload.into_boxed_slice();
        let result = Self {
            status,
            data: payload.as_mut_ptr(),
            length: payload.len(),
        };
        std::mem::forget(payload);
        result
    }
}

/// Reports the ABI version before the managed caller uses any other entry point.
#[no_mangle]
pub extern "C" fn isoplane_abi_version() -> u32 {
    ABI_VERSION
}

fn boundary(operation: impl FnOnce() -> Result<(), error::Error>) -> NativeResult {
    match catch_unwind(AssertUnwindSafe(operation)) {
        Ok(Ok(())) => NativeResult::new(NativeStatus::Success, Vec::new()),
        Ok(Err(error)) => {
            let status = match &error {
                error::Error::Process(_) => NativeStatus::ProcessError,
                error::Error::Buffer
                | error::Error::Text
                | error::Error::DebugEndpoint
                | error::Error::Settings(_)
                | error::Error::CacheDirectory => NativeStatus::InvalidInput,
                error::Error::Session(_)
                | error::Error::Cache(_)
                | error::Error::RuntimePreparation(_) => NativeStatus::InternalError,
            };
            NativeResult::new(status, error.to_string().into_bytes())
        }
        Err(payload) => {
            // A foreign panic payload may itself panic on drop. Keep it from
            // unwinding through the ABI after the original panic was contained.
            std::mem::forget(payload);
            NativeResult::new(
                NativeStatus::InternalError,
                b"Native operation failed unexpectedly; retry and report the diagnostics.".to_vec(),
            )
        }
    }
}

/// The record the caller lends at `pointer`.
///
/// # Safety
/// A non-null pointer refers to a record that stays alive and unchanged for `'a`.
unsafe fn record<'a, T>(pointer: *const T) -> Result<&'a T, error::Error> {
    // SAFETY: forwarded from the caller; null is refused.
    unsafe { pointer.as_ref() }.ok_or(error::Error::Buffer)
}

/// Where the caller receives a report.
///
/// # Safety
/// A non-null pointer refers to writable storage for one `T` for `'a`.
unsafe fn output<'a, T>(pointer: *mut T) -> Result<&'a mut MaybeUninit<T>, error::Error> {
    // SAFETY: forwarded from the caller; null is refused.
    unsafe { pointer.cast::<MaybeUninit<T>>().as_mut() }.ok_or(error::Error::Buffer)
}

/// Releases the error message of a result returned by this library.
///
/// # Safety
/// Pass an unchanged result exactly once, after all message readers finish.
/// The managed wrapper calls this in a finally block after copying the message.
#[no_mangle]
pub unsafe extern "C" fn isoplane_result_free(result: NativeResult) {
    // SAFETY: this allocation was created from a boxed slice in NativeResult::new;
    // the caller transfers sole ownership back with its original pointer and length.
    unsafe {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
            result.data,
            result.length,
        )));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panicking_operation_returns_an_error_without_unwinding() {
        let result = boundary(|| panic!("test panic"));
        assert!(
            matches!(result.status, NativeStatus::InternalError),
            "a panic must be contained and reported to managed code"
        );
        // SAFETY: this test owns the unchanged result and has finished inspecting it.
        unsafe { isoplane_result_free(result) };
    }
}
