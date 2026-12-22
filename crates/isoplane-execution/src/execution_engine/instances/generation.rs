//! Per-generation placement and reuse. Withdrawing a publication closes
//! issuance. Accepted pins still own the image and can finish their work.
use crate::execution_engine::accounting::statistics::Count;
use std::{
    sync::{Arc, Weak},
    time::Instant,
};

use isoplane_contracts::{
    capacity::{CapacityRequest, WorkClass},
    identity::{InstanceId, Revision},
    lifecycle::{DrainReport, LifecycleError},
};
use isoplane_providers::artifact_manager::ExecutableRead;
use isoplane_sandbox::wasm_sandbox::{Prefetched, ServingTemplate, SlicePermit};
use parking_lot::Mutex;

use super::{
    idle::{Allocation, IdleInstances, IdleReturn},
    occupancy::InFlight,
    resident::{LifecycleTier, ResidentInstance, TransitionError},
    InstanceManager,
};
use crate::execution_engine::{
    completion::{InvocationOwner, TurnRecovery},
    lifecycle::{Registration, WorkLease},
    reclamation,
    state::{
        artifacts::{read_executable, require_ready, ServingImage},
        PlacementError,
    },
};

#[cfg(feature = "local-debug")]
use isoplane_sandbox::wasm_sandbox::{DebugCapability, DebugModule};

mod activation;
mod availability;
use availability::PlacementGuard;
pub(super) use availability::{Join, JoinPolicy, Placement};

