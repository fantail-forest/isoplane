//! Per-generation placement and reuse. Withdrawing a publication closes
//! issuance. Accepted pins still own the image and can finish their work.
use crate::execution_engine::accounting::{statistics::Count, CorrelationExhausted};
use std::{
    sync::{Arc, Weak},
    time::Instant,
};

use isoplane_contracts::{
    capacity::{CapacityError, CapacityRequest, ReservationPolicy, WorkClass},
    guest::invocation::DispatchRecord,
    identity::{InstanceId, RegistrationId, Revision},
    lifecycle::{DrainReport, LifecycleError, ReuseHold, SelectionDecision},
};
use isoplane_providers::artifact_manager::ExecutableRead;
use isoplane_sandbox::wasm_sandbox::{Prefetched, RemainingBudget, ServingTemplate, SlicePermit};
use parking_lot::Mutex;

use super::{
    idle::{Allocation, IdleInstances, IdleReturn},
    occupancy::{InFlight, Removal},
    resident::{LifecycleTier, ResidentInstance, TransitionError},
    InstanceManager,
};
use crate::execution_engine::{
    completion::InvocationOwner,
    lifecycle::Registration,
    reclamation,
    state::{
        artifacts::{read_executable, require_ready, ServingImage},
        PlacementError, SettlementLease,
    },
};

#[cfg(feature = "local-debug")]
use isoplane_sandbox::wasm_sandbox::{DebugCapability, DebugModule};

pub(in crate::execution_engine) struct GenerationPool {
    // This pin and its grant never leave the instance manager.
    pub(super) executable: Arc<ServingImage>,
    pub(super) pool: IdleInstances,
    pub(super) mapping: reclamation::MappingSlot<Prefetched>,
    pub(super) shared: Mutex<Vec<Weak<ResidentInstance>>>,
    reuse: Mutex<Option<RegistrationId>>,
}

impl GenerationPool {
    fn new(
        pool: IdleInstances,
        executable: Arc<ServingImage>,
        mapping: reclamation::MappingSlot<Prefetched>,
    ) -> Self {
        Self {
            executable,
            mapping,
            pool,
            shared: Mutex::default(),
            reuse: Mutex::new(None),
        }
    }

    pub(in crate::execution_engine) fn tenant(&self) -> &str {
        &self.executable.owner
    }

    pub(in crate::execution_engine) fn template(
        &self,
    ) -> &isoplane_contracts::lifecycle::TemplateReference {
        &self.executable.reference
    }

    pub(in crate::execution_engine) fn tier(&self) -> isoplane_contracts::identity::CodeTier {
        self.executable.tier
    }

    pub(in crate::execution_engine) fn matches_policy(
        &self,
        policy: &isoplane_contracts::config::AppManifest,
    ) -> bool {
        self.executable.policy == *policy
    }

    pub(in crate::execution_engine) fn limits(&self) -> isoplane_contracts::config::Limits {
        self.executable.policy.effective_limits()
    }

