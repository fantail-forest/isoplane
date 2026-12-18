#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::{InvocationCompletion, TerminalReason};
use crate::execution_engine::{
    instances::{resident::ResidentInstance, Reuse},
    lifecycle::Registration,
    state,
};

impl InvocationCompletion {
    /// Starts the grace of a dispatch whose cancellation has been requested,
    /// once: when it runs out, a wake finds the dispatch and kills it if it
    /// is still in progress.
    pub(in crate::execution_engine) fn arm_grace(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        did: u64,
    ) {
        if !slot
            .scopes()
            .dispatch(did)
            .is_some_and(|dispatch| dispatch.cancellation_requested())
        {
            return;
        }
        let deadline = tokio::time::Instant::now() + self.grace;
        if !self.instances.start_grace(slot.id(), did, deadline) {
            return;
        }
        let instances = Arc::downgrade(&self.instances);
        let wake = self.wake.clone();
        let instance = slot.id();
        self.tasks.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if instances
                .upgrade()
                .is_some_and(|instances| instances.owner(instance, did).is_some())
            {
                wake.wake(state::ReadyWork::Dispatch {
                    instance,
                    dispatch: did,
                });
            }
        });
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
            .grace_status(slot.id(), now)
            .into_iter()
            .partition(|(_, expired)| *expired);
        let Some(((last, _), expired)) = expired.split_last() else {
            return false;
        };
        tracing::warn!(
            tenant = %entry.tenant(), instance = %slot.id(),
            dispatches = ?expired.iter().map(|(id, _)| *id).chain([*last]).collect::<Vec<_>>(),
            grace_ms = self.grace.as_millis() as u64,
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
            self.detach(slot, dispatch);
        }
        for &(dispatch, _) in expired {
            self.fail_grace_expired(slot, dispatch);
            self.detach(slot, dispatch);
        }
        self.fail_grace_expired(slot, *last);
        slot.discard();
        self.finish_and_release(slot, entry, *last, Reuse::Retire);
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
