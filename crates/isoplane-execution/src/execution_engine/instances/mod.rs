//! Placement, grace holds and exclusive reservations on live instances.
mod activation;
mod directory;
pub(super) use directory::ResidentLookup;
use directory::{Resident, Residents};
mod settlement;
mod starts;
pub(super) use settlement::Settling;
pub(super) use starts::ReservedStart;

/// Only placement can issue a reservation. The scheduler binds an accepted
/// invocation on success. An exclusive turn spans claim, entry and settlement
/// before releasing any deferred wake.
#[must_use]
pub(super) struct InstanceLease<Phase = starts::Reservation>(Phase);
mod idle;
mod idle_deadline;
pub(super) use idle_deadline::{IdleDeadline, IdleWindow};
mod placement;
pub(super) use placement::{StartDecision, Withdrawal};
mod reservations;
mod resident;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod fixtures {
    #[cfg(test)]
    pub(in crate::execution_engine) use super::idle::{Allocation, FixturePool};

    #[cfg(test)]
    impl super::InstanceManager {
        /// Exercise the real join attempt without exporting its resident.
        #[track_caller]
        pub(in crate::execution_engine) fn assert_join_full(
            &self,
            entry: &super::Registration,
            allow_queued: bool,
            message: &str,
        ) {
            assert!(
                matches!(
                    self.join_shared(entry, allow_queued),
                    super::Join::Unavailable { held: false }
                ),
                "{message}"
            );
        }
    }
    pub(in crate::execution_engine) use super::resident::{LifecycleTier, ResidentInstance};
}
pub(super) use resident::WakeHandle;
pub(super) type ExecutionLease<'a> = InstanceLease<resident::Exclusive<'a>>;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod test_capacity;

use std::{
    sync::{atomic::AtomicU64, Arc, Weak},
    time::Duration,
};

use isoplane_contracts::identity::InstanceId;
use parking_lot::Mutex;

use self::{
    idle::Allocation,
    resident::{LifecycleTier, ResidentInstance},
};
use super::{
    accounting::statistics::ExecutionMetrics,
    lifecycle::Registration,
    reclamation,
    state::{self, index::ShardedMap, scope::OperationRuntime, PlacementError},
    ExecutionConfig,
};

mod eviction;
use isoplane_sandbox::wasm_sandbox::Prefetched;
mod generation;
mod maintenance;
pub(super) use generation::{Closed, GenerationPool, Release, Reuse};
mod occupancy;

const ACTIVE_SHARDS: usize = 256;

/// Issue the read-only lookup before binding a runtime that can send wakes.
pub(super) struct PlacementSetup<'a> {
    cfg: &'a ExecutionConfig,
    residents: Arc<Residents>,
    capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
    metrics: Arc<ExecutionMetrics>,
}

pub(super) struct InstanceManager {
    residents: Arc<Residents>,
    active: ShardedMap<InstanceId, Occupants>,
    requests_per_instance: std::num::NonZeroU16,
    instances_per_application: u32,
    max_idle: usize,
    name: String,
    guest_resources: isoplane_sandbox::wasm_sandbox::GuestResourceLimits,
    runtime: Arc<OperationRuntime>,
    capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
    tasks: state::tasks::TaskScope,
    idle_limit: Duration,
    metrics: Arc<ExecutionMetrics>,
    pressure: reclamation::MemoryReclamation<Prefetched>,
    maintenance: Mutex<Option<std::thread::JoinHandle<()>>>,
    templates_warmed_ms: AtomicU64,
}

impl InstanceManager {
    pub(super) fn configure(
        cfg: &ExecutionConfig,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        metrics: Arc<ExecutionMetrics>,
    ) -> PlacementSetup<'_> {
        PlacementSetup {
            cfg,
            residents: Arc::default(),
            capacity,
            metrics,
        }
    }
}

