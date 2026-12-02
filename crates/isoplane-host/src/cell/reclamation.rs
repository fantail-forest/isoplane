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

/// A candidate that must be revalidated by its owning cell before reclamation.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct ReclaimCandidate {
    /// Identity within the owning cell.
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

impl Cell {
    /// Stops new residency while exhausted; resident handlers and active wakes can run.
    pub fn set_activation_paused(&self, paused: bool) {
        if self.activation_paused.swap(paused, Ordering::Relaxed) != paused {
            tracing::info!(cell = %self.cfg.name, activation_paused = paused, "memory admission changed");
        }
    }

    /// Whether safe eviction has exhausted its candidates under memory pressure.
    pub fn activation_paused(&self) -> bool {
        self.activation_paused.load(Ordering::Relaxed)
    }

    pub(super) fn admit_residency(
        &self,
    ) -> Result<(), crate::admission::MemoryCapacityUnavailable> {
        if self.activation_paused() {
            Err(crate::admission::MemoryCapacityUnavailable)
        } else {
            Ok(())
        }
    }

    /// Gives the node coordinator exclusive ownership of ordinary-handler reclamation.
    pub fn set_node_coordinated_reclamation(&self) {
        self.node_coordinated_reclamation
            .store(true, Ordering::Release);
    }

    /// Lists candidates without taking ownership; concurrent activity can invalidate them.
    pub fn reclamation_candidates(&self) -> Vec<ReclaimCandidate> {
        let mut candidates: Vec<_> = self
            .residents
            .lock()
            .values()
            .filter_map(|resident| {
                let slot = &resident.slot;
                if slot.state() != LifecycleTier::Parked {
                    return None;
                }
                let last_used_ms = slot.last_used_ms();
                let kind = match self
                    .active
                    .with(&slot.id, |book| book.iter().next().is_none())
                {
                    None => ReclaimKind::Idle,
                    Some(true) => ReclaimKind::Queued {
                        first_request: std::cmp::Reverse(
                            self.starts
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

    /// Reclaims one candidate if it still has the requested ownership and lifecycle state.
    pub fn reclaim_candidate(self: &Arc<Self>, candidate: ReclaimCandidate) -> crate::Result<bool> {
        Ok(self.evict_candidate(candidate, "memory_pressure"))
    }

    /// Releases speculative first-activation mappings before pressure evicts a resident handler.
    pub fn release_prefetched_mappings(&self) -> bool {
        self.activation_cache.release_all()
    }

    pub(super) fn reclaim_idle_engine_slot(&self) -> bool {
        self.reclamation_candidates()
            .into_iter()
            .take_while(|candidate| candidate.kind == ReclaimKind::Idle)
            .any(|candidate| self.evict_candidate(candidate, "engine_capacity"))
    }

    fn evict_candidate(&self, candidate: ReclaimCandidate, cause: &'static str) -> bool {
        let ReclaimCandidate {
            instance: id,
            kind,
            parks,
            last_used_ms: _,
        } = candidate;
        let Some((slot, module)) = self
            .residents
            .lock()
            .get(&id)
            .map(|resident| (resident.slot.clone(), resident.module.clone()))
        else {
            return false;
        };
        let Some(entry) = self.modules.read().get(&module).cloned() else {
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
                if self.active.contains_key(&id) || claim.is_none() {
                    return false;
                }
                None
            }
            ReclaimKind::Queued { .. } => {
                let count = self.starts.with(&id, VecDeque::len).unwrap_or_default();
                if count == 0
                    || !self
                        .active
                        .with(&id, |book| book.only_waiting(count))
                        .unwrap_or(false)
                {
                    return false;
                }
                let Some(places) = self.queue.reserve_returns(count) else {
                    return false;
                };
                self.active.remove(&id);
                Some((places, self.starts.remove(&id).unwrap_or_default()))
            }
        };
        drop(shared);
        slot.discard();
        self.forget(&slot);
        tracing::info!(target: "isoplane_host::cell::transition",
            event = "instance_transition", tenant = %entry.tenant, app = %module.app,
            version = %module.version, instance = id.0, previous = "parked", current = "discarded", cause);
        if let Some((places, jobs)) = returning {
            places.publish(jobs);
        }
        true
    }

    pub(super) fn sweep_handler_pressure(self: &Arc<Self>) {
        if self.node_coordinated_reclamation.load(Ordering::Acquire) {
            return;
        }
        let mut candidates = None;
        let mut checked_prefetch = false;
        loop {
            let sample = match self.memory_pressure.read().sample() {
                Ok(sample) => sample,
                Err(error) => {
                    tracing::warn!(cell = %self.cfg.name, %error, "cannot sample memory pressure");
                    return;
                }
            };
            let reclaim = self
                .cfg
                .reclamation
                .pressure_requested(sample, self.reclaiming.load(Ordering::Relaxed));
            self.reclaiming.store(reclaim, Ordering::Relaxed);
            if !reclaim {
                self.set_activation_paused(false);
                return;
            }
            if !checked_prefetch {
                checked_prefetch = true;
                if self.release_prefetched_mappings() {
                    continue;
                }
            }
            let remaining =
                candidates.get_or_insert_with(|| self.reclamation_candidates().into_iter());
            let Some(candidate) = remaining.next() else {
                self.set_activation_paused(true);
                return;
            };
            if let Err(error) = self.reclaim_candidate(candidate) {
                tracing::warn!(cell = %self.cfg.name, %error, "reclamation failed");
            }
        }
    }
}
