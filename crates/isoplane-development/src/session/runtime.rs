//! Project runs and explicit cache preparation use the same library
//! identity, compiler directory and development profile.
use isoplane_runtime_build::administration::CacheAdministration;
#[cfg(feature = "local-debug")]
use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub(crate) enum PrimingError {
    #[cfg(not(feature = "local-debug"))]
    #[error("runtime priming requires local debugger support")]
    Unavailable,
    #[cfg(feature = "local-debug")]
    #[error(transparent)]
    Cache(#[from] isoplane_runtime_build::administration::AdminError),
    #[cfg(feature = "local-debug")]
    #[error(transparent)]
    Runtime(#[from] isoplane_contracts::identity::SdkError),
    #[cfg(feature = "local-debug")]
    #[error(transparent)]
    Trust(#[from] isoplane_local::trust::TrustError),
    #[cfg(feature = "local-debug")]
    #[error(transparent)]
    Worker(#[from] std::io::Error),
}

/// What a shared runtime is compiled for: the settings a session of an
/// application package on it would compile it with.
#[cfg(feature = "local-debug")]
pub(crate) struct Preparation {
    pub(crate) manifest: isoplane_contracts::config::AppManifest,
    pub(crate) runtime_library: PathBuf,
    pub(crate) runtime_cache_directory: PathBuf,
    pub(crate) machine_roots: Option<PathBuf>,
    /// The runtime's `runtime.json`, which names its SDK and the runtime module's digest.
    pub(crate) runtime_identity: String,
}

#[cfg(feature = "local-debug")]
pub(crate) fn prepare_runtime(
    wasm: &[u8],
    debug_wasm: &[u8],
    options: Preparation,
) -> Result<isoplane_runtime_build::baseline::RuntimePreparation, PrimingError> {
    use isoplane_contracts::identity::SdkRuntime;
    use isoplane_runtime_build::baseline::RuntimePair;
    use isoplane_sandbox::wasm_sandbox::{ApplicationBundle, ModuleInput};

    let admin = developer_cache(&options.runtime_cache_directory, &options.runtime_library)?;
    let identity = SdkRuntime::from_json(options.runtime_identity.as_bytes())?;
    use isoplane_local::trust::{GuestTrustStore, TrustInputs};
    let trust = GuestTrustStore::load(TrustInputs::Development {
        machine_roots: options.machine_roots,
    })?
    .files();
    let ordinary = ApplicationBundle::new(
        ModuleInput::new(wasm),
        profile(&options.manifest, trust),
        identity.profile(),
        &options.manifest,
        Default::default(),
        None,
        Default::default(),
    )
    .baseline();
    let pair = RuntimePair {
        identity,
        ordinary,
        debug: ModuleInput::new(debug_wasm),
        baselines: isoplane_local::artifacts::ProjectBaselines::default(),
    };
    // The CLI invokes this standalone command without running a project.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(runtime.block_on(admin.prepare_runtime(pair))?)
}

pub(crate) fn developer_cache(
    root: &std::path::Path,
    library: &std::path::Path,
) -> Result<
    CacheAdministration<isoplane_runtime_build::administration::HostLibrary>,
    isoplane_runtime_build::administration::AdminError,
> {
    // SAFETY: the managed CLI selects per-user runtime storage outside the
    // project and supplies its loaded library. Only the compiler writes there.
    unsafe { CacheAdministration::at(root)?.for_development(library) }
}

pub(crate) fn profile(
    manifest: &isoplane_contracts::config::AppManifest,
    platform_files: isoplane_sandbox::wasm_sandbox::GuestFiles,
) -> isoplane_sandbox::wasm_sandbox::SandboxProfile {
    isoplane_sandbox::wasm_sandbox::SandboxProfile {
        // A development session needs no precommitted server pool on Windows.
        pooling: false,
        max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
            manifest.memory_max_bytes(),
        ),
        platform_files,
        ..Default::default()
    }
}

#[cfg(all(test, feature = "local-debug"))]
mod priming;

#[cfg(test)]
mod profiles;
