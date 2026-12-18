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

use super::{
    payload::{ByteBudget, ByteCharge, Payload},
    OperationKey, WakeTarget, INSTANCE_WORK,
};

pub(super) struct AttachedTask(pub(super) tokio::task::AbortHandle);

impl Drop for AttachedTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub(super) struct PendingWait {
    pub(super) span: tracing::Span,
    pub(super) outcome: &'static str,
}

impl Drop for PendingWait {
    fn drop(&mut self) {
        self.span.record("outcome", self.outcome);
    }
}

pub(super) enum Progress {
    Pending(Option<PendingWait>),
    Ready(Payload),
}

impl Progress {
    pub(super) fn end_wait(&mut self, reason: &'static str) {
        if let Self::Pending(Some(trace)) = self {
            trace.outcome = reason;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Origin {
    Guest(OperationTicket),
    Control {
        signal: ControlSignal,
        generation: OperationGeneration,
    },
    #[cfg(any(test, feature = "test-util"))]
    Fixture(OperationKind),
}

pub(super) struct Operation {
    pub(super) origin: Origin,
    pub(super) dispatch: u64,
    pub(super) import: &'static str,
    pub(super) progress: Progress,
    pub(super) task: Option<AttachedTask>,
}

impl Operation {
    pub(super) fn ticket(&self) -> Option<OperationTicket> {
        match self.origin {
            Origin::Guest(ticket) => Some(ticket),
            _ => None,
        }
    }

    pub(super) fn is_control(&self) -> bool {
        matches!(self.origin, Origin::Control { .. })
    }

    pub(super) fn is_guest_work(&self) -> bool {
        match self.origin {
            Origin::Guest(ticket) => ticket.kind == OperationKind::Task,
            Origin::Control { .. } => false,
            #[cfg(any(test, feature = "test-util"))]
            Origin::Fixture(kind) => kind == OperationKind::Task,
        }
    }

    pub(super) fn pending(&self) -> bool {
        matches!(self.progress, Progress::Pending(_))
    }

    pub(super) fn cancel(mut self) {
        self.progress.end_wait("cancelled");
        // Dropping the attachment and any uncommitted delivery can call
        // back into the account. Call only after detaching the record.
    }
}

/// The cancellation ID is stable for the dispatch lifetime. A continuation
/// can rearm after delivery. Neither slot counts against guest limits.
pub(super) struct OwnerGeneration {
    pub(super) id: OperationGeneration,
    pub(super) continuation: Option<OperationId>,
    pub(super) cancellation: Option<OperationId>,
}

pub(super) struct OperationSet {
    pub(super) closed: bool,
    pub(super) generations: HashMap<OperationOwner, OwnerGeneration>,
    pub(super) entry_limit: u32,
    pub(super) retained: u32,
    pub(super) entries: BTreeMap<OperationId, Operation>,
    pub(super) ready: VecDeque<OperationId>,
    pub(super) per_dispatch: HashMap<u64, u32>,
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

    pub(super) fn find(&self, key: OperationKey) -> Option<&Operation> {
        self.entries
            .get(&key.id)
            .filter(|entry| entry.ticket() == key.ticket)
    }

    pub(super) fn pending(&self, key: OperationKey) -> bool {
        self.find(key).is_some_and(Operation::pending)
    }

    pub(super) fn has_undelivered(&self) -> bool {
        self.entries
            .values()
            .any(|entry| entry.dispatch != INSTANCE_WORK && entry.is_guest_work())
    }

    pub(super) fn finished_waiting(&mut self, dispatch: u64) {
        if let Some(count) = self.per_dispatch.get_mut(&dispatch) {
            *count -= 1;
        }
    }

    /// Remove the complete record. The caller owns disposal or transfer
    /// of the returned value after unlocking the instance.
    pub(super) fn remove(&mut self, instance: InstanceId, id: OperationId) -> Option<Operation> {
        let entry = self.entries.remove(&id)?;
        if !entry.pending() {
            if let Some(offset) = self.ready.iter().position(|next| *next == id) {
                self.ready.remove(offset);
            }
        } else if !entry.is_control() {
            self.finished_waiting(entry.dispatch);
        }
        match entry.origin {
            Origin::Control {
                signal: ControlSignal::Continuation,
                generation,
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
            Origin::Control { .. } => {}
            _ => self.retained -= 1,
        }
        Some(entry)
    }
}

pub(super) struct OperationAccount {
    instance: InstanceId,
    pub(super) inner: Mutex<OperationSet>,
    pub(super) budget: Arc<ByteBudget>,
}

impl OperationAccount {
    pub(super) fn new(instance: InstanceId, limit: usize) -> Arc<Self> {
        Arc::new(Self {
            instance,
            inner: Mutex::new(OperationSet::new()),
            budget: ByteBudget::new(limit),
        })
    }

    pub(super) fn instance(&self) -> InstanceId {
        self.instance
    }

    pub(super) fn attach(
        &self,
        key: OperationKey,
        task: tokio::task::AbortHandle,
    ) -> CompletionStatus {
        // A late attachment is always aborted outside the lock.
        let task = AttachedTask(task);
        let mut state = self.inner.lock();
        match state.entries.get_mut(&key.id) {
            Some(entry) if entry.ticket() == key.ticket => {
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

    pub(super) fn complete(
        &self,
        key: OperationKey,
        result: ResultRecord,
        reservation: Option<ByteCharge>,
        mut delivery: Option<Box<dyn ResultDelivery>>,
    ) -> WakeTarget {
        let mut state = self.inner.lock();
        let Some(entry) = state
            .entries
            .get_mut(&key.id)
            .filter(|op| op.ticket() == key.ticket)
        else {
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
        state.ready.push_back(key.id);
        drop(state);
        self.budget.changed.notify_waiters();
        wait.end_wait("ready");
        drop(cancelled);
        WakeTarget::Instance(self.instance)
    }

    pub(super) fn discard(&self, key: OperationKey) -> bool {
        let mut state = self.inner.lock();
        if state.find(key).is_none() {
            return false;
        }
        let removed = state.remove(self.instance, key.id);
        drop(state);
        self.cancel(removed)
    }

    pub(super) fn cancel(&self, removed: Option<Operation>) -> bool {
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
