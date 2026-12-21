//! A single execution record survives every suspension and owner handoff.
//! Completion serializes updates with the terminal decision. No response or
//! route state participates in measuring the invocation.
mod aggregate;
mod reporting;
pub(super) use reporting::ExecutionReports;
pub(super) mod clock;
pub(super) mod reactor;
pub(super) mod statistics;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use isoplane_sandbox::wasm_sandbox::{
    ActivationDiagnostic, ActivationError, BudgetEnd, ExecutionLimit, GuestTrap, Metering,
    RemainingBudget, SliceReport,
};

pub use aggregate::ApplicationUsage;
pub(super) use clock::try_read_mono_ns;
pub use clock::{wall_millis, OccupancyInterval};

use isoplane_contracts::{
    dispatch::Refusal,
    guest::{
        invocation::{DispatchKind, GuestDispatch},
        status::TrapCode,
    },
    identity::{
        DispatchId, DispatchToken, InstanceId, InvocationId, RegistrationAuthority,
        RegistrationIdentity,
    },
    observation::ExecutionWork,
    outcome::TerminalReason,
};
use statistics::ExecutionMetrics;
mod finalization;
pub(super) use finalization::AllowanceDonation;

pub(super) fn refusal_label(reason: Refusal) -> &'static str {
    match reason {
        Refusal::Capacity => "capacity",
        Refusal::Cancelled => "request_cancelled",
        Refusal::Expired => "expired",
        Refusal::Forbidden => "forbidden",
        Refusal::StaleTarget => "stale_target",
        Refusal::Overloaded | Refusal::Unavailable => "queue_unavailable",
        Refusal::BreakerOpen => "breaker_open",
        Refusal::BreakerCapacity => "breaker_capacity",
    }
}

#[derive(Debug, thiserror::Error)]
#[error("dispatch correlation identifiers exhausted")]
pub(super) struct CorrelationExhausted;

fn add_saturating(total: &AtomicU64, increment: u64) {
    let _ = total.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
        Some(old.saturating_add(increment))
    });
}

#[cfg(test)]
type CompletionClock = Box<dyn Fn() -> Option<u64> + Send + Sync>;

#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    pub(super) occupancy_ns: u64,
    worker_occupancy_ns: u64,
    reactor_occupancy_ns: u64,
    pub(super) slice_wall_ns: u64,
    /// The longest of the dispatch's slices.
    slice_wall_max_ns: u64,
    /// Time the dispatch's slices spent ready to run, waiting for the
    /// instance's thread while other dispatches' slices ran.
    pub(super) thread_wait_ns: u64,
    pub(super) slices: u32,
    incomplete: bool,
    in_slice: bool,
    overage_ns: u64,
    limit: Option<ExecutionLimit>,
    pub(super) grace_end: Option<BudgetEnd>,
    trap_kind: Option<GuestTrap>,
}

impl Usage {
    fn occupied_ns(self) -> Option<u64> {
        (!self.incomplete && !self.in_slice).then_some(self.occupancy_ns)
    }
}

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Open,
    /// No further entry. Polls that already joined still owe their intervals.
    Draining(TerminalReason, u16),
    Closed,
}

/// One monotonic deadline across all remaining slices and waits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct GraceDeadline(tokio::time::Instant);

impl GraceDeadline {
    pub(super) fn expired(self, now: tokio::time::Instant) -> bool {
        self.0 <= now
    }

    pub(super) async fn wait(self) {
        tokio::time::sleep_until(self.0).await;
    }
}

#[derive(Default)]
pub(super) struct ExecutionRecord {
    usage: Usage,
    evidence: Evidence,
    grace: Option<GraceDeadline>,
    phase: Phase,
    polls: usize,
}

fn charge(total: &mut u64, ns: u64) -> bool {
    let overflow = total.checked_add(ns).is_none();
    *total = total.saturating_add(ns);
    overflow
}

impl ExecutionRecord {
    pub(super) fn closing(&self) -> bool {
        self.phase != Phase::Open
    }

    pub(super) fn add_thread_wait(&mut self, waited: Duration) {
        let ns = u64::try_from(waited.as_nanos()).unwrap_or_else(|_| {
            self.usage.incomplete = true;
            u64::MAX
        });
        self.usage.incomplete |= charge(&mut self.usage.thread_wait_ns, ns);
    }

    fn begin_slice(&mut self) {
        self.usage.in_slice = true;
        self.usage.incomplete |= self.usage.slices == u32::MAX;
        self.usage.slices = self.usage.slices.saturating_add(1);
    }

    pub(super) fn begin_poll(&mut self) -> bool {
        if self.closing() {
            return false;
        }
        self.polls += 1;
        true
    }

    fn charge_poll(&mut self, ns: Option<u64>) {
        let Some(ns) = ns else {
            self.usage.incomplete = true;
            return;
        };
        self.usage.incomplete |= charge(&mut self.usage.occupancy_ns, ns);
        self.usage.incomplete |= charge(&mut self.usage.reactor_occupancy_ns, ns);
    }

