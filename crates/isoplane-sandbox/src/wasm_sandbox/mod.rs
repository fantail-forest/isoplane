//! Wasm isolation for application execution and preparation.
use std::sync::Arc;
use wasmtime::Linker;

mod abi;
pub mod admission;
pub mod api;
pub mod entry;
mod filesystem;
mod guest;
pub mod image;
pub mod network;
#[cfg(feature = "rust-guests")]
pub mod outbound_http;
pub mod platform;
pub mod resources;
pub mod store;
pub mod streams;

pub use api::{
    BudgetEnd, Completion, EntryError, ExecutionLimit, GuestFailure, GuestTrap, Metering,
    RemainingBudget, SliceEntry, SlicePermit, SliceReport,
};
pub use api::{GuestImport, PlatformServices};
pub use entry::clock::try_occupancy_nanos;
#[cfg(any(test, feature = "test-util"))]
pub use entry::clock::with_clock_failure;
pub use filesystem::{FileSystemError, GuestFile, GuestFileSystem};
pub use image::executable::{NativeInputError, PrecompiledTemplate};
pub use image::state::CapturedState;
pub use image::{BackingFault, MemoryLayer, ModuleHash, TemplateImage, IMAGE_PAGE_BYTES};
#[cfg(not(any(test, feature = "test-util")))]
use store::{reservation::ReservedMapping, MappedState};
#[cfg(any(test, feature = "test-util"))]
pub use store::{reservation::ReservedMapping, MappedState, StoreBackend};
pub use store::{Initializing, InstanceStore};
pub use wasmtime::PoolConcurrencyLimitError;

use store::context::StoreState;

pub type Result<T> = anyhow::Result<T>;

/// Engine-wide configuration.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxProfile {
    /// Emit Linux perf jitdump records in this process's working directory.
    /// Disabled by default and excluded from serialized preparation settings.
    #[serde(skip)]
    pub perf_jitdump: bool,
    /// Ceiling on allocated instances, including retained hibernation mappings.
    pub max_instances: u32,
    /// Aggregate pooled table slots; omission follows the instance count.
    pub total_tables: Option<u32>,
    /// Per-instance linear-memory capacity: the most memory any instance may
    /// grow to, which must cover the ceiling of the largest memory limit the
    /// engine serves (see [`isoplane_contracts::config::memory_ceiling_bytes`]).
    pub max_memory_bytes: u64,
    /// Maximum metadata bytes retained by one pooled core instance.
    pub max_core_instance_size_bytes: usize,
    /// Maximum elements in each guest function table.
    pub table_elements: usize,
    /// Maximum function tables declared by one guest module.
    pub max_tables_per_module: u32,
    /// Native stack bytes reserved per Cranelift compiler worker.
    pub compiler_stack_bytes: usize,
    /// Maximum native stack bytes consumed by one slice.
    pub max_wasm_stack_bytes: usize,
    pub pooling: bool,
    /// `PROT_NONE` space after each slot's linear memory, never mapped, so
    /// Cranelift can drop the bounds check on any access whose static offset
    /// lands inside it. It does not enlarge what a guest may address. The
    /// pooling allocator reserves `max_instances * (max_memory_bytes + this)`
    /// of address space up front, so at 2 GiB a cell could not be configured
    /// past about ten thousand instances on x86-64; 32 MiB is wasmtime's own
    /// default and leaves room for the densities this platform is built for.
    /// Changing it changes generated code and so invalidates every cached
    /// artifact through the engine fingerprint.
    pub guard_size_bytes: u64,
    /// Read-only files the PAL filesystem serves to every guest, at
    /// pre-initialisation and at dispatch alike. Empty by default.
    pub platform_files: GuestFileSystem,
}

impl Default for SandboxProfile {
    fn default() -> Self {
        Self {
            perf_jitdump: false,
            max_instances: isoplane_contracts::config::DEFAULT_MAX_INSTANCES,
            total_tables: None,
            max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
                isoplane_contracts::config::DEFAULT_MEMORY_LIMIT_BYTES,
            ),
            max_core_instance_size_bytes:
                isoplane_contracts::config::DEFAULT_CORE_INSTANCE_SIZE_BYTES,
            table_elements: isoplane_contracts::config::DEFAULT_TABLE_ELEMENTS,
            max_tables_per_module: isoplane_contracts::config::DEFAULT_TABLES_PER_MODULE,
            compiler_stack_bytes: isoplane_contracts::config::DEFAULT_COMPILER_STACK_BYTES,
            max_wasm_stack_bytes: isoplane_contracts::config::DEFAULT_WASM_STACK_BYTES,
            pooling: true,
            guard_size_bytes: isoplane_contracts::config::DEFAULT_MEMORY_GUARD_BYTES,
            platform_files: GuestFileSystem::default(),
        }
    }
}

