//! Placement, grace holds and exclusive reservations on live instances.
mod activation;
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
pub(super) use idle_deadline::IdleDeadline;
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
    collections::HashMap,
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
    EngineSource, ExecutionConfig,
};

mod eviction;
use isoplane_sandbox::wasm_sandbox::Prefetched;
mod generation;
mod maintenance;
pub(super) use generation::{Closed, GenerationPool, Release, Reuse};
mod occupancy;

const ACTIVE_SHARDS: usize = 256;

struct Resident {
    slot: Arc<ResidentInstance>,
    registration: Arc<Registration>,
}

/// One directory owns all live residents. A notification carries only
/// the right to look up its exact instance and never keeps one alive.
#[derive(Default)]
struct Residents {
    entries: Mutex<HashMap<InstanceId, Resident>>,
}

impl Residents {
    fn locate(&self, id: InstanceId) -> Option<Arc<ResidentInstance>> {
        self.entries
            .lock()
            .get(&id)
            .map(|resident| resident.slot.clone())
    }
}

/// A late wake cannot keep a live store in the resident set, or
/// reintroduce one after removal. Only placement owns the strong index.
pub(super) struct ResidentLookup(Weak<Residents>);

impl ResidentLookup {
    /// A stopped resident, finished dispatch or expired idle period cannot
    /// receive a visit. The operation account checks its own ticket separately.
    pub(super) fn locate(&self, work: &state::ReadyWork) -> Option<WakeHandle> {
        let slot = self.0.upgrade()?.locate(work.instance())?;
        if !slot.state().is_resident() {
            return None;
        }
        match work {
            state::ReadyWork::Dispatch { dispatch, .. } => {
                slot.scopes().dispatch(*dispatch)?;
            }
            state::ReadyWork::Background(_) if slot.idle_expired() => return None,
            _ => {}
        }
        Some(slot.wake_handle())
    }

    #[cfg(test)]
    pub(super) fn containing(
        slot: Arc<ResidentInstance>,
        registration: Arc<Registration>,
    ) -> (Self, impl Send) {
        let directory = Arc::new(Residents::default());
        directory
            .entries
            .lock()
            .insert(slot.id(), Resident { slot, registration });
        (Self(Arc::downgrade(&directory)), directory)
    }
}

/// Issue the read-only lookup before binding a runtime that can send wakes.
pub(super) struct PlacementSetup<'a> {
    cfg: &'a ExecutionConfig,
    residents: Arc<Residents>,
    capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
    source: EngineSource,
    metrics: Arc<ExecutionMetrics>,
}

pub(super) struct InstanceManager {
    source: EngineSource,
    residents: Arc<Residents>,
    active: ShardedMap<InstanceId, Occupants>,
    starts: ShardedMap<InstanceId, starts::StartQueue>,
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
        source: EngineSource,
        metrics: Arc<ExecutionMetrics>,
    ) -> PlacementSetup<'_> {
        PlacementSetup {
            cfg,
            residents: Arc::default(),
            capacity,
            source,
            metrics,
        }
    }
}

impl PlacementSetup<'_> {
    pub(super) fn lookup(&self) -> ResidentLookup {
        ResidentLookup(Arc::downgrade(&self.residents))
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
            source,
            metrics,
        } = self;
        Arc::new(InstanceManager {
            residents,
            active: ShardedMap::new(ACTIVE_SHARDS),
            starts: ShardedMap::new(ACTIVE_SHARDS),
            requests_per_instance: cfg.requests_per_instance,
            instances_per_application: cfg.instances_per_application,
            max_idle: cfg.max_idle_per_module,
            name: cfg.name.clone(),
            guest_resources: cfg.guest_resources,
            runtime,
            capacity,
            source,
            tasks,
            idle_limit: Duration::from_millis(cfg.background_idle_limit_ms),
            metrics,
            pressure: reclamation::MemoryReclamation::new(returns),
            maintenance: Mutex::default(),
            templates_warmed_ms: AtomicU64::new(0),
        })
    }
}

pub(super) use occupancy::{GraceTarget, InFlight, InterruptedTurn, Removal, StoppedWork};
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
        self.forget(slot);
        slot.discard();
    }

    fn forget(&self, slot: &Arc<ResidentInstance>) {
        self.residents.entries.lock().remove(&slot.id());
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
            .reusable(idle, |slot| self.forget(slot))
        {
            Some(slot) => (slot, Allocation::Reused),
            None => (self.activate(entry, expires, true)?, Allocation::Restored),
        };
        self.track(entry, &slot);
        Ok((slot, src))
    }

    fn track(&self, entry: &Arc<Registration>, slot: &Arc<ResidentInstance>) {
        let mut residents = self.residents.entries.lock();
        residents.entry(slot.id()).or_insert_with(|| {
            slot.observe(&self.metrics);
            Resident {
                slot: slot.clone(),
                registration: entry.clone(),
            }
        });
    }

    fn discard_idle_sibling(&self, entry: &Arc<Registration>) -> bool {
        // Choose across all resident versions of this application, including
        // a generation no longer in the publication index. Never choose
        // another application's instance to satisfy this per-app limit.
        let mut siblings: Vec<_> = self
            .residents
            .entries
            .lock()
            .values()
            .filter(|resident| {
                !Arc::ptr_eq(&resident.registration, entry)
                    && resident.registration.revision().app == entry.revision().app
            })
            .map(|resident| (resident.registration.clone(), resident.slot.clone()))
            .collect();
        siblings.sort_by_key(|(_, slot)| (slot.last_used_ms(), slot.id()));
        for (sibling, slot) in siblings {
            let Some(_execution) = slot.try_lock_execution() else {
                continue;
            };
            if self.occupied(slot.id()) {
                continue;
            }
            if let Some(idle) = sibling.generation().pool.take_idle(slot.id(), |slot| {
                matches!(slot.state(), LifecycleTier::Parked)
            }) {
                self.forget(&slot);
                idle.discard();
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

    fn registration(&self, id: InstanceId) -> Option<Arc<Registration>> {
        self.residents
            .entries
            .lock()
            .get(&id)
            .map(|r| r.registration.clone())
    }
    /// Withdraw this generation from placement. Active work keeps its
    /// reservations and drains. A subsequent registration of the same
    /// revision has a different idle set and cannot inherit its work.
    pub(super) fn retire(&self, entry: &Arc<Registration>) {
        drop(entry.generation().mapping.take());
        entry.generation().pool.retire();
        let residents: Vec<_> = self
            .residents
            .entries
            .lock()
            .values()
            .filter(|r| Arc::ptr_eq(&r.registration, entry))
            .map(|r| r.slot.clone())
            .collect();
        for slot in residents {
            slot.retire();
            if slot.state() == LifecycleTier::Discarded {
                self.forget(&slot);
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
        let residents = std::mem::take(&mut *self.residents.entries.lock());
        for resident in residents.into_values() {
            resident.slot.discard();
        }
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
