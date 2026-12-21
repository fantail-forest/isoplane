use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use strum::EnumCount;

/// Exact percentiles over the most recent 4096 observations, with lifetime
/// count and mean. Recording stops if the lifetime count reaches `u64::MAX`.
#[derive(Debug)]
struct Histogram {
    state: Mutex<HistogramState>,
    cap: usize,
}

#[derive(Debug, Default)]
struct HistogramState {
    samples: VecDeque<u64>,
    count: u64,
    sum: u128,
}

struct Summary {
    count: u64,
    sum: u128,
    p50: u64,
    p99: u64,
}

impl Histogram {
    fn summary(&self) -> Summary {
        // Freeze the observation window together with its lifetime counts.
        // Sorting does not block a recording worker.
        let (count, sum, mut samples) = {
            let state = self.state.lock();
            (
                state.count,
                state.sum,
                state.samples.iter().copied().collect::<Vec<_>>(),
            )
        };
        samples.sort_unstable();
        let rank = |percent: usize| {
            samples
                .get(samples.len().saturating_sub(1) * percent / 100)
                .copied()
                .unwrap_or(0)
        };
        Summary {
            count,
            sum,
            p50: rank(50),
            p99: rank(99),
        }
    }

    fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(HistogramState {
                samples: VecDeque::with_capacity(cap),
                ..HistogramState::default()
            }),
            cap,
        }
    }

    /// Records one observation in this field's units.
    fn record(&self, value: u64) {
        let mut state = self.state.lock();
        let Some(count) = state.count.checked_add(1) else {
            tracing::warn!("host histogram lifetime count exhausted; observation dropped");
            return;
        };
        if self.cap != 0 {
            if state.samples.len() == self.cap {
                state.samples.pop_front();
            }
            state.samples.push_back(value);
        }
        state.count = count;
        state.sum += u128::from(value);
    }
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new(4096)
    }
}

/// A component reports the transition it observed. The accounting module
/// owns the counters, their arithmetic and the values exposed to diagnostics.
#[derive(EnumCount)]
pub(in crate::execution_engine) enum Count {
    RequestStart,
    Trap,
    /// Pressure blocked a new store and the final join also failed.
    MemoryRefusal,
    BreakerRefusal,
    /// An invalid lifecycle transition refused by an instance.
    TransitionRefusal,
    #[cfg(any(test, feature = "test-util"))]
    Wake,
    #[cfg(any(test, feature = "test-util"))]
    /// The owner retired or the scheduler stopped before delivery.
    DroppedWake,
    #[cfg(any(test, feature = "test-util"))]
    BudgetExit,
    #[cfg(any(test, feature = "test-util"))]
    BudgetKill,
    #[cfg(any(test, feature = "test-util"))]
    GraceExpiry,
    #[cfg(any(test, feature = "test-util"))]
    InstanceHold,
    #[cfg(any(test, feature = "test-util"))]
    ActivationForHold,
    #[cfg(any(test, feature = "test-util"))]
    MemoryRetirement,
    #[cfg(any(test, feature = "test-util"))]
    Join,
    #[cfg(any(test, feature = "test-util"))]
    Shed,
    #[cfg(any(test, feature = "test-util"))]
    LaunchRefusal,
    DestinationRefusal,
}

#[derive(Debug, Default)]
pub(in crate::execution_engine) struct ExecutionMetrics {
    counts: [AtomicU64; Count::COUNT],
    population: Arc<isoplane_sandbox::wasm_sandbox::StorePopulation>,
    activation_us: Histogram,
    by_tenant: Mutex<BTreeMap<String, Arc<TenantMetrics>>>,
    /// Overage is included in measured occupancy.
    #[cfg(any(test, feature = "test-util"))]
    overage_ns: AtomicU64,
    /// Admission to final response.
    #[cfg(any(test, feature = "test-util"))]
    dispatch_us: Histogram,
    /// Ended dispatches by the outcome and status their completion events carry.
    #[cfg(any(test, feature = "test-util"))]
    dispatch_outcomes: Mutex<BTreeMap<(&'static str, u16), u64>>,
}

#[derive(Debug, Default)]
pub(super) struct TenantMetrics {
    occupancy_ns: AtomicU64,
}

impl TenantMetrics {
    pub(super) fn record_occupancy(&self, ns: u64) {
        super::add_saturating(&self.occupancy_ns, ns);
    }

    fn occupancy_ns(&self) -> u64 {
        self.occupancy_ns.load(Ordering::Relaxed)
    }
}

impl ExecutionMetrics {
    pub(in crate::execution_engine) fn new() -> Self {
        Self::default()
    }

    pub(super) fn tenant_accounting(&self, tenant: &str) -> Arc<TenantMetrics> {
        self.by_tenant
            .lock()
            .entry(tenant.to_owned())
            .or_default()
            .clone()
    }