    pub(in crate::execution_engine) fn close_holds(&self) {
        *self.reuse.lock() = None;
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn fixture(image: Arc<ServingImage>) -> Self {
        Self::new(
            IdleInstances::new(1),
            image,
            reclamation::MappingSlot::isolated(),
        )
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn idle(&self) -> usize {
        self.pool.idle()
    }
}

impl InstanceManager {
    /// Pin a verified executable for this registration. Verification
    /// precedes any first use. Existing pins survive a later publication.
    pub(in crate::execution_engine) async fn executable(
        &self,
        read: ExecutableRead<'_, Arc<ServingTemplate>>,
    ) -> Result<GenerationPool, LifecycleError> {
        let reference = read.reference();
        let executable = read_executable(|| read.executable()).await?;
        let image = require_ready(executable)?;
        let generation = self.stage(image, &reference.revision, &reference.runtime, false)?;
        if generation.template() != reference {
            return Err(LifecycleError::Stale);
        }
        Ok(generation)
    }

    #[cfg(feature = "local-debug")]
    pub(in crate::execution_engine) fn stage_debug(
        &self,
        capability: DebugCapability,
        module: DebugModule,
    ) -> Result<(GenerationPool, isoplane_sandbox::wasm_sandbox::DebugStop), LifecycleError> {
        use isoplane_sandbox::wasm_sandbox::DebugFault;
        let authorized = module.bind(capability).map_err(|error| match error {
            DebugFault::Endpoint | DebugFault::Denied => LifecycleError::Denied,
            DebugFault::Incompatible | DebugFault::MissingInitialize => {
                LifecycleError::Incompatible
            }
        })?;
        let image = Arc::new(authorized.image);
        let generation = self.stage(
            image.clone(),
            image.image.revision(),
            &image.reference.runtime,
            true,
        )?;
        Ok((generation, authorized.interrupt))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn stage_fixture(
        &self,
        image: Arc<ServingImage>,
    ) -> Result<GenerationPool, LifecycleError> {
        self.stage(
            image.clone(),
            image.image.revision(),
            &image.reference.runtime,
            false,
        )
    }

    /// No admission, scheduling or completion code receives executable
    /// bytes or settings. Confine the verified lease to this generation.
    fn stage(
        &self,
        image: Arc<ServingImage>,
        revision: &Revision,
        runtime: &isoplane_contracts::identity::RuntimeVersion,
        debug: bool,
    ) -> Result<GenerationPool, LifecycleError> {
        ServingTemplate::verify_for(&image, revision, runtime)
            .map_err(crate::execution_engine::state::artifacts::read_error)?;
        #[cfg(feature = "local-debug")]
        if image.image.requires_debug_session() != debug {
            return Err(LifecycleError::Denied);
        }
        Ok(GenerationPool::new(
            IdleInstances::new(if debug {
                0
            } else {
                self.policy.max_idle_per_generation
            }),
            image,
            self.pressure.mapping_slot(),
        ))
    }

    /// Only the current successor can reopen reuse or retire the generation.
    pub(in crate::execution_engine) fn hold_reuse(
        &self,
        entry: Arc<Registration>,
        successor: RegistrationId,
        retire: impl FnOnce(&Arc<Registration>) + Send + Sync + 'static,
    ) -> Result<ReuseHold, LifecycleError> {
        if self.tasks.stopped() {
            return Err(LifecycleError::Stopped);
        }
        let mut hold = entry.generation().reuse.lock();
        if entry.is_closed() || entry.id() == successor || *hold == Some(successor) {
            return Err(LifecycleError::Stale);
        }
        *hold = Some(successor);
        self.retire(&entry);
        drop(hold);
        Ok(ReuseHold::new(move |decision| {
            let mut current = entry.generation().reuse.lock();
            if *current != Some(successor) || entry.is_closed() {
                return;
            }
            if decision == SelectionDecision::Rejected {
                *current = None;
                entry.generation().pool.resume();
            } else {
                entry.close_issuance();
                drop(current);
                retire(&entry);
            }
        }))
    }

    /// A pre-fence pin may become a request. Wait on issued rights before
    /// observing the final work count so a handoff cannot escape the drain.
    pub(in crate::execution_engine) async fn drain(
        &self,
        entry: &Registration,
        deadline: Instant,
    ) -> Result<DrainReport, LifecycleError> {
        if Instant::now() < deadline {
            let _ = tokio::time::timeout_at(deadline.into(), entry.fence()).await;
        }
        let report = entry.remaining();
        if !report.is_empty() {
            return Err(LifecycleError::TimedOut(report));
        }
        Ok(report)
    }

    /// Counts and reports a lifecycle transition a slot refused.
    pub(super) fn note_refused_transition(&self, tenant: &str, refused: TransitionError) {
        self.metrics.count(Count::TransitionRefusal);
        tracing::warn!(
            engine = %self.policy.name, tenant, instance = %refused.instance,
            from = %refused.from, to = %refused.to,
            "an instance refused a lifecycle transition"
        );
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn return_fixture(
        &self,
        entry: &Arc<Registration>,
        slot: &Arc<ResidentInstance>,
    ) -> Release {
        self.release_to_pool(self.placement(entry), slot)
    }

    /// Placement stays locked through the handoff to the idle list.
    /// Only an accepted offer keeps a resident entry.
    fn release_to_pool(
        &self,
        placement: PlacementGuard<'_>,
        slot: &Arc<ResidentInstance>,
    ) -> Release {
        let entry = placement.entry;
        slot.idle
            .ensure(slot.background().now() + self.policy.idle_limit);
        match entry.generation().pool.offer(slot.clone()) {
            Ok(IdleReturn::Kept) => return Release::Pooled,
            Ok(IdleReturn::Discarded) => {}
            Err(refused) => self.note_refused_transition(entry.tenant(), refused),
        }
        self.residents.forget(slot);
        Release::Discarded
    }

    /// Check one private restore. The result is never used for a request or
    /// for selecting a deployment. A failed probe cannot poison first use.
    pub(in crate::execution_engine) async fn check_ready(
        &self,
        entry: &Arc<Registration>,
        deadline: Instant,
    ) -> Result<(), LifecycleError> {
        let validate = || {
            if self.tasks.stopped() {
                return Err(LifecycleError::Stopped);
            }
            if entry.is_closed() {
                return Err(LifecycleError::Stale);
            }
            if entry.single_use() {
                return Err(LifecycleError::Denied);
            }
            if Instant::now() >= deadline {
                return Err(LifecycleError::Unavailable);
            }
            Ok(())
        };
        validate()?;
        let pin = entry.retain_work();
        validate()?;
        let expires = Some(deadline.into());
        let request = CapacityRequest::WorkerTurn {
            revision: entry.revision().clone(),
            work: WorkClass::Readiness(entry.id()),
        };
        let worker = self
            .capacity
            .reserve(request, ReservationPolicy::TryNow(expires))
            .await
            .map_err(|e| match e {
                CapacityError::Stopped => LifecycleError::Stopped,
                _ => LifecycleError::Unavailable,
            })?;
        validate()?;
        let result = self.restore_private(entry, expires).map(drop);
        drop(worker);
        drop(pin);
        validate()?;
        result.map_err(|e| match e {
            PlacementError::Activation(_) => LifecycleError::Verification,
            PlacementError::Stopped => LifecycleError::Stopped,
            _ => LifecycleError::Unavailable,
        })
    }
}

/// Serializes the last active request leaving with a new start finding
/// shared or idle state. Callers cannot edit either collection.
pub(super) struct PlacementGuard<'a> {
    entry: &'a Arc<Registration>,
    shared: parking_lot::MutexGuard<'a, Vec<Weak<ResidentInstance>>>,
}

impl PlacementGuard<'_> {
    fn take_idle(&self, id: InstanceId, permit: &SlicePermit<'_>) -> bool {
        self.entry
            .generation()
            .pool
            .take_idle(id, |slot| permit.permits(slot.id()))
            .is_some()
    }
    fn offer(&mut self, slot: &Arc<ResidentInstance>) {
        InstanceManager::list_shared(&mut self.shared, slot);
    }
}

impl InstanceManager {
    pub(super) fn placement<'a>(&self, entry: &'a Arc<Registration>) -> PlacementGuard<'a> {
        PlacementGuard {
            entry,
            shared: entry.generation().shared.lock(),
        }
    }
}