    /// The final poll inherits the obligation to publish the terminal record.
    pub(super) fn end_poll(&mut self, ns: Option<u64>) -> bool {
        self.charge_poll(ns);
        self.polls -= 1;
        matches!(self.phase, Phase::Draining(..)) && self.polls == 0
    }
}

/// Attribution is fixed at registration. No observer receives a request
/// path, the grant, a response or the exception behind a host failure.
pub(super) struct GenerationAccounting {
    target: Arc<RegistrationIdentity>,
    tenant: String,
    reports: ExecutionReports,
    metrics: Arc<ExecutionMetrics>,
    meters: Arc<ApplicationUsage>,
    #[cfg(test)]
    clock: std::sync::OnceLock<CompletionClock>,
}

impl GenerationAccounting {
    pub(super) fn new(
        authority: &RegistrationAuthority,
        reports: ExecutionReports,
        metrics: Arc<ExecutionMetrics>,
    ) -> Arc<Self> {
        Arc::new(Self {
            target: authority.identity().clone(),
            tenant: authority.tenant().to_owned(),
            #[cfg(test)]
            clock: std::sync::OnceLock::new(),
            reports,
            meters: Arc::new(ApplicationUsage::for_tenant(
                metrics.tenant_accounting(authority.tenant()),
            )),
            metrics,
        })
    }

    fn timestamp(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(clock) = self.clock.get() {
            return clock();
        }
        try_read_mono_ns()
    }

    #[cfg(test)]
    pub(super) fn use_clock(&self, read: impl Fn() -> Option<u64> + Send + Sync + 'static) {
        assert!(self.clock.set(Box::new(read)).is_ok());
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn record_instance_hold(&self) {
        self.metrics.count(statistics::Count::InstanceHold);
        self.meters.record_instance_hold();
    }

    pub(super) fn meters(&self) -> Arc<ApplicationUsage> {
        self.meters.clone()
    }
}

/// Correlation and both clocks stay with the execution token even if
/// all of its dispatch rights and response handles have already gone.
pub(super) struct ExecutionAccounting {
    source: Arc<GenerationAccounting>,
    attribution: std::sync::OnceLock<reactor::Attribution>,
    work: ExecutionWork,
    token: DispatchToken,
    dispatch_id: DispatchId,
    kind: &'static str,
    span: tracing::Span,
    subscriber: tracing::Dispatch,
    budget: RemainingBudget,
    started_ns: Option<u64>,
}

impl ExecutionAccounting {
    pub(super) fn start(
        source: Arc<GenerationAccounting>,
        invocation: Option<(InvocationId, &GuestDispatch)>,
        budget: RemainingBudget,
    ) -> Result<Self, CorrelationExhausted> {
        let token = DispatchToken::issue().ok_or(CorrelationExhausted)?;
        let (work, dispatch_id, kind) = match invocation {
            Some((id, record)) => (
                ExecutionWork::Invocation(id),
                record.dispatch_id,
                record.kind.label(),
            ),
            None => (
                ExecutionWork::Background(token),
                DispatchId::BACKGROUND,
                DispatchKind::Background.label(),
            ),
        };
        let revision = source.target.revision();
        let span = tracing::info_span!("dispatch",tenant=%source.tenant,app=%revision.app,
            version=%revision.version,dispatch_id=dispatch_id.number(),dispatch_token=token.sequence(),
            dispatch_kind=kind,instance=tracing::field::Empty);
        Ok(Self {
            attribution: Default::default(),
            started_ns: source.timestamp(),
            source,
            work,
            token,
            span,
            dispatch_id,
            kind,
            subscriber: tracing::dispatcher::get_default(Clone::clone),
            budget,
        })
    }

    /// All jobs and their children share one binding. A later request for
    /// attribution cannot move a transferred operation back to the request.
    pub(super) fn attribution<T: reactor::PollAccount + 'static>(
        &self,
        owner: &Arc<T>,
    ) -> reactor::Attribution {
        self.attribution
            .get_or_init(|| reactor::Attribution::new(owner))
            .clone()
    }

