//! Orders pressure victims and accounts for the memory they actually
//! released. Selection never grants permission to detach an instance.
mod prefetch;
use super::state::{ReserveReturns, ReturnReservation};
use isoplane_contracts::identity::{DispatchToken, InstanceId, RegistrationId};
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
    pub(super) generation: RegistrationId,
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
        shortage: Shortage<'_>,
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

    fn try_release(self, shortage: Shortage<'_>) -> Option<u64> {
        let places = match self.sample.kind {
            ReclaimKind::Idle => None,
            ReclaimKind::Queued { waiting, .. } => Some((self.returns)(waiting.get()).ok()?),
        };
        self.owner.release(self.sample, places, shortage)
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
pub(super) enum Shortage<'a> {
    Host,
    StorePool,
    Residency,
    /// Only an idle resident charged to the same application can help.
    Application {
        name: &'a str,
        current: RegistrationId,
    },
}

impl Shortage<'_> {
    pub(super) fn transition_cause(self) -> Option<&'static str> {
        match self {
            Self::Host => Some("memory_pressure"),
            Self::StorePool | Self::Residency => Some("engine_capacity"),
            Self::Application { .. } => None,
        }
    }
}

pub(super) struct MemoryReclamation<M> {
    pass: Mutex<()>,
    returns: ReserveReturns,
    mappings: Arc<Prefetches<M>>,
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
        self.mappings.slot()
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
        stopped: impl Fn() -> bool,
    ) -> bool {
        let _pass = self.pass.lock();
        !stopped() && candidate.try_release(Shortage::Host).is_some()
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
        stopped: impl Fn() -> bool,
        shortage: Shortage<'_>,
    ) -> ReclaimReport {
        let _pass = self.pass.lock();
        let mut report = ReclaimReport {
            shortfall: needed_bytes,
            ..Default::default()
        };
        if matches!(shortage, Shortage::Host | Shortage::StorePool) {
            let mut releases = self.mappings.releases();
            while !stopped() {
                let Some(bytes) = releases.next() else { break };
                if report.record(bytes) {
                    return report;
                }
            }
        }
        if stopped() {
            return report;
        }
        let mut candidates = sample();
        if shortage != Shortage::Host {
            candidates.retain(|c| c.sample.kind == ReclaimKind::Idle);
        }
        ReclaimCandidate::prioritize(&mut candidates);
        for candidate in candidates {
            if stopped() {
                break;
            }
            let Some(bytes) = candidate.try_release(shortage) else {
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

    pub(super) fn progress(&self, stopped: impl Fn() -> bool) -> ReclaimProgress {
        if self.released != 0 {
            ReclaimProgress::Released
        } else if stopped() {
            ReclaimProgress::Stopped
        } else {
            ReclaimProgress::Exhausted
        }
    }
}
