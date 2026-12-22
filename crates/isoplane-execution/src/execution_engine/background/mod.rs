use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

use crate::execution_engine::accounting::reactor::{PollAccount, PollBlocked, PollTransfer};
use crate::execution_engine::instances::{IdleDeadline, IdleWindow};
use crate::execution_engine::lifecycle::{WorkLease, WorkSource};
use crate::execution_engine::operations::{
    ResidentOperations, RetainedOperations, RetainedSignals, RetainedWork,
};
use crate::execution_engine::state::tasks::TaskScope;
use crate::execution_engine::state::RequestBackgroundTurn;
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{IdleTimers, OperationContext, RemainingBudget};

const INITIAL_NS: i64 = 5_000_000_000;
const CAPACITY_NS: i64 = 30_000_000_000;
// Five seconds of occupancy per ten seconds of elapsed host time.
const REFILL_DIVISOR: u64 = 2;

struct Credit {
    retired: bool,
    active_polls: usize,
    work: Option<WorkLease>,
    balance_ns: i64,
    updated: Instant,
    refill_remainder_ns: u64,
    consumed_ns: u64,
    unmeasured_intervals: u64,
    refilled_ns: u64,
    donated_ns: u64,
    throttled_since: Option<Instant>,
    eligible_since: Option<Instant>,
    throttled: Duration,
}

impl Credit {
    fn new(now: Instant) -> Self {
        Self {
            retired: false,
            active_polls: 0,
            work: None,
            balance_ns: INITIAL_NS,
            updated: now,
            refill_remainder_ns: 0,
            consumed_ns: 0,
            unmeasured_intervals: 0,
            refilled_ns: 0,
            donated_ns: 0,
            throttled_since: None,
            eligible_since: None,
            throttled: Duration::ZERO,
        }
    }

    /// Elapsed time and unused request allowance both repay debt before
    /// filling the balance. Only credit that fits counts toward the source.
    fn deposit(&mut self, now: Instant, ns: u128) -> u64 {
        let room = CAPACITY_NS.saturating_sub(self.balance_ns);
        let accepted = ns.min(room as u128) as i64;
        self.balance_ns += accepted;
        if self.balance_ns >= INITIAL_NS {
            if let Some(since) = self.throttled_since.take() {
                self.throttled += now.saturating_duration_since(since);
            }
        }
        accepted as u64
    }

    fn refill(&mut self, now: Instant) {
        let elapsed_ns = now.saturating_duration_since(self.updated).as_nanos();
        let available_ns = elapsed_ns + u128::from(self.refill_remainder_ns);
        let divisor = u128::from(REFILL_DIVISOR);
        self.refill_remainder_ns = (available_ns % divisor) as u64;
        let accepted = self.deposit(now, available_ns / divisor);
        self.refilled_ns = self.refilled_ns.saturating_add(accepted);
        self.updated = now;
    }

    fn donate(&mut self, now: Instant, unused: Duration) {
        self.refill(now);
        let accepted = self.deposit(now, unused.as_nanos());
        self.donated_ns = self.donated_ns.saturating_add(accepted);
    }

    fn allowance(&mut self, now: Instant) -> Result<Duration, Instant> {
        self.refill(now);
        if self.balance_ns >= INITIAL_NS {
            Ok(Duration::from_nanos(self.balance_ns as u64))
        } else {
            self.throttled_since.get_or_insert(now);
            let delay_ns = INITIAL_NS.saturating_sub(self.balance_ns) as u64;
            let delay_ns = delay_ns.saturating_mul(REFILL_DIVISOR);
            Err(now + Duration::from_nanos(delay_ns))
        }
    }

    fn charge(&mut self, now: Instant, occupied: Duration) {
        self.refill(now);
        let ns = occupied.as_nanos().min(i64::MAX as u128) as i64;
        self.balance_ns = self.balance_ns.saturating_sub(ns);
        if self.balance_ns < INITIAL_NS {
            self.eligible_since = None;
        }
        self.consumed_ns = self.consumed_ns.saturating_add(ns as u64);
    }

    fn queued(&mut self, now: Instant) {
        self.refill(now);
        if self.balance_ns >= INITIAL_NS {
            self.eligible_since.get_or_insert(now);
        }
    }
}

/// The instance owner supplies both bounds at activation. Only isolated
/// fixtures can run without a registration.
#[cfg_attr(any(test, feature = "test-util"), derive(Default))]
pub(in crate::execution_engine) struct BackgroundLifetime {
    idle: Arc<IdleDeadline>,
    source: Option<WorkSource>,
}