    pub(super) fn transfer_polls<T: reactor::PollAccount + 'static>(&self, retained: &Arc<T>) {
        if let Some(binding) = self.attribution.get() {
            binding.transfer(retained);
        }
    }

    pub(super) fn dispatch_id(&self) -> DispatchId {
        self.dispatch_id
    }

    pub(super) fn invocation(&self) -> Option<InvocationId> {
        match self.work {
            ExecutionWork::Invocation(id) => Some(id),
            ExecutionWork::Background(_) => None,
        }
    }

    pub(super) fn arrival(&self) -> DispatchToken {
        self.token
    }

    pub(super) fn in_scope<T>(&self, f: impl FnOnce() -> T) -> T {
        tracing::dispatcher::with_default(&self.subscriber, || self.span.in_scope(f))
    }

    pub(super) fn acquired(&self, id: InstanceId) {
        self.span.record("instance", tracing::field::display(id));
    }

    pub(super) fn refused(&self, reason: Refusal) {
        self.in_scope(|| {
            tracing::warn!(
                event = "dispatch_rejected",
                tenant = %self.source.tenant,
                app = %self.source.target.revision().app,
                version = %self.source.target.revision().version,
                dispatch_id = self.dispatch_id.number(),
                dispatch_token = self.token.sequence(),
                reason = refusal_label(reason),
                "dispatch admission refused"
            )
        })
    }

    fn elapsed_ns(&self) -> Option<u64> {
        self.started_ns
            .zip(self.source.timestamp())
            .and_then(|(start, end)| end.checked_sub(start))
    }

    /// Snapshot the charges and mark entry under the same record lock.
    /// A wake includes earlier slices and attributed reactor polls. The
    /// original debit also preserves fractional background allowances.
    pub(super) fn begin_slice(&self, record: &mut ExecutionRecord) -> RemainingBudget {
        record.begin_slice();
        self.budget.after(
            self.budget
                .spent_ns
                .saturating_add(record.usage.occupancy_ns),
        )
    }

    pub(super) fn charge(&self, record: &mut ExecutionRecord, slice: &SliceReport) {
        self.source.meters.record_slice(&self.source.metrics, slice);
        let usage = &mut record.usage;
        usage.in_slice = false;
        if slice.occupancy_measurement == Metering::NotExecuted {
            usage.slices = usage.slices.saturating_sub(1);
        }
        usage.incomplete |= charge(&mut usage.occupancy_ns, slice.occupancy_ns);
        usage.incomplete |= charge(&mut usage.worker_occupancy_ns, slice.occupancy_ns);
        usage.incomplete |= charge(&mut usage.slice_wall_ns, slice.wall_ns);
        usage.slice_wall_max_ns = usage.slice_wall_max_ns.max(slice.wall_ns);
        usage.incomplete |= slice.occupancy_measurement == Metering::Incomplete;
        usage.overage_ns = slice.overage_ns;
        usage.limit = slice.execution_limit;
        usage.grace_end = slice.grace_end;
        usage.trap_kind = slice.trap.as_ref().map(|trap| trap.kind);
    }
}

/// Error evidence contains only stable classifications. No application
/// data or host error text is copied to the terminal record.
#[derive(Default, Clone, Copy)]
struct Evidence {
    instance: Option<InstanceId>,
    acquired: Option<&'static str>,
    activated_for_hold: bool,
    acquisition_operation: Option<&'static str>,
    activation: Option<ActivationDiagnostic>,
    guest_trap_code: Option<TrapCode>,
}

pub(super) struct FinalRecord {
    usage: Usage,
    evidence: Evidence,
    reason: TerminalReason,
    status: u16,
}

impl ExecutionRecord {
    pub(super) fn limit(&self) -> Option<ExecutionLimit> {
        self.usage.limit
    }

    pub(super) fn budget_end(&self) -> Option<BudgetEnd> {
        self.usage.grace_end
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn usage(&self) -> Usage {
        self.usage
    }

    pub(super) fn acquired(&mut self, instance: InstanceId, source: &'static str) {
        self.evidence.instance = Some(instance);
        self.evidence.acquired = Some(source);
    }
    pub(super) fn activated_for_hold(&mut self) {
        self.evidence.activated_for_hold = true;
    }
    pub(super) fn instance(&self) -> Option<InstanceId> {
        self.evidence.instance
    }
    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn acquisition(&self) -> Option<&'static str> {
        self.evidence.acquired
    }
    pub(super) fn host_trap(&mut self, code: TrapCode) {
        self.evidence.guest_trap_code = Some(code);
    }

    pub(super) fn activation_error(&mut self, error: &ActivationError) {
        self.evidence.acquisition_operation = Some(match error {
            ActivationError::MemoryLimit => "verify_instance",
            _ => "activate_instance",
        });
        self.evidence.activation = error.diagnostic();
    }

    /// The first observed cancellation fixes this deadline across every
    /// subsequent park, resume and contention on the store.
    pub(super) fn arm_grace(&mut self, interval: Duration) -> Option<GraceDeadline> {
        if self.closing() || self.grace.is_some() {
            return None;
        }
        self.grace = Some(GraceDeadline(tokio::time::Instant::now() + interval));
        self.grace
    }

    pub(super) fn grace(&self) -> Option<GraceDeadline> {
        self.grace
    }

    /// Close admission to measurement. A poll already in flight retains
    /// its interval and the last one resumes the finalizer. This never
    /// blocks a worker thread or permits duplicate terminal reports.
    pub(super) fn freeze(&mut self, reason: TerminalReason, status: u16) -> Option<FinalRecord> {
        let (reason, status) = match self.phase {
            Phase::Closed => return None,
            Phase::Open => (reason, status),
            Phase::Draining(frozen, code) => (frozen, code),
        };
        if self.polls != 0 {
            self.phase = Phase::Draining(reason, status);
            return None;
        }
        self.phase = Phase::Closed;
        Some(FinalRecord {
            usage: self.usage,
            evidence: self.evidence,
            reason,
            status,
        })
    }
}

#[cfg(test)]
mod tests;