    pub(in crate::execution_engine) fn count(&self, event: Count) {
        super::add_saturating(&self.counts[event as usize], 1);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn grace_end(&self, end: isoplane_contracts::outcome::BudgetEnd, overage: u64) {
        use isoplane_contracts::outcome::BudgetEnd;
        self.count(match end {
            BudgetEnd::Exited => Count::BudgetExit,
            BudgetEnd::Killed => Count::BudgetKill,
        });
        super::add_saturating(&self.overage_ns, overage);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn terminal(&self, outcome: &'static str, status: u16, elapsed_ns: Option<u64>) {
        let mut totals = self.dispatch_outcomes.lock();
        let count = totals.entry((outcome, status)).or_default();
        *count = count.saturating_add(1);
        if let Some(elapsed) = elapsed_ns {
            self.dispatch_us.record(elapsed / 1_000);
        }
    }

    pub(in crate::execution_engine) fn activated(&self, elapsed: std::time::Duration) {
        self.activation_us
            .record(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX))
    }

    pub(in crate::execution_engine) fn population(
        &self,
    ) -> &Arc<isoplane_sandbox::wasm_sandbox::StorePopulation> {
        &self.population
    }

    pub(in crate::execution_engine) fn snapshot(&self) -> ExecutionSnapshot {
        let stores = self.population.snapshot();
        let activation = self.activation_us.summary();
        let read = |event: Count| self.counts[event as usize].load(Ordering::Relaxed);
        ExecutionSnapshot {
            dispatches: read(Count::RequestStart),
            traps: read(Count::Trap),
            breaker_rejections: read(Count::BreakerRefusal),
            refused_transitions: read(Count::TransitionRefusal),
            parked: stores.parked,
            hot: stores.hot,
            memory_refusals: read(Count::MemoryRefusal),
            activation_count: activation.count,
            activation_sum_us: activation.sum,
            activation_p50_us: activation.p50,
            activation_p99_us: activation.p99,
            occupancy_ns: self
                .by_tenant
                .lock()
                .values()
                .map(|metrics| metrics.occupancy_ns())
                .fold(0, u64::saturating_add),
            #[cfg(any(test, feature = "test-util"))]
            wakes: read(Count::Wake),
            #[cfg(any(test, feature = "test-util"))]
            wakes_dropped: read(Count::DroppedWake),
            #[cfg(any(test, feature = "test-util"))]
            budget_exits: read(Count::BudgetExit),
            #[cfg(any(test, feature = "test-util"))]
            budget_kills: read(Count::BudgetKill),
            #[cfg(any(test, feature = "test-util"))]
            overage_ns: self.overage_ns.load(Ordering::Relaxed),
            #[cfg(any(test, feature = "test-util"))]
            cancellation_grace_kills: read(Count::GraceExpiry),
            #[cfg(any(test, feature = "test-util"))]
            instance_holds: read(Count::InstanceHold),
            #[cfg(any(test, feature = "test-util"))]
            activations_for_holds: read(Count::ActivationForHold),
            #[cfg(any(test, feature = "test-util"))]
            memory_limit_retirements: read(Count::MemoryRetirement),
            #[cfg(any(test, feature = "test-util"))]
            served_activated: activation.count,
            #[cfg(any(test, feature = "test-util"))]
            served_shared: read(Count::Join),
            #[cfg(any(test, feature = "test-util"))]
            shed: read(Count::Shed),
            #[cfg(any(test, feature = "test-util"))]
            pending_cap_rejections: read(Count::LaunchRefusal),
            egress_denials: read(Count::DestinationRefusal),
        }
    }
}

/// A sample of engine activity. Counts and sums span the lifetime of the engine.
/// Activation percentiles use the most recent 4,096 restores. Counts can advance
/// independently while the sample is collected.
#[derive(Debug, Clone)]
pub struct ExecutionSnapshot {
    /// Placements refused under pressure after trying to join an existing resident.
    pub memory_refusals: u64,
    /// Restores timed during placement. Warm reuse and joins do not contribute.
    pub activation_count: u64,
    /// Cumulative elapsed microseconds for those restores.
    pub activation_sum_us: u128,
    /// New request starts and background turns selected for execution. Resuming an
    /// existing request does not increment the count.
    pub dispatches: u64,
    /// Guest traps observed at settlement.
    pub traps: u64,
    /// Requests declined by the per-route circuit breaker.
    pub breaker_rejections: u64,
    /// Attempts to change instance state from an incompatible state.
    pub refused_transitions: u64,
    /// Resident instances between guest turns, including those waiting for operations.
    pub parked: u64,
    /// Instances currently running a guest turn.
    pub hot: u64,
    /// Lower median restore duration in microseconds, or zero before any restore.
    pub activation_p50_us: u64,
    /// 99th percentile restore duration in microseconds, or zero before any restore.
    pub activation_p99_us: u64,
    /// Measured slice and reactor occupancy across all tenants, including
    /// work completed after retirement. A scrape never needs tenant labels.
    pub occupancy_ns: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub wakes: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub wakes_dropped: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub budget_exits: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub budget_kills: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub overage_ns: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub cancellation_grace_kills: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub instance_holds: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub activations_for_holds: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub memory_limit_retirements: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub served_activated: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub served_shared: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub shed: u64,
    #[cfg(any(test, feature = "test-util"))]
    pub pending_cap_rejections: u64,
    /// Connection policy refusals, including the per-instance open limit.
    pub egress_denials: u64,
}
/// Observation authority alone. Keeping this handle never retains a
/// worker, registration, scheduling queue or application instance.
#[derive(Clone)]
pub struct ExecutionCounters(Arc<ExecutionMetrics>);
impl ExecutionCounters {
    pub(in crate::execution_engine) fn new(source: &Arc<ExecutionMetrics>) -> Self {
        Self(source.clone())
    }
    /// Only measurements with both clock readings contribute a sample.
    #[cfg(any(test, feature = "test-util"))]
    pub fn measured_dispatches(&self) -> u64 {
        self.0.dispatch_us.summary().count
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn dispatch_outcomes(&self) -> BTreeMap<(&'static str, u16), u64> {
        self.0.dispatch_outcomes.lock().clone()
    }

    /// Lifetime occupancy for a single tenant, including its late reactor polls.
    /// Reading a missing tenant never creates a counter for it.
    pub fn tenant_occupancy_ns(&self, tenant: &str) -> Option<u64> {
        self.0
            .by_tenant
            .lock()
            .get(tenant)
            .map(|metrics| metrics.occupancy_ns())
    }

    /// Read the latest totals even after the engine has shut down.
    pub fn snapshot(&self) -> ExecutionSnapshot {
        self.0.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_writers_replace_the_entire_retained_window() {
        let histogram = Histogram::new(4);
        for value in 0..4 {
            histogram.record(value);
        }
        let ready = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for value in 100..104 {
                let histogram = &histogram;
                let ready = &ready;
                scope.spawn(move || {
                    ready.wait();
                    histogram.record(value);
                });
            }
            ready.wait();
        });
        let retained = histogram.summary();
        assert_eq!(retained.p50, 101);
        assert_eq!(retained.p99, 102);
        assert_eq!(retained.count, 8);
        assert_eq!(retained.sum, 412);
    }

