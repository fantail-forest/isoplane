mod boundary;
mod delivery;
pub(super) mod disposition;
mod failure;
pub(super) use failure::TurnRecovery;
mod grace;
mod release;
mod reply;
pub use reply::InvocationReply;
pub(super) use reply::Responder;

use std::{sync::Arc, time::Duration};

use isoplane_contracts::{
    dispatch::{Cancellation, MatchDeadline, Refusal},
    guest::{
        invocation::{DispatchKind, DispatchRecord},
        status::TrapCode,
    },
    identity::{InstanceId, InvocationId},
    outcome::Outcome,
};
use isoplane_sandbox::wasm_sandbox::{Completion, RemainingBudget, SliceReport};
use parking_lot::{Mutex, RwLock};

use super::{
    accounting::statistics::ExecutionMetrics,
    instances::InstanceManager,
    lifecycle::Registration,
    operations::PendingOperations,
    route_breaker::{RouteOutcome, RouteTicket},
    state::{self, scope::ReadySignal, PlacementError, PlacementRequest},
};

/// Ownership at an empty guest stack. A parked invocation keeps all its
/// request rights. Discard resolves every affected owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BoundaryAction {
    /// Another call still owns the backend. Keep the unconsumed entry.
    Retry,
    Park,
    Finish,
    Discard,
}

/// Decides terminal outcomes for accepted work. It cannot enqueue starts,
/// select CPU turns or enter a guest.
pub(super) struct InvocationCompletion {
    instances: Arc<InstanceManager>,
    operations: Arc<PendingOperations>,
    wake: Arc<dyn ReadySignal>,
    tasks: state::tasks::TaskScope,
    metrics: Arc<ExecutionMetrics>,
    grace: Duration,
    clock: Arc<RwLock<CompletionClock>>,
}

impl InvocationCompletion {
    pub(super) fn new(
        instances: Arc<InstanceManager>,
        operations: Arc<PendingOperations>,
        wake: Arc<dyn ReadySignal>,
        tasks: state::tasks::TaskScope,
        metrics: Arc<ExecutionMetrics>,
        grace: Duration,
        clock: Arc<RwLock<CompletionClock>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            instances,
            operations,
            wake,
            tasks,
            metrics,
            grace,
            clock,
        })
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn operations(&self) -> &Arc<PendingOperations> {
        &self.operations
    }

    /// Simulate a producer in scripted guest tests without manufacturing a ticket.
    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn settle_test_result(
        &self,
        id: u64,
        result: isoplane_contracts::guest::result::ResultRecord,
    ) {
        self.operations.settle_fixture(&*self.wake, id, result);
    }

    pub(super) fn background_owner(
        &self,
        entry: Arc<Registration>,
        record: &DispatchRecord,
        budget: RemainingBudget,
    ) -> anyhow::Result<Arc<InvocationOwner>> {
        InvocationOwner::new(entry, record, budget, None, self.clock.read().clone())
    }
    #[cfg(test)]
    pub(super) fn use_clock(&self, clock: CompletionClock) {
        *self.clock.write() = clock;
    }
}

pub(super) enum AdmissionRejection {
    Queue(Refusal),
    Breaker(Refusal),
}
impl AdmissionRejection {
    pub(super) fn code(&self) -> &'static str {
        match self {
            Self::Queue(Refusal::Capacity) => "capacity",
            Self::Queue(Refusal::Cancelled) => "request_cancelled",
            Self::Queue(Refusal::Expired) => "expired",
            Self::Queue(Refusal::Forbidden) => "forbidden",
            Self::Queue(Refusal::StaleTarget) => "stale_target",
            Self::Queue(_) => "queue_unavailable",
            Self::Breaker(Refusal::BreakerOpen) => "breaker_open",
            Self::Breaker(Refusal::BreakerCapacity) => "breaker_capacity",
            Self::Breaker(_) => "breaker_unavailable",
        }
    }
}

use super::accounting::{CompletionClock, ExecutionAccounting, ExecutionRecord, Usage};

pub(super) use isoplane_contracts::outcome::TerminalReason;

/// Construct the admission rights together. An HTTP owner never exists
/// without its original charge, target and terminal destination.
pub(super) struct Receipt {
    invocation: InvocationId,
    permit: isoplane_contracts::dispatch::WorkPermit,
    target: Arc<isoplane_contracts::identity::LocalTarget>,
    cancel: Cancellation,
    deadline: MatchDeadline,
    terminal: tokio::sync::oneshot::Sender<Outcome>,
}

