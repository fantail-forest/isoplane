//! Orders pressure victims and accounts for the memory they actually
//! released. Selection never grants permission to detach an instance.
mod prefetch;
use super::state::{tasks::TaskScope, ReserveReturns, ReturnReservation};
use isoplane_contracts::identity::{DispatchToken, InstanceId};
use parking_lot::Mutex;
pub(super) use prefetch::MappingSlot;
use prefetch::Prefetches;
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// Priority class of an eligible instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimKind {
    /// Completed dispatch with resident memory retained for reuse.
    Idle,
    /// Only unstarted requests hold this instance, newest first.
    Queued {
        first_request: DispatchToken,
        waiting: std::num::NonZeroUsize,
    },
}

/// A candidate that must be revalidated by its owning executor before reclamation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReclaimSample {
    pub(super) generation: isoplane_contracts::identity::RegistrationId,
    /// Identity within the owning executor.
    pub instance: InstanceId,
    /// Last activity boundary in Unix milliseconds: the candidate's place
    /// in least-recently-used order.
    pub last_used_ms: u64,
    /// The instance's park count when it was listed. Reclamation is refused
    /// once the instance has parked again.
    pub parks: u64,
    /// The permitted reclamation action.
    pub kind: ReclaimKind,
}

/// One step releases a single resource. Only the host can decide whether
/// the resulting headroom is sufficient for further starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimProgress {
    /// A backing was released. Sample host headroom again before choosing another victim.
    Released,
    /// No eligible victim could be released under the current reservations.
    Exhausted,
    /// Engine shutdown ended the pass before it could reclaim a resource.
    Stopped,
}

/// The source can act only on the sampled resident. It rechecks every
/// field while holding the placement and execution guards.
pub(super) trait ReleaseResident {
    fn release(
        &self,
        sample: ReclaimSample,
        places: Option<ReturnReservation>,
        cause: &'static str,
    ) -> Option<u64>;
}

/// An offer holds no resident or queue places. Only the selected offer
/// can try to reserve a return path for its entire backlog.
pub(super) struct ReclaimCandidate<'a> {
    sample: ReclaimSample,
    owner: &'a dyn ReleaseResident,
    returns: &'a ReserveReturns,
}

impl ReclaimCandidate<'_> {
    pub(super) fn sample(&self) -> ReclaimSample {
        self.sample
    }

    fn try_release(self, cause: &'static str) -> Option<u64> {
        let places = match self.sample.kind {
            ReclaimKind::Idle => None,
            ReclaimKind::Queued { waiting, .. } => Some((self.returns)(waiting.get()).ok()?),
        };
        self.owner.release(self.sample, places, cause)
    }

    pub(super) fn prioritize(candidates: &mut [Self]) {
        candidates.sort_by_key(|candidate| {
            let sample = candidate.sample();
            let priority = match sample.kind {
                ReclaimKind::Idle => None,
                ReclaimKind::Queued { first_request, .. } => Some(std::cmp::Reverse(first_request)),
            };
            (priority, sample.last_used_ms, sample.instance)
        });
    }
}

/// The host permits safe queue returns. Pool exhaustion permits only
/// speculative mappings and idle stores. Instance grants are charged
/// only for residents, so freeing a prefetch cannot resolve that refusal.
#[derive(PartialEq, Eq, Clone, Copy)]
pub(super) enum Shortage {
    Host,
    StorePool,
    Residency,
}

pub(super) struct MemoryReclamation<M> {
    pass: Mutex<()>,
    returns: ReserveReturns,
    mappings: Arc<Mutex<Prefetches<M>>>,
}

#[derive(Default)]
pub(super) struct ReclaimReport {
    pub(super) skipped: usize,
    pub(super) released: usize,
    /// Linear memory retired. Only the host's next sample can establish
    /// the actual process headroom, including shared and sparse mappings.
    pub(super) bytes: u64,
    pub(super) shortfall: u64,
}

impl<M> MemoryReclamation<M> {
    pub(super) fn new(returns: ReserveReturns) -> Self {
        Self {
            pass: Mutex::new(()),
            returns,
            mappings: Arc::default(),
        }
    }

    pub(super) fn mapping_slot(&self) -> MappingSlot<M> {
        MappingSlot::new(self.mappings.clone())
    }

    pub(super) fn candidate<'a>(
        &'a self,
        sample: ReclaimSample,
        owner: &'a dyn ReleaseResident,
    ) -> ReclaimCandidate<'a> {
        ReclaimCandidate {
            sample,
            owner,
            returns: &self.returns,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn reclaim_sample(
        &self,
        candidate: ReclaimCandidate<'_>,
        tasks: &TaskScope,
    ) -> bool {
        let _pass = self.pass.lock();
        !tasks.stopped() && candidate.try_release("memory_pressure").is_some()
    }

    pub(super) fn fence(&self) {
        let _pass = self.pass.lock();
    }

    /// Zero requests one release, even for a zero-page store. Byte targets
    /// stop once satisfied or after the last eligible candidate.
    pub(super) fn reclaim<'a>(
        &self,
        sample: impl FnOnce() -> Vec<ReclaimCandidate<'a>>,
        needed_bytes: u64,
        tasks: &TaskScope,
        shortage: Shortage,
    ) -> ReclaimReport {
        let _pass = self.pass.lock();
        let mut report = ReclaimReport {
            shortfall: needed_bytes,
            ..Default::default()
        };
        if shortage != Shortage::Residency {
            // Bound the pass by the original inventory. Never wait for
            // a concurrent registration to offer another mapping.
            let limit = self.mappings.lock().len();
            for _ in 0..limit {
                if tasks.stopped() {
                    return report;
                }
                let next = self.mappings.lock().oldest();
                let Some((mapping, bytes)) = next else { break };
                drop(mapping);
                if report.record(bytes) {
                    return report;
                }
            }
        }
        if tasks.stopped() {
            return report;
        }
        let mut candidates = sample();
        let cause = match shortage {
            Shortage::Host => "memory_pressure",
            Shortage::Residency | Shortage::StorePool => {
                candidates.retain(|c| c.sample.kind == ReclaimKind::Idle);
                "engine_capacity"
            }
        };
        ReclaimCandidate::prioritize(&mut candidates);
        for candidate in candidates {
            if tasks.stopped() {
                break;
            }
            let Some(bytes) = candidate.try_release(cause) else {
                report.skipped += 1;
                continue;
            };
            if report.record(bytes) {
                break;
            }
        }
        report
    }
}

impl ReclaimReport {
    fn record(&mut self, bytes: u64) -> bool {
        self.released += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        self.shortfall = self.shortfall.saturating_sub(bytes);
        self.shortfall == 0
    }

    pub(super) fn progress(&self, tasks: &TaskScope) -> ReclaimProgress {
        if self.released != 0 {
            ReclaimProgress::Released
        } else if tasks.stopped() {
            ReclaimProgress::Stopped
        } else {
            ReclaimProgress::Exhausted
        }
    }
}
