//! Only the instance owner can change occupancy or move a waiting start.
//! No caller retains a guard on either map across guest entry.
use std::{collections::VecDeque, sync::Arc, time::Instant};

use super::resident::ResidentInstance;
use crate::execution_engine::admission::request::Responder;
use isoplane_contracts::{capacity::CapacityLease, identity::InstanceId};
#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::Ordering;

use super::{idle::Allocation, InstanceManager};
use crate::execution_engine::{
    completion::InvocationOwner,
    lifecycle::Registration,
    state::{self, UnstartedInvocation},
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

    /// Releases a joined dispatch's reserved place without it having begun.
    pub(in crate::execution_engine) fn release_reservation(&self, instance: InstanceId) -> usize {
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

    /// When an idle store was removed from the pool, it has no shared
    /// reservation yet. Preserve the original allocation across the wait.
    pub(in crate::execution_engine) fn queue_start(
        &self,
        instance: InstanceId,
        source: Allocation,
        queued: Instant,
        job: UnstartedInvocation,
    ) {
        if source != Allocation::Joined {
            self.active.upsert(instance, |active| active.joining += 1);
        }
        self.starts.upsert(instance, |starts| {
            starts.push_back(state::WaitingStart {
                queued,
                source,
                job,
            })
        });
    }

    pub(in crate::execution_engine) fn next_start(
        &self,
        instance: InstanceId,
    ) -> Option<state::WaitingStart> {
        let waiting = self
            .starts
            .with_mut_or_remove(&instance, VecDeque::pop_front, VecDeque::is_empty)
            .flatten()?;
        if waiting.source != Allocation::Joined {
            self.release_reservation(instance);
        }
        Some(waiting)
    }

    pub(in crate::execution_engine) fn has_starts(&self, instance: InstanceId) -> bool {
        self.starts.contains_key(&instance)
    }

    pub(in crate::execution_engine) fn withdraw_starts(
        &self,
        instance: InstanceId,
    ) -> state::StartBatch {
        self.starts.remove(&instance).unwrap_or_default()
    }

    /// Workers have joined. Transfer each pending start and each occupied
    /// request to its finalizer exactly once.
    pub(in crate::execution_engine) fn close_requests(
        &self,
        mut unstarted: impl FnMut(UnstartedInvocation),
        mut running: impl FnMut(InstanceId, Vec<InFlight>),
    ) {
        for (_, starts) in self.starts.drain() {
            for waiting in starts {
                unstarted(waiting.job);
            }
        }
        for (id, group) in self.active.drain() {
            running(id, group.dispatches);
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

pub(in crate::execution_engine) enum ResponseClaim {
    Open(super::super::admission::request::Responder),
    Answered,
    Stale,
}
