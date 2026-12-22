mod boundary;
mod delivery;
mod failure;
pub(super) use failure::TurnRecovery;
mod grace;
mod release;
mod reply;
pub use reply::InvocationReply;
use reply::{ReplyHandoff, ReplyState};
pub(super) use reply::{RequestCompletion, Responder};

use std::{sync::Arc, time::Duration};

use isoplane_contracts::{
    dispatch::{Cancellation, Refusal, WorkPermit},
    guest::{invocation::GuestDispatch, status::TrapCode},
    identity::{DispatchId, DispatchToken, InstanceId},
    outcome::Outcome,
};
use isoplane_sandbox::wasm_sandbox::{
    Completion, DispatchExit, OperationOwner, RemainingBudget, ReplySettlement, SliceReport,
};
use parking_lot::Mutex;

use super::{
    accounting::statistics::ExecutionMetrics,
    background::{BackgroundSettlement, DonationTarget},
    instances::SettlementScopes,
    lifecycle::{Registration, WorkLease},
    operations::PendingOperations,
    route_breaker::{RouteOutcome, RouteTicket},
    state::{self, InvalidStart, PlacementRequest, ReadySignal, UnstartedInvocation},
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
}

#[cfg(test)]
use super::accounting::Usage;
use super::accounting::{CorrelationExhausted, ExecutionAccounting, ExecutionRecord};

pub(super) use isoplane_contracts::outcome::TerminalReason;

impl UnstartedInvocation {
    /// Only the initial queue submission binds a route. Returning a
    /// displaced job preserves both the probe and the admission permit.
    pub(super) fn bind_route(
        self: Box<Self>,
        route: Result<RouteTicket, Refusal>,
    ) -> Result<Box<Self>, Refusal> {
        if let Err(reason) = route.and_then(|ticket| self.owner().protect(ticket)) {
            self.reject(reason);
            return Err(reason);
        }
        Ok(self)
    }

    /// Refusal consumes a provisional submission. It releases the ticket
    /// without breaker feedback and creates no accepted terminal outcome.
    pub(super) fn reject(self, reason: Refusal) {
        let (owner, _) = self.withdraw();
        owner.reject(reason);
    }
}

/// Only the terminal owner can release work capacity or send the outcome.
/// Placement shares the pin but never receives either right.
pub(super) struct Receipt {
    placement: Arc<PlacementRequest>,
    permit: WorkPermit,
    terminal: tokio::sync::oneshot::Sender<Outcome>,
}

impl Receipt {
    pub(super) fn start(
        self,
        record: &GuestDispatch,
        budget: RemainingBudget,
    ) -> Result<Arc<InvocationOwner>, CorrelationExhausted> {
        InvocationOwner::new(self.placement.entry().clone(), budget, Some((self, record)))
    }

    fn open(
        placement: PlacementRequest,
        permit: WorkPermit,
    ) -> (Self, tokio::sync::oneshot::Receiver<Outcome>, Cancellation) {
        let (placement, cancel) = placement.into_shared();
        let (terminal, result) = tokio::sync::oneshot::channel();
        let receipt = Self {
            placement,
            permit,
            terminal,
        };
        (receipt, result, cancel)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn fixture(
        entry: Arc<Registration>,
        target: isoplane_contracts::identity::InvocationTarget,
    ) -> anyhow::Result<Self> {
        use isoplane_contracts::{dispatch::MatchDeadline, identity::InvocationId};
        let permit = WorkPermit::hold(&target, Box::new(()));
        let id = InvocationId::issue()
            .ok_or_else(|| anyhow::anyhow!("test invocation identifiers exhausted"))?;
        let placement = PlacementRequest::new(
            entry,
            target.into_local()?,
            id,
            MatchDeadline::None,
            Cancellation::new(),
        );
        Ok(Self::open(placement, permit).0)
    }
}

struct State {
    ownership: Option<WorkLease>,
    reply: ReplyState,
    receipt: Option<Receipt>,
    record: ExecutionRecord,
    outcome: Option<(TerminalReason, u16)>,
    donation: Option<DonationTarget>,
    route: Option<RouteTicket>,
}

impl State {
    /// A budget exit and a kill can have the same HTTP status and limit.
    /// The slice measurement distinguishes them even after a disconnect.
    fn feedback(&self) -> RouteOutcome {
        use isoplane_contracts::outcome::BudgetEnd;
        match (self.outcome, self.record.budget_end()) {
            (Some((TerminalReason::CancellationGraceExpired, _)), _)
            | (_, Some(BudgetEnd::Killed)) => RouteOutcome::Killed,
            (Some((TerminalReason::Success, _)), None) => RouteOutcome::Completed,
            _ => RouteOutcome::Neutral,
        }
    }
}

/// A single accepted invocation and its attribution record. The reactor
/// can retain this owner after a slice returns, without retaining a worker.
pub(super) struct InvocationOwner {
    entry: Arc<Registration>,
    accounting: ExecutionAccounting,
    state: Mutex<State>,
}

impl InvocationOwner {
    pub(super) fn background(
        entry: Arc<Registration>,
        budget: RemainingBudget,
    ) -> Result<Arc<Self>, CorrelationExhausted> {
        Self::new(entry, budget, None)
    }

