//! The state protected by one instance lock. The result, destination,
//! attached work and quota counters change in the same transaction.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use isoplane_contracts::{
    guest::result::{FutureError, ResultRecord},
    identity::{DispatchId, InstanceId},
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

pub(in crate::execution_engine) use callback::CompletionPort;
pub(super) use callback::Destination;
pub(in crate::execution_engine) use delivery::{OperationRead, Selection};
pub(in crate::execution_engine) use retention::{RetainedOperations, RetainedWork};

use super::{OperationIds, OperationLimit, PendingCapScope, PendingOperations};
#[cfg(any(test, feature = "test-util"))]
use super::{WakeTarget, INVALID_FUTURE};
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
        label: &'static str,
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

    fn label(self) -> &'static str {
        match self {
            Self::Guest(ticket) => ticket.kind.import().name(),
            Self::Control {
                signal: ControlSignal::Continuation,
                ..
            } => "dispatch_ready",
            Self::Control { .. } => "ctx_cancel",
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture { label, .. } => label,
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
#[derive(Clone)]
pub struct OperationNotice {
    instance: InstanceId,
    account: std::sync::Weak<OperationAccount>,
    key: OperationKey,
}

impl OperationNotice {
    fn new(account: &Arc<OperationAccount>, key: OperationKey) -> Self {
        Self {
            instance: account.instance,
            account: Arc::downgrade(account),
            key,
        }
    }

    pub(in crate::execution_engine) fn deliverable(&self) -> bool {
        self.account
            .upgrade()
            .is_some_and(|a| a.deliverable(self.key))
    }

    pub(in crate::execution_engine) fn instance(&self) -> InstanceId {
        self.instance
    }
}

/// A delivery keeps its byte charge through the consuming slice.
#[derive(Debug)]
pub struct Ready {
    _charge: ByteCharge,
    pub operation: OperationId,
    pub dispatch: DispatchId,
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
    // Handover changes the receiver. The original ticket still identifies
    // the task allowed to complete this operation.
    key: OperationKey,
    receiver: OperationOwner,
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
        self.kind().is_some_and(|kind| !kind.rearmable())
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

/// An instance can inherit waiting operations before it opens its own
/// callback. Bind its generation on first launch without losing that count.
/// The two coalesced control slots never consume the pending allowance.
#[derive(Default)]
struct Receiver {
    pending: u32,
    generation: Option<OperationGeneration>,
    continuation: Option<OperationId>,
    cancellation: Option<OperationId>,
}

struct OperationSet {
    closed: bool,
    receivers: HashMap<OperationOwner, Receiver>,
    retained: u32,
    entries: BTreeMap<OperationId, Operation>,
    ready: VecDeque<OperationId>,
}

impl OperationSet {
    fn new() -> Self {
        Self {
            closed: false,
            receivers: HashMap::new(),
            retained: 0,
            entries: BTreeMap::new(),
            ready: VecDeque::new(),
        }
    }

    fn find(&self, key: OperationKey) -> Option<&Operation> {
        self.entries.get(&key.id()).filter(|entry| entry.key == key)
    }

    fn pending(&self, key: OperationKey) -> bool {
        self.find(key).is_some_and(Operation::pending)
    }

    fn pending_total(&self) -> usize {
        self.entries.len() - self.ready.len()
    }

    fn has_undelivered(&self) -> bool {
        self.entries.values().any(|entry| {
            !matches!(entry.receiver, OperationOwner::Retained(_)) && entry.is_guest_work()
        })
    }

    fn bind(&mut self, owner: OperationOwner) -> Option<OperationGeneration> {
        if self.closed {
            return None;
        }
        let generation = &mut self.receivers.entry(owner).or_default().generation;
        if generation.is_none() {
            *generation = OperationGeneration::issue();
        }
        *generation
    }

    fn generation(&self, owner: OperationOwner) -> Option<OperationGeneration> {
        self.receivers.get(&owner)?.generation
    }

    fn finished_waiting(&mut self, owner: OperationOwner) {
        if let Some(receiver) = self.receivers.get_mut(&owner) {
            receiver.pending -= 1;
        }
    }

    /// Remove the complete record. The caller owns disposal or transfer
    /// of the returned value after unlocking the instance.
    fn remove(&mut self, id: OperationId) -> Option<Operation> {
        let entry = self.entries.remove(&id)?;
        if !entry.pending() {
            if let Some(offset) = self.ready.iter().position(|next| *next == id) {
                self.ready.remove(offset);
            }
        } else if !entry.is_control() {
            self.finished_waiting(entry.receiver);
        }
        match entry.key {
            OperationKey::Control {
                signal: ControlSignal::Continuation,
                generation,
                ..
            } => {
                if let Some(scope) = self
                    .receivers
                    .get_mut(&entry.receiver)
                    .filter(|scope| scope.generation == Some(generation))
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
    entry_limit: u32,
}

impl OperationAccount {
    pub(super) fn new(
        instance: InstanceId,
        ids: Arc<OperationIds>,
        limit: usize,
        entry_limit: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            instance,
            ids,
            inner: Mutex::new(OperationSet::new()),
            budget: ByteBudget::new(limit),
            entry_limit,
        })
    }

    pub(super) fn instance(&self) -> InstanceId {
        self.instance
    }

    pub(super) fn pending_total(&self) -> usize {
        self.inner.lock().pending_total()
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn pending_deadlines(&self) -> usize {
        self.inner
            .lock()
            .entries
            .values()
            .filter(|entry| entry.pending() && entry.kind() == Some(OperationKind::Deadline))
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

    fn commit(
        &self,
        key: OperationKey,
        result: ResultRecord,
        reservation: Option<ByteCharge>,
        mut delivery: Option<Box<dyn ResultDelivery>>,
    ) -> CompletionStatus {
        let mut state = self.inner.lock();
        let Some(entry) = state.entries.get_mut(&key.id()).filter(|op| op.key == key) else {
            return CompletionStatus::Stale;
        };
        if !entry.pending() {
            return CompletionStatus::Duplicate;
        }
        let cancel = matches!(result, ResultRecord::Err(FutureError::Cancelled));
        let payload = Payload::prepare(self, key, result, reservation, &mut delivery);
        let cancelled = if cancel { entry.task.take() } else { None };
        let mut wait = std::mem::replace(&mut entry.progress, Progress::Ready(payload));
        let receiver = entry.receiver;
        if !entry.is_control() {
            state.finished_waiting(receiver);
        }
        state.ready.push_back(key.id());
        drop(state);
        self.budget.changed.notify_waiters();
        wait.end_wait("ready");
        drop(cancelled);
        CompletionStatus::Accepted
    }

    fn discard(&self, key: OperationKey) -> bool {
        let mut state = self.inner.lock();
        if state.find(key).is_none() {
            return false;
        }
        let removed = state.remove(key.id());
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
            state.receivers.clear();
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
