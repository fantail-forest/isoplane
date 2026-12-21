#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::Count;
use isoplane_contracts::identity::DispatchId;
use std::sync::Arc;

use super::{failure::HostFailure, InvocationCompletion};
use crate::execution_engine::{
    instances::{GraceTarget, Reuse},
    state::SettlementLease,
};

impl InvocationCompletion {
    /// Only the first signal installs a timer. The timer keeps neither
    /// the resident nor the invocation alive.
    pub(super) fn arm_grace(&self, target: &GraceTarget) {
        let deadline = tokio::time::Instant::now() + self.grace;
        if !target.hold(deadline) {
            return;
        }
        let target = target.clone();
        let wake = self.wake.clone();
        self.tasks.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(work) = target.ready() {
                wake.wake(work);
            }
        });
    }

    /// Kills the dispatches whose grace has run out, evicting the instance
    /// and failing every other dispatch on it. Returns true if it did.
    pub(in crate::execution_engine) fn kill_after_grace(
        self: &Arc<Self>,
        slot: &SettlementLease<'_>,
    ) -> bool {
        let Some(status) = slot.grace_status() else {
            return false;
        };
        let Some((last, expired)) = status.expired.split_last() else {
            return false;
        };
        tracing::warn!(
            tenant = %status.registration.tenant(), instance = %slot.id(),
            dispatches = ?status.expired,
            grace_ms = self.grace.as_millis() as u64,
            "dispatch still in progress after the grace for its cancellation: killing its instance"
        );
        for dispatch in status.collateral {
            self.fail_dispatch(slot, dispatch, HostFailure::DISCARDED);
            self.detach(slot, dispatch);
        }
        for &dispatch in expired {
            self.fail_grace_expired(slot, dispatch);
            self.detach(slot, dispatch);
        }
        self.fail_grace_expired(slot, *last);
        slot.discard_store();
        self.finish_and_release(slot, &status.registration, *last, Reuse::Retire);
        true
    }

    fn fail_grace_expired(&self, slot: &SettlementLease<'_>, dispatch: DispatchId) {
        #[cfg(any(test, feature = "test-util"))]
        self.metrics.count(Count::GraceExpiry);
        self.fail_dispatch(slot, dispatch, HostFailure::GRACE_EXPIRED);
    }
}