impl Receipt {
    pub(super) fn new(
        invocation: InvocationId,
        target: isoplane_contracts::identity::LocalTarget,
        permit: isoplane_contracts::dispatch::WorkPermit,
        deadline: MatchDeadline,
        cancel: Cancellation,
        terminal: tokio::sync::oneshot::Sender<Outcome>,
    ) -> Self {
        Self {
            invocation,
            target: Arc::new(target),
            permit,
            deadline,
            cancel,
            terminal,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn fixture(
        target: isoplane_contracts::identity::InvocationTarget,
    ) -> anyhow::Result<Self> {
        let permit = isoplane_contracts::dispatch::WorkPermit::hold(&target, Box::new(()));
        Ok(Self::new(
            InvocationId::issue()
                .ok_or_else(|| anyhow::anyhow!("test invocation identifiers exhausted"))?,
            target.into_local(),
            permit,
            MatchDeadline::None,
            Cancellation::new(),
            tokio::sync::oneshot::channel().0,
        ))
    }
}

/// A retry must see the committed cooldown. A subsequent debug request
/// must see the released execution turn. Neither waits on a client read.
struct DeferredReply {
    sender: Responder,
    response: InvocationReply,
}

impl DeferredReply {
    fn send(self) {
        self.sender.send(self.response);
    }
}

struct State {
    ownership: Option<tokio::sync::watch::Receiver<()>>,
    deferred: Option<Box<DeferredReply>>,
    receipt: Option<Receipt>,
    record: ExecutionRecord,
    outcome: Option<(TerminalReason, u16)>,
    donation: Option<std::sync::Weak<crate::execution_engine::background::BackgroundWork>>,
    responded: bool,
    route: Option<RouteTicket>,
    feedback: RouteOutcome,
}

/// A single accepted invocation and its attribution record. The reactor
/// can retain this owner after a slice returns, without retaining a worker.
pub(super) struct InvocationOwner {
    entry: Arc<Registration>,
    is_http: bool,
    accounting: ExecutionAccounting,
    state: Mutex<State>,
}

impl InvocationOwner {
    pub(super) fn new(
        entry: Arc<Registration>,
        record: &DispatchRecord,
        budget: RemainingBudget,
        receipt: Option<Receipt>,
        clock: CompletionClock,
    ) -> anyhow::Result<Arc<Self>> {
        let invocation = receipt.as_ref().map(|receipt| receipt.invocation);
        let accounting =
            ExecutionAccounting::start(entry.accounting(), record, invocation, budget, clock)?;
        let ownership = entry.retain_work();
        Ok(Arc::new(Self {
            accounting,
            entry,
            is_http: matches!(record.kind, DispatchKind::Http(_)),
            state: Mutex::new(State {
                ownership: Some(ownership),
                receipt,
                record: ExecutionRecord::default(),
                outcome: None,
                donation: None,
                responded: false,
                deferred: None,
                route: None,
                feedback: RouteOutcome::Neutral,
            }),
        }))
    }

    pub(super) fn protect(&self, ticket: RouteTicket) {
        self.state.lock().route = Some(ticket);
    }

    pub(super) fn registration(&self) -> &Arc<Registration> {
        &self.entry
    }

    pub(super) fn is_request(&self) -> bool {
        self.is_http
    }

    pub(super) fn arrival_order(&self) -> u64 {
        self.accounting.arrival()
    }

    pub(super) fn placement(&self) -> Result<PlacementRequest, PlacementError> {
        let state = self.state.lock();
        let receipt = state.receipt.as_ref().ok_or(PlacementError::Stale)?;
        Ok(PlacementRequest {
            entry: self.entry.clone(),
            target: receipt.target.clone(),
            invocation: receipt.invocation,
            deadline: receipt.deadline,
            cancel: receipt.cancel.clone(),
        })
    }

    /// Recheck the exact local right under the submission lock. A drain
    /// closes issuance, but cannot withdraw an already issued pin.
    pub(super) fn pre_entry_refusal(&self) -> Option<Refusal> {
        let state = self.state.lock();
        let Some(receipt) = state.receipt.as_ref() else {
            return Some(Refusal::Capacity);
        };
        if self.entry.tenant() != receipt.target.tenant() {
            Some(Refusal::Forbidden)
        } else if receipt.cancel.is_cancelled() {
            Some(Refusal::Cancelled)
        } else if receipt.deadline.expired() {
            Some(Refusal::Expired)
        } else if self.entry.id() != receipt.target.registration() {
            Some(Refusal::StaleTarget)
        } else if !receipt.permit.covers(&receipt.target) {
            Some(Refusal::Capacity)
        } else {
            None
        }
    }

    /// Only an invocation refused before commit reaches this path.
    pub(super) fn reject(&self, reason: AdmissionRejection) {
        let rights = {
            let mut state = self.state.lock();
            (
                state.route.take(),
                state.ownership.take(),
                state.receipt.take(),
            )
        };
        drop(rights);
        self.accounting.refused(reason.code());
    }

    pub(super) fn in_scope<T>(&self, f: impl FnOnce() -> T) -> T {
        self.accounting.in_scope(f)
    }

    pub(super) fn acquired(&self, instance: InstanceId, source: &'static str) {
        self.state.lock().record.acquired(instance, source);
        self.accounting.acquired(instance);
    }

    pub(super) fn arm_grace(&self, deadline: tokio::time::Instant) -> bool {
        self.state.lock().record.arm_grace(deadline)
    }

    pub(super) fn grace(&self) -> Option<tokio::time::Instant> {
        self.state.lock().record.grace()
    }

    pub(super) fn add_thread_wait(&self, waited: std::time::Duration) {
        self.state.lock().record.add_thread_wait(waited);
    }

    pub(super) fn activated_for_hold(&self) {
        self.state.lock().record.activated_for_hold();
    }

    pub(super) fn begin_slice(&self) {
        self.state.lock().record.begin_slice();
    }

    pub(super) fn add_slice(&self, outcome: &SliceReport) {
        let mut state = self.state.lock();
        state.feedback = match outcome.completion {
            Completion::BudgetKill => RouteOutcome::Killed,
            Completion::Done => RouteOutcome::Completed,
            _ => RouteOutcome::Neutral,
        };
        self.accounting.charge(&mut state.record, outcome);
        if outcome.trap.as_ref().is_some_and(|trap| {
            trap.kind == isoplane_sandbox::wasm_sandbox::GuestTrap::ClockFailure
        }) {
            state.outcome = Some((TerminalReason::OccupancyClockUnavailable, 500));
        }
    }

    pub(super) fn next_budget(&self) -> RemainingBudget {
        self.accounting.remaining(self.usage())
    }

    pub(super) fn usage(&self) -> Usage {
        self.state.lock().record.usage()
    }

    pub(super) fn select(&self, reason: TerminalReason, status: u16) {
        let mut state = self.state.lock();
        if !state.record.closing() {
            state.outcome = Some((reason, status));
        }
    }

    pub(super) fn result(
        &self,
        status: u16,
        headers: Vec<(String, String)>,
        body: impl Into<bytes::Bytes>,
        completion: Completion,
        trap: Option<String>,
    ) -> InvocationReply {
        #[cfg(any(test, feature = "test-util"))]
        let state = self.state.lock();
        InvocationReply {
            dispatch_id: self.dispatch_id(),
            status,
            headers,
            body: body.into(),
            completion,
            #[cfg(any(test, feature = "test-util"))]
            occupancy_ns: state.record.usage().occupancy_ns,
            #[cfg(any(test, feature = "test-util"))]
            wall_ns: state.record.usage().slice_wall_ns,
            #[cfg(any(test, feature = "test-util"))]
            slices: state.record.usage().slices,
            #[cfg(any(test, feature = "test-util"))]
            instance: state.record.instance().unwrap_or(InstanceId(0)),
            #[cfg(any(test, feature = "test-util"))]
            acquired: state.record.acquisition().unwrap_or("none"),
            trap,
        }
    }

    pub(super) fn answer(&self, sender: &Responder, result: InvocationReply) {
        let mut state = self.state.lock();
        if state.responded {
            return;
        }
        state.responded = true;
        let cooldown = state.route.is_some()
            && (state.feedback == RouteOutcome::Killed
                || matches!(
                    state.outcome,
                    Some((TerminalReason::CancellationGraceExpired, _))
                ));
        // A completed single-use guest can otherwise send its entire
        // buffered reply while the worker still owns the debug turn.
        // Streaming heads remain independent of terminal accounting.
        let single_use = self.entry.single_use() && result.completion != Completion::Parked;
        if !state.record.closing() && (cooldown || single_use) {
            state.deferred = Some(Box::new(DeferredReply {
                sender: sender.clone(),
                response: result,
            }));
            return;
        }
        drop(state);
        sender.send(result);
    }

    pub(super) fn disposed(&self) {
        self.state.lock().feedback = RouteOutcome::Completed;
    }

    pub(super) fn host_trap(&self, code: TrapCode) {
        self.state.lock().record.host_trap(code);
    }

    fn record_activation_error(&self, error: &isoplane_sandbox::wasm_sandbox::ActivationError) {
        self.state.lock().record.activation_error(error);
    }

    pub(super) fn failure_result(&self, status: u16, code: &'static str) -> InvocationReply {
        self.result(
            status,
            vec![],
            code.as_bytes().to_vec(),
            Completion::Trapped,
            Some(code.into()),
        )
    }

    pub(super) fn select_result(&self, result: &InvocationReply) {
        let mut state = self.state.lock();
        // A bodyless reply can finish before the guest. Only provisional
        // success can be superseded here. A cancellation or transport loss
        // remains the cause even when guest cleanup subsequently traps.
        if state.record.closing()
            || state.outcome.is_some_and(|(reason, _)| {
                reason != TerminalReason::Success
                    || matches!(result.completion, Completion::Done | Completion::Parked)
            })
        {
            return;
        }
        let reason = match result.completion {
            Completion::Done => TerminalReason::Success,
            Completion::Cancelled => TerminalReason::RequestCancelled,
            Completion::Failed => TerminalReason::RequestFailed,
            Completion::Trapped => TerminalReason::GuestTrap,
            Completion::BudgetKill | Completion::BudgetExit => {
                Self::limit_reason(state.record.usage().limit)
            }
            Completion::Parked => return,
        };
        state.outcome = Some((reason, result.status));
    }

    pub(super) fn dispatch_id(&self) -> u64 {
        self.accounting.dispatch_id()
    }

    pub(super) fn instance(&self) -> Option<InstanceId> {
        self.state.lock().record.instance()
    }

    #[cfg(test)]
    pub(super) fn outcome(&self) -> Option<(&'static str, u16)> {
        self.state
            .lock()
            .outcome
            .map(|(reason, status)| (reason.label(), status))
    }

    pub(super) fn donate_to(
        &self,
        background: &Arc<crate::execution_engine::background::BackgroundWork>,
    ) {
        self.state.lock().donation = Some(Arc::downgrade(background));
    }

    /// The last attributed reactor poll resumes here if one was already in
    /// progress. Take every right under the same gate, then drop the lock
    /// before any callbacks, permit releases or terminal notifications.
    pub(super) fn finish(&self) {
        let mut state = self.state.lock();
        let Some((reason, status)) = state.outcome else {
            return;
        };
        let Some(record) = state.record.freeze(reason, status) else {
            return;
        };
        let route = state.route.take();
        let feedback = match (reason, state.feedback) {
            (TerminalReason::CancellationGraceExpired, _) => RouteOutcome::Killed,
            (TerminalReason::Success, RouteOutcome::Completed) => RouteOutcome::Completed,
            (_, RouteOutcome::Completed) => RouteOutcome::Neutral,
            (_, feedback) => feedback,
        };
        let mut deferred = state.deferred.take();
        let _ownership = state.ownership.take();
        let receipt = state.receipt.take();
        let recipient = state.donation.take();
        drop(state);

        if let Some(ticket) = route {
            ticket.record(feedback);
        }
        if !self.entry.single_use() {
            if let Some(reply) = deferred.take() {
                reply.send();
            }
        }
        let mut measured = self.accounting.finish(record);
        if let (Some(pool), Some(credit)) = (
            recipient.and_then(|weak| weak.upgrade()),
            measured.take_donation(),
        ) {
            pool.donate(credit);
        }
        if let Some(receipt) = receipt {
            drop(receipt.permit);
            if let Some(outcome) = measured.into_outcome() {
                if receipt.terminal.send(outcome).is_err() {
                    tracing::trace!(
                        dispatch_id = self.dispatch_id(),
                        "terminal result reader released"
                    );
                }
            }
        }
        // Dropping the receipt above ends execution's share. The HTTP
        // body retains its own share until delivery or abandonment.
        if let Some(reply) = deferred {
            reply.send();
        }
    }

    pub(super) fn settlement(self: &Arc<Self>) -> Settlement {
        Settlement(self.clone())
    }
}

impl crate::execution_engine::accounting::reactor::Observer for InvocationOwner {
    fn started(&self) -> bool {
        self.state.lock().record.begin_poll()
    }

    fn interval(&self, ns: Option<u64>) {
        self.state.lock().record.charge_poll(ns);
    }

    fn finished(&self) {
        let finish = self.state.lock().record.end_poll();
        if finish {
            self.finish();
        }
    }
}

pub(super) struct Settlement(Arc<InvocationOwner>);

impl Drop for Settlement {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.select(TerminalReason::HostPanic, 500);
        }
        self.0.finish();
    }
}

#[cfg(test)]
pub(super) mod tests;