impl BackgroundLifetime {
    pub(in crate::execution_engine) fn new(idle: Arc<IdleDeadline>, source: WorkSource) -> Self {
        Self {
            idle,
            source: Some(source),
        }
    }
}

enum Demand {
    Inactive,
    Throttled,
    Eligible(Duration),
}

pub(in crate::execution_engine) struct BackgroundWork {
    credit: Mutex<Credit>,
    instance: InstanceId,
    signals: Option<RetainedSignals>,
    lifetime: BackgroundLifetime,
    requested: AtomicBool,
    refill_watch: AtomicBool,
    changed: tokio::sync::Notify,
}

impl BackgroundWork {
    /// Bind retained callbacks and their poll accounting to this allowance.
    /// Neither can be rebound by an individual request.
    pub(in crate::execution_engine) fn bind(
        instance: InstanceId,
        operations: Option<&ResidentOperations>,
        lifetime: BackgroundLifetime,
    ) -> (Arc<Self>, Option<OperationContext>) {
        let signals = operations.map(ResidentOperations::background_signals);
        let work = Arc::new(Self::new(instance, signals, lifetime));
        let context = operations.and_then(|account| {
            let attribution = super::accounting::reactor::Attribution::new(&work);
            let turn = Arc::downgrade(&work);
            account.retained(turn, attribution)
        });
        (work, context)
    }

    fn new(
        instance: InstanceId,
        signals: Option<RetainedSignals>,
        lifetime: BackgroundLifetime,
    ) -> Self {
        let start = lifetime.idle.now();
        Self {
            credit: Mutex::new(Credit::new(start)),
            instance,
            signals,
            lifetime,
            requested: AtomicBool::new(false),
            refill_watch: AtomicBool::new(false),
            changed: tokio::sync::Notify::new(),
        }
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn test_deadline(&self) -> Arc<IdleDeadline> {
        self.lifetime.idle.clone()
    }

    pub(in crate::execution_engine) fn has_work(&self) -> bool {
        self.requested.load(Ordering::Acquire) || self.credit.lock().active_polls > 0
    }

    /// Consider all retained work on idle return, including host operations
    /// without a timer. The instance manager arms expiry independently.
    pub(in crate::execution_engine) fn on_idle(
        self: &Arc<Self>,
        tenant: &str,
        revision: &isoplane_contracts::identity::Revision,
        has_guest_work: bool,
        tasks: &TaskScope,
    ) {
        if has_guest_work
            || self.has_work()
            || self
                .signals
                .as_ref()
                .is_some_and(RetainedSignals::has_retained)
        {
            self.settlement().report(tenant, revision);
        }
        self.turns().schedule(tasks);
    }

    fn next_timer(timers: Option<IdleTimers>, stop_at: Instant) -> Option<Instant> {
        timers?.earliest_deadline.filter(|at| *at < stop_at)
    }

    /// Only an eligible guest callback needs a task. A late wake must
    /// still belong to the same idle period before it can request a turn.
    pub(in crate::execution_engine) fn arm_timer(
        self: &Arc<Self>,
        window: Arc<IdleWindow>,
        timers: Option<IdleTimers>,
        tasks: &TaskScope,
    ) -> Option<tokio::task::AbortHandle> {
        let at = Self::next_timer(timers, window.deadline())?;
        let work = Arc::downgrade(self);
        let scope = tasks.clone();
        Some(tasks.spawn(async move {
            tokio::time::sleep_until(at).await;
            let Some(work) = work.upgrade() else {
                return;
            };
            if work
                .lifetime
                .idle
                .claim_callback(&window, || work.request())
            {
                work.turns().schedule(&scope);
            }
        }))
    }

    pub(in crate::execution_engine) fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }

    pub(in crate::execution_engine) fn ready(&self) -> bool {
        self.requested.load(Ordering::Acquire)
            || self.signals.as_ref().is_some_and(RetainedSignals::ready)
    }

