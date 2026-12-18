//! Number operations once per engine. A single instance account owns each
//! registration, its result, task and delivery order. A private initializer
//! uses the same state transitions in a separate directory.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use isoplane_contracts::{guest::result::ResultRecord, identity::InstanceId};
#[cfg(any(test, feature = "test-util"))]
use isoplane_sandbox::wasm_sandbox::ResultDelivery;
use isoplane_sandbox::wasm_sandbox::{
    ControlSignal, OperationGeneration, OperationId, OperationOwner, OperationTicket,
};

use super::state::index::ShardedMap;

mod account;
mod callback;
mod delivery;
mod payload;
pub(super) mod preparation;
mod retention;

#[cfg(any(test, feature = "test-util"))]
mod fixtures;
#[cfg(test)]
mod tests;

use account::{Operation, OperationAccount, OperationSet, Origin, PendingWait, Progress};
use payload::{ByteCharge, ReadSpace};

pub(super) use callback::{OperationAuthority, OperationReadiness};
pub(super) use delivery::{OperationRead, Selection};
pub use isoplane_contracts::guest::invocation::INSTANCE_WORK;
#[cfg(any(test, feature = "test-util"))]
pub use isoplane_contracts::guest::invocation::INVALID_FUTURE;
pub(super) use retention::{RetainedOperations, RetainedWork};

/// The address that issued an operation stays fixed through handover.
/// A control notification has no guest-issued ticket.
#[derive(Clone, Copy)]
struct OperationKey {
    id: OperationId,
    ticket: Option<OperationTicket>,
}

impl From<OperationTicket> for OperationKey {
    fn from(ticket: OperationTicket) -> Self {
        Self {
            id: ticket.id,
            ticket: Some(ticket),
        }
    }
}

/// The owner whose retained or pending future limit refused allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingCapScope {
    /// Outstanding work attributed to one dispatch.
    Dispatch,
    /// Retained entries shared by all work in an instance.
    Instance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// An allocation refused by a dispatch or retained-instance entry limit.
pub struct OperationLimit {
    /// Which ownership limit refused the operation.
    pub scope: PendingCapScope,
    /// Maximum entries allowed in that scope.
    pub limit: u32,
    /// Entries already occupying that scope.
    pub outstanding: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeTarget {
    /// The owning instance has a deliverable result.
    Instance(InstanceId),
    /// The future had no owner any more; the result is dropped.
    Orphan,
    /// Already completed; not a guest-visible event.
    Duplicate,
}

pub(crate) fn retained_entry_limit(
    native_handles: usize,
    pending_per_request: u32,
    requests: std::num::NonZeroU16,
) -> u32 {
    native_handles
        .saturating_add(usize::from(requests.get()).saturating_mul(pending_per_request as usize))
        .min(u32::MAX as usize) as u32
}

pub struct PendingOperations {
    next: AtomicU64,
    accounts: ShardedMap<InstanceId, Arc<OperationAccount>>,
    buffered_budget_bytes: usize,
}

impl PendingOperations {
    pub fn new(buffered_budget_bytes: usize) -> Self {
        Self {
            next: AtomicU64::new(1),
            accounts: ShardedMap::new(64),
            buffered_budget_bytes,
        }
    }

    fn account(&self, instance: InstanceId) -> Arc<OperationAccount> {
        self.accounts.get_or_insert_with(instance, || {
            OperationAccount::new(instance, self.buffered_budget_bytes)
        })
    }

    fn existing(&self, instance: InstanceId) -> Option<Arc<OperationAccount>> {
        self.accounts.with(&instance, Arc::clone)
    }

    pub(crate) fn set_entry_limit(&self, instance: InstanceId, limit: u32) {
        self.account(instance).inner.lock().entry_limit = limit;
    }

    fn issue(&self) -> Option<OperationId> {
        self.next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()
            .map(OperationId)
    }

    /// Registration, quota reservation and publication are a single
    /// transition under the account lock. No host task exists yet.
    fn register(
        &self,
        account: &OperationAccount,
        state: &mut OperationSet,
        dispatch: u64,
        limit: u32,
        import: &'static str,
        origin: impl FnOnce(OperationId) -> Origin,
    ) -> Result<OperationId, OperationLimit> {
        let instance_limit = OperationLimit {
            scope: PendingCapScope::Instance,
            limit: state.entry_limit,
            outstanding: state.retained,
        };
        if state.closed || state.retained >= state.entry_limit {
            return Err(instance_limit);
        }
        let outstanding = state.per_dispatch.get(&dispatch).copied().unwrap_or(0);
        if outstanding >= limit {
            return Err(OperationLimit {
                scope: PendingCapScope::Dispatch,
                limit,
                outstanding,
            });
        }
        let id = self.issue().ok_or(instance_limit)?;
        let trace = PendingWait {
            span: tracing::info_span!("host_future_wait",
                instance = %account.instance(), dispatch_id = dispatch, future_id = id.0, import,
                outcome = tracing::field::Empty),
            outcome: "discarded",
        };
        let entry = Operation {
            origin: origin(id),
            dispatch,
            import,
            progress: Progress::Pending(Some(trace)),
            task: None,
        };
        state.entries.insert(id, entry);
        state.retained += 1;
        *state.per_dispatch.entry(dispatch).or_default() += 1;
        Ok(id)
    }

    fn alloc_control(
        &self,
        account: &OperationAccount,
        state: &mut OperationSet,
        dispatch: u64,
        signal: ControlSignal,
        generation: OperationGeneration,
    ) -> Option<OperationId> {
        let owner = OperationOwner::Dispatch {
            instance: account.instance(),
            dispatch,
        };
        let bound = state
            .generations
            .get_mut(&owner)
            .filter(|bound| bound.id == generation)?;
        let (import, slot) = match signal {
            ControlSignal::Continuation => ("dispatch_ready", &mut bound.continuation),
            ControlSignal::Cancellation => ("ctx_cancel", &mut bound.cancellation),
            ControlSignal::Background => return None,
        };
        if let Some(id) = *slot {
            return Some(id);
        }
        let id = self.issue()?;
        *slot = Some(id);
        state.entries.insert(
            id,
            Operation {
                origin: Origin::Control { signal, generation },
                dispatch,
                import,
                progress: Progress::Pending(None),
                task: None,
            },
        );
        Some(id)
    }

    pub fn has_runnable(&self, instance: InstanceId) -> bool {
        self.has_result(instance, Selection::Foreground)
    }

    pub(crate) fn has_background_ready(&self, instance: InstanceId) -> bool {
        self.has_result(instance, Selection::Background)
    }

    #[cfg(feature = "rust-guests")]
    pub fn pending_for_import(&self, instance: InstanceId, import: &str) -> usize {
        self.existing(instance).map_or(0, |account| {
            account
                .inner
                .lock()
                .entries
                .values()
                .filter(|entry| entry.pending() && entry.import == import)
                .count()
        })
    }

    pub fn pending_total(&self, instance: InstanceId) -> usize {
        self.existing(instance).map_or(0, |account| {
            let state = account.inner.lock();
            state.entries.len() - state.ready.len()
        })
    }

    /// Remove only this instance from the directory before cancelling its
    /// tasks. A late callback still points to its original, closed account.
    pub fn release_instance(&self, instance: InstanceId) {
        if let Some(account) = self.accounts.remove(&instance) {
            account.close();
        }
    }
}

/// A delivery keeps its byte charge through the consuming slice.
#[derive(Debug)]
pub struct Ready {
    _charge: ByteCharge,
    pub future: u64,
    pub dispatch: u64,
    pub result: ResultRecord,
    pub waited: Option<std::time::Duration>,
}
