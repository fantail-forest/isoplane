//! Borrowed CLI records. Nothing borrowed escapes the native entry point.
use crate::interop::{NativeManifest, NativeSetting, NativeText};
use crate::session::Options;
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
    pub(crate) unsafe fn read(&self) -> Result<Options, crate::error::Error> {
        // SAFETY: forwarded from the caller.
        unsafe {
            Ok(Options {
                manifest: self.manifest.read()?,
                state_directory: self.state_directory.read()?.into(),
                runtime_library: self.runtime_library.read()?.into(),
                compilation_directory: self.compilation_directory.read()?.into(),
                runtime_cache_directory: self.runtime_cache_directory.read()?.into(),
                machine_roots: self.machine_roots.optional()?.map(PathBuf::from),
                configuration: crate::interop::settings(
                    self.configuration,
                    self.configuration_length,
                )?,
                log_filter: self.log_filter.read()?.into(),
                port: self.port_set.then_some(self.port),
                debug_endpoint: self
                    .debug_endpoint
                    .optional()?
                    .map(str::parse)
                    .transpose()
                    .map_err(|_| crate::error::Error::DebugEndpoint)?,
                package: self.package.read()?.into(),
            })
        }
    }
}