    #[test]
    fn the_window_evicts_the_oldest_sample_and_totals_remain_lifetime() {
        let histogram = Histogram::new(2);
        for value in [90, 10, 20] {
            histogram.record(value);
        }
        assert_eq!(histogram.state.lock().samples, [10, 20]);
        let retained = histogram.summary();
        assert_eq!(retained.p50, 10);
        assert_eq!(retained.p99, 10);
        assert_eq!(retained.count, 3);
        assert_eq!(retained.sum, 120);
        histogram.record(30);
        let rolled = histogram.summary();
        assert_eq!(
            rolled.p50, 20,
            "the second survivor becomes the next lower rank"
        );
        assert_eq!(rolled.count, 4);
        assert_eq!(rolled.sum, 150);
    }

    #[test]
    fn zero_capacity_retains_only_lifetime_totals() {
        let histogram = Histogram::new(0);
        histogram.record(u64::MAX);
        histogram.record(u64::MAX);
        let retained = histogram.summary();
        assert_eq!(retained.p99, 0);
        assert_eq!(retained.count, 2);
        assert_eq!(retained.sum, 2 * u128::from(u64::MAX));
        assert!(histogram.state.lock().samples.is_empty());
    }

    #[test]
    fn an_exhausted_count_keeps_the_last_valid_distribution() {
        let histogram = Histogram::new(1);
        {
            let mut state = histogram.state.lock();
            state.count = u64::MAX - 1;
            state.sum = u128::from(u64::MAX - 1) * u128::from(u64::MAX);
        }
        histogram.record(u64::MAX);
        histogram.record(0);
        let retained = histogram.summary();
        assert_eq!(retained.count, u64::MAX);
        assert_eq!(retained.sum, u128::from(u64::MAX) * u128::from(u64::MAX));
        assert_eq!(retained.p99, u64::MAX);
    }

    #[test]
    fn percentiles_are_exact_over_the_window() {
        let h = Histogram::new(1000);
        for i in 1..=100u64 {
            h.record(i);
        }
        let retained = h.summary();
        assert_eq!(retained.count, 100, "every sample is counted");
        assert_eq!(retained.p50, 50, "nearest rank, lower inclusive");
        assert_eq!(retained.p99, 99, "p99 of 1..=100");
        assert_eq!(retained.sum, 5_050, "the sum of 1..=100");
    }

    #[test]
    fn an_empty_histogram_reads_zero_rather_than_panicking() {
        let h = Histogram::default();
        let retained = h.summary();
        assert_eq!(retained.p50, 0, "no samples, no p50");
        assert_eq!(retained.p99, 0, "no samples, no p99");
        assert_eq!(retained.sum, 0, "no samples, no sum");
    }
}
