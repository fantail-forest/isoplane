mod boundary;
mod delivery;
mod failure;
pub(super) use failure::TurnRecovery;
mod grace;
mod release;
mod reply;
pub use reply::InvocationReply;
use reply::ReplyHandoff;
pub(super) use reply::Responder;

use std::{sync::Arc, time::Duration};

use isoplane_contracts::{
    dispatch::{Refusal, WorkPermit},
    guest::{invocation::GuestDispatch, status::TrapCode},
    identity::{DispatchId, DispatchToken, InstanceId},
    outcome::Outcome,
};
use isoplane_sandbox::wasm_sandbox::{Completion, OperationOwner, RemainingBudget, SliceReport};
use parking_lot::Mutex;

use super::{
    accounting::statistics::ExecutionMetrics,
    lifecycle::Registration,
    operations::PendingOperations,
    route_breaker::{RouteOutcome, RouteTicket},
    state::{self, scope::ReadySignal, InvalidStart, PlacementRequest},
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
    operations: Arc<PendingOperations>,
    metrics: Arc<ExecutionMetrics>,
    cancellation: Arc<CancellationWakes>,
}

/// Streams can request a visit or arm the first cancellation deadline.
/// Neither action grants access to settlement or the operation registry.
struct CancellationWakes {
    wake: Arc<dyn ReadySignal>,
    tasks: state::tasks::TaskScope,
    grace: Duration,
}

impl InvocationCompletion {
    pub(super) fn new(
        operations: Arc<PendingOperations>,
        wake: Arc<dyn ReadySignal>,
        tasks: state::tasks::TaskScope,
        metrics: Arc<ExecutionMetrics>,
        grace: Duration,
    ) -> Self {
        Self {
            operations,
            metrics,
            cancellation: Arc::new(CancellationWakes { wake, tasks, grace }),
        }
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
        self.operations
            .settle_fixture(self.cancellation.wake.clone(), id, result);
    }

    pub(super) fn background_owner(
        entry: Arc<Registration>,
        record: &GuestDispatch,
        budget: RemainingBudget,
    ) -> Result<Arc<InvocationOwner>, CorrelationExhausted> {
        InvocationOwner::new(entry, record, budget, None)
    }
}

#[cfg(test)]
use super::accounting::Usage;
use super::accounting::{CorrelationExhausted, ExecutionAccounting, ExecutionRecord};

pub(super) use isoplane_contracts::outcome::TerminalReason;

/// Only the terminal owner can release work capacity or send the outcome.
/// Placement shares the pin but never receives either right.
pub(super) struct Receipt {
    placement: Arc<PlacementRequest>,
    permit: WorkPermit,
    terminal: tokio::sync::oneshot::Sender<Outcome>,
}

