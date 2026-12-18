//! Sample without retaining a resident. A ticket grants one attempt to
//! revalidate the exact generation and park boundary under the entry guard.

use super::{resident::LifecycleTier, InstanceManager};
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
        cause: &'static str,
    ) -> Option<u64> {
        let id = sample.instance;
        let (slot, entry) = {
            let residents = self.residents.entries.lock();
            let resident = residents.get(&id)?;
            (resident.slot.clone(), resident.registration.clone())
        };
        let execution = slot.try_lock_execution()?;
        let shared = entry.generation().shared.lock();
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
                _claim = entry.generation().pool.claim_idle(id)?;
                None
            }
            kind @ ReclaimKind::Queued { .. } => {
                let places = places?;
                Some((places, self.detach_backlog(id, kind)?))
            }
        };
        let bytes = slot.memory_bytes();
        slot.retire();
        drop(shared);
        slot.discard();
        self.forget(&slot);
        let module = entry.revision();
        tracing::info!(target: isoplane_contracts::observation::TRANSITION_TARGET,
            event = "instance_transition", tenant = %entry.tenant(), app = %module.app,
            version = %module.version, instance = id.0, previous = "parked", current = "discarded", cause);
        drop(execution);
        if let Some((places, jobs)) = returning {
            places.publish(jobs.collect());
        }
        Some(bytes)
    }
}

impl InstanceManager {
    fn candidates(&self) -> Vec<ReclaimCandidate<'_>> {
        self.residents
            .entries
            .lock()
            .values()
            .filter_map(|resident| {
                let slot = &resident.slot;
                if slot.state() != LifecycleTier::Parked {
                    return None;
                }
                let kind = self.reclaim_kind(slot.id())?;
                let sample = ReclaimSample {
                    instance: slot.id(),
                    generation: resident.registration.id(),
                    kind,
                    last_used_ms: slot.last_used_ms(),
                    parks: slot.parks(),
                };
                Some(self.pressure.candidate(sample, self))
            })
            .collect()
    }

    pub(in crate::execution_engine) fn fence_reclamation(&self) {
        self.pressure.fence();
    }

    pub(in crate::execution_engine) fn reclaim_step(&self) -> ReclaimProgress {
        if self.tasks.stopped() {
            return ReclaimProgress::Stopped;
        }
        let report = self
            .pressure
            .reclaim(|| self.candidates(), 0, &self.tasks, Shortage::Host);
        tracing::debug!(
            skipped = report.skipped,
            released = report.released,
            bytes = report.bytes,
            shortfall = report.shortfall,
            "memory reclamation step"
        );
        report.progress(&self.tasks)
    }

    pub(super) fn reclaim_pool_slot(&self) -> bool {
        self.pressure
            .reclaim(|| self.candidates(), 0, &self.tasks, Shortage::StorePool)
            .released
            != 0
    }

    pub(super) fn reclaim_idle_engine_slot(&self) -> bool {
        self.pressure
            .reclaim(|| self.candidates(), 0, &self.tasks, Shortage::Residency)
            .released
            != 0
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn samples(&self) -> Vec<ReclaimSample> {
        let mut samples = self.candidates();
        ReclaimCandidate::prioritize(&mut samples);
        samples
            .into_iter()
            .map(|candidate| candidate.sample())
            .collect()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn reclaim_sample(&self, sample: ReclaimSample) -> bool {
        let candidate = self.pressure.candidate(sample, self);
        self.pressure.reclaim_sample(candidate, &self.tasks)
    }
}
