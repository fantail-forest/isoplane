//! A waiting start keeps the original placement until an execution permit
//! is available or the entire reservation is withdrawn.
use isoplane_contracts::identity::InstanceId;
use std::{collections::VecDeque, sync::Arc};
use tokio::time::Instant;

use super::{idle::Allocation, resident::ResidentInstance, InstanceManager};
use crate::execution_engine::{
    completion::InvocationOwner,
    state::{InstanceLease, UnstartedInvocation},
};

pub(in crate::execution_engine) struct Reservation {
    allocation: Allocation,
    activated_for_hold: bool,
}

impl InstanceLease {
    pub(super) fn reserved(
        slot: Arc<ResidentInstance>,
        allocation: Allocation,
        activated_for_hold: bool,
    ) -> Self {
        Self {
            slot,
            phase: Reservation {
                allocation,
                activated_for_hold,
            },
        }
    }

    pub(in crate::execution_engine) fn bind(self, job: UnstartedInvocation) -> ReservedStart {
        if self.phase.activated_for_hold {
            job.completion.activated_for_hold();
        }
        ReservedStart { lease: self, job }
    }

    pub(in crate::execution_engine) fn joined(&self) -> bool {
        self.phase.allocation == Allocation::Joined
    }
}

#[must_use]
pub(in crate::execution_engine) struct ReservedStart {
    lease: InstanceLease,
    job: UnstartedInvocation,
}

impl ReservedStart {
    pub(in crate::execution_engine) fn resident(&self) -> &Arc<ResidentInstance> {
        &self.lease.slot
    }

    pub(in crate::execution_engine) fn joined(&self) -> bool {
        self.lease.joined()
    }

    pub(in crate::execution_engine) fn owner(&self) -> &Arc<InvocationOwner> {
        &self.job.completion
    }

    pub(super) fn into_parts(self) -> (Arc<ResidentInstance>, Allocation, UnstartedInvocation) {
        (self.lease.slot, self.lease.phase.allocation, self.job)
    }
}

pub(super) type StartQueue = VecDeque<WaitingStart>;

pub(super) struct WaitingStart {
    queued: Instant,
    start: ReservedStart,
}

impl WaitingStart {
    fn resume(self) -> ReservedStart {
        self.start.owner().add_thread_wait(self.queued.elapsed());
        self.start
    }

    pub(super) fn release(self) -> UnstartedInvocation {
        self.resume().job
    }

    pub(super) fn arrival(&self) -> u64 {
        self.start.owner().arrival_order()
    }
}

impl InstanceManager {
    /// A join already counts towards occupancy. A private or idle start
    /// first needs to account for its place when it enters this queue.
    pub(in crate::execution_engine) fn queue_start(&self, start: ReservedStart, queued: Instant) {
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
    ) -> Option<ReservedStart> {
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
