use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use isoplane_contracts::identity::CodeTier;
use parking_lot::Mutex;

/// A bounded-memory lifetime distribution over microseconds, with four buckets
/// per power of two and inclusive bucket-upper quantiles. Recording stops if
/// the lifetime count reaches `u64::MAX`.
#[derive(Debug)]
struct Histogram {
    state: Mutex<HistogramState>,
}

#[derive(Debug)]
struct HistogramState {
    distribution: histogram::Histogram,
    count: u64,
    sum_us: u128,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    /// Creates an empty histogram covering every `u64` microsecond value.
    fn new() -> Self {
        let distribution = histogram::Histogram::new(2, 64)
            .expect("grouping power 2 is below maximum power 64, within the supported range");
        Self {
            state: Mutex::new(HistogramState {
                distribution,
                count: 0,
                sum_us: 0,
            }),
        }
    }

    /// Records one microsecond observation without narrowing its range.
    fn record_us(&self, us: u64) {
        let mut state = self.state.lock();
        let Some(count) = state.count.checked_add(1) else {
            tracing::warn!("HTTP histogram lifetime count exhausted; observation dropped");
            return;
        };
        if let Err(error) = state.distribution.increment(us) {
            tracing::error!(%error, us, "HTTP histogram rejected an observation");
            return;
        }
        state.count = count;
        state.sum_us += u128::from(us);
    }

    /// Records a duration, saturating values beyond `u64::MAX` microseconds.
    fn record(&self, duration: std::time::Duration) {
        self.record_us(duration.as_micros().min(u128::from(u64::MAX)) as u64);
    }

    fn snapshot(&self) -> LatencySnapshot {
        let state = self.state.lock();
        let rank = |q| match state.distribution.quantile_bucket(q) {
            Ok(Some(bucket)) => bucket.end(),
            Ok(None) => 0,
            Err(error) => {
                tracing::error!(%error, quantile=q, "HTTP histogram rejected a quantile");
                0
            }
        };
        LatencySnapshot {
            count: state.count,
            sum_us: state.sum_us,
            p50_us: rank(0.50),
            p99_us: rank(0.99),
        }
    }
}

/// Lifetime totals and inclusive quantile bounds sampled together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatencySnapshot {
    /// Number of observations represented in the distribution.
    pub count: u64,
    /// Total elapsed microseconds across the observations.
    pub sum_us: u128,
    /// Inclusive upper bound of the median bucket, or zero before any samples.
    pub p50_us: u64,
    /// Inclusive upper bound of the 99th percentile bucket, or zero before any samples.
    pub p99_us: u64,
}

/// Fixed-size values with no connection, request or application handles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IngressSnapshot {
    /// Requests received, including those refused before dispatch.
    pub requests_total: u64,
    /// Requests that transferred to an invocation owner.
    pub accepted: u64,
    /// Committed HTTP responses by status class. Index 2 counts 2xx and index 5 includes
    /// 5xx and higher codes.
    pub committed: [u64; 6],
    /// Requests hidden or unknown at lookup or dispatch. A handler returning 404 does not
    /// count.
    pub requests_404: u64,
    /// Requests refused for overload by HTTP admission.
    pub requests_shed: u64,
    /// Host failures obtaining an invocation ID, a route or an accepted reply.
    pub requests_failed: u64,
    /// Dispatch attempts after HTTP admission to a fast-tier target.
    pub dispatches_tier_fast: u64,
    /// Dispatch attempts after HTTP admission to an optimized target.
    pub dispatches_tier_optimized: u64,
    /// Greatest catalog generation observed at request intake.
    pub route_generation: u64,
    /// Lifetime of requests observed through response delivery or cancellation.
    pub request_latency: LatencySnapshot,
    /// Queue delays for waiters that obtained permission to proceed.
    pub admission_wait: LatencySnapshot,
}

/// HTTP observations independent of final guest execution accounting.
#[derive(Debug, Default)]
pub struct IngressMetrics {
    requests_total: AtomicU64,
    /// Only successful dispatcher decisions.
    accepted: AtomicU64,
    /// Responses committed to the transport, partitioned by HTTP status class.
    committed: [AtomicU64; 6],
    requests_404: AtomicU64,
    requests_shed: AtomicU64,
    requests_failed: AtomicU64,
    dispatches_tier_fast: AtomicU64,
    dispatches_tier_optimized: AtomicU64,

