//! Only the instance owner can change occupancy or move a waiting start.
//! No caller retains a guard on either map across guest entry.
use std::sync::Arc;

use super::{
    resident::{Exclusive, ResidentInstance},
    InstanceLease,
};
use isoplane_contracts::{capacity::CapacityLease, identity::InstanceId};
#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::Ordering;

use super::InstanceManager;
use crate::execution_engine::{
    completion::{InvocationOwner, Responder, TurnRecovery},
    lifecycle::Registration,
    state::{
        scope::{InstanceExecution, ParkedScope},
        DispatchAddress, UnstartedInvocation,
    },
};

/// The request charge stays attached while the guest is parked, including
/// after the responder has sent the head. Background work never takes one.
pub(in crate::execution_engine) struct InFlight {
    request: Option<CapacityLease>,
    responder: Option<Responder>,
    owner: Arc<InvocationOwner>,
}

impl InFlight {
    pub(super) fn request(
        owner: Arc<InvocationOwner>,
        charge: CapacityLease,
        responder: Responder,
    ) -> Self {
        Self {
            request: Some(charge),
            responder: Some(responder),
            owner,
        }
    }

    pub(super) fn background(owner: Arc<InvocationOwner>) -> Self {
        Self {
            request: None,
            responder: None,
            owner,
        }
    }

    pub(in crate::execution_engine) fn owner(&self) -> &Arc<InvocationOwner> {
        &self.owner
    }

    pub(in crate::execution_engine) fn responder(&self) -> Option<&Responder> {
        self.responder.as_ref()
    }
}

/// Both halves were matched under the same exclusive lease.
pub(in crate::execution_engine) struct ParkedInvocation<'a> {
    owner: Arc<InvocationOwner>,
    scope: ParkedScope<'a>,
}

impl ParkedInvocation<'_> {
    pub(in crate::execution_engine) fn recovery(&self) -> TurnRecovery {
        TurnRecovery::active(&self.owner)
    }

    pub(in crate::execution_engine) fn enter(self) -> Arc<InvocationOwner> {
        self.scope.enter();
        self.owner
    }
}

pub(super) enum JoinDecision {
    Reserved,
    Held,
    Unavailable,
}

/// The dispatches in progress on one instance, and the ones that have joined
/// it and wait for their first slice.
#[derive(Default)]
pub(super) struct Occupants {
    dispatches: Vec<InFlight>,
    joining: usize,
    /// Whether one of the dispatches is in the grace after its cancellation.
    /// The instance takes no new dispatches meanwhile, since a kill at the
    /// end of the grace would fail them too.
    held: bool,
}

impl Occupants {
    fn get(&self, dispatch: u64) -> Option<&InFlight> {
        self.dispatches
            .iter()
            .find(|active| active.owner.dispatch_id() == dispatch)
    }

    fn get_mut(&mut self, dispatch: u64) -> Option<&mut InFlight> {
        self.dispatches
            .iter_mut()
            .find(|active| active.owner.dispatch_id() == dispatch)
    }

    fn iter(&self) -> impl Iterator<Item = &InFlight> {
        self.dispatches.iter()
    }

    pub(super) fn has_started(&self) -> bool {
        !self.dispatches.is_empty()
    }

    pub(super) fn only_waiting(&self, count: usize) -> bool {
        !self.has_started() && self.joining == count
    }

    pub(super) fn count(&self) -> usize {
        self.dispatches.len() + self.joining
    }
}

/// Transfer every started owner of one stopped instance. A late waiting
/// start can outlive a discarded store, in which case there are no scopes.
pub(in crate::execution_engine) struct StoppedWork<'a> {
    pub(in crate::execution_engine) instance: InstanceId,
    pub(in crate::execution_engine) scopes: Option<&'a InstanceExecution>,
    pub(in crate::execution_engine) dispatches: Vec<InFlight>,
}

