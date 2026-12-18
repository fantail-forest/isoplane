//! A waiting start keeps the original placement until an execution permit
//! is available or the entire reservation is withdrawn.
use isoplane_contracts::identity::InstanceId;
use std::{collections::VecDeque, sync::Arc};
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

    pub(super) fn into_parts(self) -> (Arc<ResidentInstance>, Allocation, UnstartedInvocation) {
        (self.0.place.slot, self.0.place.allocation, self.0.job)
    }
}

pub(super) type StartQueue = VecDeque<WaitingStart>;

pub(super) struct WaitingStart {
    queued: Instant,
    start: StartLease,
}

impl WaitingStart {
    fn resume(self) -> StartLease {
        self.start.owner().add_thread_wait(self.queued.elapsed());
        self.start
    }

    pub(super) fn release(self) -> UnstartedInvocation {
        self.resume().0.job
    }

    pub(super) fn arrival(&self) -> u64 {
        self.start.owner().arrival_order()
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

    /// A join already counts towards occupancy. A private or idle start
    /// first needs to account for its place when it enters this queue.
    pub(in crate::execution_engine) fn queue_start(&self, start: StartLease, queued: Instant) {
        let instance = start.instance();
        if !start.joined() {
            self.reserve_wait(instance);
        }
        self.starts.upsert(instance, |starts| {
            starts.push_back(WaitingStart { queued, start })
        });
    }

    pub(in crate::execution_engine) fn next_start(
        &self,
        instance: InstanceId,
    ) -> Option<StartLease> {
        let waiting = self
            .starts
            .with_mut_or_remove(&instance, VecDeque::pop_front, VecDeque::is_empty)
            .flatten()?;
        if !waiting.start.joined() {
            self.release_reservation(instance);
        }
        Some(waiting.resume())
    }

    pub(in crate::execution_engine) fn has_starts(&self, instance: InstanceId) -> bool {
        self.starts.contains_key(&instance)
    }

    /// Detach the backlog before settlement so a responder never runs
    /// under the directory lock.
    pub(in crate::execution_engine) fn withdraw_starts(
        &self,
        instance: InstanceId,
        mut settle: impl FnMut(UnstartedInvocation, bool),
    ) {
        if let Some(waiting) = self.starts.remove(&instance) {
            for item in waiting {
                self.release_reservation(instance);
                let joined = item.start.joined();
                settle(item.release(), joined);
            }
        }
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn waiting_starts(
        &self,
        instance: InstanceId,
    ) -> Option<usize> {
        self.starts.with(&instance, VecDeque::len)
    }
}
