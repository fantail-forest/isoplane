//! Sample without retaining a resident. A ticket grants one attempt to
//! revalidate the exact generation and park boundary under the entry guard.

use super::{resident::LifecycleTier, ExecutionLease, InstanceManager};
use crate::execution_engine::{
    reclamation::{
        ReclaimCandidate, ReclaimKind, ReclaimProgress, ReclaimSample, ReleaseResident, Shortage,
    },
    state::ReturnReservation,
};

impl ReleaseResident for InstanceManager {
    /// The execution guard excludes a new start. The registration guard
    /// excludes a concurrent placement reservation. Neither is held while
    /// looking for other victims or publishing the backlog.
    fn release(
        &self,
        sample: ReclaimSample,
        places: Option<ReturnReservation>,
        shortage: Shortage<'_>,
    ) -> Option<u64> {
        let id = sample.instance;
        let super::Resident {
            slot,
            registration: entry,
        } = self.residents.pin(id)?;
        let execution = slot.try_lock_execution()?;
        let placement = self.placement(&entry);
        if sample.generation != entry.id()
            || sample.parks != slot.parks()
            || slot.state() != LifecycleTier::Parked
            || slot.last_used_ms() != sample.last_used_ms
        {
            return None;
        }
        let _claim;
        let returning = match sample.kind {
            ReclaimKind::Idle => {
                if self.occupied(id) {
                    return None;
                }
                _claim = placement.claim_idle(id)?;
                None
            }
            kind @ ReclaimKind::Queued { .. } => {
                let places = places?;
                Some((places, self.occupancy.detach_backlog(id, kind)?))
            }
        };
        let bytes = slot.memory_bytes();
        slot.retire();
        drop(placement);
        self.evict(&execution, Eviction::Shortage(shortage));
        drop(execution);
        if let Some((places, jobs)) = returning {
            places.publish(jobs.collect());
        }
        Some(bytes)
    }
}

pub(super) enum Eviction<'a> {
    IdleDeadline,
    Shortage(Shortage<'a>),
}

impl InstanceManager {
    /// The caller has detached this resident from placement. Keep its
    /// exclusive lease through disposal and the transition report.
    pub(super) fn evict(&self, execution: &ExecutionLease<'_>, reason: Eviction<'_>) {
        let slot = execution.resident();
        let previous = slot.state();
        slot.discard();
        self.residents.forget(slot);
        let cause = match reason {
            Eviction::IdleDeadline => "no_request_for_background",
            Eviction::Shortage(Shortage::Host) => "memory_pressure",
            Eviction::Shortage(Shortage::StorePool | Shortage::Residency) => "engine_capacity",
            Eviction::Shortage(Shortage::Application { .. }) => return,
        };
        let revision = slot.revision();
        tracing::info!(target: isoplane_contracts::observation::TRANSITION_TARGET,
            event = "instance_transition", tenant = %slot.tenant(),
            app = %revision.app, version = %revision.version, instance = slot.id().sequence(),
            previous = previous.as_str(), current = LifecycleTier::Discarded.as_str(), cause);
    }

    fn candidates(&self, shortage: Shortage<'_>) -> Vec<ReclaimCandidate<'_>> {
        self.residents
            .parked(|entry| match shortage {
                Shortage::Application { name, current } => {
                    entry.id() != current && entry.revision().app == name
                }
                _ => true,
            })
            .into_iter()
            .filter_map(|observed| {
                let sample = ReclaimSample {
                    instance: observed.instance,
                    generation: observed.generation,
                    kind: self.occupancy.reclaim_kind(observed.instance)?,
                    last_used_ms: observed.last_used_ms,
                    parks: observed.parks,
                };
                Some(self.pressure.candidate(sample, self))
            })
            .collect()
    }

    pub(in crate::execution_engine) fn fence_reclamation(&self) {
        self.pressure.fence();
    }

    pub(in crate::execution_engine) fn reclaim_one(
        &self,
        shortage: Shortage<'_>,
    ) -> ReclaimProgress {
        let stopped = || self.tasks.stopped();
        if stopped() {
            return ReclaimProgress::Stopped;
        }
        let report = self
            .pressure
            .reclaim(|| self.candidates(shortage), 0, stopped, shortage);
        if shortage == Shortage::Host {
            tracing::debug!(
                skipped = report.skipped,
                released = report.released,
                bytes = report.bytes,
                shortfall = report.shortfall,
                "memory reclamation step"
            );
        }
        report.progress(stopped)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn samples(&self) -> Vec<ReclaimSample> {
        let mut samples = self.candidates(Shortage::Host);
        ReclaimCandidate::prioritize(&mut samples);
        samples
            .into_iter()
            .map(|candidate| candidate.sample())
            .collect()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn reclaim_sample(&self, sample: ReclaimSample) -> bool {
        let candidate = self.pressure.candidate(sample, self);
        self.pressure
            .reclaim_sample(candidate, || self.tasks.stopped())
    }
}
