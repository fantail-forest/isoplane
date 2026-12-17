pub(super) mod disposition;
pub(super) mod failure;
pub(super) mod reply;

use super::route_breaker::{Feedback, RouteTicket};
use super::*;
use isoplane_contracts::dispatch::{Cancellation, MatchDeadline, Refusal};
use isoplane_contracts::identity::InvocationId;
use isoplane_contracts::outcome::Outcome;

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

pub(super) type CompletionClock = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

pub(super) use isoplane_contracts::outcome::TerminalReason;

#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    pub(super) occupancy_ns: u64,
    reactor_occupancy_ns: u64,
    pub(super) slice_wall_ns: u64,
    /// The longest of the dispatch's slices.
    slice_wall_max_ns: u64,
    /// Time the dispatch's slices spent ready to run, waiting for the
    /// instance's thread while other dispatches' slices ran.
    thread_wait_ns: u64,
    pub(super) slices: u32,
    incomplete: bool,
    in_slice: bool,
    overage_ns: u64,
    limit: Option<isoplane_sandbox::wasm_sandbox::ExecutionLimit>,
    grace_end: Option<isoplane_sandbox::wasm_sandbox::GraceEnd>,
    trap_kind: Option<isoplane_sandbox::wasm_sandbox::TrapKind>,
}

