use super::FieldViolation;
use crate::ingress_capacity::IngressCapacityPolicy;
use isoplane_execution::execution_engine::{ExecutionConfig, RouteBreakerConfig};
use isoplane_sandbox::wasm_sandbox::GuestResourceLimits;
use serde::{Deserialize, Serialize};
use std::num::{NonZeroU16, NonZeroUsize};

/// The operator's `[host]` table. Decode keys here so an invalid setting keeps
/// its source line, including errors inside a nested budget.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionPolicy {
    instances_per_application: u32,
    pub requests_per_instance: NonZeroU16,
    pub(crate) exec_threads: usize,
    pub(crate) reactor_threads: usize,
    pub(super) queue_depth_per_worker: usize,
    #[serde(rename = "max_idle_per_module")]
    max_idle_per_generation: usize,
    pub(super) buffered_future_bytes: usize,
    slice_wall_ms_cap: u32,
    cancellation_grace_ms: u64,
    pub(super) guest_resources: GuestResourceLimits,
    pub(crate) reclamation: ReclamationConfig,
    #[serde(with = "BreakerSettings")]
    pub(crate) breaker: RouteBreakerConfig,
    pub(crate) sweep_interval_ms: u64,
    background_idle_limit_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(
    remote = "RouteBreakerConfig",
    default = "RouteBreakerConfig::default",
    deny_unknown_fields
)]
struct BreakerSettings {
    max_entries: NonZeroUsize,
    kill_threshold: u32,
    window_ms: u64,
    cooldown_ms: u64,
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        let workers = IngressCapacityPolicy::workers();
        let limits = ExecutionConfig::default();
        Self {
            instances_per_application: limits.instances_per_application,
            requests_per_instance: limits.requests_per_instance,
            exec_threads: workers.execution,
            reactor_threads: workers.reactor,
            queue_depth_per_worker: limits.queue_depth_per_worker,
            max_idle_per_generation: limits.max_idle_per_generation,
            buffered_future_bytes: limits.buffered_future_bytes,
            slice_wall_ms_cap: limits.slice_wall_ms_cap,
            cancellation_grace_ms: limits.cancellation_grace_ms,
            guest_resources: limits.guest_resources,
            reclamation: ReclamationConfig::default(),
            breaker: limits.breaker,
            sweep_interval_ms: limits.sweep_interval_ms,
            background_idle_limit_ms: limits.background_idle_limit_ms,
        }
    }
}

/// Available-memory thresholds for starting and stopping host reclamation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReclamationConfig {
    /// Begin reclaiming handlers below this percentage of available memory.
    pub(crate) reclaim_below_percent: u8,
    /// Stop reclaiming when available memory reaches this percentage.
    pub(crate) recover_above_percent: u8,
}

impl Default for ReclamationConfig {
    fn default() -> Self {
        Self {
            reclaim_below_percent: 10,
            recover_above_percent: 15,
        }
    }
}

impl ExecutionPolicy {
    pub(super) fn validate(&self) -> Result<ExecutionConfig, FieldViolation> {
        let policy = self.reclamation;
        if policy.reclaim_below_percent >= policy.recover_above_percent
            || policy.recover_above_percent > 100
        {
            return Err(FieldViolation::Pressure);
        }
        let limits = ExecutionConfig {
            instances_per_application: self.instances_per_application,
            requests_per_instance: self.requests_per_instance,
            exec_threads: self.exec_threads,
            reactor_threads: self.reactor_threads,
            queue_depth_per_worker: self.queue_depth_per_worker,
            max_idle_per_generation: self.max_idle_per_generation,
            buffered_future_bytes: self.buffered_future_bytes,
            slice_wall_ms_cap: self.slice_wall_ms_cap,
            cancellation_grace_ms: self.cancellation_grace_ms,
            guest_resources: self.guest_resources,
            breaker: self.breaker,
            sweep_interval_ms: self.sweep_interval_ms,
            background_idle_limit_ms: self.background_idle_limit_ms,
            ..ExecutionConfig::default()
        };
        limits.validate().map_err(FieldViolation::InvalidHost)?;
        Ok(limits)
    }
}
