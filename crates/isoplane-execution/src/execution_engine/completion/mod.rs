mod boundary;
mod delivery;
pub(super) mod disposition;
pub(super) mod failure;
mod grace;
mod release;
pub(super) mod reply;

use super::route_breaker::{Feedback, RouteTicket};
use super::*;
use isoplane_contracts::dispatch::{Cancellation, MatchDeadline, Refusal};
use isoplane_contracts::identity::InvocationId;
use isoplane_contracts::outcome::Outcome;

/// Ownership at an empty guest stack. A parked invocation keeps all its
/// request rights. Discard resolves every affected owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BoundaryAction {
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
        runtime: &OperationRuntime,
        tasks: state::tasks::TaskScope,
        metrics: Arc<ExecutionMetrics>,
        grace: Duration,
        clock: Arc<RwLock<CompletionClock>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            instances,
            operations: runtime.futures.clone(),
            wake: runtime.wake.clone(),
            tasks,
            metrics,
            grace,
            clock,
        })
    }

    pub(super) fn background_owner(
        &self,
        entry: Arc<Registration>,
        record: &DispatchRecord,
        budget: SliceBudget,
    ) -> anyhow::Result<Arc<InvocationOwner>> {
        InvocationOwner::new(entry, record, budget, None, self.clock.read().clone())
    }
    #[cfg(test)]
    pub(super) fn use_clock(&self, clock: CompletionClock) {
        *self.clock.write() = clock;
    }

    fn cancel_operation(&self, id: u64) {
        use isoplane_contracts::guest::result::{FutureError, ResultRecord};
        if let operations::WakeTarget::Instance(owner) = self
            .operations
            .complete(id, ResultRecord::Err(FutureError::Cancelled))
        {
            self.wake.signal(owner);
        }
    }
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

struct DispatchToken(u64);

impl DispatchToken {
    fn next(counter: &AtomicU64) -> anyhow::Result<Self> {
        counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                value.checked_add(1)
            })
            .map(Self)
            .map_err(|_| anyhow::anyhow!("dispatch correlation identifiers exhausted"))
    }
}

pub(super) enum AdmissionRejection {
    QueueUnavailable,
    Breaker(crate::execution_engine::route_breaker::BreakerRejection),
}

use super::accounting::{CompletionClock, ExecutionAccounting, ExecutionRecord, Usage};

pub(super) use isoplane_contracts::outcome::TerminalReason;

struct Receipt {
    invocation: InvocationId,
    target: Arc<isoplane_contracts::identity::LocalTarget>,
    cancel: Cancellation,
    deadline: MatchDeadline,
    terminal: tokio::sync::oneshot::Sender<Outcome>,
}

/// A failure to deliver after committing protection does not change the
/// terminal result. A retry in response to this failure sees the cooldown.
struct KillReply {
    sender: super::admission::request::Responder,
    response: InvocationReply,
}

struct State {
    ownership: Option<tokio::sync::watch::Receiver<()>>,
    after_kill: Option<Box<KillReply>>,
    receipt: Option<Receipt>,
    instance: Option<InstanceId>,
    acquired: Option<&'static str>,
    /// The dispatch activated an instance because the ones with room were
    /// held by dispatches in their grace.
    activated_for_hold: bool,
    record: ExecutionRecord,
    outcome: Option<(TerminalReason, u16)>,
    donation: Option<std::sync::Weak<crate::execution_engine::background::BackgroundWork>>,
    responded: bool,
    dispatch_permit: Option<Box<dyn Send + Sync>>,
    route: Option<RouteTicket>,
    feedback: Feedback,
    acquisition_operation: Option<&'static str>,
    acquisition_error_kind: Option<&'static str>,
    io_kind: Option<std::io::ErrorKind>,
    os_error: Option<i32>,
    guest_trap_code: Option<TrapCode>,
}

/// A single accepted invocation and its attribution record. The reactor
/// can retain this owner after a slice returns, without retaining a worker.
pub(super) struct InvocationOwner {
    token: DispatchToken,
    entry: Arc<Registration>,
    pub(super) invocation: Option<InvocationId>,
    tenant: String,
    module: Revision,
    dispatch_id: u64,
    kind: &'static str,
    is_http: bool,
    accounting: ExecutionAccounting,
    span: tracing::Span,
    subscriber: tracing::Dispatch,
    state: Mutex<State>,
}

