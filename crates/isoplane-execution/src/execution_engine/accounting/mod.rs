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
    BudgetEnd, ExecutionLimit, GuestTrap, Metering, RemainingBudget, SliceReport,
};

pub use aggregate::ApplicationUsage;
pub use clock::{try_read_mono_ns, OccupancyInterval};

use isoplane_contracts::{
    guest::{invocation::DispatchRecord, status::TrapCode},
    identity::{InstanceId, InvocationId, RegistrationId, Revision},
    observation::ExecutionWork,
    outcome::TerminalReason,
};
use statistics::ExecutionMetrics;
mod finalization;
pub(super) use finalization::AllowanceDonation;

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

fn add_occupied(total: &AtomicU64, ns: u64) {
    let _ = total.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
        Some(old.saturating_add(ns))
    });
}

pub(super) type CompletionClock = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    pub(super) occupancy_ns: u64,
    pub(super) worker_occupancy_ns: u64,
    pub(super) reactor_occupancy_ns: u64,
    pub(super) slice_wall_ns: u64,
    /// The longest of the dispatch's slices.
    pub(super) slice_wall_max_ns: u64,
    /// Time the dispatch's slices spent ready to run, waiting for the
    /// instance's thread while other dispatches' slices ran.
    pub(super) thread_wait_ns: u64,
    pub(super) slices: u32,
    pub(super) incomplete: bool,
    pub(super) in_slice: bool,
    pub(super) overage_ns: u64,
    pub(super) limit: Option<ExecutionLimit>,
    pub(super) grace_end: Option<BudgetEnd>,
    pub(super) trap_kind: Option<GuestTrap>,
}

