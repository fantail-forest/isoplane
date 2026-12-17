//! Maintenance is deliberately independent of the host pressure loop.
use super::*;

impl InstanceManager {
    /// Keep slow page reads off both the reactor and serving CPU workers.
    pub(in crate::execution_engine) fn start_maintenance(
        self: &Arc<Self>,
        interval: Duration,
    ) -> anyhow::Result<()> {
        let instances = Arc::downgrade(self);
        let tasks = self.tasks.clone();
        let name = format!("{}-idle", self.name);
        let subscriber = tracing::dispatcher::get_default(Clone::clone);
        let handle = std::thread::Builder::new().name(name).spawn(move || {
            let _subscriber = tracing::dispatcher::set_default(&subscriber);
            while !tasks.stopped() {
                std::thread::park_timeout(interval);
                if tasks.stopped() {
                    return;
                }
                let Some(manager) = instances.upgrade() else {
                    return;
                };
                let swept =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| manager.sweep_idle()));
                if swept.is_err() {
                    tracing::error!(engine=%manager.name,"a maintenance pass panicked");
                }
            }
        })?;
        *self.maintenance.lock() = Some(handle);
        Ok(())
    }

    pub(in crate::execution_engine) fn join_maintenance(&self) -> ShutdownStatus {
        if let Some(handle) = self.maintenance.lock().take() {
            handle.thread().unpark();
            if handle.thread().id() != std::thread::current().id() && handle.join().is_err() {
                tracing::error!(engine=%self.name,"the maintenance worker panicked while stopping");
                return ShutdownStatus::Failed;
            }
        }
        ShutdownStatus::Stopped
    }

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
            if !registration.is_closed() {
                entries
                    .entry(registration.id())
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