impl PlacementSetup<'_> {
    pub(super) fn lookup(&self) -> ResidentLookup {
        self.residents.lookup()
    }

    pub(super) fn bind(
        self,
        runtime: Arc<OperationRuntime>,
        tasks: state::tasks::TaskScope,
        returns: state::ReserveReturns,
    ) -> Arc<InstanceManager> {
        let Self {
            cfg,
            residents,
            capacity,
            metrics,
        } = self;
        Arc::new(InstanceManager {
            residents,
            active: ShardedMap::new(ACTIVE_SHARDS),
            requests_per_instance: cfg.requests_per_instance,
            instances_per_application: cfg.instances_per_application,
            max_idle: cfg.max_idle_per_module,
            name: cfg.name.clone(),
            guest_resources: cfg.guest_resources,
            runtime,
            capacity,
            tasks,
            idle_limit: Duration::from_millis(cfg.background_idle_limit_ms),
            metrics,
            pressure: reclamation::MemoryReclamation::new(returns),
            maintenance: Mutex::default(),
            templates_warmed_ms: AtomicU64::new(0),
        })
    }
}

pub(super) use occupancy::{
    GraceTarget, InFlight, InterruptedTurn, Removal, StoppedWork, WithdrawnStart,
};
use occupancy::{JoinDecision, Occupants};

/// Whether a dispatch found an instance already running others to join.
enum Join {
    Joined(Arc<ResidentInstance>),
    /// None had room. `held` is whether one would have, but for a dispatch
    /// in its grace.
    Unavailable {
        held: bool,
    },
}

/// Where a Handler dispatch begins.
enum Placement {
    Joined(Arc<ResidentInstance>),
    /// None had room. `idle` is an instance taken from the pool for
    /// acquisition to try first; `held` is as for [`Join::Unavailable`].
    Acquire {
        idle: Option<Arc<ResidentInstance>>,
        held: bool,
    },
}

impl InstanceManager {
    /// An instance of `entry` that already has dispatches in progress and room
    /// for another, with a place reserved for it, so the instance is not
    /// released before the dispatch begins. Instances are tried oldest first.
    fn join_shared(&self, entry: &Registration, allow_queued: bool) -> Join {
        self.join_listed(&mut entry.generation().shared.lock(), allow_queued, None)
    }

    /// An instance to join, as [`InstanceManager::join_shared`] finds one, or else an
    /// idle instance taken from the pool in the same step.
    fn place(&self, entry: &Registration) -> Placement {
        let mut shared = entry.generation().shared.lock();
        match self.join_listed(&mut shared, false, None) {
            Join::Joined(slot) => Placement::Joined(slot),
            Join::Unavailable { held } => Placement::Acquire {
                idle: entry.generation().pool.pop_idle(),
                held,
            },
        }
    }

    fn join_listed(
        &self,
        shared: &mut Vec<Weak<ResidentInstance>>,
        allow_queued: bool,
        exact: Option<InstanceId>,
    ) -> Join {
        let mut joined = None;
        let mut held = false;
        shared.retain(|candidate| {
            let Some(slot) = candidate.upgrade() else {
                return false;
            };
            if joined.is_some() || exact.is_some_and(|id| id != slot.id()) {
                return true;
            }
            if slot.state() == LifecycleTier::Discarded || slot.is_retiring() {
                return false;
            }
            match self.reserve_join(&slot, allow_queued) {
                None => false,
                Some(JoinDecision::Reserved) => {
                    joined = Some(slot);
                    true
                }
                Some(JoinDecision::Held) => {
                    held = true;
                    true
                }
                Some(JoinDecision::Unavailable) => true,
            }
        });
        match joined {
            Some(slot) => Join::Joined(slot),
            None => Join::Unavailable { held },
        }
    }

    /// Offers an instance that has begun a dispatch to later dispatches.
    fn share(&self, entry: &Registration, slot: &Arc<ResidentInstance>) {
        Self::list_shared(&mut entry.generation().shared.lock(), slot);
    }

    fn list_shared(shared: &mut Vec<Weak<ResidentInstance>>, slot: &Arc<ResidentInstance>) {
        if !shared
            .iter()
            .any(|candidate| std::ptr::eq(candidate.as_ptr(), Arc::as_ptr(slot)))
        {
            shared.push(Arc::downgrade(slot));
        }
    }

