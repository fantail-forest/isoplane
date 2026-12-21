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
pub(super) use capture::InitializationRecord;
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
pub(super) use slice::Interruption;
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
