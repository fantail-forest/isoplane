//! Orders pressure victims and accounts for the memory they actually
//! released. Selection never grants permission to detach an instance.
use super::instances::eviction::ReclaimCandidate;
use isoplane_contracts::identity::InstanceId;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(test)]
mod tests;

/// Priority class of an eligible instance.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum ReclaimKind {
    /// Completed dispatch with resident memory retained for reuse.
    Idle,
    /// Only unstarted requests hold this instance, newest first.
    Queued {
        first_request: std::cmp::Reverse<u64>,
    },
}

/// A candidate that must be revalidated by its owning executor before reclamation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReclaimSample {
    pub(super) generation: isoplane_contracts::identity::RegistrationId,
    pub(super) waiting: usize,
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
    Released,
    Exhausted,
    Stopped,
}

#[derive(Default)]
pub(super) struct MemoryReclamation {
    pass: Mutex<()>,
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

impl MemoryReclamation {
    pub(super) fn fence(&self) {
        let _pass = self.pass.lock();
    }

    /// Zero requests one release, even for a zero-page store. Byte targets
    /// stop once satisfied or after the last eligible candidate.
    pub(super) fn reclaim(
        &self,
        mut candidates: Vec<ReclaimCandidate<'_>>,
        needed_bytes: u64,
        stopped: &AtomicBool,
        cause: &'static str,
    ) -> ReclaimReport {
        let _pass = self.pass.lock();
        let mut report = ReclaimReport {
            shortfall: needed_bytes,
            ..Default::default()
        };
        Self::prioritize(&mut candidates);
        for candidate in candidates {
            if stopped.load(Ordering::Acquire) {
                break;
            }
            let Some(bytes) = candidate.try_release(cause) else {
                report.skipped += 1;
                continue;
            };
            report.released += 1;
            report.bytes = report.bytes.saturating_add(bytes);
            report.shortfall = report.shortfall.saturating_sub(bytes);
            if report.shortfall == 0 {
                break;
            }
        }
        report
    }

    pub(super) fn prioritize(candidates: &mut [ReclaimCandidate<'_>]) {
        candidates.sort_by_key(|candidate| {
            let sample = candidate.sample();
            (sample.kind, sample.last_used_ms, sample.instance)
        });
    }
}
