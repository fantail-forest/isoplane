//! Maintenance is deliberately independent of the host pressure loop.
use super::*;

impl InstanceManager {
    /// Warm each in-use generation at most once per sweep. Retired and
    /// dormant deployments do not contribute speculative reads.
    pub(in crate::execution_engine) fn sweep_idle(&self) {
        let now = now_ms();
        let last = self.templates_warmed_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) < TEMPLATE_WARM_INTERVAL_MS {
            return;
        }
        let mut entries = HashMap::new();
        for resident in self.residents.entries.lock().values() {
            let registration = &resident.registration;
            if !registration.closed.load(Ordering::Acquire) {
                entries
                    .entry(registration.authority.id())
                    .or_insert_with(|| registration.lease.clone());
            }
        }
        if entries.is_empty() {
            return;
        }
        self.templates_warmed_ms.store(now, Ordering::Relaxed);
        for entry in entries.into_values() {
            if let Err(error) = entry.image.warm_page_cache() {
                tracing::warn!(module = %entry.image.module(), %error,
                    "could not warm the template's page cache");
            }
        }
    }

    pub(in crate::execution_engine) fn refresh_gauges(&self) {
        let (mut parked, mut hot) = (0u64, 0u64);
        for resident in self.residents.entries.lock().values() {
            match resident.slot.state() {
                LifecycleTier::Hot => hot += 1,
                LifecycleTier::Parked => parked += 1,
                LifecycleTier::Discarded => {}
            }
        }
        self.metrics.parked.store(parked, Ordering::Relaxed);
        self.metrics.hot.store(hot, Ordering::Relaxed);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn ids(&self) -> Vec<InstanceId> {
        self.residents.entries.lock().keys().copied().collect()
    }
}