/// A worker lost its exclusive turn. Keep the failed request distinct
/// from the other occupants until their shared store has been discarded.
pub(in crate::execution_engine) struct InterruptedTurn<'a> {
    manager: &'a InstanceManager,
    instance: InstanceId,
    slot: Option<&'a Arc<ResidentInstance>>,
    active: InFlight,
}

impl InterruptedTurn<'_> {
    pub(in crate::execution_engine) fn instance(&self) -> InstanceId {
        self.instance
    }

    pub(in crate::execution_engine) fn scopes(&self) -> Option<&InstanceExecution> {
        self.slot.map(|slot| slot.scopes())
    }

    pub(in crate::execution_engine) fn finish(
        self,
        settle: impl FnOnce(StoppedWork<'_>),
        refuse: impl FnMut(UnstartedInvocation, bool),
    ) -> Option<Responder> {
        if let Some(slot) = self.slot {
            self.manager.withdraw_stopped(slot, settle, refuse);
        } else {
            settle(StoppedWork {
                instance: self.instance,
                scopes: None,
                dispatches: Vec::new(),
            });
        }
        self.active.responder
    }
}

/// What [`InstanceManager::remove_active`] removed.
pub(in crate::execution_engine) struct Removal {
    /// Pending joins do not count as started requests.
    pub(in crate::execution_engine) last_request: bool,
    /// The dispatch, when it was still active.
    pub(in crate::execution_engine) dispatch: Option<InFlight>,
    /// How many dispatches remain on the instance.
    pub(in crate::execution_engine) remaining: usize,
}

impl InstanceManager {
    /// Reserve before leaving the directory lock. A busy store with
    /// pending work is considered only by the final bounded join.
    pub(super) fn reserve_join(
        &self,
        slot: &ResidentInstance,
        allow_queued: bool,
    ) -> Option<JoinDecision> {
        let behind = slot.scopes().has_runnable_operation() || self.starts.contains_key(&slot.id());
        self.active.with_mut(&slot.id(), |active| {
            let requests = active
                .iter()
                .filter(|occupied| occupied.request.is_some())
                .count();
            if requests + active.joining >= usize::from(self.requests_per_instance.get()) {
                return JoinDecision::Unavailable;
            }
            if active.held {
                return JoinDecision::Held;
            }
            if (behind && !allow_queued) || !slot.below_memory_limit() {
                return JoinDecision::Unavailable;
            }
            active.joining += 1;
            JoinDecision::Reserved
        })
    }

    pub(super) fn can_start_join(&self, instance: InstanceId) -> bool {
        self.active
            .with(&instance, |active| !active.held)
            .unwrap_or(false)
    }

    /// Starts a dispatch's grace, once, holding its instance from new
    /// dispatches. Returns whether this call started it.
    pub(in crate::execution_engine) fn start_grace(
        &self,
        instance: InstanceId,
        dispatch: u64,
        deadline: tokio::time::Instant,
    ) -> bool {
        self.active
            .with_mut(&instance, |active| {
                let started = active
                    .get_mut(dispatch)
                    .is_some_and(|dispatch| dispatch.owner.arm_grace(deadline));
                if !started {
                    return false;
                }
                #[cfg(any(test, feature = "test-util"))]
                if !active.held {
                    self.metrics.instance_holds.fetch_add(1, Ordering::Relaxed);
                    if let Some(started) = active.get_mut(dispatch) {
                        started.owner.registration().usage().record_instance_hold();
                    }
                }
                active.held = true;
                true
            })
            .unwrap_or(false)
    }

    /// Starts tracking a dispatch on its instance; `joined` releases the place
    /// [`InstanceManager::join_shared`] reserved for it.
    pub(super) fn insert_active(&self, instance: InstanceId, dispatch: InFlight, joined: bool) {
        self.active.upsert(instance, |active| {
            active.dispatches.push(dispatch);
            if joined {
                active.joining -= 1;
            }
        });
    }

    pub(super) fn reserve_wait(&self, instance: InstanceId) {
        self.active.upsert(instance, |active| active.joining += 1);
    }