struct Receipt {
    invocation: InvocationId,
    _registration: Arc<dyn Send + Sync>,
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
    after_kill: Option<Box<KillReply>>,
    receipt: Option<Receipt>,
    instance: Option<InstanceId>,
    acquired: Option<&'static str>,
    admitted: bool,
    /// The dispatch activated an instance because the ones with room were
    /// held by dispatches in their grace.
    activated_for_hold: bool,
    usage: Usage,
    outcome: Option<(TerminalReason, u16)>,
    emitted: bool,
    finish_requested: bool,
    reactor_polls: usize,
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

pub(super) struct InvocationCompletion {
    token: DispatchToken,
    pub(super) entry: Arc<Registration>,
    tenant: String,
    module: Revision,
    dispatch_id: u64,
    kind: &'static str,
    pub(super) is_http: bool,
    budget: SliceBudget,
    started_ns: Option<u64>,
    clock: CompletionClock,
    span: tracing::Span,
    subscriber: tracing::Dispatch,
    state: Mutex<State>,
}

impl InvocationCompletion {
    pub(super) fn new(
        entry: Arc<Registration>,
        record: &DispatchRecord,
        budget: SliceBudget,
        clock: CompletionClock,
    ) -> anyhow::Result<Arc<Self>> {
        let token = DispatchToken::next(&NEXT_TOKEN)?;
        let tenant = entry.tenant.clone();
        let module = entry.activator.module().clone();
        let span = tracing::info_span!("dispatch", tenant = %tenant, app = %module.app,
            version = %module.version, dispatch_id = record.dispatch_id, dispatch_token = token.0,
            dispatch_kind = record.kind.label(), instance = tracing::field::Empty);
        Ok(Arc::new(Self {
            token,
            entry,
            tenant,
            module,
            dispatch_id: record.dispatch_id,
            kind: record.kind.label(),
            is_http: matches!(record.kind, DispatchKind::Http(_)),
            budget,
            started_ns: clock(),
            clock,
            span,
            subscriber: tracing::dispatcher::get_default(Clone::clone),
            state: Mutex::new(State {
                instance: None,
                acquired: None,
                receipt: None,
                admitted: false,
                activated_for_hold: false,
                usage: Usage::default(),
                outcome: None,
                emitted: false,
                finish_requested: false,
                reactor_polls: 0,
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

    pub(super) fn arrival_order(&self) -> u64 {
        self.token.0
    }

    pub(super) fn observe(
        &self,
        invocation: InvocationId,
        cancel: Cancellation,
        deadline: MatchDeadline,
        terminal: tokio::sync::oneshot::Sender<Outcome>,
        registration: Arc<dyn Send + Sync>,
    ) {
        self.state.lock().receipt = Some(Receipt {
            invocation,
            _registration: registration,
            cancel,
            deadline,
            terminal,
        });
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

    pub(super) fn admitted(&self) {
        self.state.lock().admitted = true;
    }

    pub(super) fn reject(&self, reason: AdmissionRejection) {
        let admitted = {
            let mut state = self.state.lock();
            state.route.take();
            state.admitted
        };
        if admitted && matches!(reason, AdmissionRejection::QueueUnavailable) {
            self.select(TerminalReason::QueueUnavailable, 503);
            self.finish();
            return;
        }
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
        let mut state = self.state.lock();
        state.usage.thread_wait_ns = state
            .usage
            .thread_wait_ns
            .saturating_add(waited.as_nanos() as u64);
    }

    pub(super) fn activated_for_hold(&self) {
        self.state.lock().activated_for_hold = true;
    }

    pub(super) fn begin_slice(&self) {
        let mut state = self.state.lock();
        state.usage.in_slice = true;
        state.usage.slices = state.usage.slices.saturating_add(1);
    }

    pub(super) fn add_slice(&self, outcome: &SliceReport) {
        let mut state = self.state.lock();
        state.feedback = match outcome.completion {
            Completion::BudgetKill => Feedback::Killed,
            Completion::Done => Feedback::Completed,
            _ => Feedback::Neutral,
        };
        let usage = &mut state.usage;
        usage.in_slice = false;
        usage.occupancy_ns = usage.occupancy_ns.saturating_add(outcome.occupancy_ns);
        usage.slice_wall_ns = usage.slice_wall_ns.saturating_add(outcome.wall_ns);
        usage.slice_wall_max_ns = usage.slice_wall_max_ns.max(outcome.wall_ns);
        usage.incomplete |=
            outcome.occupancy_measurement == isoplane_sandbox::wasm_sandbox::Metering::Incomplete;
        usage.overage_ns = outcome.overage_ns;
        usage.limit = outcome.execution_limit;
        usage.grace_end = outcome.grace_end;
        usage.trap_kind = outcome.trap.as_ref().map(|trap| trap.kind);
        if outcome.trap.as_ref().is_some_and(|trap| {
            trap.kind == isoplane_sandbox::wasm_sandbox::TrapKind::OccupancyClockUnavailable
        }) {
            state.outcome = Some((TerminalReason::OccupancyClockUnavailable, 500));
        }
    }

    pub(super) fn next_budget(&self) -> SliceBudget {
        self.budget.after(self.usage().occupancy_ns)
    }

    pub(super) fn usage(&self) -> Usage {
        self.state.lock().usage
    }

    pub(super) fn select(&self, reason: TerminalReason, status: u16) {
        let mut state = self.state.lock();
        if !state.emitted {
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
            occupancy_ns: state.usage.occupancy_ns,
            #[cfg(any(test, feature = "test-util"))]
            wall_ns: state.usage.slice_wall_ns,
            #[cfg(any(test, feature = "test-util"))]
            slices: state.usage.slices,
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
        if !state.emitted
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

    pub(super) fn acquisition_failed(&self, error: &anyhow::Error) -> u16 {
        let mut state = self.state.lock();
        state.acquisition_operation = error
            .downcast_ref::<crate::execution_engine::instances::idle::AcquisitionOperation>()
            .map(|operation| operation.0);
        state.acquisition_error_kind = error
            .is::<crate::execution_engine::ReloadedTemplateDiffers>()
            .then_some("reloaded_template_differs");
        let exhausted = error
            .is::<crate::execution_engine::instances::reservations::MemoryCapacityUnavailable>(
        );
        let instance_limit =
            crate::execution_engine::instances::reservations::instance_capacity_exhausted(error);
        let status = if exhausted || instance_limit {
            503
        } else {
            500
        };
        state.outcome = Some((
            if instance_limit {
                TerminalReason::InstanceCapacityUnavailable
            } else if exhausted {
                TerminalReason::MemoryCapacityUnavailable
            } else {
                TerminalReason::AcquisitionFailed
            },
            status,
        ));
        if let Some(error) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        {
            state.io_kind = Some(error.kind());
            state.os_error = error.raw_os_error();
        }
        status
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
        if state.emitted || state.outcome.is_some() {
            return;
        }
        let reason = match result.completion {
            Completion::Done => TerminalReason::Success,
            Completion::Cancelled => TerminalReason::RequestCancelled,
            Completion::Failed => TerminalReason::RequestFailed,
            Completion::Trapped => TerminalReason::GuestTrap,
            Completion::BudgetKill | Completion::BudgetExit => match state.usage.limit {
                Some(isoplane_sandbox::wasm_sandbox::ExecutionLimit::Wall) => {
                    TerminalReason::WallLimit
                }
                Some(isoplane_sandbox::wasm_sandbox::ExecutionLimit::Occupancy) | None => {
                    TerminalReason::OccupancyLimit
                }
            },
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
        self.started_ns
            .zip((self.clock)())
            .and_then(|(start, end)| end.checked_sub(start))
    }

    pub(super) fn donate_to(
        &self,
        background: &Arc<crate::execution_engine::background::BackgroundWork>,
    ) {
        self.state.lock().donation = Some(Arc::downgrade(background));
    }

    pub(super) fn finish(&self) {
        let mut state = self.state.lock();
        state.finish_requested = true;
        if state.reactor_polls != 0 {
            return;
        }
        if state.emitted {
            return;
        }
        let Some((reason, status)) = state.outcome else {
            return;
        };
        state.emitted = true;
        let route = state.route.take();
        let after_kill = state.after_kill.take();
        let feedback = if reason == TerminalReason::CancellationGraceExpired {
            Feedback::Killed
        } else if state.feedback == Feedback::Completed && reason != TerminalReason::Success {
            Feedback::Neutral
        } else {
            state.feedback
        };
        let receipt = state.receipt.take();
        let instance_id = state.instance;
        state.dispatch_permit.take();
        let usage = state.usage;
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
            | TerminalReason::BackgroundFailed
            | TerminalReason::BackgroundCancelled
            | TerminalReason::TransportFailure
            | TerminalReason::QueueUnavailable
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
        if !usage.incomplete && !usage.in_slice {
            if let Some(pool) = donation {
                pool.donate(Duration::from_nanos(
                    self.budget.budget_ns().saturating_sub(usage.occupancy_ns),
                ));
            }
        }
        let total_wall_ns = self.total_wall_ns();
        self.in_scope(|| tracing::info!(
            event = "dispatch_completed", tenant = %self.tenant,
            app = %self.module.app, version = %self.module.version,
            dispatch_token = self.token.0, dispatch_id = self.dispatch_id, dispatch_kind = self.kind,
            instance, acquired, activated_for_hold, outcome = reason.label(), status,
            error_kind, error_classification_complete, acquisition_operation, io_kind, os_error, guest_trap_code,
            occupancy_scope = "dispatch_slices_and_reactor_polls", activation_occupancy_included = false,
            slice_occupancy_ns = usage.occupancy_ns.saturating_sub(usage.reactor_occupancy_ns),
            reactor_occupancy_ns = usage.reactor_occupancy_ns,
            occupancy_ns = usage.occupancy_ns, occupancy_complete = !usage.incomplete && !usage.in_slice,
            slice_wall_ns = usage.slice_wall_ns,
            slice_wall_max_ns = usage.slice_wall_max_ns,
            thread_wait_ns = usage.thread_wait_ns,
            slice_wall_complete = !usage.in_slice,
            total_wall_ns, total_wall_complete = total_wall_ns.is_some(),
            slices = usage.slices, occupancy_budget_ns = self.budget.budget_ns(),
            slice_wall_cap_ns = u64::from(self.budget.slice_wall_ms_cap) * 1_000_000,
            overage_ns = usage.overage_ns, grace_end = usage.grace_end.map(|phase| phase.as_str()),
            "dispatch completed"
        ));
        if let Some(receipt) = receipt {
            let outcome = Outcome {
                invocation: receipt.invocation,
                instance: instance_id,
                reason,
                occupied_ns: (!usage.incomplete && !usage.in_slice).then_some(usage.occupancy_ns),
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

impl crate::execution_engine::accounting::reactor::Observer for InvocationCompletion {
    fn started(&self) {
        self.state.lock().reactor_polls += 1;
    }

    fn interval(&self, ns: Option<u64>) {
        let mut state = self.state.lock();
        match ns {
            Some(ns) => {
                state.usage.occupancy_ns = state.usage.occupancy_ns.saturating_add(ns);
                state.usage.reactor_occupancy_ns =
                    state.usage.reactor_occupancy_ns.saturating_add(ns);
            }
            None => state.usage.incomplete = true,
        }
    }

    fn finished(&self) {
        let mut state = self.state.lock();
        state.reactor_polls -= 1;
        let finish = state.finish_requested && state.reactor_polls == 0;
        drop(state);
        if finish {
            self.finish();
        }
    }
}

pub(super) struct Settlement(Arc<InvocationCompletion>);

impl Drop for Settlement {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.select(TerminalReason::HostPanic, 500);
        }
        self.0.finish();
    }
}

impl ExecutionEngine {
    pub(super) fn completion_owner(
        &self,
        module: &Revision,
        record: &DispatchRecord,
    ) -> anyhow::Result<Arc<InvocationCompletion>> {
        let entry = self
            .lifecycle
            .modules
            .read()
            .get(module)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("module `{module}` is not registered"))?;
        anyhow::ensure!(
            !entry.tenant.trim().is_empty(),
            "module `{module}` has no tenant identity"
        );
        anyhow::ensure!(
            !module.app.trim().is_empty() && !module.version.trim().is_empty(),
            "module `{module}` has incomplete app/version identity"
        );
        InvocationCompletion::new(
            entry,
            record,
            SliceBudget {
                occupancy_ms: record.occupancy_budget_ms,
                slice_wall_ms_cap: self.cfg.slice_wall_ms_cap,
                spent_ns: 0,
            },
            self.completion_clock.read().clone(),
        )
    }
}

#[cfg(test)]
pub(super) mod tests;
