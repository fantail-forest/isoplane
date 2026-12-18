//! Sample without retaining a resident. A ticket grants one attempt to
//! revalidate the exact generation and park boundary under the entry guard.
use isoplane_contracts::identity::InstanceId;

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
            ReclaimKind::Queued { first_request } => {
                let count = sample.waiting;
                if count == 0
                    || !self.active.with(&id, |book| book.only_waiting(count))?
                    || self.waiting_batch(id)? != (count, first_request.0)
                {
                    return None;
                }
                let places = places?;
                let jobs = self.starts.remove(&id)?;
                self.active.remove(&id);
                Some((places, jobs))
            }
        };
        let bytes = slot.store.memory_len() as u64;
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
            places.publish(jobs);
        }
        Some(bytes)
    }
}

impl InstanceManager {
    fn waiting_batch(&self, id: InstanceId) -> Option<(usize, u64)> {
        self.starts
            .with(&id, |starts| {
                let first = starts
                    .iter()
                    .map(|waiting| waiting.job.completion.arrival_order())
                    .min()?;
                Some((starts.len(), first))
            })
            .flatten()
    }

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
                let (kind, waiting) = match self
                    .active
                    .with(&slot.id, |book| book.iter().next().is_none())
                {
                    None => (ReclaimKind::Idle, 0),
                    Some(true) => {
                        let (count, first) = self.waiting_batch(slot.id)?;
                        (
                            ReclaimKind::Queued {
                                first_request: std::cmp::Reverse(first),
                            },
                            count,
                        )
                    }
                    Some(false) => return None,
                };
                let sample = ReclaimSample {
                    instance: slot.id,
                    generation: resident.registration.id(),
                    kind,
                    waiting,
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
