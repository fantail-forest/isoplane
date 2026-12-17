pub(super) mod maintenance;
pub(super) mod pressure;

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

/// Tracks the pressure hysteresis independently of per-instance occupancy.
/// Exhaustion only suspends creation of new residents. Existing work and
/// eligible joins can still progress.
pub(super) struct MemoryReclamation {
    pub(super) memory_pressure:
        RwLock<Arc<dyn crate::execution_engine::reclamation::pressure::MemoryPressureSource>>,
    pub(super) reclaiming: AtomicBool,
    coordinated: AtomicBool,
    paused: AtomicBool,
}

impl Default for MemoryReclamation {
    fn default() -> Self {
        Self {
            memory_pressure: RwLock::new(Arc::new(
                crate::execution_engine::reclamation::pressure::SystemMemoryPressure,
            )),
            reclaiming: AtomicBool::new(false),
            coordinated: AtomicBool::new(false),
            paused: AtomicBool::new(false),
        }
    }
}

impl MemoryReclamation {
    pub(super) fn admit(
        &self,
    ) -> Result<(), crate::execution_engine::instances::reservations::MemoryCapacityUnavailable>
    {
        if self.paused.load(Ordering::Acquire) {
            Err(crate::execution_engine::instances::reservations::MemoryCapacityUnavailable)
        } else {
            Ok(())
        }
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
                let Some(places) = scheduler.reserve_returns(count) else {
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

    fn sweep(&self, engine: &ExecutionEngine) {
        if self.coordinated.load(Ordering::Acquire) {
            return;
        }
        let mut candidates = None;
        let mut checked_prefetch = false;
        loop {
            let sample = match self.memory_pressure.read().sample() {
                Ok(sample) => sample,
                Err(error) => {
                    tracing::warn!(cell = %engine.cfg.name, %error, "cannot sample memory pressure");
                    return;
                }
            };
            let reclaim = engine
                .cfg
                .reclamation
                .pressure_requested(sample, self.reclaiming.load(Ordering::Relaxed));
            self.reclaiming.store(reclaim, Ordering::Relaxed);
            if !reclaim {
                engine.set_activation_paused(false);
                return;
            }
            if !checked_prefetch {
                checked_prefetch = true;
                if engine.release_prefetched_mappings() {
                    continue;
                }
            }
            let remaining =
                candidates.get_or_insert_with(|| self.candidates(&engine.instances).into_iter());
            let Some(candidate) = remaining.next() else {
                engine.set_activation_paused(true);
                return;
            };
            self.evict(
                &engine.instances,
                &engine.scheduler,
                candidate,
                "memory_pressure",
            );
        }
    }
}

impl ExecutionEngine {
    pub fn set_activation_paused(&self, paused: bool) {
        if self.reclamation.paused.swap(paused, Ordering::AcqRel) != paused {
            tracing::info!(cell=%self.cfg.name,activation_paused=paused,"memory admission changed");
        }
    }
    pub fn activation_paused(&self) -> bool {
        self.reclamation.paused.load(Ordering::Acquire)
    }
    pub fn set_node_coordinated_reclamation(&self) {
        self.reclamation.coordinated.store(true, Ordering::Release);
    }
    pub fn reclamation_candidates(&self) -> Vec<ReclaimCandidate> {
        self.reclamation.candidates(&self.instances)
    }
    pub fn reclaim_candidate(&self, candidate: ReclaimCandidate) -> bool {
        self.reclamation.evict(
            &self.instances,
            &self.scheduler,
            candidate,
            "memory_pressure",
        )
    }
    pub fn release_prefetched_mappings(&self) -> bool {
        self.instances.activation_cache.release_all()
    }
    pub(super) fn reclaim_idle_engine_slot(&self) -> bool {
        self.reclamation_candidates()
            .into_iter()
            .take_while(|candidate| candidate.kind == ReclaimKind::Idle)
            .any(|candidate| {
                self.reclamation.evict(
                    &self.instances,
                    &self.scheduler,
                    candidate,
                    "engine_capacity",
                )
            })
    }
    pub(super) fn sweep_handler_pressure(&self) {
        self.reclamation.sweep(self);
    }
}