impl InvocationOwner {
    pub(super) fn new(
        entry: Arc<Registration>,
        record: &DispatchRecord,
        budget: SliceBudget,
        invocation: Option<InvocationId>,
        clock: CompletionClock,
    ) -> anyhow::Result<Arc<Self>> {
        let token = DispatchToken::next(&NEXT_TOKEN)?;
        let tenant = entry.lease.owner.clone();
        let ownership = entry.retain_work();
        let module = entry.lease.image.module().clone();
        let span = tracing::info_span!("dispatch", tenant = %tenant, app = %module.app,
            version = %module.version, dispatch_id = record.dispatch_id, dispatch_token = token.0,
            dispatch_kind = record.kind.label(), instance = tracing::field::Empty);
        Ok(Arc::new(Self {
            token,
            entry,
            invocation,
            tenant,
            module,
            dispatch_id: record.dispatch_id,
            kind: record.kind.label(),
            is_http: matches!(record.kind, DispatchKind::Http(_)),
            accounting: ExecutionAccounting::start(budget, clock),
            span,
            subscriber: tracing::dispatcher::get_default(Clone::clone),
            state: Mutex::new(State {
                ownership: Some(ownership),
                instance: None,
                acquired: None,
                receipt: None,
                activated_for_hold: false,
                record: ExecutionRecord::default(),
                outcome: None,
                donation: None,
                responded: false,
                after_kill: None,
                dispatch_permit: None,
                route: None,
                feedback: Feedback::Neutral,
                acquisition_operation: None,
                acquisition_error_kind: None,
                io_kind: None,
                os_error: None,
                guest_trap_code: None,
            }),
        }))
    }

    pub(super) fn hold_dispatch_permit(&self, permit: Box<dyn Send + Sync>) {
        self.state.lock().dispatch_permit = Some(permit);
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
        self.token.0
    }

    pub(super) fn observe(
        &self,
        invocation: InvocationId,
        cancel: Cancellation,
        deadline: MatchDeadline,
        terminal: tokio::sync::oneshot::Sender<Outcome>,
        target: isoplane_contracts::identity::LocalTarget,
    ) {
        self.state.lock().receipt = Some(Receipt {
            invocation,
            target: Arc::new(target),
            cancel,
            deadline,
            terminal,
        });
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

    pub(super) fn pre_entry_refusal(&self) -> Option<Refusal> {
        let state = self.state.lock();
        let receipt = state.receipt.as_ref()?;
        if receipt.cancel.is_cancelled() {
            Some(Refusal::Cancelled)
        } else if receipt.deadline.expired() {
            Some(Refusal::Expired)
        } else {
            None
        }
    }

    /// Only an invocation refused before commit reaches this path.
    pub(super) fn reject(&self, reason: AdmissionRejection) {
        let mut state = self.state.lock();
        state.route.take();
        state.ownership.take();
        drop(state);
        let reason = match reason {
            AdmissionRejection::QueueUnavailable => "queue_unavailable",
            AdmissionRejection::Breaker(
                crate::execution_engine::route_breaker::BreakerRejection::Open,
            ) => "breaker_open",
            AdmissionRejection::Breaker(
                crate::execution_engine::route_breaker::BreakerRejection::Capacity,
            ) => "breaker_capacity",
        };
        self.in_scope(|| {
            tracing::warn!(event = "dispatch_rejected", tenant = %self.tenant,
            app = %self.module.app, version = %self.module.version, dispatch_id = self.dispatch_id,
            dispatch_token = self.token.0, reason, "dispatch admission refused")
        });
    }

    pub(super) fn in_scope<T>(&self, f: impl FnOnce() -> T) -> T {
        tracing::dispatcher::with_default(&self.subscriber, || self.span.in_scope(f))
    }

    pub(super) fn acquired(&self, instance: InstanceId, source: &'static str) {
        let mut state = self.state.lock();
        state.instance = Some(instance);
        state.acquired = Some(source);
        self.span
            .record("instance", tracing::field::display(instance));
    }

    pub(super) fn add_thread_wait(&self, waited: std::time::Duration) {
        self.state.lock().record.add_thread_wait(waited);
    }

    pub(super) fn activated_for_hold(&self) {
        self.state.lock().activated_for_hold = true;
    }

    pub(super) fn begin_slice(&self) {
        self.state.lock().record.begin_slice();
    }

    pub(super) fn add_slice(&self, metrics: &ExecutionMetrics, outcome: &SliceReport) {
        self.entry.meters.record_slice(metrics, outcome);
        let mut state = self.state.lock();
        state.feedback = match outcome.completion {
            Completion::BudgetKill => Feedback::Killed,
            Completion::Done => Feedback::Completed,
            _ => Feedback::Neutral,
        };
        self.accounting.charge(&mut state.record, outcome);
        if outcome.trap.as_ref().is_some_and(|trap| {
            trap.kind == isoplane_sandbox::wasm_sandbox::TrapKind::OccupancyClockUnavailable
        }) {
            state.outcome = Some((TerminalReason::OccupancyClockUnavailable, 500));
        }
    }

    pub(super) fn next_budget(&self) -> SliceBudget {
        self.accounting.remaining(self.usage())
    }

    pub(super) fn usage(&self) -> Usage {
        self.state.lock().record.usage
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
            dispatch_id: self.dispatch_id,
            status,
            headers,
            body: body.into(),
            completion,
            #[cfg(any(test, feature = "test-util"))]
            occupancy_ns: state.record.usage.occupancy_ns,
            #[cfg(any(test, feature = "test-util"))]
            wall_ns: state.record.usage.slice_wall_ns,
            #[cfg(any(test, feature = "test-util"))]
            slices: state.record.usage.slices,
            #[cfg(any(test, feature = "test-util"))]
            instance: state.instance.unwrap_or(InstanceId(0)),
            #[cfg(any(test, feature = "test-util"))]
            acquired: state.acquired.unwrap_or("none"),
            trap,
        }
    }

