use super::{EventTotals, LocalExecutionObserver, TelemetryError};
use crate::capacity::StartGauge;
use isoplane_execution::execution_engine::ExecutionCounters;
use isoplane_ingress::{IngressSnapshot, LatencySnapshot};

/// Only the host can attach sources and seal observation. Diagnostics
/// receives the bound read operation for the lifetime of its listener.
pub(crate) type MetricsReader = Box<dyn Fn() -> MetricsSnapshot + Send + Sync>;

pub(super) struct Sources {
    engine: ExecutionCounters,
    ingress: Box<dyn Fn() -> IngressSnapshot + Send + Sync>,
    starts: StartGauge,
}

/// One scrape. No owner, lock or lease crosses into the renderer.
#[derive(Debug, Clone, Default)]
pub struct MetricsSnapshot {
    pub execution: EventTotals,
    pub ingress: IngressSnapshot,
    pub dispatches_total: u64,
    /// Measured occupancy: monotonic time over active worker intervals, summed over tenants.
    pub occupancy_ms_total: f64,
    pub activation: LatencySnapshot,
    pub instances_hot: u64,
    pub instances_parked: u64,
    /// Memory pressure has exhausted safe eviction candidates.
    pub activation_paused: bool,
    /// Requests refused because they required another resident instance.
    pub memory_refusals: u64,
    pub traps_total: u64,
    /// Requests refused by the hang breaker, including retained-path capacity refusals.
    pub breaker_rejections: u64,
    /// Lifecycle transitions instance slots refused.
    pub refused_transitions: u64,
}

impl LocalExecutionObserver {
    /// Bind exactly once, after engine construction and before starting listeners.
    pub(crate) fn attach(
        &self,
        engine: ExecutionCounters,
        ingress: impl Fn() -> IngressSnapshot + Send + Sync + 'static,
        starts: StartGauge,
    ) -> Result<(), TelemetryError> {
        self.sources
            .set(Sources {
                engine,
                ingress: Box::new(ingress),
                starts,
            })
            .map_err(|_| TelemetryError::AlreadyAttached)
    }

    pub(crate) fn reader(self: &std::sync::Arc<Self>) -> MetricsReader {
        let observer = self.clone();
        Box::new(move || observer.snapshot())
    }

    /// Copies lifetime totals and gauges without resetting them or consulting live stores.
    pub(crate) fn snapshot(&self) -> MetricsSnapshot {
        let execution = self.events();
        let Some(sources) = self.sources.get() else {
            return MetricsSnapshot {
                execution,
                ..Default::default()
            };
        };
        let engine = sources.engine.snapshot();
        MetricsSnapshot {
            execution,
            ingress: (sources.ingress)(),
            dispatches_total: engine.dispatches,
            occupancy_ms_total: engine.occupancy_ns as f64 / 1e6,
            activation: LatencySnapshot {
                p50_us: engine.activation_p50_us,
                p99_us: engine.activation_p99_us,
                count: engine.activation_count,
                sum_us: engine.activation_sum_us,
            },
            instances_hot: engine.hot,
            instances_parked: engine.parked,
            activation_paused: sources.starts.paused(),
            memory_refusals: engine.memory_refusals,
            traps_total: engine.traps,
            breaker_rejections: engine.breaker_rejections,
            refused_transitions: engine.refused_transitions,
        }
    }
}