    /// Releases a joined dispatch's reserved place without it having begun.
    pub(super) fn release_reservation(&self, instance: InstanceId) -> usize {
        self.active
            .with_mut_or_remove(
                &instance,
                |active| {
                    active.joining -= 1;
                    active.count()
                },
                |active| active.count() == 0,
            )
            .unwrap_or(0)
    }

    /// Match accounting and guest state before consuming a foreground
    /// result. The turn excludes dispatch completion until entry or release.
    pub(in crate::execution_engine) fn parked<'a>(
        &self,
        execution: &'a InstanceLease<Exclusive<'_>>,
        target: DispatchAddress,
    ) -> Option<ParkedInvocation<'a>> {
        let scope = execution.resident().scopes().parked(target)?;
        let owner = self.owner(target.instance, target.dispatch_id)?;
        Some(ParkedInvocation { owner, scope })
    }

    /// A control signal can only address a live owner. Never run
    /// accounting or delivery code while the directory is locked.
    pub(in crate::execution_engine) fn owner(
        &self,
        instance: InstanceId,
        dispatch: u64,
    ) -> Option<Arc<InvocationOwner>> {
        self.active
            .with(&instance, |active| {
                active.get(dispatch).map(|v| v.owner.clone())
            })
            .flatten()
    }

    pub(in crate::execution_engine) fn has_responder(
        &self,
        instance: InstanceId,
        dispatch: u64,
    ) -> bool {
        self.active
            .with(&instance, |active| {
                active.get(dispatch).is_some_and(|v| v.responder.is_some())
            })
            .unwrap_or(false)
    }

    pub(in crate::execution_engine) fn claim_response(
        &self,
        instance: InstanceId,
        expected: &Arc<InvocationOwner>,
    ) -> ResponseClaim {
        self.active
            .with_mut(&instance, |active| {
                let Some(req) = active
                    .get_mut(expected.dispatch_id())
                    .filter(|v| Arc::ptr_eq(&v.owner, expected))
                else {
                    return ResponseClaim::Stale;
                };
                req.responder
                    .take()
                    .map_or(ResponseClaim::Answered, ResponseClaim::Open)
            })
            .unwrap_or(ResponseClaim::Stale)
    }

    pub(in crate::execution_engine) fn active_registration(
        &self,
        id: InstanceId,
    ) -> Option<Arc<Registration>> {
        self.active
            .with(&id, |active| {
                active
                    .iter()
                    .next()
                    .map(|req| req.owner.registration().clone())
            })
            .flatten()
    }

    #[cfg(test)]
    /// Runs `f` on the earliest of `instance`'s dispatches in progress.
    pub(in crate::execution_engine) fn first_active<R>(
        &self,
        instance: InstanceId,
        f: impl FnOnce(&Arc<InvocationOwner>) -> R,
    ) -> Option<R> {
        self.active
            .with(&instance, |active| {
                active.iter().next().map(|a| f(&a.owner))
            })
            .flatten()
    }

    pub(in crate::execution_engine) fn active_dispatch_ids(
        &self,
        instance: InstanceId,
    ) -> Vec<u64> {
        self.active
            .with(&instance, |active| {
                active
                    .iter()
                    .map(|dispatch| dispatch.owner.dispatch_id())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Removes a dispatch from its instance.
    pub(in crate::execution_engine) fn remove_active(
        &self,
        instance: InstanceId,
        dispatch: u64,
    ) -> Removal {
        self.active
            .with_mut_or_remove(
                &instance,
                |active| {
                    let removed = active
                        .dispatches
                        .iter()
                        .position(|candidate| candidate.owner.dispatch_id() == dispatch)
                        .map(|index| active.dispatches.remove(index));
                    if removed.is_some() && active.iter().all(|other| other.owner.grace().is_none())
                    {
                        active.held = false;
                    }
                    Removal {
                        last_request: removed.as_ref().is_some_and(|r| r.owner.is_request())
                            && !active.iter().any(|r| r.owner.is_request()),
                        dispatch: removed,
                        remaining: active.count(),
                    }
                },
                |active| active.count() == 0,
            )
            .unwrap_or(Removal {
                last_request: false,
                dispatch: None,
                remaining: 0,
            })
    }

    pub(in crate::execution_engine) fn occupied(&self, instance: InstanceId) -> bool {
        self.active.contains_key(&instance)
    }

    pub(in crate::execution_engine) fn grace_status(
        &self,
        instance: InstanceId,
        now: tokio::time::Instant,
    ) -> Vec<(u64, bool)> {
        self.active
            .with(&instance, |active| {
                active
                    .iter()
                    .map(|dispatch| {
                        (
                            dispatch.owner.dispatch_id(),
                            dispatch.owner.grace().is_some_and(|at| at <= now),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The worker guards have unwound. Reacquire the turn before checking
    /// ownership, since a delayed recovery can race a later wake. A matching
    /// dispatch number alone is insufficient to retire the instance.
    pub(in crate::execution_engine) fn interrupt(
        &self,
        owner: &Arc<InvocationOwner>,
        finish: impl FnOnce(Option<InterruptedTurn<'_>>),
    ) {
        let instance = owner.instance();
        let slot = instance.and_then(|id| self.resident(id));
        let _execution = slot.as_ref().map(|slot| slot.lock_execution());
        let turn = instance.and_then(|instance| {
            let _placement = self.placement(owner.registration());
            let active = self.active.with_mut_or_remove(
                &instance,
                |group| {
                    let index = group
                        .dispatches
                        .iter()
                        .position(|flight| Arc::ptr_eq(&flight.owner, owner))?;
                    Some(group.dispatches.remove(index))
                },
                |group| group.count() == 0,
            )??;
            if let Some(slot) = &slot {
                slot.retire();
            }
            Some(InterruptedTurn {
                manager: self,
                instance,
                slot: slot.as_ref(),
                active,
            })
        });
        finish(turn);
    }

    pub(in crate::execution_engine) fn withdraw_refused(
        &self,
        slot: &Arc<ResidentInstance>,
        settle: impl FnOnce(StoppedWork<'_>),
        refuse: impl FnMut(UnstartedInvocation, bool),
    ) {
        if self.retire_refused(slot) {
            self.withdraw_stopped(slot, settle, refuse);
        }
    }

    fn withdraw_stopped(
        &self,
        slot: &Arc<ResidentInstance>,
        settle: impl FnOnce(StoppedWork<'_>),
        refuse: impl FnMut(UnstartedInvocation, bool),
    ) {
        settle(self.withdraw_active(slot));
        self.withdraw_starts(slot.id(), refuse);
        self.discard(slot);
    }

    /// The instance has been withdrawn from placement. Transfer the active
    /// dispatches together, leaving reservations with their unentered owners.
    fn withdraw_active<'a>(&self, slot: &'a ResidentInstance) -> StoppedWork<'a> {
        let instance = slot.id();
        let dispatches = self
            .active
            .with_mut_or_remove(
                &instance,
                |group| {
                    group.held = false;
                    std::mem::take(&mut group.dispatches)
                },
                |group| group.count() == 0,
            )
            .unwrap_or_default();
        StoppedWork {
            instance,
            scopes: Some(slot.scopes()),
            dispatches,
        }
    }

    /// Workers have joined. Transfer each pending start and each occupied
    /// request to its finalizer exactly once.
    pub(in crate::execution_engine) fn close_requests(
        &self,
        mut unstarted: impl FnMut(UnstartedInvocation),
        mut running: impl FnMut(StoppedWork<'_>),
    ) {
        for (_, starts) in self.starts.drain() {
            for waiting in starts {
                unstarted(waiting.release());
            }
        }
        for (id, group) in self.active.drain() {
            let slot = self.resident(id);
            running(StoppedWork {
                instance: id,
                scopes: slot.as_ref().map(|slot| slot.scopes()),
                dispatches: group.dispatches,
            });
            if let Some(slot) = slot {
                self.discard(&slot);
            }
        }
    }
}

pub(in crate::execution_engine) enum ResponseClaim {
    Open(Responder),
    Answered,
    Stale,
}
