//! Only the instance owner can change occupancy or move a waiting start.
//! No caller retains a guard on either map across guest entry.
use std::{collections::VecDeque, sync::Arc, time::Instant};

use isoplane_contracts::identity::InstanceId;

use super::{idle::Allocation, InstanceManager};
use crate::execution_engine::{
    completion::InvocationOwner,
    lifecycle::Registration,
    state::{self, InFlight, UnstartedInvocation},
};

/// The dispatches in progress on one instance, and the ones that have joined
/// it and wait for their first slice.
#[derive(Default)]
pub(super) struct Occupants {
    pub(super) dispatches: Vec<InFlight>,
    pub(super) joining: usize,
    /// Whether one of the dispatches is in the grace after its cancellation.
    /// The instance takes no new dispatches meanwhile, since a kill at the
    /// end of the grace would fail them too.
    pub(super) held: bool,
}

impl Occupants {
    pub(super) fn get(&self, dispatch: u64) -> Option<&InFlight> {
        self.dispatches
            .iter()
            .find(|active| active.dispatch_id == dispatch)
    }

    pub(super) fn get_mut(&mut self, dispatch: u64) -> Option<&mut InFlight> {
        self.dispatches
            .iter_mut()
            .find(|active| active.dispatch_id == dispatch)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &InFlight> {
        self.dispatches.iter()
    }

    pub(super) fn only_waiting(&self, count: usize) -> bool {
        self.dispatches.is_empty() && self.joining == count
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
    /// Starts tracking a dispatch on its instance; `joined` releases the place
    /// [`InstanceManager::join_shared`] reserved for it.
    pub(in crate::execution_engine) fn insert_active(
        &self,
        instance: InstanceId,
        dispatch: InFlight,
        joined: bool,
    ) {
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
                active.get(dispatch).map(|v| v.completion.clone())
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
                    .filter(|v| Arc::ptr_eq(&v.completion, expected))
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
                    .map(|req| req.completion.registration().clone())
            })
            .flatten()
    }

    #[cfg(test)]
    /// Runs `f` on the earliest of `instance`'s dispatches in progress.
    pub(in crate::execution_engine) fn first_active<R>(
        &self,
        instance: InstanceId,
        f: impl FnOnce(&InFlight) -> R,
    ) -> Option<R> {
        self.active
            .with(&instance, |active| active.iter().next().map(f))
            .flatten()
    }

    pub(in crate::execution_engine) fn active_dispatch_ids(
        &self,
        instance: InstanceId,
    ) -> Vec<u64> {
        self.active
            .with(&instance, |active| {
                active.iter().map(|dispatch| dispatch.dispatch_id).collect()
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
                        .position(|candidate| candidate.dispatch_id == dispatch)
                        .map(|index| active.dispatches.remove(index));
                    if removed.is_some()
                        && active
                            .iter()
                            .all(|other| other.completion.grace().is_none())
                    {
                        active.held = false;
                    }
                    Removal {
                        last_request: removed.as_ref().is_some_and(|r| r.completion.is_request())
                            && !active.iter().any(|r| r.completion.is_request()),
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
                            dispatch.dispatch_id,
                            dispatch.completion.grace().is_some_and(|at| at <= now),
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