impl Usage {
    pub(super) fn occupied_ns(self) -> Option<u64> {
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

#[derive(Default)]
pub(super) struct ExecutionRecord {
    usage: Usage,
    evidence: Evidence,
    grace: Option<tokio::time::Instant>,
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

    pub(super) fn begin_slice(&mut self) {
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

    pub(super) fn charge_poll(&mut self, ns: Option<u64>) {
        let Some(ns) = ns else {
            self.usage.incomplete = true;
            return;
        };
        self.usage.incomplete |= charge(&mut self.usage.occupancy_ns, ns);
        self.usage.incomplete |= charge(&mut self.usage.reactor_occupancy_ns, ns);
    }

    /// The final poll inherits the obligation to publish the terminal record.
    pub(super) fn end_poll(&mut self) -> bool {
        self.polls -= 1;
        matches!(self.phase, Phase::Draining(..)) && self.polls == 0
    }
}

/// Attribution is fixed at registration. No observer receives a request
/// path, the grant, a response or the exception behind a host failure.
pub(super) struct GenerationAccounting {
    registration: RegistrationId,
    tenant: String,
    revision: Revision,
    reports: ExecutionReports,
    metrics: Arc<ExecutionMetrics>,
    meters: Arc<ApplicationUsage>,
}

impl GenerationAccounting {
    pub(super) fn new(
        registration: RegistrationId,
        tenant: &str,
        revision: &Revision,
        reports: ExecutionReports,
        metrics: Arc<ExecutionMetrics>,
    ) -> Arc<Self> {
        Arc::new(Self {
            registration,
            tenant: tenant.to_owned(),
            revision: revision.clone(),
            reports,
            meters: Arc::new(ApplicationUsage::for_tenant(
                metrics.tenant_accounting(tenant),
            )),
            metrics,
        })
    }

    pub(super) fn meters(&self) -> Arc<ApplicationUsage> {
        self.meters.clone()
    }
}

/// Correlation and both clocks stay with the execution token even if
/// all of its dispatch rights and response handles have already gone.
pub(super) struct ExecutionAccounting {
    source: Arc<GenerationAccounting>,
    work: ExecutionWork,
    token: DispatchToken,
    dispatch_id: u64,
    kind: &'static str,
    span: tracing::Span,
    subscriber: tracing::Dispatch,
    budget: RemainingBudget,
    started_ns: Option<u64>,
    clock: CompletionClock,
}

impl ExecutionAccounting {
    pub(super) fn start(
        source: Arc<GenerationAccounting>,
        record: &DispatchRecord,
        invocation: Option<InvocationId>,
        budget: RemainingBudget,
        clock: CompletionClock,
    ) -> anyhow::Result<Self> {
        let token = DispatchToken::next(&NEXT_TOKEN)?;
        let work = invocation.map_or(
            ExecutionWork::Background(token.0),
            ExecutionWork::Invocation,
        );
        let revision = &source.revision;
        let span = tracing::info_span!("dispatch",tenant=%source.tenant,app=%revision.app,
            version=%revision.version,dispatch_id=record.dispatch_id,dispatch_token=token.0,
            dispatch_kind=record.kind.label(),instance=tracing::field::Empty);
        Ok(Self {
            source,
            work,
            token,
            span,
            dispatch_id: record.dispatch_id,
            kind: record.kind.label(),
            subscriber: tracing::dispatcher::get_default(Clone::clone),
            budget,
            started_ns: clock(),
            clock,
        })
    }

    pub(super) fn dispatch_id(&self) -> u64 {
        self.dispatch_id
    }

    pub(super) fn invocation(&self) -> Option<InvocationId> {
        match self.work {
            ExecutionWork::Invocation(id) => Some(id),
            ExecutionWork::Background(_) => None,
        }
    }

    pub(super) fn arrival(&self) -> u64 {
        self.token.0
    }

    pub(super) fn in_scope<T>(&self, f: impl FnOnce() -> T) -> T {
        tracing::dispatcher::with_default(&self.subscriber, || self.span.in_scope(f))
    }

    pub(super) fn acquired(&self, id: InstanceId) {
        self.span.record("instance", tracing::field::display(id));
    }

    pub(super) fn refused(&self, reason: &'static str) {
        self.in_scope(||tracing::warn!(event="dispatch_rejected",tenant=%self.source.tenant,
            app=%self.source.revision.app,version=%self.source.revision.version,dispatch_id=self.dispatch_id,
            dispatch_token=self.token.0,reason,"dispatch admission refused"))
    }

    fn elapsed_ns(&self) -> Option<u64> {
        self.started_ns
            .zip((self.clock)())
            .and_then(|(start, end)| end.checked_sub(start))
    }

    pub(super) fn remaining(&self, usage: Usage) -> RemainingBudget {
        self.budget
            .after(self.budget.spent_ns.saturating_add(usage.occupancy_ns))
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
    acquisition_error_kind: Option<&'static str>,
    io_kind: Option<std::io::ErrorKind>,
    os_error: Option<i32>,
    guest_trap_code: Option<TrapCode>,
}

pub(super) struct FinalRecord {
    usage: Usage,
    evidence: Evidence,
    reason: TerminalReason,
    status: u16,
}

impl ExecutionRecord {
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

    pub(super) fn acquisition_error(&mut self, error: &anyhow::Error) {
        let state = &mut self.evidence;
        state.acquisition_operation = error
            .downcast_ref::<crate::execution_engine::state::AcquisitionOperation>()
            .map(|operation| operation.0);
        state.acquisition_error_kind = error
            .chain()
            .any(|source| source.is::<isoplane_sandbox::wasm_sandbox::ReloadedTemplateDiffers>())
            .then_some("reloaded_template_differs");
        if let Some(error) = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        {
            state.io_kind = Some(error.kind());
            state.os_error = error.raw_os_error();
        }
    }

    /// The first observed cancellation fixes this deadline across every
    /// subsequent park, resume and contention on the store.
    pub(super) fn arm_grace(&mut self, deadline: tokio::time::Instant) -> bool {
        if self.closing() || self.grace.is_some() {
            return false;
        }
        self.grace = Some(deadline);
        true
    }

    pub(super) fn grace(&self) -> Option<tokio::time::Instant> {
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
