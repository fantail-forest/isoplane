//! The state protected by one instance lock. The result, destination,
//! attached work and quota counters change in the same transaction.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use isoplane_contracts::{
    guest::result::{FutureError, ResultRecord},
    identity::InstanceId,
};
use isoplane_sandbox::wasm_sandbox::{
    CompletionStatus, ControlSignal, OperationGeneration, OperationId, OperationKind,
    OperationOwner, OperationTicket, ResultDelivery,
};
use parking_lot::Mutex;

mod callback;
mod delivery;
#[cfg(any(test, feature = "test-util"))]
mod fixtures;
mod payload;
mod registration;
mod retention;
#[cfg(test)]
mod tests;

pub(in crate::execution_engine) use callback::{OperationAuthority, OperationReadiness};
pub(in crate::execution_engine) use delivery::{OperationRead, Selection};
pub(in crate::execution_engine) use retention::{RetainedOperations, RetainedWork};

#[cfg(any(test, feature = "test-util"))]
use super::INVALID_FUTURE;
use super::{
    OperationIds, OperationLimit, PendingCapScope, PendingOperations, WakeTarget, INSTANCE_WORK,
};
use payload::{ByteBudget, ByteCharge, Payload, ReadSpace};

/// Producer identity is immutable even when a foreground operation is
/// transferred to the retained queue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OperationKey {
    Guest(OperationTicket),
    Control {
        id: OperationId,
        signal: ControlSignal,
        generation: OperationGeneration,
    },
    #[cfg(any(test, feature = "test-util"))]
    Fixture {
        id: OperationId,
        kind: OperationKind,
    },
}

impl OperationKey {
    fn id(self) -> OperationId {
        match self {
            Self::Guest(ticket) => ticket.id,
            Self::Control { id, .. } => id,
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture { id, .. } => id,
        }
    }

    fn ticket(self) -> Option<OperationTicket> {
        match self {
            Self::Guest(ticket) => Some(ticket),
            _ => None,
        }
    }
}

impl From<OperationTicket> for OperationKey {
    fn from(ticket: OperationTicket) -> Self {
        Self::Guest(ticket)
    }
}

/// The scheduler can route a wake without access to the producer ticket,
/// buffered result, or task. The registry checks the original key.
#[derive(Clone, Copy)]
pub struct OperationNotice {
    instance: InstanceId,
    key: OperationKey,
}

