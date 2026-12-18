//! A waiting start keeps the original placement until an execution permit
//! is available or the entire reservation is withdrawn.
use isoplane_contracts::identity::InstanceId;
use std::sync::Arc;
use tokio::time::Instant;

use super::{idle::Allocation, resident::ResidentInstance, InstanceLease, InstanceManager};
use crate::execution_engine::{
    completion::{InvocationOwner, TurnRecovery},
    state::{StartLease, UnstartedInvocation},
};

/// A place in this generation. Placement can reserve one without
/// ever receiving the invocation payload, responder or transport.
pub(in crate::execution_engine) struct Reservation {
    slot: Arc<ResidentInstance>,
    allocation: Allocation,
    activated_for_hold: bool,
}

impl InstanceLease {
    pub(super) fn reserved(slot: Arc<ResidentInstance>, allocation: Allocation) -> Self {
        Self(Reservation {
            slot,
            allocation,
            activated_for_hold: false,
        })
    }

    pub(super) fn activated_for_hold(mut self) -> Self {
        self.0.activated_for_hold = true;
        self
    }

    /// Bind only after placement succeeds. A queued start keeps the
    /// invocation and place together until entry or withdrawal.
    pub(in crate::execution_engine) fn bind(self, job: UnstartedInvocation) -> StartLease {
        if self.0.activated_for_hold {
            job.owner().activated_for_hold();
        }
        InstanceLease(ReservedStart { place: self.0, job })
    }
}

pub(in crate::execution_engine) struct ReservedStart {
    place: Reservation,
    job: UnstartedInvocation,
}

impl StartLease {
    pub(in crate::execution_engine) fn instance(&self) -> InstanceId {
        self.0.place.slot.id()
    }

    pub(in crate::execution_engine) fn joined(&self) -> bool {
        self.0.place.allocation == Allocation::Joined
    }

    pub(in crate::execution_engine) fn owner(&self) -> &Arc<InvocationOwner> {
        self.0.job.owner()
    }

    pub(in crate::execution_engine) fn recovery(&self) -> TurnRecovery {
        self.0.job.recovery()
    }

    pub(super) fn unbind(self) -> UnstartedInvocation {
        self.0.job
    }

    pub(super) fn into_parts(self) -> (Arc<ResidentInstance>, Allocation, UnstartedInvocation) {
        (self.0.place.slot, self.0.place.allocation, self.0.job)
    }
}

impl InstanceManager {
    /// Hold the resident exclusively for a start and its settlement. A
    /// busy join stays with the manager. Give the scheduler only the right
    /// to arrange another visit after the running turn leaves.
    pub(in crate::execution_engine) fn claim_start(
        &self,
        start: StartLease,
        enter: impl FnOnce(&super::ExecutionLease<'_>, StartLease),
    ) -> Option<super::WakeHandle> {
        let slot = start.0.place.slot.clone();
        let execution = if start.joined() {
            let Some(turn) = slot.try_lock_execution() else {
                self.queue_start(start, Instant::now());
                return Some(slot.wake_handle());
            };
            turn
        } else {
            slot.lock_execution()
        };
        enter(&execution, start);
        None
    }
}
