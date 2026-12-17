pub(super) mod maintenance;

use super::*;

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
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ReclaimCandidate {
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
    /// Never overlap pressure passes or detach a batch after stop.
    pass: Mutex<()>,
}

#[derive(Default)]
struct ReclaimReport {
    skipped: usize,
    released: Option<InstanceId>,
}

impl MemoryReclamation {
    /// Let any reclamation already in progress finish before instance teardown.
    pub(super) fn fence(&self) {
        let _pass = self.pass.lock();
    }

    /// Lists candidates without taking ownership; concurrent activity can invalidate them.
    fn candidates(&self, instances: &InstanceManager) -> Vec<ReclaimCandidate> {
        let mut candidates: Vec<_> = instances
            .residents
            .lock()
            .values()
            .filter_map(|resident| {
                let slot = &resident.slot;
                if slot.state() != LifecycleTier::Parked {
                    return None;
                }
                let last_used_ms = slot.last_used_ms();
                let kind = match instances
                    .active
                    .with(&slot.id, |book| book.iter().next().is_none())
                {
                    None => ReclaimKind::Idle,
                    Some(true) => ReclaimKind::Queued {
                        first_request: std::cmp::Reverse(
                            instances
                                .starts
                                .with(&slot.id, |starts| {
                                    starts
                                        .iter()
                                        .map(|(_, job)| job.completion.arrival_order())
                                        .min()
                                })
                                .flatten()?,
                        ),
                    },
                    _ => return None,
                };
                Some(ReclaimCandidate {
                    instance: slot.id,
                    last_used_ms,
                    parks: slot.parks(),
                    kind,
                })
            })
            .collect();
        candidates
            .sort_by_key(|candidate| (candidate.kind, candidate.last_used_ms, candidate.instance));
        candidates
    }

    fn evict(
        &self,
        instances: &InstanceManager,
        scheduler: &SliceScheduler,
        candidate: ReclaimCandidate,
        cause: &'static str,
    ) -> bool {
        let ReclaimCandidate {
            instance: id,
            kind,
            parks,
            last_used_ms: _,
        } = candidate;
        let Some((slot, module, entry)) = instances.residents.lock().get(&id).map(|resident| {
            (
                resident.slot.clone(),
                resident.module.clone(),
                resident.registration.clone(),
            )
        }) else {
            return false;
        };
        let Some(_execution) = slot.try_lock_execution() else {
            return false;
        };
        let shared = entry.shared.lock();
        if slot.parks() != parks || slot.state() != LifecycleTier::Parked {
            return false;
        }
        let claim;
        let returning = match kind {
            ReclaimKind::Idle => {
                claim = entry.pool.claim_idle(id);
                if instances.active.contains_key(&id) || claim.is_none() {
                    return false;
                }
                None
            }
            ReclaimKind::Queued { .. } => {
                let count = instances
                    .starts
                    .with(&id, VecDeque::len)
                    .unwrap_or_default();
                if count == 0
                    || !instances
                        .active
                        .with(&id, |book| book.only_waiting(count))
                        .unwrap_or(false)
                {
                    return false;
                }
                let Ok(places) = scheduler.reserve_returns(count) else {
                    return false;
                };
                instances.active.remove(&id);
                Some((places, instances.starts.remove(&id).unwrap_or_default()))
            }
        };
        drop(shared);
        slot.discard();
        instances.forget(&slot);
        tracing::info!(target: "isoplane_execution::execution_engine::transition",
            event = "instance_transition", tenant = %entry.lease.owner, app = %module.app,
            version = %module.version, instance = id.0, previous = "parked", current = "discarded", cause);
        if let Some((places, jobs)) = returning {
            places.publish(jobs);
        }
        true
    }

    /// The sample is advisory. Re-check each candidate under its instance
    /// and queue ownership locks, returning after the first actual release.
    fn reclaim(
        &self,
        instances: &InstanceManager,
        scheduler: &SliceScheduler,
        candidates: Vec<ReclaimCandidate>,
    ) -> ReclaimReport {
        let mut report = ReclaimReport::default();
        for candidate in candidates {
            if self.evict(instances, scheduler, candidate, "memory_pressure") {
                report.released = Some(candidate.instance);
                break;
            }
            report.skipped += 1;
        }
        report
    }
}

impl InstanceManager {
    fn reclaim_step(&self, engine: &ExecutionEngine) -> ReclaimProgress {
        let pressure = &engine.reclamation;
        let _pass = pressure.pass.lock();
        if engine.shutdown.load(Ordering::Acquire) {
            return ReclaimProgress::Stopped;
        }
        if self.activation_cache.release_oldest() {
            return ReclaimProgress::Released;
        }
        let report = pressure.reclaim(self, &engine.scheduler, pressure.candidates(self));
        tracing::debug!(
            skipped = report.skipped,
            released = report.released.is_some(),
            "memory reclamation step"
        );
        if report.released.is_some() {
            ReclaimProgress::Released
        } else {
            ReclaimProgress::Exhausted
        }
    }
}

impl ExecutionEngine {
    /// The host requests one safe release. It never chooses the victim or
    /// receives a capability for a live store.
    pub fn reclaim_step(&self) -> ReclaimProgress {
        self.instances.reclaim_step(self)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn reclamation_candidates(&self) -> Vec<ReclaimCandidate> {
        self.reclamation.candidates(&self.instances)
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn reclaim_candidate(&self, candidate: ReclaimCandidate) -> bool {
        self.reclamation.evict(
            &self.instances,
            &self.scheduler,
            candidate,
            "memory_pressure",
        )
    }
    pub(super) fn reclaim_idle_engine_slot(&self) -> bool {
        self.reclamation
            .candidates(&self.instances)
            .into_iter()
            .take_while(|c| c.kind == ReclaimKind::Idle)
            .any(|candidate| {
                self.reclamation.evict(
                    &self.instances,
                    &self.scheduler,
                    candidate,
                    "engine_capacity",
                )
            })
    }
}