impl OperationNotice {
    pub(in crate::execution_engine) fn instance(&self) -> InstanceId {
        self.instance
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

struct AttachedTask(tokio::task::AbortHandle);

impl Drop for AttachedTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct PendingWait {
    span: tracing::Span,
    outcome: &'static str,
}

impl Drop for PendingWait {
    fn drop(&mut self) {
        self.span.record("outcome", self.outcome);
    }
}

enum Progress {
    Pending(Option<PendingWait>),
    Ready(Payload),
}

impl Progress {
    fn end_wait(&mut self, reason: &'static str) {
        if let Self::Pending(Some(trace)) = self {
            trace.outcome = reason;
        }
    }
}

struct Operation {
    key: OperationKey,
    dispatch: u64,
    #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
    import: &'static str,
    progress: Progress,
    task: Option<AttachedTask>,
}

impl Operation {
    fn is_control(&self) -> bool {
        matches!(self.key, OperationKey::Control { .. })
    }

    fn kind(&self) -> Option<OperationKind> {
        match self.key {
            OperationKey::Guest(ticket) => Some(ticket.kind),
            OperationKey::Control { .. } => None,
            #[cfg(any(test, feature = "test-util"))]
            OperationKey::Fixture { kind, .. } => Some(kind),
        }
    }

    fn is_guest_work(&self) -> bool {
        self.kind()
            .is_some_and(|kind| kind != OperationKind::RearmablePoll)
    }

    fn pending(&self) -> bool {
        matches!(self.progress, Progress::Pending(_))
    }

    fn cancel(mut self) {
        self.progress.end_wait("cancelled");
        // Dropping the attachment and any uncommitted delivery can call
        // back into the account. Call only after detaching the record.
    }
}

/// The cancellation ID is stable for the dispatch lifetime. A continuation
/// can rearm after delivery. Neither slot counts against guest limits.
struct OwnerGeneration {
    id: OperationGeneration,
    continuation: Option<OperationId>,
    cancellation: Option<OperationId>,
}

struct OperationSet {
    closed: bool,
    generations: HashMap<OperationOwner, OwnerGeneration>,
    entry_limit: u32,
    retained: u32,
    entries: BTreeMap<OperationId, Operation>,
    ready: VecDeque<OperationId>,
    per_dispatch: HashMap<u64, u32>,
}

impl OperationSet {
    fn new() -> Self {
        Self {
            closed: false,
            generations: HashMap::new(),
            entry_limit: super::retained_entry_limit(
                isoplane_sandbox::wasm_sandbox::GuestResourceLimits::default().native_handles,
                isoplane_contracts::config::Limits::default().pending_futures_per_dispatch,
                crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
            ),
            retained: 0,
            entries: BTreeMap::new(),
            ready: VecDeque::new(),
            per_dispatch: HashMap::new(),
        }
    }

    fn find(&self, key: OperationKey) -> Option<&Operation> {
        self.entries.get(&key.id()).filter(|entry| entry.key == key)
    }

    fn pending(&self, key: OperationKey) -> bool {
        self.find(key).is_some_and(Operation::pending)
    }

    fn has_undelivered(&self) -> bool {
        self.entries
            .values()
            .any(|entry| entry.dispatch != INSTANCE_WORK && entry.is_guest_work())
    }

    fn finished_waiting(&mut self, dispatch: u64) {
        if let Some(count) = self.per_dispatch.get_mut(&dispatch) {
            *count -= 1;
        }
    }

    /// Remove the complete record. The caller owns disposal or transfer
    /// of the returned value after unlocking the instance.
    fn remove(&mut self, instance: InstanceId, id: OperationId) -> Option<Operation> {
        let entry = self.entries.remove(&id)?;
        if !entry.pending() {
            if let Some(offset) = self.ready.iter().position(|next| *next == id) {
                self.ready.remove(offset);
            }
        } else if !entry.is_control() {
            self.finished_waiting(entry.dispatch);
        }
        match entry.key {
            OperationKey::Control {
                signal: ControlSignal::Continuation,
                generation,
                ..
            } => {
                let owner = OperationOwner::Dispatch {
                    instance,
                    dispatch: entry.dispatch,
                };
                if let Some(scope) = self
                    .generations
                    .get_mut(&owner)
                    .filter(|scope| scope.id == generation)
                {
                    scope.continuation = None;
                }
            }
            OperationKey::Control { .. } => {}
            _ => self.retained -= 1,
        }
        Some(entry)
    }
}

pub(super) struct OperationAccount {
    instance: InstanceId,
    ids: Arc<OperationIds>,
    inner: Mutex<OperationSet>,
    budget: Arc<ByteBudget>,
}

impl OperationAccount {
    pub(super) fn new(instance: InstanceId, ids: Arc<OperationIds>, limit: usize) -> Arc<Self> {
        Arc::new(Self {
            instance,
            ids,
            inner: Mutex::new(OperationSet::new()),
            budget: ByteBudget::new(limit),
        })
    }

    fn instance(&self) -> InstanceId {
        self.instance
    }

    pub(super) fn set_entry_limit(&self, limit: u32) {
        self.inner.lock().entry_limit = limit;
    }

    pub(super) fn pending_total(&self) -> usize {
        let state = self.inner.lock();
        state.entries.len() - state.ready.len()
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn pending_for_import(&self, import: &str) -> usize {
        self.inner
            .lock()
            .entries
            .values()
            .filter(|entry| entry.pending() && entry.import == import)
            .count()
    }

    fn attach(&self, key: OperationKey, task: tokio::task::AbortHandle) -> CompletionStatus {
        // A late attachment is always aborted outside the lock.
        let task = AttachedTask(task);
        let mut state = self.inner.lock();
        match state.entries.get_mut(&key.id()) {
            Some(entry) if entry.key == key => {
                if entry.pending() && entry.task.is_none() {
                    entry.task = Some(task);
                    CompletionStatus::Accepted
                } else {
                    CompletionStatus::Duplicate
                }
            }
            _ => CompletionStatus::Stale,
        }
    }

    fn complete(
        &self,
        key: OperationKey,
        result: ResultRecord,
        reservation: Option<ByteCharge>,
        mut delivery: Option<Box<dyn ResultDelivery>>,
    ) -> WakeTarget {
        let mut state = self.inner.lock();
        let Some(entry) = state.entries.get_mut(&key.id()).filter(|op| op.key == key) else {
            return WakeTarget::Orphan;
        };
        if !entry.pending() {
            return WakeTarget::Duplicate;
        }
        let cancel = matches!(result, ResultRecord::Err(FutureError::Cancelled));
        let payload = Payload::prepare(self, key, result, reservation, &mut delivery);
        let cancelled = if cancel { entry.task.take() } else { None };
        let mut wait = std::mem::replace(&mut entry.progress, Progress::Ready(payload));
        let dispatch = entry.dispatch;
        if !entry.is_control() {
            state.finished_waiting(dispatch);
        }
        state.ready.push_back(key.id());
        drop(state);
        self.budget.changed.notify_waiters();
        wait.end_wait("ready");
        drop(cancelled);
        WakeTarget::Instance(self.instance)
    }

    fn discard(&self, key: OperationKey) -> bool {
        let mut state = self.inner.lock();
        if state.find(key).is_none() {
            return false;
        }
        let removed = state.remove(self.instance, key.id());
        drop(state);
        self.cancel(removed)
    }

    fn cancel(&self, removed: Option<Operation>) -> bool {
        let Some(entry) = removed else {
            return false;
        };
        self.budget.changed.notify_waiters();
        entry.cancel();
        true
    }

    pub(super) fn close(&self) {
        let entries = {
            let mut state = self.inner.lock();
            state.closed = true;
            state.generations.clear();
            state.per_dispatch.clear();
            state.ready.clear();
            state.retained = 0;
            std::mem::take(&mut state.entries)
        };
        self.budget.changed.notify_waiters();
        for operation in entries.into_values() {
            operation.cancel();
        }
    }
}