pub(in crate::execution_engine) struct GenerationPool {
    // This pin and its grant never leave the instance manager.
    executable: Arc<ServingImage>,
    pool: IdleInstances,
    mapping: reclamation::MappingSlot<Prefetched>,
    shared: Mutex<Vec<Weak<ResidentInstance>>>,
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
        }
    }

    pub(super) fn residency_bytes(&self) -> u64 {
        isoplane_contracts::config::memory_ceiling_bytes(self.executable.policy.memory_max_bytes())
    }

    pub(super) fn template_for_warming(&self) -> Arc<ServingTemplate> {
        self.executable.image.clone()
    }

    pub(super) fn suspend_reuse(&self) -> super::idle::ReuseSuspension {
        drop(self.mapping.take());
        let (_, suspension) = self.pool.retire();
        suspension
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

    pub(in crate::execution_engine) fn single_use(&self) -> bool {
        #[cfg(feature = "local-debug")]
        {
            self.executable.image.requires_debug_session()
        }
        #[cfg(not(feature = "local-debug"))]
        {
            false
        }
    }

    pub(in crate::execution_engine) fn limits(&self) -> isoplane_contracts::config::Limits {
        self.executable.policy.effective_limits()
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
        self.arm_idle(slot);
        match entry.generation().pool.offer(slot.clone()) {
            Ok(IdleReturn::Kept) => return Release::Pooled,
            Ok(IdleReturn::Discarded) => {}
            Err(refused) => self.note_refused_transition(entry.tenant(), refused),
        }
        self.residents.forget(slot);
        Release::Discarded
    }

    fn validate_probe(
        &self,
        entry: &Registration,
        deadline: Instant,
    ) -> Result<(), LifecycleError> {
        if self.tasks.stopped() {
            return Err(LifecycleError::Stopped);
        }
        if entry.is_closed() {
            return Err(LifecycleError::Stale);
        }
        if Instant::now() >= deadline {
            return Err(LifecycleError::Unavailable);
        }
        Ok(())
    }

    /// Check one private restore. The result is never used for a request or
    /// for selecting a deployment. A failed probe cannot poison first use.
    pub(in crate::execution_engine) async fn check_ready(
        self: &Arc<Self>,
        entry: &Arc<Registration>,
        deadline: Instant,
    ) -> Result<(), LifecycleError> {
        self.validate_probe(entry, deadline)?;
        let pin = WorkLease::new(entry.clone());
        self.validate_probe(entry, deadline)?;
        let expires = Some(deadline.into());
        let request = CapacityRequest::WorkerTurn {
            revision: entry.revision().clone(),
            work: WorkClass::Readiness(entry.id()),
        };
        let failure = |cause| match cause {
            PlacementError::Activation(_) => LifecycleError::Verification,
            PlacementError::Stopped => LifecycleError::Stopped,
            _ => LifecycleError::Unavailable,
        };
        let worker = self.reserve_now(request, expires).map_err(failure)?;

        // A dropped wait cancels a queued probe. Once mapping starts the
        // worker must retain both leases until the private store is gone.
        let manager = self.clone();
        let generation = entry.clone();
        let probe = self.tasks.blocking(move || {
            let _pin = pin;
            let _worker = worker;
            manager.validate_probe(&generation, deadline)?;
            manager
                .restore_private(&generation, expires)
                .map(drop)
                .map_err(failure)
        });
        let wait = {
            let _reactor = self.tasks.enter();
            tokio::time::timeout_at(
                deadline.into(),
                tokio_util::task::AbortOnDropHandle::new(probe),
            )
        };
        let result = wait.await;
        self.validate_probe(entry, deadline)?;
        match result {
            Ok(Ok(status)) => status,
            Ok(Err(_)) | Err(_) => Err(LifecycleError::Unavailable),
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

    /// Recheck the current grant under placement after the store is
    /// claimed. Retained polls can spend credit while a worker waits.
    /// A declined turn consumes neither demand nor an idle reservation.
    pub(in crate::execution_engine) fn start_background<'s>(
        &self,
        execution: &super::ExecutionLease<'_>,
        permit: SlicePermit<'s>,
        wall_cap: u32,
        recovery: &mut Option<TurnRecovery>,
    ) -> Option<(SlicePermit<'s>, Arc<InvocationOwner>)> {
        let slot = execution.resident();
        if !permit.permits(slot.id()) {
            return None;
        }
        let entry = self.residents.registration(slot.id())?;
        let mut placement = self.placement(&entry);
        let budget = slot.background().grant(wall_cap)?;
        let idle = !self.occupied(slot.id());
        if idle && !placement.take_idle(slot.id(), &permit) {
            return None;
        }
        if slot.idle_expired() {
            drop(permit);
            drop(placement);
            if idle {
                self.evict(execution, super::eviction::Eviction::IdleDeadline);
            }
            return None;
        }
        let owner = match InvocationOwner::background(entry.clone(), budget) {
            Ok(owner) => owner,
            Err(error) => {
                tracing::error!(instance = %slot.id(), %error, "background accounting refused a turn");
                drop(permit);
                if idle {
                    self.release_to_pool(placement, slot);
                }
                return None;
            }
        };
        self.occupancy
            .insert_active(slot.id(), InFlight::background(owner.clone()), false);
        placement.offer(slot);
        drop(placement);

        owner.acquired(slot.id(), "background");
        // An unwinding guest binding must leave an identifiable owner.
        *recovery = Some(TurnRecovery::active(&owner));
        owner.add_thread_wait(slot.background().begin_turn());
        slot.scopes().start_background();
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

impl InstanceManager {
    /// Relinquish a provisional start without acquiring another grant or
    /// losing a join that arrived before the reservation was cancelled.
    pub(super) fn cancel_start(
        self: &Arc<Self>,
        entry: &Arc<Registration>,
        slot: &Arc<ResidentInstance>,
        source: Allocation,
    ) {
        let shared = self.placement(entry);
        let occupied =
            source == Allocation::Joined && self.occupancy.release_reservation(slot.id());
        let release = self.finish_placement(shared, slot, occupied, Reuse::Eligible);
        if matches!(release, Release::Evict) {
            self.finish_eviction(slot);
        }
    }

    /// Both cancelled reservations and departing dispatches leave under the
    /// placement guard. Forced retirement asks completion to settle collateral work.
    /// Ordinary retirement waits for the other occupants to drain.
    pub(super) fn finish_placement(
        self: &Arc<Self>,
        shared: PlacementGuard<'_>,
        slot: &Arc<ResidentInstance>,
        occupied: bool,
        reuse: Reuse,
    ) -> Release {
        if reuse == Reuse::Retire {
            slot.retire();
            return Release::Evict;
        }
        if occupied {
            return Release::Shared;
        }
        if slot.is_retiring() {
            return Release::Evict;
        }
        // Release placement before arming timers. A discarded store has
        // no idle window left to watch.
        let entry = shared.entry;
        let release = self.release_to_pool(shared, slot);
        if matches!(release, Release::Pooled) && slot.state() != LifecycleTier::Discarded {
            self.watch_idle(slot, entry);
        }
        release
    }
}
