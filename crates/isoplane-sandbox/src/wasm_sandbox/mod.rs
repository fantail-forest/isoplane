//! Wasm isolation for application execution and preparation.

mod abi;
mod admission;
mod api;
mod entry;
mod filesystem;
mod guest;
mod image;
mod network;
#[cfg(feature = "rust-guests")]
mod outbound_http;
mod platform;
mod resources;
mod runtime;
pub use runtime::{
    CompilerInput, NativeArtifact, NativeInputError, PrecompiledTemplate, SandboxStartError,
    WasmSandbox, ARTIFACT_FORMAT,
};
mod store;
mod streams;

#[cfg(any(test, feature = "test-util"))]
pub mod testing;

// Shared inputs and results. Callers use the sandbox facade directly.
pub use admission::{AdmissionError, ValidationReport, Violation, ViolationCode};
pub use api::{
    task, ActivationDiagnostic, ActivationError, AdmissionFault, AdmittedModule,
    ApplicationInitialization, BudgetEnd, CaptureError, Completion, CompletionStatus,
    ControlSignal, EntryError, ExecutableLease, ExecutionLimit, GuestFailure, GuestTrap,
    InitializationBudget, InitializationStep, InitializationTurn, Metering, ModuleInput,
    ModuleProfile, ModulePurpose, OperationCompletion, OperationContext, OperationError,
    OperationGeneration, OperationId, OperationKind, OperationOwner, OperationResult,
    OperationServices, OperationTicket, OperationValue, PreparationCompletion, PreparationId,
    PreparationOperations, ReadReservation, RemainingBudget, ResultDelivery, RuntimeCode,
    RuntimeInitialization, SignalResult, SliceEntry, SlicePermit, SliceReport, StoreRequest,
};
#[cfg(feature = "local-debug")]
pub use api::{DebugCapability, DebugFault, DebugModule, DebugStop, DEBUG_BUDGET_MS};
pub use entry::clock::try_occupancy_nanos;
pub use filesystem::{FileSystemError, GuestFile, GuestFiles};
pub use store::{
    Initializing, InstanceStore, PopulationSnapshot, Prefetched, ServingTemplate, StorePopulation,
};

// Immutable inputs, captured output and storage contracts.
pub use image::{
    application::{ApplicationBase, ApplicationBundle, ApplicationCapture, ApplicationPlan},
    capture::{CaptureOutput, PreparationStatistics, VerifiedCapture},
    executable::CompiledModule,
    format::{
        ImageMismatch, ImageSelection, NativeLoad, PreparedError, PreparedIdentity,
        PreparedPayload, PreparedTemplate, ReadAhead,
    },
    runtime::{BaselineImage, BaselineRequest, RuntimeImage, RuntimeSource},
    ImageSource, ModuleHash, RestoredImage,
};
use image::{state::CapturedState, BackingFault, MemoryLayer, TemplateImage};

// Host policies and opaque handles for engine callbacks.
pub use api::{
    AdditionalDestinations, ConnectionOwner, Connector, DenyReason, DestinationPolicy, DnsError,
    LocalDevelopmentDestinations, NetworkAuthority, NetworkLimits, PreparationConnections,
    PreparationNetwork, PublicDestinations, Resolver,
};
#[cfg(feature = "rust-guests")]
pub use api::{
    FetchError, HttpTransport, OutboundBody, OutboundRequest, OutboundResponse, ResponseBody,
};
pub use network::{
    ConnectionCeilings, ConnectionLimit, ConnectionLimitProblem, ConnectionLimits,
    ConnectionLimitsError, ConnectionSettings, NetworkError, NetworkLifetime,
};
#[cfg(feature = "rust-guests")]
pub use network::{ConnectionPermit, PinnedConnection};
#[cfg(feature = "rust-guests")]
pub use outbound_http::PlainHttp;
pub use platform::{DispatchScope, InstancePlatform, GUEST_LOG_TARGET};
pub use resources::{reactor_now_on, GuestResourceLimits, IdleTimers};
pub use streams::{
    ReplyDelivery, ReplyEnd, ReplyOutput, ReplySettlement, ReplyStream, RequestStreams,
    ResponseHandle,
};

#[cfg(test)]
use platform::GuestImport;
#[cfg(any(test, feature = "test-util"))]
use platform::PlatformServices;
#[cfg(any(test, feature = "test-util"))]
use store::reservation::ReservedMapping;
use store::PrivateStore;
#[cfg(any(test, feature = "test-util"))]
use store::StoreBackend;

use store::context::StoreState;

use anyhow::Result;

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
    /// of address space up front. A 2 GiB guard limits an x86-64 sandbox
    /// to about ten thousand instances. Wasmtime's 32 MiB default leaves
    /// room for the configured pool.
    /// Changing it changes generated code and so invalidates every cached
    /// artifact through the engine fingerprint.
    pub guard_size_bytes: u64,
    /// Read-only files the PAL filesystem serves to every guest, at
    /// pre-initialisation and at dispatch alike. Empty by default.
    pub platform_files: GuestFiles,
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
            platform_files: GuestFiles::default(),
        }
    }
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
        self.admission().admit_module(input, profile)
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
        io: Option<std::sync::Arc<PreparationOperations>>,
    ) -> std::result::Result<InstanceStore<Initializing>, api::CaptureError> {
        InstanceStore::begin(self.stores(), input, owner, io)
    }

    /// Run a single initialization, resume or collection turn.
    pub fn initialize(
        &self,
        store: &mut InstanceStore<Initializing>,
        step: api::InitializationStep<'_>,
        budget: RemainingBudget,
    ) -> std::result::Result<SliceReport, api::CaptureError> {
        entry::SliceExecutor::initialize(self.stores(), store, step, budget)
    }

    /// Only complete, independently restored images can reach publication.
    pub fn capture(
        &self,
        store: InstanceStore<Initializing>,
        storage: &std::path::Path,
    ) -> std::result::Result<image::capture::VerifiedCapture, api::CaptureError> {
        let state = store.into_capture_state(self.stores())?;
        TemplateImage::capture(state, self.image_reader(), storage, |image, limit| {
            let mapping = image.map(self.stores(), |runtime, _| Ok(runtime.verification(limit)))?;
            Ok(mapping.into_memory())
        })
    }
}