    route_generation: AtomicU64,

    /// Time from intake through HTTP body delivery.
    request_latency: Histogram,
    /// Time in the admission queue before a permit was granted.
    admission_wait: Histogram,
}

impl IngressMetrics {
    /// Start recording HTTP activity for a listener.
    pub fn new() -> Self {
        Self::default()
    }

    /// Each latency series is sampled once under its own recording lock.
    pub fn snapshot(&self) -> IngressSnapshot {
        IngressSnapshot {
            requests_total: self.requests_total.load(Relaxed),
            accepted: self.accepted.load(Relaxed),
            committed: self
                .committed
                .each_ref()
                .map(|counter| counter.load(Relaxed)),
            requests_404: self.requests_404.load(Relaxed),
            requests_shed: self.requests_shed.load(Relaxed),
            requests_failed: self.requests_failed.load(Relaxed),
            dispatches_tier_fast: self.dispatches_tier_fast.load(Relaxed),
            dispatches_tier_optimized: self.dispatches_tier_optimized.load(Relaxed),
            route_generation: self.route_generation.load(Relaxed),
            request_latency: self.request_latency.snapshot(),
            admission_wait: self.admission_wait.snapshot(),
        }
    }

    pub(crate) fn received(&self) {
        count(&self.requests_total);
    }

    /// A catalog can report the snapshot used by a lookup, including a miss.
    /// The observer can only advance this listener's generation gauge.
    pub fn route_observer(self: &std::sync::Arc<Self>) -> impl Fn(u64) + Send + Sync + 'static {
        let metrics = self.clone();
        move |generation| metrics.saw_generation(generation)
    }

    fn saw_generation(&self, generation: u64) {
        self.route_generation.fetch_max(generation, Relaxed);
    }

    pub(crate) fn committed(&self, status: hyper::StatusCode) {
        count(&self.committed[usize::from(status.as_u16() / 100).min(5)]);
    }

    pub(crate) fn unrouted(&self) {
        count(&self.requests_404);
    }
    pub(crate) fn failed(&self) {
        count(&self.requests_failed);
    }
    pub(crate) fn accepted(&self) {
        count(&self.accepted);
    }
    pub(crate) fn shed(&self) {
        count(&self.requests_shed);
    }
    pub(crate) fn queued(&self, wait: std::time::Duration) {
        self.admission_wait.record(wait);
    }
    pub(crate) fn finished(&self, elapsed: std::time::Duration) {
        self.request_latency.record(elapsed);
    }
    pub(crate) fn note_tier(&self, tier: CodeTier) {
        count(match tier {
            CodeTier::Fast => &self.dispatches_tier_fast,
            CodeTier::Optimized => &self.dispatches_tier_optimized,
        });
    }
}

