//! Placement, grace holds and exclusive reservations on live instances.
mod bindings;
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
pub(super) use placement::{Acquisition, PlacementTurn, PlacementWait, StartDecision, Withdrawal};
mod reservations;
mod resident;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod fixtures {
    pub use super::bindings::ResidentBindings as InstanceExecution;
    #[cfg(test)]
    pub(in crate::execution_engine) use super::idle::{Allocation, FixturePool};

    #[cfg(test)]
    impl super::InstanceManager {
        /// Exercise the real join attempt without exporting its resident.
        #[track_caller]
        pub(in crate::execution_engine) fn assert_join_full(
            &self,
            entry: &std::sync::Arc<super::Registration>,
            allow_queued: bool,
            message: &str,
        ) {
            assert!(
                matches!(
                    self.placement(entry).join(if allow_queued {
                        super::generation::JoinPolicy::Queued
                    } else {
                        super::generation::JoinPolicy::Ready
                    }),
                    super::generation::Join::Unavailable { held: false }
                ),
                "{message}"
            );
        }
    }
    pub(in crate::execution_engine) use super::resident::{LifecycleTier, ResidentInstance};
}
pub(super) use resident::{WakeHandle, WakeReservation};
pub(super) type ExecutionLease<'a> = InstanceLease<resident::Exclusive<'a>>;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod test_capacity;

use std::{
    sync::{atomic::AtomicU64, Arc},
    time::Duration,
};

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::InstanceId;
use parking_lot::Mutex;

use self::{
    idle::Allocation,
    resident::{LifecycleTier, ResidentInstance},
};
use super::{
    accounting::statistics::ExecutionMetrics,
    lifecycle::Registration,
    operations::ServingOperations,
    reclamation,
    state::{self, PlacementError},
};

mod eviction;
use isoplane_sandbox::wasm_sandbox::Prefetched;
mod generation;
mod maintenance;
pub(super) use generation::{Closed, GenerationPool, Release, Reuse};
mod occupancy;

/// Placement is independent of queue sizing, admission and reactor policy.
pub(super) struct PlacementPolicy {
    pub(super) name: String,
    pub(super) instances_per_application: u32,
    pub(super) requests_per_instance: std::num::NonZeroU16,
    pub(super) max_idle_per_generation: usize,
    pub(super) guest_resources: isoplane_sandbox::wasm_sandbox::GuestResourceLimits,
    pub(super) idle_limit: Duration,
}

/// Issue the read-only lookup before binding a runtime that can send wakes.
pub(super) struct PlacementSetup {
    policy: PlacementPolicy,
    residents: Arc<Residents>,
    capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
    metrics: Arc<ExecutionMetrics>,
}

pub(super) struct InstanceManager {
    residents: Arc<Residents>,
    occupancy: Arc<Occupancy>,
    policy: PlacementPolicy,
    runtime: Arc<ServingOperations>,
    capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
    tasks: state::tasks::TaskScope,
    metrics: Arc<ExecutionMetrics>,
    pressure: reclamation::MemoryReclamation<Prefetched>,
    maintenance: Mutex<Option<std::thread::JoinHandle<()>>>,
    templates_warmed_ms: AtomicU64,
}

impl InstanceManager {
    pub(super) fn configure(
        policy: PlacementPolicy,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        metrics: Arc<ExecutionMetrics>,
    ) -> PlacementSetup {
        PlacementSetup {
            policy,
            residents: Arc::default(),
            capacity,
            metrics,
        }
    }
}

impl PlacementSetup {
    pub(super) fn lookup(&self) -> ResidentLookup {
        self.residents.lookup()
    }

    pub(super) fn bind(
        self,
        runtime: Arc<ServingOperations>,
        tasks: state::tasks::TaskScope,
        returns: state::ReserveReturns,
    ) -> Arc<InstanceManager> {
        let Self {
            policy,
            residents,
            capacity,
            metrics,
        } = self;
        Arc::new(InstanceManager {
            residents,
            occupancy: Arc::new(Occupancy::new(policy.requests_per_instance)),
            policy,
            runtime,
            capacity,
            tasks,
            metrics,
            pressure: reclamation::MemoryReclamation::new(returns),
            maintenance: Mutex::default(),
            templates_warmed_ms: AtomicU64::new(0),
        })
    }
}

use occupancy::Occupancy;
pub(super) use occupancy::{
    GraceTarget, InFlight, InterruptedTurn, Removal, StoppedWork, WithdrawnStart,
};

impl InstanceManager {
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
            let placement = self.placement(&sibling);
            if self.occupied(slot.id()) {
                continue;
            }
            if let Some(idle) = placement.take_parked(slot.id()) {
                drop(placement);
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
        drop(self.suspend_reuse(entry));
    }

    /// Only the attempt that suspended the pool can authorize future returns.
    pub(super) fn suspend_reuse(&self, entry: &Arc<Registration>) -> idle::ReuseSuspension {
        let suspension = entry.generation().suspend_reuse();
        // A background turn may have removed an idle store just before
        // the pool closed. Wait for its owner to join the generation.
        let _placement = self.placement(entry);
        for slot in self.residents.in_generation(entry) {
            slot.retire();
            // An idle reclamation claim or pending reuse can delay actual
            // disposal. Do not let its reactor restart after drain.
            if slot.idle.has_window() && !self.occupied(slot.id()) {
                slot.background().retire();
            }
            if slot.state() == LifecycleTier::Discarded {
                self.residents.forget(&slot);
            }
        }
        suspension
    }
}

impl InstanceManager {
    /// Reservations can outlive the turn that made them eligible. A new
    /// template at its memory limit is permitted exactly one initial start.
    fn admit_start(&self, slot: &ResidentInstance, source: Allocation) -> bool {
        if source != Allocation::Restored && !slot.accepts_another_request() {
            slot.retire();
            return false;
        }
        if source == Allocation::Joined && !self.occupancy.can_start_join(slot.id()) {
            return false;
        }
        if !slot.idle.admit() {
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
struct ProvisionalStore(Arc<ResidentInstance>);

impl InstanceManager {
    fn restore_private(
        &self,
        entry: &Arc<Registration>,
        expires: Option<tokio::time::Instant>,
    ) -> Result<ProvisionalStore, PlacementError> {
        self.activate(entry, expires, false).map(ProvisionalStore)
    }
}