/// A configured wasmtime engine plus its epoch watchdog.
pub struct WasmSandbox {
    inner: Arc<SandboxRuntime>,
}

pub(crate) struct SandboxRuntime {
    pub(crate) wasmtime: wasmtime::Engine,
    pub(crate) cfg: SandboxProfile,
    /// Built once; a `Linker<T>` is reusable across every store of the same
    /// `T`, and the per-instance context lives in the store data.
    pub(crate) linker: Linker<StoreState>,
    pub(crate) watchdog: entry::watchdog::Watchdog,
    pub(crate) fingerprint: String,
    /// Native code shared by templates whose manifests record the same payload.
    pub(crate) natives: image::format::native::NativeIndex,
}

impl WasmSandbox {
    /// Check package inputs before spending time on a build or installation.
    /// This returns a report only. It cannot authorize compilation or reuse.
    pub fn check_application(
        input: &api::ModuleInput,
        runtime: &isoplane_contracts::identity::RuntimeVersion,
        policy: &isoplane_contracts::config::AppManifest,
    ) -> std::result::Result<admission::ValidationReport, admission::AdmissionError> {
        admission::ModuleAdmission::screen(input, runtime, policy)
    }

    /// Bind the original bytes, any instrumented code and the deployment
    /// policy to this sandbox before selecting a compiler or cached output.
    pub fn admit_module(
        &self,
        input: api::ModuleInput,
        profile: &api::ModuleProfile,
    ) -> std::result::Result<api::AdmittedModule, api::AdmissionFault> {
        admission::ModuleAdmission::for_sandbox(self).admit_module(input, profile)
    }

    /// Settings used by this engine, for compatible external preparation.
    pub fn configuration(&self) -> SandboxProfile {
        self.inner.cfg.clone()
    }

    /// Fails on a configuration wasmtime rejects and on an engine that turns
    /// out to accept threads or shared memory.
    pub fn new(cfg: SandboxProfile) -> Result<Self> {
        // Before wasmtime installs its own handler, so wasmtime passes on the faults it does not claim.
        #[cfg(target_os = "linux")]
        image::fault::install()?;
        let wasmtime = admission::profile::build_engine(&cfg)?;
        admission::profile::assert_feature_set(&wasmtime)?;
        let linker = guest::GuestInterface::link(&wasmtime).map_err(anyhow::Error::from)?;
        let watchdog = entry::watchdog::Watchdog::start(wasmtime.clone())?;
        let fingerprint = admission::profile::engine_fingerprint(&wasmtime, &cfg);
        Ok(Self {
            inner: Arc::new(SandboxRuntime {
                wasmtime,
                cfg,
                linker,
                watchdog,
                fingerprint,
                natives: Default::default(),
            }),
        })
    }
}

impl WasmSandbox {
    /// Reserve before accepting an entry or removing an operation result.
    pub fn claim(store: &InstanceStore) -> std::result::Result<SlicePermit<'_>, EntryError> {
        entry::SliceExecutor::claim(store)
    }

    /// Wait without holding a worker. Discard also wakes a blocked owner.
    pub async fn available(store: &InstanceStore) {
        store.available().await;
    }

    /// Synchronously consume one permit on the claiming worker.
    pub fn run(
        permit: SlicePermit<'_>,
        call: SliceEntry<'_>,
        budget: RemainingBudget,
    ) -> SliceReport {
        entry::SliceExecutor::run(permit, call, budget)
    }
}

impl WasmSandbox {
    /// Create a single-use application initializer in its own operation scope.
    pub fn begin_initialization(
        &self,
        input: api::ApplicationInitialization,
        owner: api::PreparationId,
    ) -> std::result::Result<InstanceStore<Initializing>, api::CaptureError> {
        InstanceStore::begin(self, input, owner)
    }

    /// Run a single initialization, resume or collection turn.
    pub fn initialize(
        &self,
        store: &mut InstanceStore<Initializing>,
        step: api::InitializationStep<'_>,
        budget: RemainingBudget,
    ) -> std::result::Result<SliceReport, api::CaptureError> {
        entry::SliceExecutor::initialize(self, store, step, budget)
    }

    /// Only complete, independently restored images can reach publication.
    pub fn capture(
        &self,
        store: InstanceStore<Initializing>,
        storage: &std::path::Path,
    ) -> std::result::Result<image::capture::VerifiedCapture, api::CaptureError> {
        TemplateImage::capture(self, store.into_capture_state(self)?, storage)
    }
}
