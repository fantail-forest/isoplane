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
pub trait OperationCompletion: Send + Sync + 'static {
    fn reserve(
        &self,
        kind: OperationKind,
        import: &'static str,
    ) -> Result<OperationTicket, OperationError>;
    fn attach(&self, ticket: OperationTicket, task: AbortHandle) -> CompletionStatus;
    fn complete(&self, ticket: OperationTicket, result: ResultRecord) -> CompletionStatus;
    /// Explicit disposition suppresses even a ready result until it is taken.
    fn discard(&self, ticket: OperationTicket) -> CompletionStatus;
    fn pending(&self, ticket: OperationTicket) -> bool;
    #[cfg(feature = "rust-guests")]
    fn pending_for_import(&self, import: &'static str) -> usize;
}
