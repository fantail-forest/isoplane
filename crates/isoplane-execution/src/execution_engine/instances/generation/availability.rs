//! One generation's active and idle candidates. Selecting a join, taking
//! a parked store and returning the last active store must be ordered.
//! No placement lock can survive a wait for an execution guard.
use super::{
    Allocation, InstanceId, InstanceManager, LifecycleTier, PlacementError, Registration,
    ResidentInstance,
};
use crate::execution_engine::instances::{
    idle::IdleClaim,
    occupancy::{JoinDecision, Occupancy},
};
use isoplane_sandbox::wasm_sandbox::SlicePermit;
use std::sync::{Arc, Weak};

/// Whether a dispatch found an instance already running others to join.
pub(in crate::execution_engine::instances) enum Join {
    Joined(Arc<ResidentInstance>),
    /// None had room. `held` is whether one would have, but for a dispatch
    /// in its grace.
    Unavailable {
        held: bool,
    },
}

/// Where a new invocation begins.
pub(in crate::execution_engine::instances) enum Placement {
    Joined(Arc<ResidentInstance>),
    /// None had room. `idle` is an instance taken from the pool for
    /// acquisition to try first; `held` is as for [`Join::Unavailable`].
    Acquire {
        idle: Option<Arc<ResidentInstance>>,
        held: bool,
    },
}

#[derive(Clone, Copy)]
pub(in crate::execution_engine::instances) enum JoinPolicy {
    /// Prefer fresh execution to work queued behind another invocation.
    Ready,
    /// After bounded activation fails, one final join can queue.
    Queued,
    /// An instance-bound request can wait on that instance only.
    Named(InstanceId),
}

/// Serializes the last active request leaving with a new start finding
/// shared or idle state. Callers cannot edit either collection.
pub(in crate::execution_engine::instances) struct PlacementGuard<'a> {
    pub(super) entry: &'a Arc<Registration>,
    occupancy: &'a Occupancy,
    shared: parking_lot::MutexGuard<'a, Vec<Weak<ResidentInstance>>>,
}

impl InstanceManager {
    pub(in crate::execution_engine::instances) fn placement<'a>(
        &'a self,
        entry: &'a Arc<Registration>,
    ) -> PlacementGuard<'a> {
        PlacementGuard {
            entry,
            occupancy: &self.occupancy,
            shared: entry.generation().shared.lock(),
        }
    }
}

impl<'a> PlacementGuard<'a> {
    /// Consume the guard before the caller attempts activation or reuse.
    pub(in crate::execution_engine::instances) fn select(mut self) -> Placement {
        match self.join(JoinPolicy::Ready) {
            Join::Joined(slot) => Placement::Joined(slot),
            Join::Unavailable { held } => Placement::Acquire {
                idle: self.entry.generation().pool.pop_idle(),
                held,
            },
        }
    }

    /// Reserve the oldest eligible resident before a departing owner
    /// can publish it to the idle pool.
    pub(in crate::execution_engine::instances) fn join(&mut self, policy: JoinPolicy) -> Join {
        let mut joined = None;
        let mut held = false;
        let occupancy = self.occupancy;
        self.shared.retain(|candidate| {
            let Some(slot) = candidate.upgrade() else {
                return false;
            };
            if joined.is_some() || matches!(policy, JoinPolicy::Named(id) if id != slot.id()) {
                return true;
            }
            if slot.state() == LifecycleTier::Discarded || slot.is_retiring() {
                return false;
            }
            match occupancy.reserve_join(&slot, !matches!(policy, JoinPolicy::Ready)) {
                None => false,
                Some(JoinDecision::Reserved) => {
                    joined = Some(slot);
                    true
                }
                Some(JoinDecision::Held) => {
                    held = true;
                    true
                }
                Some(JoinDecision::Unavailable) => true,
            }
        });
        match joined {
            Some(slot) => Join::Joined(slot),
            None => Join::Unavailable { held },
        }
    }

    pub(in crate::execution_engine::instances) fn offer(&mut self, slot: &Arc<ResidentInstance>) {
        if !self
            .shared
            .iter()
            .any(|candidate| std::ptr::eq(candidate.as_ptr(), Arc::as_ptr(slot)))
        {
            self.shared.push(Arc::downgrade(slot));
        }
    }

    pub(in crate::execution_engine::instances) fn take_parked(
        &self,
        id: InstanceId,
    ) -> Option<Arc<ResidentInstance>> {
        self.entry
            .generation()
            .pool
            .take_idle(id, |slot| slot.state() == LifecycleTier::Parked)
    }

    pub(super) fn take_idle(&self, id: InstanceId, permit: &SlicePermit<'_>) -> bool {
        self.entry
            .generation()
            .pool
            .take_idle(id, |slot| permit.permits(slot.id()))
            .is_some()
    }

    /// Retain just the victim's idle place when releasing the placement
    /// guard. Discard and queue publication happen outside the lock.
    pub(in crate::execution_engine::instances) fn claim_idle(
        &self,
        id: InstanceId,
    ) -> Option<IdleClaim<'a>> {
        self.entry.generation().pool.claim_idle(id)
    }
}

impl InstanceManager {
    /// A provisional grant is private until restore succeeds. A host fault
    /// or retained context cannot strand the charge after failed activation.
    pub(in crate::execution_engine::instances) fn acquire_resident(
        &self,
        entry: &Arc<Registration>,
        idle: Option<Arc<ResidentInstance>>,
        expires: Option<tokio::time::Instant>,
    ) -> Result<(Arc<ResidentInstance>, Allocation), PlacementError> {
        let (slot, src) = match entry
            .generation()
            .pool
            .reusable(idle, |slot| self.residents.forget(slot))
        {
            Some(slot) => (slot, Allocation::Reused),
            None => (self.activate(entry, expires, true)?, Allocation::Restored),
        };
        self.residents.track(entry, &slot, &self.metrics);
        Ok((slot, src))
    }
}
