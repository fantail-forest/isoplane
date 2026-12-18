//! The execution owner injects a callback bound to one live scope.
//! Guest code sees only the operation number. It cannot construct a ticket.
use isoplane_contracts::{
    guest::result::{FutureError, ResultRecord},
    identity::InstanceId,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::AbortHandle;

/// A guest-visible operation number. Zero is reserved for a refused launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OperationId(pub u64);

impl From<u64> for OperationId {
    fn from(id: u64) -> Self {
        Self(id)
    }
}

/// One lifetime of an execution scope, distinct even across private initializers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationGeneration(u64);

impl OperationGeneration {
    /// Exhaustion refuses new work. A generation must never wrap.
    pub fn issue() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()
            .map(Self)
    }
}

/// Authority granted by the caller at guest entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OperationOwner {
    Dispatch { instance: InstanceId, dispatch: u64 },
    Retained(InstanceId),
    Initialization(InstanceId),
}

impl OperationOwner {
    pub fn instance(self) -> InstanceId {
        match self {
            Self::Dispatch { instance, .. }
            | Self::Retained(instance)
            | Self::Initialization(instance) => instance,
        }
    }
}

/// A poll may be abandoned safely when a new dispatch can recreate its wake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    Task,
    UploadRead,
    ResponseWrite,
    RearmablePoll,
}

impl OperationKind {
    /// Resolve the stream lifetime at the ABI boundary. A handover can
    /// preserve a producer but cannot move its original request streams.
    pub fn for_import(import: &str) -> Self {
        match import {
            "req_body_read" => Self::UploadRead,
            "resp_write" => Self::ResponseWrite,
            _ => Self::Task,
        }
    }
}

/// Snapshot the original owner. Handing work to the instance changes delivery
/// but does not grant another dispatch the right to complete this operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationTicket {
    pub id: OperationId,
    pub owner: OperationOwner,
    pub generation: OperationGeneration,
    pub kind: OperationKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionStatus {
    Accepted,
    Duplicate,
    Stale,
}

/// An error before registration produces no wake. Once registered, failures
/// carry their cause to the owning guest using its existing result encoding.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OperationError {
    #[error("operation scope was revoked")]
    Cancelled,
    #[error("operation allowance exhausted")]
    Quota,
    #[error("result exceeds byte allowance")]
    BufferLimit,
    #[error("operation denied: {0}")]
    Denied(String),
    #[error("request stream failed: {0}")]
    Stream(String),
    #[cfg(feature = "rust-guests")]
    #[error("outbound network failed: {0}")]
    Network(String),
    #[error("host operation failed: {0}")]
    HostFailure(String),
    #[cfg(feature = "rust-guests")]
    #[error("body no longer available")]
    NotFound,
}

impl From<FutureError> for OperationError {
    fn from(error: FutureError) -> Self {
        match error {
            FutureError::Cancelled => Self::Cancelled,
            FutureError::BufferLimit => Self::BufferLimit,
            FutureError::Denied(reason) => Self::Denied(reason),
            FutureError::Io(reason) => Self::HostFailure(reason),
            #[cfg(feature = "rust-guests")]
            FutureError::NotFound => Self::NotFound,
        }
    }
}

impl From<OperationError> for FutureError {
    fn from(error: OperationError) -> Self {
        match error {
            OperationError::Cancelled => Self::Cancelled,
            OperationError::Quota | OperationError::BufferLimit => Self::BufferLimit,
            OperationError::Denied(reason) => Self::Denied(reason),
            OperationError::HostFailure(reason) | OperationError::Stream(reason) => {
                Self::Io(reason)
            }
            #[cfg(feature = "rust-guests")]
            OperationError::Network(reason) => Self::Io(reason),
            #[cfg(feature = "rust-guests")]
            OperationError::NotFound => Self::NotFound,
        }
    }
}

/// Addressed to the trusted owner of a completion port. Control events never
/// draw from the guest launch allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlSignal {
    Continuation,
    Cancellation,
    Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalResult {
    ControlId(OperationId),
    BackgroundRequested,
    Inactive,
}

