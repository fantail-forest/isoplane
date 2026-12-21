/// One invocation of a declared import.
#[derive(Debug)]
pub struct GuestImport<'a> {
    /// The service bound by the linker.
    pub import: isoplane_contracts::guest::imports::HostImport,
    /// The guest input borrowed for this call. Empty for imports that take only scalars.
    pub payload: &'a [u8],
    /// Non-buffer scalar arguments in declaration order.
    pub scalars: [u64; 3],
}

/// The guest-facing adapter installed on a store. Serving and initialization
/// provide distinct implementations and capability sets.
pub trait PlatformServices: Send + 'static {
    /// Restore template resource identities before guest code runs, preserving already-owned
    /// resources when rebinding the same template after Store destruction.
    fn restore_prepared_resources(
        &mut self,
        resources: &isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<(), BindingError> {
        if resources == &isoplane_contracts::guest::native_io::PreparedResources::default() {
            Ok(())
        } else {
            Err(BindingError::Unsupported("prepared native resources"))
        }
    }

    /// Per-instance linear-memory ceiling, bounded by the engine capacity.
    /// None uses the engine capacity.
    fn memory_limit_bytes(&self) -> Option<u64> {
        None
    }

    /// Perform a nonblocking native resource operation for this instance.
    /// Hosts without native readiness support refuse the operation explicitly.
    fn native_io(
        &mut self,
        _request: crate::wasm_sandbox::platform::NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        Err(isoplane_contracts::guest::native_io::Error::Unsupported(
            "native I/O host binding",
        ))
    }

    /// Launch without waiting. Only an accepted launch has a wake ID.
    fn call_future(&mut self, call: GuestImport<'_>) -> Option<OperationId>;

    /// A synchronous import. Returns the raw result, 0 for void. Runs inside
    /// the dispatch's CPU budget on the execution-pool thread.
    fn call_sync(&mut self, call: GuestImport<'_>) -> i64;

    /// An import whose `(ptr, cap)` pair is an out-buffer. The host writes
    /// into `out`, a host-side buffer the engine copies into linear memory
    /// afterwards, and returns the value's full length or a typed refusal.
    /// The default refuses unsupported fill operations.
    fn call_fill(&mut self, call: GuestImport<'_>, _out: &mut [u8]) -> Result<i64, BindingError> {
        Err(BindingError::Unsupported(call.import.name()))
    }

    /// The coarse clock sampled at slice entry and after future-returning imports.
    /// Serving bindings keep this value fixed throughout their slice.
    fn slice_clock_ms(&self) -> u64;

    /// The engine is entering the guest for a slice.
    ///
    /// The serving binding fixes exposed clock, timer and cancellation observations
    /// at this boundary. Native socket readiness and DNS results may change during
    /// the slice; this does not snapshot every I/O observation.
    fn begin_slice(&mut self);

    /// The guest has returned from a slice. Anything that changed while it ran
    /// and that it should learn of, such as its cancellation, is delivered from
    /// here, so it reaches the guest no sooner than its next slice.
    fn end_slice(&mut self);

    /// The dispatch crossed B. Called from the epoch deadline callback on the
    /// execution-pool thread with the guest suspended at a back-edge, once per
    /// slice. The host completes the dispatch's cancellation future and
    /// poisons its imports so every later call returns `Cancelled`. Must not
    /// re-enter the guest. The default offers no grace, so every over-budget
    /// dispatch takes the hard trap at B+G.
    fn enter_grace(&mut self) {}
}

/// A synchronous binding refusal that the engine converts into a guest trap.
#[derive(Debug, thiserror::Error)]
pub enum BindingError {
    /// The execution context cannot perform this operation.
    #[error("unsupported host binding: {0}")]
    Unsupported(&'static str),
    /// The guest supplied invalid arguments for an operation.
    #[error("invalid host binding request: {0}")]
    InvalidRequest(&'static str),
    /// The host could not obtain secure entropy for this draw.
    #[error("host entropy unavailable: {0}")]
    Entropy(#[source] std::io::Error),
}

/// Fallible initialization operations under explicit host capability policy.
pub trait InitializationBindings: Send + 'static {
    /// Whether this application initialization can obtain fresh host entropy.
    /// Shared runtime baselines refuse it because their captured state is reused by applications.
    fn permits_entropy(&self) -> bool {
        false
    }
    /// Whether this context admits asynchronous native capabilities.
    fn permits_io(&self) -> bool {
        false
    }
    /// Execute a nonblocking native operation under preparation's outbound policy.
    fn native_io(
        &mut self,
        _request: crate::wasm_sandbox::platform::NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        Err(isoplane_contracts::guest::native_io::Error::Denied(
            "initialization I/O is disabled".into(),
        ))
    }
    /// Frozen preparation clock advanced at each returned slice.
    fn slice_clock_ms(&self) -> u64 {
        0
    }

    /// The engine is entering the guest for a slice; see
    /// [`PlatformServices::begin_slice`].
    fn begin_slice(&mut self);

    /// Application memory ceiling during initialization; None uses engine capacity.
    fn memory_limit_bytes(&self) -> Option<u64> {
        None
    }

    /// Answer an init-visible scalar operation or return a typed refusal.
    fn call_sync(&mut self, call: GuestImport<'_>) -> Result<i64, BindingError>;
    /// Fill an init-visible output buffer, returning its full logical length.
    fn call_fill(&mut self, call: GuestImport<'_>, out: &mut [u8]) -> Result<i64, BindingError>;
}

/// Propagate execution accounting across spawned platform work.
pub mod task;

mod operation;
pub use operation::{
    CompletionStatus, ControlSignal, OperationCompletion, OperationError, OperationGeneration,
    OperationId, OperationKind, OperationOwner, OperationResult, OperationTicket, SignalResult,
};

mod buffers;
pub(in crate::wasm_sandbox) use buffers::RetainedBytes;
mod context;
pub(in crate::wasm_sandbox) use context::{NativeIo, NativeReactor};
pub use context::{OperationContext, OperationServices};

#[cfg(feature = "rust-guests")]
pub(super) use context::Registration;
pub(super) use context::{Operation, OperationExecutor, ReactorWork};
pub use operation::{OperationValue, ReadReservation, ResultDelivery};

mod module;
pub use super::admission::AdmittedModule;
pub use module::{AdmissionFault, ModuleInput, ModuleProfile, ModulePurpose};

mod network;
pub use super::platform::PreparationOperations;
pub use network::{
    AdditionalDestinations, DenyReason, DestinationPolicy, LocalDevelopmentDestinations,
    NetworkAuthority, NetworkLimits, PreparationConnections, PreparationNetwork,
    PublicDestinations,
};
mod connector;
pub use connector::{ConnectionOwner, Connector, DnsError, Resolver};

mod capture;
pub use capture::{
    CaptureError, InitializationStep, InitializationTurn, PreparationCompletion, PreparationId,
};

pub use super::image::application::ApplicationInitialization;
pub use super::runtime::{RuntimeCode, RuntimeInitialization};

mod budget;
pub use budget::InitializationBudget;

#[cfg(feature = "local-debug")]
mod debug;
#[cfg(feature = "local-debug")]
pub use debug::{DebugCapability, DebugFault, DebugModule, DebugStop, DEBUG_BUDGET_MS};

mod activation;
pub use super::abi::{GuestFailure, GuestTrap};
mod slice;
pub use super::entry::SlicePermit;
pub use activation::{ActivationDiagnostic, ActivationError, ExecutableLease, StoreRequest};
pub use slice::{
    BudgetEnd, Completion, EntryError, ExecutionLimit, Metering, RemainingBudget, SliceEntry,
    SliceReport,
};

#[cfg(feature = "rust-guests")]
/// Reads an owned HTTP response without exposing the transport implementation.
#[async_trait::async_trait]
pub trait ResponseBody: Send + 'static {
    /// Wait for data or terminal status before reserving result bytes.
    /// This does not consume a byte of the response.
    async fn available(&mut self) -> Result<usize, FetchError>;

    /// Reads at most `max_len` bytes, or the next available chunk when zero.
    /// EOF and transport errors end the body.
    async fn read(
        &mut self,
        max_len: usize,
    ) -> Result<isoplane_contracts::guest::result::BodyChunk, FetchError>;
}

#[cfg(feature = "rust-guests")]
mod http;
#[cfg(feature = "rust-guests")]
pub use http::{FetchError, HttpTransport, OutboundBody, OutboundRequest, OutboundResponse};