    pub(super) fn turns(self: &Arc<Self>) -> BackgroundTurns<'_> {
        BackgroundTurns(self)
    }

    fn demand(&self) -> Demand {
        if self.signals.is_none() || !self.ready() {
            return Demand::Inactive;
        }
        let mut credit = self.credit.lock();
        if credit.retired {
            return Demand::Inactive;
        }
        match credit.allowance(self.lifetime.idle.now()) {
            Ok(credit) => Demand::Eligible(credit),
            Err(_) => Demand::Throttled,
        }
    }

    /// Take the current reading only after a store claim. An unsuccessful
    /// placement leaves demand intact and will get a new reading next time.
    pub(super) fn grant(&self, slice_wall_ms_cap: u32) -> Option<RemainingBudget> {
        let Demand::Eligible(allowance) = self.demand() else {
            return None;
        };
        // The slice limit is in milliseconds. Carry the rounded fraction
        // as already spent so that resuming never creates fresh credit.
        let occupancy_ms = allowance.as_nanos().div_ceil(1_000_000) as u32;
        Some(RemainingBudget {
            occupancy_ms,
            slice_wall_ms_cap,
            spent_ns: u64::from(occupancy_ms) * 1_000_000 - allowance.as_nanos() as u64,
        })
    }

    pub(in crate::execution_engine) fn observe_queue(&self) {
        if self.ready() {
            self.queued();
        }
    }

    pub(in crate::execution_engine) fn begin_turn(&self) -> Duration {
        self.requested.store(false, Ordering::Release);
        self.take_thread_wait()
    }

    fn notify(&self) -> bool {
        // A refill or donation may have arrived after the idle cutoff.
        if self.lifetime.idle.live_time().is_none() {
            self.requested.store(false, Ordering::Release);
            return false;
        }
        if let Some(host) = &self.signals {
            use crate::execution_engine::state::ScheduleResult;
            if matches!(
                host.schedule(),
                ScheduleResult::Stale | ScheduleResult::Stopped
            ) {
                self.requested.store(false, Ordering::Release);
                return false;
            }
        }
        true
    }

    async fn wait_for_credit(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.credit.lock().retired {
                return;
            }
            let Err(at) = self.allowance() else {
                return;
            };
            tokio::select! {
                () = tokio::time::sleep_until(at) => {},
                () = changed => {},
            }
        }
    }

    fn allowance(&self) -> Result<Duration, Instant> {
        self.credit.lock().allowance(self.lifetime.idle.now())
    }

    fn queued(&self) {
        // Sample after locking, as for a charge or donation. An earlier
        // timestamp could rewind the last refill when these race.
        self.credit.lock().queued(self.lifetime.idle.now());
    }

    fn take_thread_wait(&self) -> Duration {
        self.credit
            .lock()
            .eligible_since
            .take()
            .map_or(Duration::ZERO, |at| {
                self.lifetime.idle.now().saturating_duration_since(at)
            })
    }

    pub(in crate::execution_engine) fn charge(&self, occupied: Duration) {
        self.credit
            .lock()
            .charge(self.lifetime.idle.now(), occupied);
    }

    pub(in crate::execution_engine) fn retire(&self) {
        self.credit.lock().retired = true;
        self.requested.store(false, Ordering::Release);
        self.changed.notify_waiters();
    }

    fn credit_unused(&self, unused: Duration) {
        let mut credit = self.credit.lock();
        if credit.retired {
            return;
        }
        credit.donate(self.lifetime.idle.now(), unused);
        drop(credit);
        self.changed.notify_waiters();
        if self.requested.load(Ordering::Acquire) && self.allowance().is_ok() {
            self.notify();
        }
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn consumed_ns(&self) -> u64 {
        self.credit.lock().consumed_ns
    }

    pub(super) fn settlement(self: &Arc<Self>) -> BackgroundSettlement<'_> {
        BackgroundSettlement(self)
    }
}

/// A finishing request transfers subsequent polls and names their
/// destination for its final measurement. Neither keeps the resident alive.
pub(super) struct DonationTarget(std::sync::Weak<BackgroundWork>);

impl DonationTarget {
    pub(super) fn donate(self, credit: super::accounting::AllowanceDonation) {
        let Some(work) = self.0.upgrade() else {
            return;
        };
        if let Some(unused) = credit.redeem(work.instance) {
            work.credit_unused(unused);
        }
    }
}

/// Settlement can transfer retained results and settle a measured slice.
/// It cannot request a turn, arm a timer or retire the resident.
pub(super) struct BackgroundSettlement<'a>(&'a Arc<BackgroundWork>);

