//! A waiting start keeps the original placement until an execution permit
//! is available or the entire reservation is withdrawn.
use isoplane_contracts::identity::InstanceId;
use std::{collections::VecDeque, sync::Arc};
use tokio::time::Instant;

use super::{idle::Allocation, resident::ResidentInstance, InstanceManager};
use crate::execution_engine::{
    completion::{InvocationOwner, TurnRecovery},
    state::{InstanceLease, UnstartedInvocation},
};

/// A reservation binds exactly one accepted start to the selected store.
/// The scheduler can wait with it, but only placement can take it apart.
pub(in crate::execution_engine) struct Reservation {
    allocation: Allocation,
    job: UnstartedInvocation,
}

impl InstanceLease {
    pub(super) fn reserved(
        slot: Arc<ResidentInstance>,
        allocation: Allocation,
        job: UnstartedInvocation,
    ) -> Self {
        Self {
            slot,
            phase: Reservation { allocation, job },
        }
    }

    pub(in crate::execution_engine) fn resident(&self) -> &Arc<ResidentInstance> {
        &self.slot
    }

    pub(in crate::execution_engine) fn joined(&self) -> bool {
        self.phase.allocation == Allocation::Joined
    }

    pub(in crate::execution_engine) fn owner(&self) -> &Arc<InvocationOwner> {
        &self.phase.job.completion
    }

    pub(in crate::execution_engine) fn recovery(&self) -> TurnRecovery {
        TurnRecovery::start(&self.phase.job)
    }

    pub(super) fn into_parts(self) -> (Arc<ResidentInstance>, Allocation, UnstartedInvocation) {
        (self.slot, self.phase.allocation, self.phase.job)
    }
}

pub(super) type StartQueue = VecDeque<WaitingStart>;

pub(super) struct WaitingStart {
    queued: Instant,
    start: InstanceLease,
}

impl WaitingStart {
    fn resume(self) -> InstanceLease {
        self.start.owner().add_thread_wait(self.queued.elapsed());
        self.start
    }

    pub(super) fn release(self) -> UnstartedInvocation {
        self.resume().phase.job
    }

    pub(super) fn arrival(&self) -> u64 {
        self.start.owner().arrival_order()
    }
}

impl InstanceManager {
    /// A join already counts towards occupancy. A private or idle start
    /// first needs to account for its place when it enters this queue.
    pub(in crate::execution_engine) fn queue_start(&self, start: InstanceLease, queued: Instant) {
        let instance = start.resident().id();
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
    ) -> Option<InstanceLease> {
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