fn count(counter: &AtomicU64) {
    counter
        .fetch_update(Relaxed, Relaxed, |n| n.checked_add(1))
        .unwrap_or(u64::MAX);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrapes_freeze_their_values_and_lifetime_counters_saturate() {
        let metrics = IngressMetrics::new();
        metrics.requests_total.store(u64::MAX - 1, Relaxed);
        metrics.received();
        metrics.saw_generation(7);
        metrics.committed(hyper::StatusCode::OK);
        metrics.finished(std::time::Duration::from_micros(1));
        let frozen = metrics.snapshot();
        assert_eq!(metrics.snapshot(), frozen);
        metrics.received();
        metrics.saw_generation(6);
        metrics.committed(hyper::StatusCode::OK);
        metrics.finished(std::time::Duration::from_micros(3));
        assert_eq!(frozen.committed[2], 1);
        assert_eq!(
            frozen.request_latency,
            LatencySnapshot {
                count: 1,
                sum_us: 1,
                p50_us: 1,
                p99_us: 1
            }
        );
        let current = metrics.snapshot();
        assert_eq!(current.requests_total, u64::MAX);
        assert_eq!(current.route_generation, 7);
        assert_eq!(current.committed[2], 2);
        assert_eq!(
            (
                current.request_latency.count,
                current.request_latency.sum_us
            ),
            (2, 4)
        );
    }

    #[test]
    fn a_single_value_is_never_above_its_quantile_bucket() {
        for value_us in [0, 1, 2, 3, 95, u64::MAX] {
            let metrics = IngressMetrics::new();
            metrics.request_latency.record_us(value_us);
            assert!(
                metrics.request_latency.snapshot().p99_us as f64 >= value_us as f64,
                "p99 {} is below its only observation {value_us}",
                metrics.request_latency.snapshot().p99_us as f64
            );
            assert_eq!(metrics.request_latency.snapshot().count, 1);
        }
    }

    #[test]
    fn large_observations_keep_their_totals_and_storage_is_bounded() {
        let metrics = IngressMetrics::new();
        let histogram = &metrics.request_latency;
        let buckets = histogram.state.lock().distribution.config().total_buckets();
        for _ in 0..1000 {
            histogram.record_us(u64::MAX);
        }
        assert_eq!(histogram.snapshot().count, 1000);
        assert_eq!(histogram.snapshot().sum_us, 1000 * u128::from(u64::MAX));
        assert_eq!(histogram.snapshot().p99_us as f64, u64::MAX as f64);
        assert_eq!(
            histogram.state.lock().distribution.config().total_buckets(),
            buckets
        );
        assert!(buckets <= 256, "four buckets per power of two");
    }

    #[test]
    fn durations_beyond_the_microsecond_range_saturate() {
        let histogram = Histogram::new();
        histogram.record(std::time::Duration::MAX);
        assert_eq!(histogram.snapshot().count, 1);
        assert_eq!(histogram.snapshot().sum_us, u128::from(u64::MAX));
        assert_eq!(histogram.snapshot().p99_us as f64, u64::MAX as f64);
    }

    #[test]
    fn concurrent_observations_preserve_their_count_and_sum() {
        let metrics = IngressMetrics::new();
        let ready = std::sync::Barrier::new(5);
        std::thread::scope(|scope| {
            for value_us in 100..104 {
                let ready = &ready;
                let histogram = &metrics.request_latency;
                scope.spawn(move || {
                    ready.wait();
                    for _ in 0..1000 {
                        histogram.record_us(value_us);
                    }
                });
            }
            ready.wait();
        });
        assert_eq!(metrics.request_latency.snapshot().count, 4000);
        assert_eq!(metrics.request_latency.snapshot().sum_us, 406_000);
        assert!(metrics.request_latency.snapshot().p99_us as f64 >= 103.0);
    }

    #[test]
    fn an_exhausted_count_keeps_the_last_valid_distribution() {
        let histogram = Histogram::new();
        {
            let mut state = histogram.state.lock();
            state.distribution.add(u64::MAX, u64::MAX - 1).unwrap();
            state.count = u64::MAX - 1;
            state.sum_us = u128::from(u64::MAX - 1) * u128::from(u64::MAX);
        }
        histogram.record_us(u64::MAX);
        histogram.record_us(0);
        assert_eq!(histogram.snapshot().count, u64::MAX);
        assert_eq!(
            histogram.snapshot().sum_us,
            u128::from(u64::MAX) * u128::from(u64::MAX)
        );
        assert_eq!(histogram.snapshot().p99_us as f64, u64::MAX as f64);
    }

    #[test]
    fn histogram_quantiles_are_within_one_bucket() {
        let h = Histogram::new();
        for i in 1..=1000u64 {
            h.record_us(i);
        }
        let p50 = h.snapshot().p50_us as f64;
        assert!(
            (400.0..=640.0).contains(&p50),
            "p50 of 1..=1000 must land in the bucket around 500, was {p50}"
        );
        let p99 = h.snapshot().p99_us as f64;
        assert!(
            (960.0..=1300.0).contains(&p99),
            "p99 of 1..=1000 must land in the bucket around 990, was {p99}"
        );
    }

    #[test]
    fn histogram_is_monotone_in_the_quantile() {
        let h = Histogram::new();
        for i in [1u64, 5, 50, 500, 5_000, 50_000] {
            h.record_us(i);
        }
        assert!(
            h.snapshot().p50_us <= h.snapshot().p99_us,
            "p50 cannot exceed p99"
        );
        assert_eq!(h.snapshot().count, 6, "every sample is counted");
    }

    #[test]
    fn an_empty_histogram_reports_zero_not_nan() {
        let h = Histogram::new();
        assert_eq!(
            h.snapshot().p50_us as f64,
            0.0,
            "no samples is a zero quantile"
        );
    }
}