impl InstanceManager {
    /// Called under the execution guard. A background visit may race
    /// placement for a store that was idle when the wake was queued.
    /// Never detach it from a worker that has already removed it.
    pub(super) fn retire_refused(&self, slot: &Arc<ResidentInstance>) -> bool {
        let Some(entry) = self.residents.registration(slot.id()) else {
            // A late join can still have a reservation after revocation.
            return self.occupied(slot.id());
        };
        let _placement = self.placement(&entry);
        if !self.occupied(slot.id())
            && entry
                .generation()
                .pool
                .take_idle(slot.id(), |_| true)
                .is_none()
        {
            return false;
        }
        slot.retire();
        true
    }

    /// Check the live registration and allowance under the exclusive turn.
    /// Planning leaves demand intact until the scheduler claims the store.
    pub(in crate::execution_engine) fn plan_background<'a>(
        &'a self,
        execution: &'a super::ExecutionLease<'_>,
        wall_cap: u32,
    ) -> Option<BackgroundPlan<'a>> {
        let slot = execution.resident();
        if !slot.state().is_resident() {
            return None;
        }
        let limit = slot
            .scopes()
            .pending_futures_limit(crate::execution_engine::operations::INSTANCE_WORK);
        let (record, budget) = slot.background().plan(wall_cap, limit)?;
        let entry = self.residents.registration(slot.id())?;
        Some(BackgroundPlan {
            manager: self,
            slot,
            entry,
            record,
            budget,
        })
    }
}

/// Holds the eligible generation for just this turn. The scheduler can
/// abandon the plan without spending credit or taking the idle store.
pub(in crate::execution_engine) struct BackgroundPlan<'a> {
    manager: &'a InstanceManager,
    slot: &'a Arc<ResidentInstance>,
    entry: Arc<Registration>,
    record: DispatchRecord,
    budget: RemainingBudget,
}