/// Execution owns registration, attachment, result retention and wake delivery.
/// None of these calls may enter the guest. Control signals use separate capacity.
#[async_trait::async_trait]
pub trait OperationCompletion: Send + Sync + 'static {
    fn register(
        &self,
        kind: OperationKind,
        import: &'static str,
    ) -> Result<OperationTicket, OperationError>;
    fn attach(&self, ticket: OperationTicket, task: AbortHandle) -> CompletionStatus;
    fn ready(&self, ticket: OperationTicket, result: OperationResult) -> CompletionStatus;
    fn signal(&self, signal: ControlSignal) -> SignalResult;
    /// A guest can release a number on this live instance. Host tasks must
    /// present the full original ticket to discard their own result.
    fn discard_id(&self, id: OperationId) -> CompletionStatus;
    /// Wait only after input is available. The grant may be smaller than requested.
    async fn reserve_read(
        &self,
        ticket: OperationTicket,
        max_bytes: usize,
    ) -> Result<Box<dyn ReadReservation>, OperationError>;
    /// Explicit disposition suppresses even a ready result until it is taken.
    fn discard(&self, ticket: OperationTicket) -> CompletionStatus;
    fn pending(&self, ticket: OperationTicket) -> bool;
    #[cfg(feature = "rust-guests")]
    fn pending_for_import(&self, import: &'static str) -> usize;
}

/// Commit when execution takes the result. Dropping an uncommitted delivery
/// returns its consumed prefix to the source unless the stream has closed.
pub trait ResultDelivery: Send {
    fn delivered(&mut self);
}

/// The payload and any reversible change made while producing it.
pub struct OperationValue {
    pub bytes: Vec<u8>,
    pub delivery: Option<Box<dyn ResultDelivery>>,
}

pub type OperationResult = Result<OperationValue, OperationError>;

impl OperationValue {
    /// Keep the provider cause until execution commits the result to its ABI.
    pub(in crate::wasm_sandbox) fn stream(record: ResultRecord) -> OperationResult {
        match record {
            ResultRecord::Err(FutureError::Io(reason)) => Err(OperationError::Stream(reason)),
            other => Self::from_record(other),
        }
    }

    pub fn from_record(record: ResultRecord) -> OperationResult {
        match record {
            ResultRecord::Ok(bytes) => Ok(Self {
                bytes,
                delivery: None,
            }),
            ResultRecord::Err(error) => Err(error.into()),
        }
    }
}

/// A single byte grant. Completing consumes it, so it cannot be transferred
/// to a different ticket or used for more than one read.
pub trait ReadReservation: Send {
    fn bytes(&self) -> usize;
    fn complete(self: Box<Self>, value: OperationResult) -> CompletionStatus;
}

/// The sandbox end of a launched operation. All reports use its original ticket.
#[derive(Clone)]
pub(in crate::wasm_sandbox) struct Operation {
    pub(crate) context: super::OperationContext,
    ticket: OperationTicket,
}
impl Operation {
    pub(in crate::wasm_sandbox) fn begin(
        context: super::OperationContext,
        import: &'static str,
    ) -> Result<Self, OperationError> {
        let ticket = context
            .operations
            .register(OperationKind::for_import(import), import)?;
        Ok(Self { context, ticket })
    }
    pub(in crate::wasm_sandbox) fn id(&self) -> u64 {
        self.ticket.id.0
    }
    pub(in crate::wasm_sandbox) fn complete(&self, result: ResultRecord) -> u64 {
        self.settle(OperationValue::from_record(result))
    }
    pub(in crate::wasm_sandbox) fn settle(&self, result: OperationResult) -> u64 {
        self.context.operations.ready(self.ticket, result);
        self.id()
    }
    pub(in crate::wasm_sandbox) fn spawn(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> AbortHandle {
        let handle = self.context.spawn(task).abort_handle();
        self.context.operations.attach(self.ticket, handle.clone());
        handle
    }
    pub(in crate::wasm_sandbox) async fn reserve_read(
        &self,
        available: usize,
    ) -> Result<Box<dyn ReadReservation>, isoplane_contracts::guest::result::FutureError> {
        self.context
            .operations
            .reserve_read(self.ticket, available)
            .await
            .map_err(FutureError::from)
    }
}
