//! The sandbox owns linking and compilation. Only the watchdog and immutable
//! store policy must follow a live store after its last factory is dropped.
use super::{
    admission,
    entry::watchdog::{Shared, Watchdog},
    guest,
    image::format::native::NativeIndex,
    platform::PlatformAbstractionLayer,
    GuestFiles, Result, SandboxProfile, StoreState,
};
use std::sync::Arc;
use wasmtime::{Instance, Linker, Module, Store};

mod compilation;
pub use compilation::{CompilerInput, NativeInputError, PrecompiledTemplate, ARTIFACT_FORMAT};
mod probe;

/// One configured Wasmtime engine, its guest interface and its image cache.
pub struct WasmSandbox {
    linker: Linker<StoreState>,
    stores: Arc<StoreRuntime>,
    fingerprint: String,
    natives: NativeIndex,
}

/// Stores can bind fresh platform state and enter the watchdog. They never
/// need the linker, compiler or the directory of other native images.
pub(super) struct StoreRuntime {
    profile: SandboxProfile,
    watchdog: Watchdog,
}

impl StoreRuntime {
    pub(super) fn pooled(&self) -> bool {
        self.profile.pooling
    }

    pub(super) fn reserved(&self, bytes: u64) -> StoreState {
        StoreState::unbound(&self.profile, bytes)
    }

    pub(super) fn bind(&self, platform: PlatformAbstractionLayer) -> StoreState {
        StoreState::with_platform(platform, &self.profile)
    }

    pub(super) fn watchdog(&self) -> Arc<Shared> {
        self.watchdog.shared().clone()
    }
}

impl WasmSandbox {
    /// Fails on a configuration wasmtime rejects and on an engine that turns
    /// out to accept threads or shared memory.
    pub fn new(cfg: SandboxProfile) -> Result<Self> {
        // Before wasmtime installs its own handler, so wasmtime passes on the faults it does not claim.
        #[cfg(target_os = "linux")]
        super::image::fault::install()?;
        let wasmtime = admission::profile::build_engine(&cfg)?;
        admission::profile::assert_feature_set(&wasmtime)?;
        let linker = guest::GuestInterface::link(&wasmtime).map_err(anyhow::Error::from)?;
        let watchdog = Watchdog::start(wasmtime.clone())?;
        let fingerprint = admission::profile::engine_fingerprint(&wasmtime, &cfg);
        Ok(Self {
            stores: Arc::new(StoreRuntime {
                profile: cfg,
                watchdog,
            }),
            linker,
            fingerprint,
            natives: NativeIndex::new(wasmtime),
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

    pub(super) fn stores(&self) -> &Arc<StoreRuntime> {
        &self.stores
    }

    pub(super) fn platform_files(&self) -> &GuestFiles {
        &self.stores.profile.platform_files
    }

    pub(super) fn memory_ceiling(&self) -> u64 {
        self.stores.profile.max_memory_bytes
    }

    pub(super) fn native_images(&self) -> &NativeIndex {
        &self.natives
    }

    pub(super) fn owns_module(&self, module: &Module) -> bool {
        wasmtime::Engine::same(self.linker.engine(), module.engine())
    }

    pub(super) fn instantiate(
        &self,
        module: &Module,
        state: StoreState,
    ) -> Result<(Store<StoreState>, Instance)> {
        let mut store =
            tracing::info_span!("activation_store").in_scope(|| state.attach(self.linker.engine()));
        let instance = tracing::info_span!("activation_instantiate")
            .in_scope(|| self.linker.instantiate(&mut store, module))
            .map_err(anyhow::Error::from)?;
        Ok((store, instance))
    }
}