    fn new(
        entry: Arc<Registration>,
        budget: RemainingBudget,
        request: Option<(Receipt, &GuestDispatch)>,
    ) -> Result<Arc<Self>, CorrelationExhausted> {
        let invocation = request
            .as_ref()
            .map(|(receipt, record)| (receipt.placement.invocation(), *record));
        let accounting = ExecutionAccounting::start(entry.accounting(), invocation, budget)?;
        let ownership = WorkLease::new(entry.clone());
        Ok(Arc::new(Self {
            accounting,
            entry,
            state: Mutex::new(State {
                ownership: Some(ownership),
                receipt: request.map(|(receipt, _)| receipt),
                record: ExecutionRecord::default(),
                outcome: None,
                donation: None,
                reply: ReplyState::Waiting,
                route: None,
            }),
        }))
    }

    fn protect(&self, ticket: RouteTicket) -> Result<(), Refusal> {
        let mut state = self.state.lock();
        let receipt = state.receipt.as_ref().ok_or(Refusal::Capacity)?;
        if !receipt.placement.covered_by(&receipt.permit) {
            return Err(Refusal::Capacity);
        }
        state.route = Some(ticket);
        Ok(())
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

    /// Only an invocation refused before commit reaches this path.
    fn reject(&self, reason: Refusal) {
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

    fn result(&self, status: u16, completion: Completion, trap: Option<String>) -> InvocationReply {
        #[cfg(any(test, feature = "test-util"))]
        let state = self.state.lock();
        InvocationReply {
            dispatch_id: self.dispatch_id(),
            status,
            headers: Vec::new(),
            body: bytes::Bytes::new(),
            completion,
            #[cfg(any(test, feature = "test-util"))]
            occupancy_ns: state.record.usage().occupancy_ns,
            #[cfg(any(test, feature = "test-util"))]
            wall_ns: state.record.usage().slice_wall_ns,
            #[cfg(any(test, feature = "test-util"))]
            slices: state.record.usage().slices,
            #[cfg(any(test, feature = "test-util"))]
            instance: state.record.instance().unwrap_or(InstanceId::fixture(0)),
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
        if !matches!(state.reply, ReplyState::Waiting) {
            return;
        }
        if !state.record.closing() {
            if self.entry.single_use() && reply.completion() != Completion::Parked {
                state.reply = ReplyState::AfterTurn(Box::new(reply));
                return;
            }
            if state.route.is_some() && state.feedback() == RouteOutcome::Killed {
                state.reply = ReplyState::AfterBreaker(Box::new(reply));
                return;
            }
        }
        state.reply = ReplyState::Sent;
        drop(state);
        reply.send();
    }

    fn host_trap(&self, code: TrapCode) {
        self.state.lock().record.host_trap(code);
    }

    fn record_activation_error(&self, error: &isoplane_sandbox::wasm_sandbox::ActivationError) {
        self.state.lock().record.activation_error(error);
    }

    fn failure_result(
        &self,
        status: u16,
        completion: Completion,
        message: impl Into<String>,
    ) -> InvocationReply {
        let message = message.into();
        let mut reply = self.result(status, completion, None);
        // Scripted dispatch tests inspect the diagnostic as bytes. It never
        // belongs in the body presented to a real requester.
        #[cfg(any(test, feature = "test-util"))]
        {
            reply.body = bytes::Bytes::copy_from_slice(message.as_bytes());
        }
        reply.trap = Some(message);
        reply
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

    fn transfer_retained(&self, background: BackgroundSettlement<'_>) {
        let target = background.inherit(self.accounting.retained_polls());
        self.state.lock().donation = Some(target);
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
        let feedback = state.feedback();
        let reply = state.reply.release();
        let _ownership = state.ownership.take();
        let receipt = state.receipt.take();
        let recipient = state.donation.take();
        drop(state);

        if let Some(ticket) = route {
            ticket.record(feedback);
        }
        let after_turn = match reply {
            ReplyState::AfterBreaker(reply) => {
                reply.send();
                None
            }
            ReplyState::AfterTurn(reply) => Some(reply),
            ReplyState::Waiting | ReplyState::Sent => None,
        };
        let mut measured = self.accounting.finish(record);
        if let (Some(target), Some(credit)) = (recipient, measured.take_donation()) {
            target.donate(credit);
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
        if let Some(reply) = after_turn {
            reply.send();
        }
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

/// Freeze the terminal decision before acknowledging the transport.
/// An active reactor poll can still defer the final charge. Withdrawal may
/// find only one of the owner and guest scope still present.
#[must_use]
struct Settlement {
    owner: Option<Arc<InvocationOwner>>,
    reply: Option<ReplySettlement>,
}

impl Settlement {
    fn close(
        owner: Option<&Arc<InvocationOwner>>,
        scopes: Option<SettlementScopes<'_>>,
        dispatch: DispatchId,
        exit: DispatchExit,
    ) -> Self {
        // Arm recovery before any platform cleanup can unwind.
        let mut guard = Self {
            owner: owner.cloned(),
            reply: None,
        };
        guard.reply = scopes.and_then(|scope| scope.end_dispatch(dispatch, exit));
        guard
    }
}

impl Drop for Settlement {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            if std::thread::panicking() {
                failure::HostFailure::PANIC.select(owner);
            }
            owner.finish();
        }
        // ReplySettlement acknowledges the transport after this method.
    }
}

#[cfg(test)]
pub(super) mod tests;