    pub(super) fn answer(
        &self,
        sender: &crate::execution_engine::admission::request::Responder,
        result: InvocationReply,
    ) {
        let mut state = self.state.lock();
        if state.responded {
            return;
        }
        state.responded = true;
        if !state.record.closing()
            && state.route.is_some()
            && (state.feedback == Feedback::Killed
                || matches!(
                    state.outcome,
                    Some((TerminalReason::CancellationGraceExpired, _))
                ))
        {
            state.after_kill = Some(Box::new(KillReply {
                sender: sender.clone(),
                response: result,
            }));
            return;
        }
        drop(state);
        answer(sender, result);
    }

    pub(super) fn disposed(&self) {
        self.state.lock().feedback = Feedback::Completed;
    }

    pub(super) fn host_trap(&self, code: TrapCode) {
        self.state.lock().guest_trap_code = Some(code);
    }

    fn record_acquisition_error(&self, error: &anyhow::Error) {
        let mut state = self.state.lock();
        state.acquisition_operation = error
            .downcast_ref::<crate::execution_engine::instances::idle::AcquisitionOperation>()
            .map(|operation| operation.0);
        state.acquisition_error_kind = error
            .is::<isoplane_sandbox::wasm_sandbox::image::ReloadedTemplateDiffers>()
            .then_some("reloaded_template_differs");
        if let Some(error) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        {
            state.io_kind = Some(error.kind());
            state.os_error = error.raw_os_error();
        }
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
                Self::limit_reason(state.record.usage.limit)
            }
            Completion::Parked => return,
        };
        state.outcome = Some((reason, result.status));
    }

    pub(super) fn dispatch_id(&self) -> u64 {
        self.dispatch_id
    }

    pub(super) fn instance(&self) -> Option<InstanceId> {
        self.state.lock().instance
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn outcome(&self) -> Option<(&'static str, u16)> {
        self.state
            .lock()
            .outcome
            .map(|(reason, status)| (reason.label(), status))
    }

    pub(super) fn total_wall_ns(&self) -> Option<u64> {
        self.accounting.elapsed_ns()
    }

    pub(super) fn donate_to(
        &self,
        background: &Arc<crate::execution_engine::background::BackgroundWork>,
    ) {
        self.state.lock().donation = Some(Arc::downgrade(background));
    }

    pub(super) fn finish(&self) {
        let mut state = self.state.lock();
        let Some((reason, status)) = state.outcome else {
            return;
        };
        let Some((usage, unused)) = self.accounting.finish(&mut state.record) else {
            return;
        };
        let route = state.route.take();
        let after_kill = state.after_kill.take();
        let feedback = if reason == TerminalReason::CancellationGraceExpired {
            Feedback::Killed
        } else if state.feedback == Feedback::Completed && reason != TerminalReason::Success {
            Feedback::Neutral
        } else {
            state.feedback
        };
        let _ownership = state.ownership.take();
        let receipt = state.receipt.take();
        let instance_id = state.instance;
        state.dispatch_permit.take();
        let instance = state.instance.map(|id| id.0);
        let acquired = state.acquired;
        let activated_for_hold = state.activated_for_hold;
        let acquisition_operation = state.acquisition_operation;
        let io_kind = state.io_kind.map(|kind| format!("{kind:?}"));
        let os_error = state.os_error;
        let guest_trap_code = state.guest_trap_code.map(|code| format!("{code:?}"));
        let classify_trap = || match usage.trap_kind {
            Some(kind) => (
                Some(kind.tenant_code()),
                kind != isoplane_sandbox::wasm_sandbox::TrapKind::Other,
            ),
            None if state.guest_trap_code.is_some() => (Some("host_import_trap"), true),
            None => (Some("unclassified_guest_trap"), false),
        };
        let (error_kind, error_classification_complete) = match reason {
            TerminalReason::Success => (None, true),
            TerminalReason::GuestTrap => classify_trap(),
            TerminalReason::AcquisitionFailed => {
                if state.io_kind.is_some() {
                    (Some("host_io"), true)
                } else if let Some(kind) = state.acquisition_error_kind {
                    (Some(kind), true)
                } else {
                    (Some("unclassified_host_error"), false)
                }
            }
            TerminalReason::OccupancyLimit
            | TerminalReason::Expired
            | TerminalReason::Indeterminate
            | TerminalReason::InstanceCapacityUnavailable
            | TerminalReason::MemoryCapacityUnavailable
            | TerminalReason::WallLimit
            | TerminalReason::RequestCancelled
            | TerminalReason::RequestFailed
            | TerminalReason::BudgetExit
            | TerminalReason::BackgroundFailed
            | TerminalReason::BackgroundCancelled
            | TerminalReason::TransportFailure
            | TerminalReason::Shed
            | TerminalReason::EntryRefused
            | TerminalReason::HostPanic
            | TerminalReason::OccupancyClockUnavailable
            | TerminalReason::Stopped
            | TerminalReason::InstanceDiscarded
            | TerminalReason::CancellationGraceExpired => (Some(reason.label()), true),
        };
        let donation = state.donation.take().and_then(|pool| pool.upgrade());
        drop(state);
        if let Some(ticket) = route {
            ticket.settle(feedback, crate::execution_engine::now_ms());
        }
        if let Some(reply) = after_kill {
            answer(&reply.sender, reply.response);
        }
        if let (Some(pool), Some(unused)) = (donation, unused.filter(|time| !time.is_zero())) {
            pool.donate(unused);
        }
        let total_wall_ns = self.total_wall_ns();
        use isoplane_contracts::observation::{
            ExecutionMeasurement, ExecutionPhase, ExecutionWork,
        };
        let work = self.invocation.map_or(
            ExecutionWork::Background(self.token.0),
            ExecutionWork::Invocation,
        );
        self.entry.reports.publish(
            self.entry.id(),
            self.module.clone(),
            ExecutionPhase::Terminal(ExecutionMeasurement {
                work,
                instance: instance_id,
                reason,
                budget: usage.grace_end,
                occupied_ns: usage.occupied_ns(),
                elapsed_ns: total_wall_ns,
                slices: usage.slices,
            }),
        );
        self.in_scope(|| tracing::info!(
            event = "dispatch_completed", tenant = %self.tenant,
            app = %self.module.app, version = %self.module.version,
            dispatch_token = self.token.0, dispatch_id = self.dispatch_id, dispatch_kind = self.kind,
            invocation = self.invocation.map(|id| id.to_string()), registration = ?self.entry.id(),
            instance, acquired, activated_for_hold, outcome = reason.label(), status,
            error_kind, error_classification_complete, acquisition_operation, io_kind, os_error, guest_trap_code,
            occupancy_scope = "dispatch_slices_and_reactor_polls", activation_occupancy_included = false,
            slice_occupancy_ns = usage.worker_occupancy_ns,
            reactor_occupancy_ns = usage.reactor_occupancy_ns,
            occupancy_ns = usage.occupancy_ns, occupancy_complete = !usage.incomplete && !usage.in_slice,
            slice_wall_ns = usage.slice_wall_ns,
            slice_wall_max_ns = usage.slice_wall_max_ns,
            thread_wait_ns = usage.thread_wait_ns,
            slice_wall_complete = !usage.in_slice,
            total_wall_ns, total_wall_complete = total_wall_ns.is_some(),
            slices = usage.slices, occupancy_budget_ns = self.accounting.budget.budget_ns(),
            slice_wall_cap_ns = u64::from(self.accounting.budget.slice_wall_ms_cap) * 1_000_000,
            overage_ns = usage.overage_ns, grace_end = usage.grace_end.map(|phase| phase.as_str()),
            "dispatch completed"
        ));
        if let Some(receipt) = receipt {
            let outcome = Outcome {
                invocation: receipt.invocation,
                instance: instance_id,
                reason,
                occupied_ns: usage.occupied_ns(),
                budget: usage.grace_end,
                slices: usage.slices,
            };
            if receipt.terminal.send(outcome).is_err() {
                tracing::trace!(
                    dispatch_id = self.dispatch_id,
                    "terminal result reader released"
                );
            }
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
