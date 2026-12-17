use crate::execution_engine::*;

/// Routes completions onto the exec pool. Weak references, so a discarded
/// instance's late completion is a no-op rather than a resurrection.
pub(in crate::execution_engine) struct ScheduleNotification {
    pub(in crate::execution_engine) queue: Arc<SliceScheduler>,
    pub(in crate::execution_engine) index: Arc<Mutex<HashMap<InstanceId, Weak<ResidentInstance>>>>,
    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) metrics: Arc<ExecutionMetrics>,
}

impl ReadySignal for ScheduleNotification {
    fn signal(&self, owner: InstanceId) {
        let slot = self.index.lock().get(&owner).and_then(Weak::upgrade);
        let Some(s) = slot else {
            // The result is already Ready in the future table; for a live
            // instance this is a dispatch that is never answered.
            #[cfg(any(test, feature = "test-util"))]
            self.metrics.wakes_dropped.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(
                instance = %owner,
                "a completion arrived for an instance that is no longer resident; the wake \
                 is dropped and any dispatch awaiting it will not be answered"
            );
            return;
        };
        #[cfg(any(test, feature = "test-util"))]
        self.metrics.wakes.fetch_add(1, Ordering::Relaxed);
        self.queue.push_wake(WakeItem { slot: s });
    }
}
