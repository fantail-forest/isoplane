//! Maintenance is deliberately independent of the host pressure loop.
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use super::InstanceManager;
use crate::execution_engine::{accounting::wall_millis, shutdown::ShutdownStatus};

// Re-warm live templates before a later activation needs to fault them in.
const TEMPLATE_WARM_INTERVAL_MS: u64 = 10_000;

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::InstanceId;

impl InstanceManager {
    /// Keep slow page reads off both the reactor and serving CPU workers.
    pub(in crate::execution_engine) fn start_maintenance(
        self: &Arc<Self>,
        interval: Duration,
    ) -> std::io::Result<()> {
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
        let now = wall_millis();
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
                    .or_insert_with(|| registration.generation().executable.clone());
            }
        }
        if entries.is_empty() {
            return;
        }
        self.templates_warmed_ms.store(now, Ordering::Relaxed);
        for entry in entries.into_values() {
            if let Err(error) = entry.image.warm_page_cache() {
                tracing::warn!(module = %entry.image.revision(), %error,
                    "could not warm the template's page cache");
            }
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn ids(&self) -> Vec<InstanceId> {
        self.residents.entries.lock().keys().copied().collect()
    }
}
