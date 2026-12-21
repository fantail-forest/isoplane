//! Borrowed CLI records. Nothing borrowed escapes the native entry point.
use super::values::{NativeManifest, NativeSetting, NativeText};
use super::{boundary, error, events, record, values, NativeResult};
use crate::session::{DevelopmentSession, Options};
use isoplane_contracts::identity::GuestSettings;
use std::ffi::c_void;
use std::path::PathBuf;

/// What a local session runs and where it keeps its files, as the managed
/// owner lends it for a call.
#[repr(C)]
pub struct NativeSessionOptions {
    pub manifest: NativeManifest,
    /// The absolute directory that holds the session's lock and state.
    pub state_directory: NativeText,
    /// The native library, whose identity the compiled runtime depends on.
    pub runtime_library: NativeText,
    /// The absolute directory for the project's prepared application.
    pub compilation_directory: NativeText,
    /// The absolute directory of the per-user cache of compiled runtimes.
    pub runtime_cache_directory: NativeText,
    /// The machine's trusted roots exported as PEM, or empty to trust the shipped roots alone.
    pub machine_roots: NativeText,
    /// The application's settings.
    pub configuration: *const NativeSetting,
    pub configuration_length: usize,
    /// The filter that admits host log records, in `RUST_LOG` syntax.
    pub log_filter: NativeText,
    /// Whether to listen on `port` rather than the default port.
    pub port_set: bool,
    /// The loopback port to listen on, where zero lets the system choose one.
    pub port: u16,
    /// Where the guest's debugger agent connects, or empty to run without a debugger.
    pub debug_endpoint: NativeText,
    /// The absolute path of the application package the shared runtime loads.
    pub package: NativeText,
}

impl NativeSessionOptions {
    /// # Safety
    /// Every text and the settings array are readable for their lengths for this call.
    unsafe fn read(&self) -> Result<Options, error::Error> {
        // SAFETY: forwarded from the caller.
        unsafe {
            Ok(Options {
                manifest: self.manifest.read()?,
                state_directory: self.state_directory.read()?.into(),
                runtime_library: self.runtime_library.read()?.into(),
                compilation_directory: self.compilation_directory.read()?.into(),
                runtime_cache_directory: self.runtime_cache_directory.read()?.into(),
                machine_roots: self.machine_roots.optional()?.map(PathBuf::from),
                configuration: GuestSettings::from_values(&values::settings(
                    self.configuration,
                    self.configuration_length,
                )?),
                log_filter: self.log_filter.read()?.into(),
                port: self.port_set.then_some(self.port),
                debug_endpoint: self
                    .debug_endpoint
                    .optional()?
                    .map(str::parse)
                    .transpose()
                    .map_err(|_| error::Error::DebugEndpoint)?,
                package: self.package.read()?.into(),
            })
        }
    }
}

/// # Safety
/// The live session and pinned module outlive the borrow. The options
/// and their arrays are readable for this call.
unsafe fn request<'a>(
    session: *mut c_void,
    wasm: *const u8,
    wasm_length: usize,
    options: *const NativeSessionOptions,
) -> Result<(&'a DevelopmentSession, &'a [u8], Options), error::Error> {
    // SAFETY: callers own the handle and lend the supplied records and module.
    unsafe {
        Ok((
            record(session.cast::<DevelopmentSession>())?,
            values::lent(wasm, wasm_length)?,
            record(options)?.read()?,
        ))
    }
}

/// Creates a local session lifetime. Free it only after its run call returns.
#[no_mangle]
pub extern "C" fn isoplane_session_create() -> *mut c_void {
    Box::into_raw(Box::new(DevelopmentSession::new())).cast()
}

/// Runs a local application's native host until stopped, including across
/// debug requests, and reports each of its events to `callback`, which may
/// read the event only during the call.
///
/// # Safety
/// The session comes from `isoplane_session_create` and remains alive for the call.
/// The module and options stay pinned and readable. The callback and context stay alive
/// until this call returns; callbacks may be concurrent and cannot throw across FFI.
#[no_mangle]
pub unsafe extern "C" fn isoplane_session_run(
    session: *mut c_void,
    wasm: *const u8,
    wasm_length: usize,
    options: *const NativeSessionOptions,
    callback: extern "C" fn(*mut c_void, *const events::NativeEvent),
    context: *mut c_void,
) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed owner retains the session and pins the module and options.
        let (session, wasm, options) = unsafe { request(session, wasm, wasm_length, options)? };
        session
            .run(wasm, options, events::native_events(callback, context))
            .map_err(error::Error::Session)
    })
}

/// Offers a newly published module to the running local host.
///
/// # Safety
/// The session remains alive, and the module and options remain pinned, for this call.
#[no_mangle]
pub unsafe extern "C" fn isoplane_session_reload(
    session: *mut c_void,
    wasm: *const u8,
    wasm_length: usize,
    options: *const NativeSessionOptions,
) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed owner retains the session and pins the module and options.
        let (session, wasm, options) = unsafe { request(session, wasm, wasm_length, options)? };
        session.reload(wasm, options).map_err(error::Error::Session)
    })
}

/// Requests cooperative shutdown; `isoplane_session_run` joins owned work before returning.
///
/// # Safety
/// The session remains alive throughout the call.
#[no_mangle]
pub unsafe extern "C" fn isoplane_session_stop(session: *mut c_void) -> NativeResult {
    boundary(|| {
        // SAFETY: the managed owner retains the session for this call.
        let session = unsafe { record(session.cast::<DevelopmentSession>())? };
        session.stop();
        Ok(())
    })
}

/// Releases a local session after its run and all other calls have returned.
///
/// # Safety
/// The pointer is the unchanged result of `isoplane_session_create`, freed once.
#[no_mangle]
pub unsafe extern "C" fn isoplane_session_free(session: *mut c_void) {
    // SAFETY: the managed owner joins the run task before transferring sole ownership.
    unsafe { drop(Box::from_raw(session.cast::<DevelopmentSession>())) };
}
