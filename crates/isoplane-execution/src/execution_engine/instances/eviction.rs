//! Sample without retaining a resident. A ticket grants one attempt to
//! revalidate the exact generation and park boundary under the entry guard.
use super::*;
use crate::execution_engine::{
    reclamation::{ReclaimKind, ReclaimSample},
    scheduling::{ReturnError, ReturnReservation},
};

pub(in crate::execution_engine) struct ReclaimCandidate<'a> {
    owner: &'a InstanceManager,
    sample: ReclaimSample,
}

impl<'a> ReclaimCandidate<'a> {
    pub(in crate::execution_engine) fn sample(&self) -> ReclaimSample {
        self.sample
    }

    fn reserve_returns(&self, count: usize) -> Result<ReturnReservation<'a>, ReturnError> {
        self.owner.returns.reserve_returns(count)
    }

    /// The execution guard excludes a new start. The registration guard
    /// excludes a concurrent placement reservation. Neither is held while
    /// looking for other victims.
    pub(in crate::execution_engine) fn try_release(self, cause: &'static str) -> Option<u64> {
        let instances = self.owner;
        let id = self.sample.instance;
        let (slot, entry) = {
            let residents = instances.residents.entries.lock();
            let resident = residents.get(&id)?;
            (resident.slot.clone(), resident.registration.clone())
        };
        let _execution = slot.try_lock_execution()?;
        let shared = entry.shared.lock();
        if self.sample.generation != entry.authority.id()
            || self.sample.parks != slot.parks()
            || slot.state() != LifecycleTier::Parked
            || slot.last_used_ms() != self.sample.last_used_ms
        {
            return None;
        }
        let _claim;
        let returning = match self.sample.kind {
            ReclaimKind::Idle => {
                if instances.occupied(id) {
                    return None;
                }
                _claim = entry.pool.claim_idle(id)?;
                None
            }
            ReclaimKind::Queued { first_request } => {
                let count = self.sample.waiting;
                if count == 0
                    || !instances
                        .active
                        .with(&id, |book| book.only_waiting(count))?
                    || instances.waiting_batch(id)? != (count, first_request.0)
                {
                    return None;
                }
                // Failure here leaves every reservation and job with the store.
                let places = self.reserve_returns(count).ok()?;
                let jobs = instances.starts.remove(&id)?;
                instances.active.remove(&id);
                Some((places, jobs))
            }
        };
        let bytes = slot.store.memory_len() as u64;
        slot.retire();
        drop(shared);
        slot.discard();
        instances.forget(&slot);
        let module = entry.lease.image.module();
        tracing::info!(target: "isoplane_execution::execution_engine::transition",
            event = "instance_transition", tenant = %entry.lease.owner, app = %module.app,
            version = %module.version, instance = id.0, previous = "parked", current = "discarded", cause);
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
                    .map(|(_, job)| job.completion.arrival_order())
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
                    generation: resident.registration.authority.id(),
                    kind,
                    waiting,
                    last_used_ms: slot.last_used_ms(),
                    parks: slot.parks(),
                };
                Some(ReclaimCandidate {
                    owner: self,
                    sample,
                })
            })
            .collect()
    }

    pub(in crate::execution_engine) fn fence_reclamation(&self) {
        self.pressure.fence();
    }

    pub(in crate::execution_engine) fn reclaim_step(&self) -> ReclaimProgress {
        if self.stopped.load(Ordering::Acquire) {
            return ReclaimProgress::Stopped;
        }
        if self.activation_cache.release_oldest() {
            return ReclaimProgress::Released;
        }
        let report = self
            .pressure
            .reclaim(self.candidates(), 0, &self.stopped, "memory_pressure");
        tracing::debug!(
            skipped = report.skipped,
            released = report.released,
            bytes = report.bytes,
            shortfall = report.shortfall,
            "memory reclamation step"
        );
        if report.released != 0 {
            ReclaimProgress::Released
        } else if self.stopped.load(Ordering::Acquire) {
            ReclaimProgress::Stopped
        } else {
            ReclaimProgress::Exhausted
        }
    }

    pub(super) fn reclaim_idle_engine_slot(&self) -> bool {
        let idle = self
            .candidates()
            .into_iter()
            .filter(|candidate| candidate.sample.kind == ReclaimKind::Idle)
            .collect();
        self.pressure
            .reclaim(idle, 0, &self.stopped, "engine_capacity")
            .released
            != 0
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn samples(&self) -> Vec<ReclaimSample> {
        let mut samples = self.candidates();
        reclamation::MemoryReclamation::prioritize(&mut samples);
        samples
            .into_iter()
            .map(|candidate| candidate.sample())
            .collect()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn reclaim_sample(&self, sample: ReclaimSample) -> bool {
        let candidate = ReclaimCandidate {
            owner: self,
            sample,
        };
        self.pressure
            .reclaim(vec![candidate], 0, &self.stopped, "memory_pressure")
            .released
            != 0
    }
}