    fn discard(&self, slot: &Arc<ResidentInstance>) {
        self.residents.forget(slot);
        slot.discard();
    }

    #[cfg(test)]
    pub(super) fn reuse_or_restore(
        &self,
        entry: &Arc<Registration>,
        idle: Option<Arc<ResidentInstance>>,
    ) -> Result<(Arc<ResidentInstance>, Allocation), PlacementError> {
        self.acquire_resident(entry, idle, None)
    }

    /// A provisional grant is private until restore succeeds. A host fault
    /// or retained context cannot strand the charge after failed activation.
    fn acquire_resident(
        &self,
        entry: &Arc<Registration>,
        idle: Option<Arc<ResidentInstance>>,
        expires: Option<tokio::time::Instant>,
    ) -> Result<(Arc<ResidentInstance>, Allocation), PlacementError> {
        let (slot, src) = match entry
            .generation()
            .pool
            .reusable(idle, |slot| self.residents.forget(slot))
        {
            Some(slot) => (slot, Allocation::Reused),
            None => (self.activate(entry, expires, true)?, Allocation::Restored),
        };
        self.residents.track(entry, &slot, &self.metrics);
        Ok((slot, src))
    }

    fn discard_idle_sibling(&self, entry: &Arc<Registration>) -> bool {
        let mut siblings = self.residents.siblings(entry);
        siblings.sort_by_key(|r| (r.slot.last_used_ms(), r.slot.id()));
        for Resident {
            registration: sibling,
            slot,
        } in siblings
        {
            let Some(_execution) = slot.try_lock_execution() else {
                continue;
            };
            if self.occupied(slot.id()) {
                continue;
            }
            if let Some(idle) = sibling.generation().pool.take_idle(slot.id(), |slot| {
                matches!(slot.state(), LifecycleTier::Parked)
            }) {
                self.discard(&idle);
                return true;
            }
        }
        false
    }
}

impl InstanceManager {
    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn resident(&self, id: InstanceId) -> Option<Arc<ResidentInstance>> {
        self.residents.locate(id)
    }

    /// Withdraw this generation from placement. Active work keeps its
    /// reservations and drains. A subsequent registration of the same
    /// revision has a different idle set and cannot inherit its work.
    pub(super) fn retire(&self, entry: &Arc<Registration>) {
        drop(entry.generation().mapping.take());
        entry.generation().pool.retire();
        for slot in self.residents.in_generation(entry) {
            slot.retire();
            if slot.state() == LifecycleTier::Discarded {
                self.residents.forget(&slot);
            }
        }
    }
}

impl InstanceManager {
    /// Reservations can outlive the turn that made them eligible. A new
    /// template at its memory limit is permitted exactly one initial start.
    fn admit_start(&self, slot: &ResidentInstance, source: Allocation) -> bool {
        if source != Allocation::Restored && (!slot.below_memory_limit() || slot.is_retiring()) {
            slot.retire();
            return false;
        }
        if source == Allocation::Joined && !self.can_start_join(slot.id()) {
            return false;
        }
        if !slot.idle.admit(slot.background().now()) {
            slot.retire();
            return false;
        }
        true
    }
}

impl InstanceManager {
    /// Workers have joined. Discard idle, claimed and privately restored
    /// stores too, even if diagnostics or an operation retains a reference.
    pub(super) fn stop(&self) {
        self.residents.discard_all();
    }
}

/// The only reference to an unpublished store. Dropping it releases
/// residency through InstanceStore, including for an abandoned probe.
pub(super) struct ProvisionalStore(Arc<ResidentInstance>);

impl InstanceManager {
    fn restore_private(
        &self,
        entry: &Arc<Registration>,
        expires: Option<tokio::time::Instant>,
    ) -> Result<ProvisionalStore, PlacementError> {
        self.activate(entry, expires, false).map(ProvisionalStore)
    }
}
