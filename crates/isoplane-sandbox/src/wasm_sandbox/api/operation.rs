//! The execution owner injects a callback bound to one live scope.
//! Guest code sees only the operation number. It cannot construct a ticket.
use isoplane_contracts::{
    guest::{
        imports::HostImport,
        result::{FutureError, ResultRecord},
    },
    identity::{DispatchId, InstanceId},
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
    Dispatch {
        instance: InstanceId,
        dispatch: DispatchId,
    },
    Retained(InstanceId),
    Initialization(InstanceId),
}

impl OperationOwner {
    /// Delivery follows the current receiver, including work handed over to
    /// the instance or completed while preparing an image.
    pub fn dispatch(self) -> DispatchId {
        match self {
            Self::Dispatch { dispatch, .. } => dispatch,
            Self::Retained(_) => DispatchId::BACKGROUND,
            Self::Initialization(_) => DispatchId::NONE,
        }
    }

    pub fn instance(self) -> InstanceId {
        match self {
            Self::Dispatch { instance, .. }
            | Self::Retained(instance)
            | Self::Initialization(instance) => instance,
        }
    }
}

/// The operation determines how execution can retain, cancel and account for it.
/// Native readiness waits can be abandoned and rearmed by a later dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    /// Name resolution or a connection attempt.
    Socket,
    /// Waiting for a socket to become ready.
    SocketPoll,
    /// Waking the guest to poll a native timer.
    TimerPoll,
    /// Reading a dispatch's request body.
    UploadRead,
    /// Writing to a dispatch's response.
    ResponseWrite,
    #[cfg(feature = "rust-guests")]
    /// A guest deadline counted against the instance timer limit.
    Deadline,
    #[cfg(feature = "rust-guests")]
    /// An outbound HTTP request.
    Fetch,
    #[cfg(feature = "rust-guests")]
    /// Reading from an outbound HTTP response.
    BodyRead,
}

impl OperationKind {
    /// Attribute reactor work to its guest service in traces.
    pub fn import(self) -> HostImport {
        match self {
            Self::Socket | Self::SocketPoll => HostImport::SocketCall,
            Self::TimerPoll => HostImport::PollCall,
            Self::UploadRead => HostImport::ReqBodyRead,
            Self::ResponseWrite => HostImport::RespWrite,
            #[cfg(feature = "rust-guests")]
            Self::Deadline => HostImport::ClockDeadlineIn,
            #[cfg(feature = "rust-guests")]
            Self::Fetch => HostImport::HttpFetch,
            #[cfg(feature = "rust-guests")]
            Self::BodyRead => HostImport::HttpBodyRead,
        }
    }

    /// A later poll can recreate this wake without repeating a side effect.
    pub fn rearmable(self) -> bool {
        matches!(self, Self::SocketPoll | Self::TimerPoll)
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
    fn register(&self, kind: OperationKind) -> Result<OperationTicket, OperationError>;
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
    fn pending_deadlines(&self) -> usize;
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