impl Receipt {
    pub(super) fn new(
        placement: PlacementRequest,
        permit: WorkPermit,
        terminal: tokio::sync::oneshot::Sender<Outcome>,
    ) -> Self {
        Self {
            placement: Arc::new(placement),
            permit,
            terminal,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn fixture(
        entry: Arc<Registration>,
        target: isoplane_contracts::identity::InvocationTarget,
    ) -> anyhow::Result<Self> {
        use isoplane_contracts::{
            dispatch::{Cancellation, MatchDeadline},
            identity::InvocationId,
        };
        let permit = WorkPermit::hold(&target, Box::new(()));
        let id = InvocationId::issue()
            .ok_or_else(|| anyhow::anyhow!("test invocation identifiers exhausted"))?;
        Ok(Self::new(
            PlacementRequest::new(
                entry,
                target.into_local()?,
                id,
                MatchDeadline::None,
                Cancellation::new(),
            ),
            permit,
            tokio::sync::oneshot::channel().0,
        ))
    }
}

struct State {
    ownership: Option<tokio::sync::watch::Receiver<()>>,
    deferred: Option<Box<ReplyHandoff>>,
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
    accounting: ExecutionAccounting,
    state: Mutex<State>,
}

impl InvocationOwner {
    /// Bind the terminal record and the placement to the same registration.
    pub(super) fn request(
        record: &GuestDispatch,
        budget: RemainingBudget,
        receipt: Receipt,
    ) -> Result<Arc<Self>, CorrelationExhausted> {
        Self::new(
            receipt.placement.entry().clone(),
            record,
            budget,
            Some(receipt),
        )
    }

    fn new(
        entry: Arc<Registration>,
        record: &GuestDispatch,
        budget: RemainingBudget,
        receipt: Option<Receipt>,
    ) -> Result<Arc<Self>, CorrelationExhausted> {
        let invocation = receipt
            .as_ref()
            .map(|receipt| receipt.placement.invocation());
        let accounting =
            ExecutionAccounting::start(entry.accounting(), record, invocation, budget)?;
        let ownership = entry.retain_work();
        Ok(Arc::new(Self {
            accounting,
            entry,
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
        self.accounting.invocation().is_some()
    }

    fn operations(&self, instance: InstanceId) -> OperationOwner {
        if self.is_request() {
            OperationOwner::Dispatch {
                instance,
                dispatch: self.dispatch_id(),
            }
        } else {
            OperationOwner::Retained(instance)
        }
    }

    pub(super) fn arrival_order(&self) -> DispatchToken {
        self.accounting.arrival()
    }

    pub(super) fn placement(&self) -> Result<Arc<PlacementRequest>, InvalidStart> {
        self.state
            .lock()
            .receipt
            .as_ref()
            .map(|receipt| receipt.placement.clone())
            .ok_or(InvalidStart::Stale)
    }

    pub(super) fn has_work_permit(&self) -> bool {
        self.state
            .lock()
            .receipt
            .as_ref()
            .is_some_and(|receipt| receipt.placement.covered_by(&receipt.permit))
    }

    /// Only an invocation refused before commit reaches this path.
    pub(super) fn reject(&self, reason: Refusal) {
        let rights = {
            let mut state = self.state.lock();
            (
                state.route.take(),
                state.ownership.take(),
                state.receipt.take(),
            )
        };
        drop(rights);
        self.accounting.refused(reason);
    }

    pub(super) fn in_scope<T>(&self, f: impl FnOnce() -> T) -> T {
        self.accounting.in_scope(f)
    }

    pub(super) fn acquired(&self, instance: InstanceId, source: &'static str) {
        self.state.lock().record.acquired(instance, source);
        self.accounting.acquired(instance);
    }

    pub(super) fn arm_grace(&self, interval: Duration) -> Option<super::accounting::GraceDeadline> {
        self.state.lock().record.arm_grace(interval)
    }

    pub(super) fn grace(&self) -> Option<super::accounting::GraceDeadline> {
        self.state.lock().record.grace()
    }

    pub(super) fn add_thread_wait(&self, waited: std::time::Duration) {
        self.state.lock().record.add_thread_wait(waited);
    }

    pub(super) fn activated_for_hold(&self) {
        self.state.lock().record.activated_for_hold();
    }

    #[must_use]
    pub(super) fn begin_slice(&self) -> RemainingBudget {
        self.accounting.begin_slice(&mut self.state.lock().record)
    }

    fn add_slice(&self, outcome: &SliceReport) {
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

    #[cfg(test)]
    pub(super) fn usage(&self) -> Usage {
        self.state.lock().record.usage()
    }

    fn select(&self, reason: TerminalReason, status: u16) {
        let mut state = self.state.lock();
        if !state.record.closing() {
            state.outcome = Some((reason, status));
        }
    }

    fn result(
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

    fn answer(&self, sender: &Responder, result: InvocationReply) {
        self.handoff(ReplyHandoff::new(sender.clone(), result, None));
    }

    fn handoff(&self, reply: ReplyHandoff) {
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
        // The next request must observe the cooldown or the released
        // debug turn. Streamed headers and intermediate writes stay live.
        let single_use = self.entry.single_use() && reply.completion() != Completion::Parked;
        if !state.record.closing() && (cooldown || single_use) {
            state.deferred = Some(Box::new(reply));
            return;
        }
        drop(state);
        reply.send();
    }

    fn disposed(&self) {
        self.state.lock().feedback = RouteOutcome::Completed;
    }

    fn host_trap(&self, code: TrapCode) {
        self.state.lock().record.host_trap(code);
    }

    fn record_activation_error(&self, error: &isoplane_sandbox::wasm_sandbox::ActivationError) {
        self.state.lock().record.activation_error(error);
    }

    fn failure_result(&self, status: u16, code: &'static str) -> InvocationReply {
        self.result(
            status,
            vec![],
            bytes::Bytes::from_static(code.as_bytes()),
            Completion::Trapped,
            Some(code.into()),
        )
    }

    fn select_result(&self, result: &InvocationReply) {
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
                Self::limit_reason(state.record.limit())
            }
            Completion::Parked => return,
        };
        state.outcome = Some((reason, result.status));
    }

    pub(super) fn dispatch_id(&self) -> DispatchId {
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

    /// Each poll pins its observer until the interval ends. A new poll
    /// after handover sees the retained work owner instead.
    pub(super) fn attribution(self: &Arc<Self>) -> super::accounting::reactor::Attribution {
        self.accounting.attribution(self)
    }

    fn donate_to(&self, background: &Arc<crate::execution_engine::background::BackgroundWork>) {
        self.accounting.transfer_polls(background);
        self.state.lock().donation = Some(Arc::downgrade(background));
    }

    /// The last attributed reactor poll resumes here if one was already in
    /// progress. Take every right under the same gate, then drop the lock
    /// before any callbacks, permit releases or terminal notifications.
    fn finish(&self) {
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
                        dispatch_id = self.dispatch_id().number(),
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

    fn settlement(self: &Arc<Self>) -> Settlement {
        Settlement(self.clone())
    }
}

impl crate::execution_engine::accounting::reactor::PollAccount for InvocationOwner {
    fn enter(self: Arc<Self>) -> Result<(), super::accounting::reactor::PollBlocked> {
        if self.state.lock().record.begin_poll() {
            Ok(())
        } else {
            Err(super::accounting::reactor::PollBlocked::Closed)
        }
    }

    fn leave(&self, ns: Option<u64>) {
        let finish = self.state.lock().record.end_poll(ns);
        if finish {
            self.finish();
        }
    }
}

struct Settlement(Arc<InvocationOwner>);

impl Drop for Settlement {
    fn drop(&mut self) {
        if std::thread::panicking() {
            failure::HostFailure::PANIC.select(&self.0);
        }
        self.0.finish();
    }
}

#[cfg(test)]
pub(super) mod tests;
