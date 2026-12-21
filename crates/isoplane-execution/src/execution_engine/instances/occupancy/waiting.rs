//! Transfer a place between a worker and its instance queue. No backlog
//! may leave under pressure while any of its starts is held by a worker.
use super::{InstanceManager, Occupancy, Occupants, WithdrawnStart};
use crate::execution_engine::{
    reclamation::ReclaimKind,
    state::{StartLease, UnstartedInvocation},
};
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::SlicePermit;
use std::num::NonZeroUsize;
use tokio::time::Instant;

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
        self.resume().unbind()
    }
}

impl Occupants {
    fn enqueue(&mut self, start: StartLease, queued: Instant) {
        if start.joined() {
            self.reserved -= 1;
        }
        self.waiting.push_back(WaitingStart { queued, start });
    }

    fn take_next(&mut self, permit: &SlicePermit<'_>) -> Option<WaitingStart> {
        if !permit.permits(self.waiting.front()?.start.instance()) {
            return None;
        }
        let waiting = self.waiting.pop_front()?;
        if waiting.start.joined() {
            self.reserved += 1;
        }
        Some(waiting)
    }

    fn queued_candidate(&self) -> Option<ReclaimKind> {
        if !self.dispatches.is_empty() || self.reserved != 0 {
            return None;
        }
        let waiting = NonZeroUsize::new(self.waiting.len())?;
        let first = self
            .waiting
            .iter()
            .map(|item| item.start.owner().arrival_order())
            .min()?;
        Some(ReclaimKind::Queued {
            first_request: first,
            waiting,
        })
    }
}

impl InstanceManager {
    pub(in crate::execution_engine) fn queue_start(&self, start: StartLease, queued: Instant) {
        self.occupancy
            .active
            .upsert(start.instance(), |group| group.enqueue(start, queued));
    }

    /// A wake is only a hint. Keep the oldest reservation in place
    /// until the worker holds its store and can enter that exact start.
    pub(in crate::execution_engine) fn take_start(
        &self,
        instance: InstanceId,
        permit: &SlicePermit<'_>,
    ) -> Option<StartLease> {
        let waiting = self.occupancy.active.with_mut_or_remove(
            &instance,
            |group| group.take_next(permit),
            |group| group.count() == 0,
        )??;
        Some(waiting.resume())
    }

    pub(in crate::execution_engine) fn has_starts(&self, instance: InstanceId) -> bool {
        self.occupancy
            .active
            .with(&instance, |group| !group.waiting.is_empty())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn waiting_starts(
        &self,
        instance: InstanceId,
    ) -> Option<usize> {
        self.occupancy
            .active
            .with(&instance, |group| group.waiting.len())
            .filter(|count| *count != 0)
    }
}

impl Occupancy {
    /// Remove the entire backlog before any callback can publish a reply.
    /// An owner between reservation and queueing still has its own place.
    pub(in crate::execution_engine::instances) fn withdraw_starts(
        &self,
        instance: InstanceId,
        mut settle: impl FnMut(WithdrawnStart),
    ) {
        let waiting = self.active.with_mut_or_remove(
            &instance,
            |group| std::mem::take(&mut group.waiting),
            |group| group.count() == 0,
        );
        if let Some(waiting) = waiting {
            for item in waiting {
                settle(if item.start.joined() {
                    WithdrawnStart::Joined(item.release())
                } else {
                    WithdrawnStart::Primary(item.release())
                });
            }
        }
    }

    pub(in crate::execution_engine::instances) fn reclaim_kind(
        &self,
        instance: InstanceId,
    ) -> Option<ReclaimKind> {
        self.active
            .with(&instance, Occupants::queued_candidate)
            .unwrap_or(Some(ReclaimKind::Idle))
    }

    /// The caller holds the turn, placement guard and return reservation.
    /// Check eligibility, batch size and priority as we detach. Wait accounting resumes
    /// when the caller publishes the batch, after releasing both guards.
    pub(in crate::execution_engine::instances) fn detach_backlog(
        &self,
        instance: InstanceId,
        expected: ReclaimKind,
    ) -> Option<impl Iterator<Item = UnstartedInvocation> + use<>> {
        let waiting = self.active.with_mut_or_remove(
            &instance,
            |group| {
                (group.queued_candidate() == Some(expected))
                    .then(|| std::mem::take(&mut group.waiting))
            },
            |group| group.count() == 0,
        )??;
        Some(waiting.into_iter().map(WaitingStart::release))
    }
}
