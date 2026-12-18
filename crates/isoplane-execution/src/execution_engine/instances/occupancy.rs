//! A place belongs to a reservation, a queued start or an entered owner.
//! Transfer it under one lock. Guest entry and settlement never hold the lock.
mod grace;
mod waiting;
pub(in crate::execution_engine) use grace::GraceTarget;
use std::{collections::VecDeque, num::NonZeroU16, sync::Arc};
use waiting::WaitingStart;

use super::{
    resident::{Exclusive, ResidentInstance},
    InstanceLease,
};
use isoplane_contracts::{capacity::CapacityLease, identity::InstanceId};

use super::InstanceManager;
use crate::execution_engine::{
    completion::{InvocationOwner, Responder, TurnRecovery},
    lifecycle::Registration,
    state::{
        index::ShardedMap,
        scope::{InstanceExecution, ParkedScope},
        DispatchAddress, SettlementLease, UnstartedInvocation,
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
struct Occupants {
    dispatches: Vec<InFlight>,
    /// Places held by joined starts in transit to the turn or queue.
    reserved: usize,
    waiting: VecDeque<WaitingStart>,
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

    fn unstarted(&self) -> usize {
        self.reserved + self.waiting.len()
    }

    fn count(&self) -> usize {
        self.dispatches.len() + self.unstarted()
    }
}

/// Placement has released the reservation. A lost join is collateral
/// to another turn, even though neither request entered on this visit.
pub(in crate::execution_engine) enum WithdrawnStart {
    Primary(UnstartedInvocation),
    Joined(UnstartedInvocation),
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
        refuse: impl FnMut(WithdrawnStart),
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

/// One settled dispatch and the ownership that remains on the instance.
pub(in crate::execution_engine) struct Removal {
    /// Pending joins do not count as started requests.
    last_request: bool,
    /// The dispatch, when it was still active.
    pub(in crate::execution_engine) dispatch: Option<InFlight>,
    /// How many dispatches remain on the instance.
    pub(in crate::execution_engine) remaining: usize,
}

/// All owners and unentered places for one instance share one shard.
/// Grace callbacks have no access to admission, stores or reclamation.
pub(super) struct Occupancy {
    active: ShardedMap<InstanceId, Occupants>,
    requests_per_instance: NonZeroU16,
}

impl Occupancy {
    pub(super) fn new(requests_per_instance: NonZeroU16) -> Self {
        const SHARDS: usize = 256;
        Self {
            active: ShardedMap::new(SHARDS),
            requests_per_instance,
        }
    }

    pub(super) fn request_limit(&self) -> NonZeroU16 {
        self.requests_per_instance
    }

    /// Reserve before releasing placement. A busy store with
    /// pending work is considered only by the final bounded join.
    pub(super) fn reserve_join(
        &self,
        slot: &ResidentInstance,
        allow_queued: bool,
    ) -> Option<JoinDecision> {
        let runnable = slot.scopes().has_runnable_operation();
        self.active.with_mut(&slot.id(), |active| {
            let requests = active
                .iter()
                .filter(|occupied| occupied.request.is_some())
                .count();
            if requests + active.unstarted() >= usize::from(self.requests_per_instance.get()) {
                return JoinDecision::Unavailable;
            }
            if active.held {
                return JoinDecision::Held;
            }
            if (!allow_queued && (runnable || !active.waiting.is_empty()))
                || !slot.below_memory_limit()
            {
                return JoinDecision::Unavailable;
            }
            active.reserved += 1;
            JoinDecision::Reserved
        })
    }

    pub(super) fn can_start_join(&self, instance: InstanceId) -> bool {
        self.active
            .with(&instance, |active| !active.held)
            .unwrap_or(false)
    }

    /// Convert a reserved place into an active owner without releasing
    /// capacity for an intervening join.
    pub(super) fn insert_active(&self, instance: InstanceId, dispatch: InFlight, joined: bool) {
        self.active.upsert(instance, |active| {
            active.dispatches.push(dispatch);
            if joined {
                active.reserved -= 1;
            }
        });
    }

    /// Releases a joined dispatch's reserved place without it having begun.
    pub(super) fn release_reservation(&self, instance: InstanceId) -> usize {
        self.active
            .with_mut_or_remove(
                &instance,
                |active| {
                    active.reserved -= 1;
                    active.count()
                },
                |active| active.count() == 0,
            )
            .unwrap_or(0)
    }

    /// A control signal can only address a live owner. Never run
    /// accounting or delivery code while the directory is locked.
    fn owner(&self, instance: InstanceId, dispatch: u64) -> Option<Arc<InvocationOwner>> {
        self.active
            .with(&instance, |active| {
                active.get(dispatch).map(|v| v.owner.clone())
            })
            .flatten()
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
}

impl InstanceManager {
    /// Match accounting and guest state before consuming a foreground
    /// result. The turn excludes dispatch completion until entry or release.
    pub(in crate::execution_engine) fn parked<'a>(
        &self,
        execution: &'a InstanceLease<Exclusive<'_>>,
        target: DispatchAddress,
    ) -> Option<ParkedInvocation<'a>> {
        let scope = execution.resident().scopes().parked(target)?;
        let owner = self.occupancy.owner(target.instance, target.dispatch_id)?;
        Some(ParkedInvocation { owner, scope })
    }

    #[cfg(test)]
    /// Runs `f` on the earliest of `instance`'s dispatches in progress.
    pub(in crate::execution_engine) fn first_active<R>(
        &self,
        instance: InstanceId,
        f: impl FnOnce(&Arc<InvocationOwner>) -> R,
    ) -> Option<R> {
        self.occupancy
            .active
            .with(&instance, |active| {
                active.iter().next().map(|a| f(&a.owner))
            })
            .flatten()
    }

    pub(in crate::execution_engine) fn active_dispatch_ids(
        &self,
        instance: InstanceId,
    ) -> Vec<u64> {
        self.occupancy
            .active
            .with(&instance, |active| {
                active
                    .iter()
                    .map(|dispatch| dispatch.owner.dispatch_id())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(in crate::execution_engine) fn occupied(&self, instance: InstanceId) -> bool {
        self.occupancy.active.contains_key(&instance)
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
        let slot = instance.and_then(|id| self.residents.locate(id));
        let _execution = slot.as_ref().map(|slot| slot.lock_execution());
        let turn = instance.and_then(|instance| {
            let _placement = self.placement(owner.registration());
            let active = self.occupancy.active.with_mut_or_remove(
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

    fn withdraw_stopped(
        &self,
        slot: &Arc<ResidentInstance>,
        settle: impl FnOnce(StoppedWork<'_>),
        refuse: impl FnMut(WithdrawnStart),
    ) {
        settle(self.occupancy.withdraw_active(slot));
        self.occupancy.withdraw_starts(slot.id(), refuse);
        self.discard(slot);
    }

    /// Workers have joined. Transfer each pending start and each occupied
    /// request to its finalizer exactly once.
    pub(in crate::execution_engine) fn close_requests(
        &self,
        mut unstarted: impl FnMut(UnstartedInvocation),
        mut running: impl FnMut(StoppedWork<'_>),
    ) {
        let mut groups = self.occupancy.active.drain();
        for (_, group) in &mut groups {
            for waiting in group.waiting.drain(..) {
                unstarted(waiting.release());
            }
        }
        for (id, group) in groups {
            let slot = self.residents.locate(id);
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

impl SettlementLease<'_> {
    pub(in crate::execution_engine) fn owner(&self, dispatch: u64) -> Option<Arc<InvocationOwner>> {
        self.0.manager.occupancy.owner(self.id(), dispatch)
    }

    pub(in crate::execution_engine) fn has_responder(&self, dispatch: u64) -> bool {
        self.0
            .manager
            .occupancy
            .active
            .with(&self.id(), |active| {
                active.get(dispatch).is_some_and(|v| v.responder.is_some())
            })
            .unwrap_or(false)
    }

    pub(in crate::execution_engine) fn claim_response(
        &self,
        expected: &Arc<InvocationOwner>,
    ) -> Option<Responder> {
        self.0
            .manager
            .occupancy
            .active
            .with_mut(&self.id(), |active| {
                active
                    .get_mut(expected.dispatch_id())
                    .filter(|flight| Arc::ptr_eq(&flight.owner, expected))?
                    .responder
                    .take()
            })
            .flatten()
    }

    pub(in crate::execution_engine) fn active_registration(&self) -> Option<Arc<Registration>> {
        self.0
            .manager
            .occupancy
            .active
            .with(&self.id(), |active| {
                active
                    .iter()
                    .next()
                    .map(|req| req.owner.registration().clone())
            })
            .flatten()
    }

    pub(in crate::execution_engine) fn active_dispatch_ids(&self) -> Vec<u64> {
        self.0.manager.active_dispatch_ids(self.id())
    }

    /// Preserve pending reservations. Only the last started request starts
    /// the idle clock, even when other work remains.
    pub(in crate::execution_engine) fn detach(&self, dispatch: u64) -> Removal {
        let removal = self
            .0
            .manager
            .occupancy
            .active
            .with_mut_or_remove(
                &self.id(),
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
            });
        if removal.last_request {
            self.0.manager.last_request_ended(self.0.slot);
        }
        removal
    }

    pub(in crate::execution_engine) fn withdraw_refused(
        &self,
        settle: impl FnOnce(StoppedWork<'_>),
        refuse: impl FnMut(WithdrawnStart),
    ) {
        if self.0.manager.retire_refused(self.0.slot) {
            self.0.manager.withdraw_stopped(self.0.slot, settle, refuse);
        }
    }
}