impl BackgroundPlan<'_> {
    /// Transfer an eligible idle store directly to the shared set. Only
    /// the owner of its slice reservation can make this transition.
    pub(in crate::execution_engine) fn enter<'store>(
        self,
        permit: SlicePermit<'store>,
        open: impl FnOnce(
            Arc<Registration>,
            &DispatchRecord,
            RemainingBudget,
        ) -> Result<Arc<InvocationOwner>, CorrelationExhausted>,
    ) -> Option<(SlicePermit<'store>, Arc<InvocationOwner>)> {
        let Self {
            manager,
            slot,
            entry,
            record,
            budget,
        } = self;
        let mut shared = manager.placement(&entry);
        let idle = !manager.occupied(slot.id());
        if !permit.permits(slot.id()) || (idle && !shared.take_idle(slot.id(), &permit)) {
            return None;
        }
        if slot.idle_expired() {
            drop(permit);
            drop(shared);
            if idle {
                manager.stop_idle(&entry, slot.clone());
            }
            return None;
        }
        let owner = match open(entry.clone(), &record, budget) {
            Ok(owner) => owner,
            Err(error) => {
                tracing::error!(instance = %slot.id(), %error, "background accounting refused a turn");
                drop(permit);
                if idle {
                    manager.release_to_pool(shared, slot);
                }
                return None;
            }
        };
        manager
            .occupancy
            .insert_active(slot.id(), InFlight::background(owner.clone()), false);
        shared.offer(slot);
        Some((permit, owner))
    }
}

/// Completion can rule out reuse when the guest cannot continue or an
/// operation failed to transfer. Only placement can authorize reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::execution_engine) enum Reuse {
    Eligible,
    Retire,
}

/// Keep the caller's settlement guard alive across the placement decision.
pub(in crate::execution_engine) struct Closed<T> {
    pub(in crate::execution_engine) reuse: Reuse,
    pub(in crate::execution_engine) settlement: T,
}

/// Ownership when a request or a provisional reservation leaves.
pub(in crate::execution_engine) enum Release {
    /// Other calls or reserved starts still own the store.
    Shared,
    /// The generation accepted the idle store.
    Pooled,
    /// The idle list declined the store. Its resident entry is gone.
    Discarded,
    /// The store is no longer reusable. Completion must settle any other owners.
    Evict,
}

impl SettlementLease<'_> {
    /// Serialize departure with placement. The caller closes its operation
    /// scope in this interval, then receives the settlement guard back after
    /// the shared list is unlocked. No observer runs under the placement lock.
    pub(in crate::execution_engine) fn release<T>(
        &self,
        entry: &Arc<Registration>,
        dispatch: u64,
        close: impl FnOnce(Removal) -> Closed<T>,
    ) -> (T, Release) {
        let slot = self.0.slot;
        let shared = self.0.manager.placement(entry);
        let removal = self.detach(dispatch);
        let occupied = removal.remaining != 0;
        let Closed { settlement, reuse } = close(removal);
        let release = if reuse == Reuse::Retire || (!occupied && slot.is_retiring()) {
            // Close admission while still holding placement. Teardown
            // settles collateral owners after the guard is released.
            slot.retire();
            Release::Evict
        } else if occupied {
            Release::Shared
        } else {
            self.0.manager.return_idle(shared, slot)
        };
        (settlement, release)
    }
}

impl InstanceManager {
    /// Relinquish a provisional start without acquiring another grant or
    /// losing a join that arrived before the reservation was cancelled.
    pub(super) fn cancel_start(
        self: &Arc<Self>,
        entry: &Arc<Registration>,
        slot: &Arc<ResidentInstance>,
        source: Allocation,
    ) -> Release {
        let shared = self.placement(entry);
        if source == Allocation::Joined && self.occupancy.release_reservation(slot.id()) != 0 {
            return Release::Shared;
        }
        if slot.is_retiring() {
            return Release::Evict;
        }
        self.return_idle(shared, slot)
    }

    /// Finish placement before starting timers. An already discarded
    /// instance has no idle window left to watch.
    fn return_idle(
        self: &Arc<Self>,
        shared: PlacementGuard<'_>,
        slot: &Arc<ResidentInstance>,
    ) -> Release {
        let entry = shared.entry;
        let release = self.release_to_pool(shared, slot);
        if matches!(release, Release::Pooled) && slot.state() != LifecycleTier::Discarded {
            self.watch_idle(slot, entry);
        }
        release
    }
}