impl BackgroundSettlement<'_> {
    pub(super) fn inherit(self, polls: PollTransfer<'_>) -> DonationTarget {
        polls.to(self.0);
        DonationTarget(Arc::downgrade(self.0))
    }

    pub(super) fn charge_slice(&self, occupancy_ns: u64) {
        self.0.charge(Duration::from_nanos(occupancy_ns));
    }

    /// Authorize only a batch addressed to this live instance.
    pub(super) fn retain(self, work: RetainedWork) -> Result<RetainedOperations, RetainedWork> {
        if self.0.credit.lock().retired {
            return Err(work);
        }
        work.accept(self.0.instance)
    }

    pub(super) fn report(&self, tenant: &str, revision: &isoplane_contracts::identity::Revision) {
        let work = self.0;
        let retained_connections = work
            .signals
            .as_ref()
            .map_or(0, RetainedSignals::connections);
        let credit = work.credit.lock();
        tracing::info!(event = "background_accounting", tenant, app = %revision.app,
            version = %revision.version, instance = work.instance.sequence(), retained_connections,
            occupancy_ns = credit.consumed_ns, refilled_ns = credit.refilled_ns,
            unmeasured_intervals = credit.unmeasured_intervals,
            donated_ns = credit.donated_ns, balance_ns = credit.balance_ns,
            capacity_ns = CAPACITY_NS, resume_balance_ns = INITIAL_NS, refill_occupancy_ns = 1_000_000_000u64,
            refill_interval_ns = 1_000_000_000 * REFILL_DIVISOR,
            throttled_ns = credit.throttled.as_nanos() as u64,
            "instance background allowance");
    }
}

/// A scheduler can check for a turn or schedule a fresh visit. Only
/// placement can take a grant and consume demand on the claimed store.
pub(super) struct BackgroundTurns<'a>(&'a Arc<BackgroundWork>);

impl BackgroundTurns<'_> {
    pub(super) fn eligible(&self) -> bool {
        matches!(self.0.demand(), Demand::Eligible(_))
    }

    /// Refill waits live with the allowance. One observer per instance can
    /// arm a timer, and a donation wakes it without waiting for the timer.
    pub(super) fn schedule(self, tasks: &TaskScope) {
        let work = self.0;
        if tasks.stopped() || work.lifetime.idle.live_time().is_none() {
            return;
        }
        match work.demand() {
            Demand::Inactive => return,
            Demand::Eligible(_) => {
                work.notify();
                return;
            }
            Demand::Throttled => {}
        }
        if work.refill_watch.swap(true, Ordering::AcqRel) {
            return;
        }
        let work = work.clone();
        tasks.spawn(async move {
            work.wait_for_credit().await;
            work.refill_watch.store(false, Ordering::Release);
            if !work.credit.lock().retired && work.ready() {
                work.notify();
            }
        });
    }
}

impl RequestBackgroundTurn for BackgroundWork {
    /// A guest can request a turn while the instance is hot. Wake
    /// coalescing keeps the callback out of the current slice.
    fn request_turn(&self) -> bool {
        // Coalesced and throttled requests can return without a callback.
        // Check the manager's original deadline before accepting either.
        if self.lifetime.idle.live_time().is_none() {
            return false;
        }
        {
            let credit = self.credit.lock();
            if credit.retired {
                return false;
            }
            if self.requested.swap(true, Ordering::AcqRel) {
                return true;
            }
        }
        self.allowance().is_err() || self.notify()
    }
}

impl PollAccount for BackgroundWork {
    fn enter(self: Arc<Self>) -> Result<(), PollBlocked> {
        let mut credit = self.credit.lock();
        // A retained task may wake independently of the store. The idle
        // cutoff applies even while the expiry worker is waiting for a turn.
        let now = self.lifetime.idle.live_time().ok_or(PollBlocked::Closed)?;
        if credit.retired {
            return Err(PollBlocked::Closed);
        }
        if credit.allowance(now).is_err() {
            drop(credit);
            return Err(PollBlocked::Wait(Box::pin(async move {
                self.wait_for_credit().await
            })));
        }
        // Count one background owner across overlapping polls. No join
        // is held while a task is waiting for credit or for I/O.
        if credit.active_polls == 0 {
            if let Some(source) = &self.lifetime.source {
                credit.work = Some(source.join().ok_or(PollBlocked::Closed)?);
            }
        }
        credit.active_polls += 1;
        Ok(())
    }

