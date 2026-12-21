//! The sandbox owns linking and compilation. Only the watchdog and immutable
//! store policy must follow a live store after its last factory is dropped.
use super::{
    admission,
    entry::watchdog::{Shared, Watchdog},
    guest,
    image::format::native::{LinkedModule, NativeIndex},
    platform::PlatformAbstractionLayer,
    GuestFiles, SandboxProfile, StoreState,
};
use anyhow::Context;
use std::sync::Arc;
use wasmtime::{Engine, Instance, Module, Store};

mod baseline;
pub use baseline::{RuntimeCode, RuntimeInitialization};
mod compilation;
pub use compilation::{
    CompilerInput, NativeArtifact, NativeInputError, PrecompiledTemplate, ARTIFACT_FORMAT,
};

/// Sandbox construction stops at the first failed phase, before admitting work.
#[derive(Debug, thiserror::Error)]
pub enum SandboxStartError {
    /// Wasmtime or the host rejected this combination of engine and policy.
    #[error(transparent)]
    Profile(anyhow::Error),
    /// The host could not register the guest imports with this engine.
    #[error("linking the guest interface: {0:#}")]
    Interface(anyhow::Error),
    /// An operating system service required by the runtime could not start.
    #[error("{operation}: {source}")]
    Platform {
        /// Which service the host was starting.
        operation: &'static str,
        /// Original operating system failure.
        source: std::io::Error,
    },
}

/// One configured Wasmtime engine, its guest interface and its image cache.
pub struct WasmSandbox {
    stores: Arc<StoreRuntime>,
    admission: Arc<admission::ModuleAdmission>,
    fingerprint: String,
    natives: NativeIndex,
}

/// Stores can bind fresh platform state and enter the watchdog. They never
/// need the linker, compiler or the directory of other native images.
pub(super) struct StoreRuntime {
    engine: Engine,
    profile: SandboxProfile,
    watchdog: Watchdog,
}

impl StoreRuntime {
    pub(super) fn owns_module(&self, module: &Module) -> bool {
        Engine::same(&self.engine, module.engine())
    }

    pub(super) fn platform_files(&self) -> &GuestFiles {
        &self.profile.platform_files
    }

    pub(super) fn pooled(&self) -> bool {
        self.profile.pooling
    }

    pub(super) fn reserved(&self, bytes: u64) -> StoreState {
        StoreState::unbound(&self.profile, bytes)
    }

    /// Verification uses the initialization ceiling with no live services.
    pub(super) fn verification(&self, bytes: u64) -> StoreState {
        StoreState::verification(&self.profile, bytes)
    }

    pub(super) fn bind(&self, platform: PlatformAbstractionLayer) -> StoreState {
        StoreState::with_platform(platform, &self.profile)
    }

    /// Inspect data segments without binding services. A start function that
    /// reaches the host must fail before its result can enter the shared image.
    pub(super) fn probe(
        &self,
        native: &LinkedModule,
    ) -> anyhow::Result<(Store<StoreState>, Instance)> {
        let state = self.reserved(self.profile.max_memory_bytes);
        let mut store = Store::new(&self.engine, state);
        store.limiter(|data| &mut data.limits);
        store.set_epoch_deadline(u64::MAX / 2);
        let instance = native
            .instantiate(&mut store)
            .map_err(anyhow::Error::from)
            .context("instantiating the template to read its pre-initialized image")?;
        Ok((store, instance))
    }

    pub(super) fn watchdog(&self) -> Arc<Shared> {
        self.watchdog.shared().clone()
    }
}

impl WasmSandbox {
    /// Bind the checked engine profile, guest imports and watchdog together.
    /// No store can outlive the service that enforces its deadlines.
    pub fn new(cfg: SandboxProfile) -> Result<Self, SandboxStartError> {
        // Wasmtime chains to the pre-existing handler for faults it does not claim.
        #[cfg(target_os = "linux")]
        super::image::fault::install().map_err(|source| SandboxStartError::Platform {
            operation: "installing the image fault handler",
            source,
        })?;
        let wasmtime =
            admission::profile::build_engine(&cfg).map_err(SandboxStartError::Profile)?;
        let linker = guest::GuestInterface::link(&wasmtime)
            .map_err(|error| SandboxStartError::Interface(error.into()))?;
        let watchdog =
            Watchdog::start(wasmtime.clone()).map_err(|source| SandboxStartError::Platform {
                operation: "spawning the epoch watchdog thread",
                source,
            })?;
        let fingerprint = admission::profile::engine_fingerprint(&wasmtime, &cfg);
        Ok(Self {
            admission: admission::ModuleAdmission::new(cfg.max_memory_bytes),
            stores: Arc::new(StoreRuntime {
                engine: wasmtime,
                profile: cfg,
                watchdog,
            }),
            fingerprint,
            natives: NativeIndex::new(linker),
        })
    }

    /// Settings used by this engine, for compatible external preparation.
    pub fn configuration(&self) -> SandboxProfile {
        self.stores.profile.clone()
    }

    /// Compatibility tuple for native artifacts produced by this sandbox.
    pub fn compiler_fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(super) fn admission(&self) -> &Arc<admission::ModuleAdmission> {
        &self.admission
    }

    pub(super) fn stores(&self) -> &Arc<StoreRuntime> {
        &self.stores
    }

    pub(super) fn platform_files(&self) -> &GuestFiles {
        self.stores.platform_files()
    }

    pub(super) fn memory_ceiling(&self) -> u64 {
        self.stores.profile.max_memory_bytes
    }

    pub(super) fn native_images(&self) -> &NativeIndex {
        &self.natives
    }
}
