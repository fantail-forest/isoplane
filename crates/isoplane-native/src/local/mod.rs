pub mod debug;
mod runtime;

pub use runtime::{prepare_runtime, Baselines, LocalApp, Prepared, RuntimePreparation};

/// Resolved application inputs; callers own project discovery and publication.
#[derive(Clone)]
pub struct Inputs {
    /// Application capabilities and resource limits.
    pub manifest: isoplane_contracts::config::AppManifest,
    /// Private local persistent state and preparation cache.
    pub state_directory: std::path::PathBuf,
    /// The loaded native implementation, included in the preparation identity.
    pub runtime_library: std::path::PathBuf,
    /// Compiler-owned storage for what is prepared from this project alone,
    /// selected by the CLI outside application source control.
    pub compilation_directory: std::path::PathBuf,
    /// Compiler-owned storage for compiled shared runtimes, which every
    /// project of the user on the same runtime reuses.
    pub runtime_cache_directory: std::path::PathBuf,
    /// Host-provided files visible to the sandbox.
    pub platform_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    /// The application package's files; empty for a shared runtime prepared
    /// ahead of any application.
    pub application_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    /// Provenance of the runtime selected for the application package.
    pub runtime_profile: isoplane_contracts::identity::RuntimeVersion,
}

impl Inputs {
    /// Every file the sandbox sees while it has no template to bind
    /// application files to: during initialization and under a debugger.
    fn served_files(
        &self,
    ) -> Result<
        isoplane_sandbox::wasm_sandbox::GuestFileSystem,
        isoplane_sandbox::wasm_sandbox::FileSystemError,
    > {
        self.platform_files.merge(&self.application_files)
    }

    fn tenant(&self) -> String {
        let identity = blake3::hash(self.state_directory.as_os_str().as_encoded_bytes());
        format!("local:{identity}")
    }
}

/// Failure to prepare or start a local application.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Native compilation, admission or initialization failed.
    #[error("local preparation failed: {0:#}")]
    Preparation(anyhow::Error),
    /// Local host services could not be started.
    #[error("local host startup failed: {0:#}")]
    Startup(anyhow::Error),
    /// There is no application package to prepare.
    #[error("the application package is empty")]
    EmptyPackage,
    /// A debugger peer did not identify a bound loopback endpoint.
    #[error("the debugger endpoint must be the session-owned 127.0.0.1 address with a bound port")]
    DebugEndpoint,
}

mod capacity;
