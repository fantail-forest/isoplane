use crate::execution_engine::*;

impl ExecutionEngine {
    /// Starts the grace of a dispatch whose cancellation has been requested,
    /// once: when it runs out, a wake finds the dispatch and kills it if it
    /// is still in progress.
    pub(in crate::execution_engine) fn arm_grace(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        did: u64,
    ) {
        if !slot
            .ctx
            .dispatch(did)
            .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            return;
        }
        let deadline =
            tokio::time::Instant::now() + Duration::from_millis(self.cfg.cancellation_grace_ms);
        if !self.instances.start_grace(slot.id, did, deadline) {
            return;
        }
        let executor = Arc::downgrade(self);
        let watched = Arc::downgrade(slot);
        let stopping = self.scheduler.stopping.clone();
        self.cleanup.spawn_on(
            async move {
                tokio::select! {
                    () = tokio::time::sleep_until(deadline) => {},
                    () = stopping.cancelled() => return,
                }
                let (Some(executor), Some(slot)) = (executor.upgrade(), watched.upgrade()) else {
                    return;
                };
                if executor
                    .instances
                    .with_active(slot.id, did, |_| ())
                    .is_some()
                {
                    executor.queue_wake(slot);
                }
            },
            &self.rt.reactor,
        );
    }

    /// Kills the dispatches whose grace has run out, evicting the instance
    /// and failing every other dispatch on it. Returns true if it did.
    pub(in crate::execution_engine) fn kill_after_grace(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) -> bool {
        let now = tokio::time::Instant::now();
        let (expired, others): (Vec<_>, Vec<_>) = self
            .instances
            .active
            .with(&slot.id, |active| {
                active
                    .iter()
                    .map(|dispatch| {
                        let expired = dispatch.grace_deadline.is_some_and(|at| at <= now);
                        (dispatch.dispatch_id, expired)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
            .into_iter()
            .partition(|(_, expired)| *expired);
        let Some(((last, _), expired)) = expired.split_last() else {
            return false;
        };
        tracing::warn!(
            tenant = %entry.lease.owner, instance = %slot.id,
            dispatches = ?expired.iter().map(|(id, _)| *id).chain([*last]).collect::<Vec<_>>(),
            grace_ms = self.cfg.cancellation_grace_ms,
            "dispatch still in progress after the grace for its cancellation: killing its instance"
        );
        for (dispatch, _) in others {
            self.fail_dispatch(
                slot,
                dispatch,
                TerminalReason::InstanceDiscarded,
                503,
                "instance_discarded",
            );
            self.end_dispatch_books(slot, dispatch);
        }
        for &(dispatch, _) in expired {
            self.fail_grace_expired(slot, dispatch);
            self.end_dispatch_books(slot, dispatch);
        }
        self.fail_grace_expired(slot, *last);
        slot.discard();
        self.finish_and_release(slot, entry, *last, evict());
        true
    }

    fn fail_grace_expired(&self, slot: &Arc<ResidentInstance>, dispatch: u64) {
        #[cfg(any(test, feature = "test-util"))]
        self.metrics
            .cancellation_grace_kills
            .fetch_add(1, Ordering::Relaxed);
        self.fail_dispatch(
            slot,
            dispatch,
            TerminalReason::CancellationGraceExpired,
            503,
            "cancellation_grace_expired",
        );
    }
}
