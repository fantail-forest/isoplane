//! The execution owner injects a callback bound to one live scope.
//! Guest code sees only the operation number. It cannot construct a ticket.
use isoplane_contracts::{guest::result::ResultRecord, identity::InstanceId};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::AbortHandle;

/// A guest-visible operation number. Zero is reserved for a refused launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    RearmablePoll,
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

/// Launch failed before starting a task. No wake will follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OperationError {
    #[error("operation scope was revoked")]
    Cancelled,
    #[error("operation allowance exhausted")]
    Quota,
}

/// Execution owns registration, attachment, result retention and wake delivery.
/// None of these calls may enter the guest. Control signals use separate capacity.
#[async_trait::async_trait]
pub trait OperationCompletion: Send + Sync + 'static {
    fn reserve(
        &self,
        kind: OperationKind,
        import: &'static str,
    ) -> Result<OperationTicket, OperationError>;
    fn attach(&self, ticket: OperationTicket, task: AbortHandle) -> CompletionStatus;
    fn complete(&self, ticket: OperationTicket, result: ResultRecord) -> CompletionStatus;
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
    pub result: ResultRecord,
    pub delivery: Option<Box<dyn ResultDelivery>>,
}

/// A single byte grant. Completing consumes it, so it cannot be transferred
/// to a different ticket or used for more than one read.
pub trait ReadReservation: Send {
    fn bytes(&self) -> usize;
    fn complete(self: Box<Self>, value: OperationValue) -> CompletionStatus;
}

/// The sandbox end of a launched operation. All reports use its original ticket.
#[derive(Clone)]
pub struct Operation {
    pub(crate) context: super::OperationContext,
    ticket: OperationTicket,
}
impl Operation {
    pub fn begin(
        context: super::OperationContext,
        import: &'static str,
    ) -> Result<Self, OperationError> {
        let ticket = context.operations.reserve(OperationKind::Task, import)?;
        Ok(Self { context, ticket })
    }
    pub fn id(&self) -> u64 {
        self.ticket.id.0
    }
    pub fn complete(&self, result: ResultRecord) -> u64 {
        self.context.operations.complete(self.ticket, result);
        self.id()
    }
    pub fn spawn(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> AbortHandle {
        let handle = self.context.spawn(task).abort_handle();
        self.context.operations.attach(self.ticket, handle.clone());
        handle
    }
    pub async fn reserve_read(
        &self,
        available: usize,
    ) -> Result<Box<dyn ReadReservation>, isoplane_contracts::guest::result::FutureError> {
        use isoplane_contracts::guest::result::FutureError;
        self.context
            .operations
            .reserve_read(self.ticket, available)
            .await
            .map_err(|error| match error {
                OperationError::Quota => FutureError::BufferLimit,
                OperationError::Cancelled => FutureError::Cancelled,
            })
    }
}