    fn leave(&self, ns: Option<u64>) {
        let mut credit = self.credit.lock();
        if let Some(ns) = ns {
            credit.charge(self.lifetime.idle.now(), Duration::from_nanos(ns));
        } else {
            credit.unmeasured_intervals = credit.unmeasured_intervals.saturating_add(1);
        }
        credit.active_polls -= 1;
        if credit.active_polls == 0 {
            let work = credit.work.take();
            drop(credit);
            drop(work);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_idle_stop_applies_to_timers_and_non_timer_resources() {
        let now = Instant::now();
        let stop_at = now + Duration::from_secs(300);
        let next = |earliest_deadline| {
            BackgroundWork::next_timer(Some(IdleTimers { earliest_deadline }), stop_at)
        };
        for deadline in [None, Some(stop_at), Some(stop_at + Duration::from_secs(1))] {
            assert_eq!(next(deadline), None);
        }
        let due = now + Duration::from_secs(1);
        assert_eq!(next(Some(due)), Some(due));
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_donation_cannot_revive_retired_instance_work() {
        let pool = BackgroundWork::new(InstanceId::fixture(4), None, Default::default());
        pool.charge(Duration::from_secs(1));
        pool.retire();
        pool.credit_unused(Duration::from_secs(3));
        assert!(pool.allowance().is_err());
        assert_eq!(pool.credit.lock().donated_ns, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn refill_and_donations_repay_debt_without_exceeding_the_credit_cap() {
        let pool = BackgroundWork::new(InstanceId::fixture(1), None, Default::default());
        assert_eq!(pool.allowance(), Ok(Duration::from_secs(5)));
        pool.queued();
        pool.charge(Duration::from_millis(10));
        let eligible_at = Instant::now() + Duration::from_millis(20);
        assert_eq!(pool.allowance(), Err(eligible_at));
        pool.queued();
        assert_eq!(pool.take_thread_wait(), Duration::ZERO);
        tokio::time::advance(Duration::from_millis(20)).await;
        assert_eq!(pool.allowance(), Ok(Duration::from_secs(5)));
        pool.queued();
        pool.charge(Duration::from_secs(6));
        assert_eq!(pool.credit.lock().balance_ns, -1_000_000_000);
        assert!(pool.allowance().is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(pool.allowance().is_err());
        assert_eq!(pool.credit.lock().balance_ns, -500_000_000);
        pool.queued();
        assert_eq!(
            pool.take_thread_wait(),
            Duration::ZERO,
            "allowance delay is not thread wait"
        );
        pool.credit_unused(Duration::from_secs(1));
        assert!(
            pool.allowance().is_err(),
            "positive credit alone does not resume an exhausted pool"
        );
        pool.credit_unused(Duration::from_millis(4500));
        pool.queued();
        tokio::time::advance(Duration::from_nanos(1)).await;
        pool.queued();
        assert_eq!(
            pool.take_thread_wait(),
            Duration::from_nanos(1),
            "coalescing preserves eligibility time"
        );
        assert_eq!(pool.allowance(), Ok(Duration::from_secs(5)));
        pool.credit_unused(Duration::from_secs(60));
        assert_eq!(pool.allowance(), Ok(Duration::from_secs(30)));
        tokio::time::advance(Duration::from_secs(300)).await;
        assert_eq!(pool.allowance(), Ok(Duration::from_secs(30)));
        pool.charge(Duration::from_secs(31));
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(pool.allowance().is_err());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(pool.allowance(), Ok(Duration::from_secs(5)));
        assert_eq!(
            BackgroundWork::new(InstanceId::fixture(2), None, Default::default()).allowance(),
            Ok(Duration::from_secs(5))
        );
    }
    #[tokio::test(start_paused = true)]
    async fn background_reactor_polls_wait_for_credit_and_resume_on_a_donation() {
        use crate::execution_engine::accounting::reactor::{Attribution, TaskUsage};
        use std::future::{poll_fn, Future};
        use std::task::{Context, Poll, Waker};
        let pool = Arc::new(BackgroundWork::new(
            InstanceId::fixture(1),
            None,
            Default::default(),
        ));
        pool.charge(Duration::from_secs(6));
        let attribution = Attribution::new(&pool);
        let meters = Arc::new(crate::execution_engine::accounting::ApplicationUsage::new());
        let polls = std::cell::Cell::new(0);
        let mut operation = Box::pin(TaskUsage::new(meters.clone(), attribution).measure(poll_fn(
            |_| {
                polls.set(polls.get() + 1);
                Poll::<()>::Pending
            },
        )));
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(operation.as_mut().poll(&mut context), Poll::Pending);
        assert_eq!(polls.get(), 0, "no host operation runs while in debt");
        pool.credit_unused(Duration::from_secs(6));
        crate::execution_engine::accounting::clock::with_readings([130, 100], || {
            assert_eq!(operation.as_mut().poll(&mut context), Poll::Pending);
        });
        assert_eq!(polls.get(), 1);
        assert_eq!(pool.credit.lock().unmeasured_intervals, 1);
        assert_eq!(pool.credit.lock().balance_ns, 5_000_000_000);
        crate::execution_engine::accounting::clock::with_readings([100, 130], || {
            assert_eq!(operation.as_mut().poll(&mut context), Poll::Pending);
        });
        assert_eq!(polls.get(), 2);
        assert_eq!(meters.occupancy_ns(), 30);
        assert_eq!(pool.credit.lock().unmeasured_intervals, 1);
        assert_eq!(pool.credit.lock().balance_ns, 5_000_000_000 - 30);
    }
}
