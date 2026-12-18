//! Bounded placement. Pressure affects fresh residency only, and a
//! fallback join never changes the cause of a failed acquisition.
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use isoplane_contracts::{capacity::CapacityLease, identity::InstanceId};

use super::{
    idle::Allocation,
    reservations,
    resident::{LifecycleTier, ResidentInstance},
    InstanceManager, Join, Placement, ProvisionalStore,
};
use crate::execution_engine::{
    first_activation::RestorePermit,
    lifecycle::Registration,
    state::{self, InstanceLease, PlacementError, PlacementRequest},
};

impl PlacementError {
    pub(in crate::execution_engine) fn from_acquisition(error: anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<isoplane_contracts::capacity::CapacityError>() {
            (*error).into()
        } else if error.is::<reservations::MemoryCapacityUnavailable>() {
            Self::Pressure
        } else if reservations::instance_capacity_exhausted(&error) {
            Self::Busy
        } else if error.is::<state::AcquisitionOperation>() {
            Self::Activation(error)
        } else {
            Self::Acquisition(error)
        }
    }
}

/// A rejected start keeps its unstarted owner. Only an unpinned,
/// memory-ineligible reservation can return to ordinary scheduling.
pub(in crate::execution_engine) enum StartDecision {
    Enter {
        permit: CapacityLease,
        invocation: isoplane_contracts::identity::InvocationId,
    },
    Return,
}

impl InstanceManager {
    fn check(&self, request: &PlacementRequest) -> Result<(), PlacementError> {
        let entry = &request.entry;
        let revision = entry.revision();
        let target = &request.target;
        if self.tasks.stopped() {
            return Err(PlacementError::Stopped);
        }
        if request.cancel.is_cancelled() {
            return Err(PlacementError::Cancelled);
        }
        if request.deadline.expired() {
            return Err(PlacementError::Expired);
        }
        if entry.id() != target.registration()
            || entry.tenant() != target.tenant()
            || revision.app != target.app()
            || revision.version != target.version()
        {
            return Err(PlacementError::Stale);
        }
        Ok(())
    }

    /// A first-use permit is obtained before asking for a worker. The
    /// permit itself is the only authority to perform a private restore.
    pub(in crate::execution_engine) async fn begin(
        &self,
        request: &PlacementRequest,
    ) -> Result<Option<RestorePermit>, PlacementError> {
        self.check(request)?;
        if let Some(id) = request.target.instance() {
            if self
                .registration(id)
                .is_none_or(|entry| !Arc::ptr_eq(&entry, &request.entry))
            {
                return Err(PlacementError::Stale);
            }
        }
        request.entry.first_activation().begin().await
    }

    pub(in crate::execution_engine) fn restore_candidate(
        &self,
        request: &PlacementRequest,
        permit: RestorePermit,
    ) -> Result<ProvisionalStore, PlacementError> {
        self.check(request)?;
        let started = Instant::now();
        let restore = self.restore_private(&request.entry, request.expires());
        match restore {
            Ok(store) => {
                self.check(request)?;
                permit.complete(true)?;
                self.note_acquired(Allocation::Restored, started.elapsed());
                Ok(store)
            }
            Err(error) => {
                if matches!(error, PlacementError::Activation(_)) {
                    permit.complete(false)?;
                }
                Err(error)
            }
        }
    }

    /// Recheck under the instance execution guard after any join wait.
    /// Reserve before entry. The grant must survive every subsequent park.
    pub(in crate::execution_engine) fn authorize_start(
        &self,
        slot: &Arc<ResidentInstance>,
        source: Allocation,
        request: &PlacementRequest,
    ) -> Result<StartDecision, PlacementError> {
        self.check(request)?;
        if request.target.instance().is_some_and(|id| id != slot.id)
            || self
                .registration(slot.id)
                .is_none_or(|entry| !Arc::ptr_eq(&entry, &request.entry))
        {
            return Err(PlacementError::Stale);
        }
        // Only an entering request may consume an existing idle window.
        // Even a nonblocking provider may observe a concurrent cancellation.
        let lease = self.reserve_request(slot, request)?;
        self.check(request)?;
        if !self.admit_start(slot, source) {
            return if request.target.instance().is_some() {
                Err(PlacementError::Stale)
            } else {
                Ok(StartDecision::Return)
            };
        }
        Ok(StartDecision::Enter {
            permit: lease,
            invocation: request.invocation,
        })
    }

    /// A named resident can join or be reused. Never activate on a miss.
    fn acquire_exact(
        &self,
        entry: &Arc<Registration>,
        id: InstanceId,
    ) -> Result<InstanceLease, PlacementError> {
        if self
            .registration(id)
            .is_none_or(|current| !Arc::ptr_eq(entry, &current))
        {
            return Err(PlacementError::Stale);
        }
        let mut shared = entry.generation().shared.lock();
        if let Join::Joined(slot) = self.join_listed(&mut shared, true, Some(id)) {
            return Ok(InstanceLease::reserved(slot, Allocation::Joined, false));
        }
        if let Some(slot) = entry
            .generation()
            .pool
            .take_idle(id, |slot| slot.state() == LifecycleTier::Parked)
        {
            return Ok(InstanceLease::reserved(slot, Allocation::Reused, false));
        }
        Err(PlacementError::Busy)
    }

    pub(in crate::execution_engine) fn acquire(
        &self,
        request: &PlacementRequest,
    ) -> Result<InstanceLease, PlacementError> {
        self.check(request)?;
        let entry = &request.entry;
        let _acquisition = tracing::info_span!("acquire").entered();
        let started = Instant::now();
        if let Some(id) = request.target.instance() {
            return self.acquire_exact(entry, id);
        }
        let (idle, held) = match self.place(entry) {
            Placement::Joined(slot) => {
                return Ok(InstanceLease::reserved(slot, Allocation::Joined, false))
            }
            Placement::Acquire { idle, held } => (idle, held),
        };
        let acquired = self.acquire_resident(entry, idle, request.expires());
        let (slot, allocation) = match acquired {
            Ok(v) => v,
            Err(error) => {
                self.check(request)?;
                let cause = PlacementError::from_acquisition(error);
                if matches!(
                    cause,
                    PlacementError::Stopped | PlacementError::Expired | PlacementError::Cancelled
                ) {
                    return Err(cause);
                }
                // A failed attempt to create fresh residency leaves the
                // existing generation eligible for one queued join.
                if let Join::Joined(slot) = self.join_shared(entry, true) {
                    return Ok(InstanceLease::reserved(slot, Allocation::Joined, false));
                }
                if matches!(cause, PlacementError::Pressure) {
                    self.metrics.memory_refusals.fetch_add(1, Ordering::Relaxed);
                }
                return Err(cause);
            }
        };
        self.note_acquired(allocation, started.elapsed());
        if held && allocation == Allocation::Restored {
            #[cfg(any(test, feature = "test-util"))]
            {
                self.metrics
                    .activations_for_holds
                    .fetch_add(1, Ordering::Relaxed);
                entry.usage().record_activation_for_hold();
            }
        }
        Ok(InstanceLease::reserved(
            slot,
            allocation,
            held && allocation == Allocation::Restored,
        ))
    }

    /// The metrics for how a dispatch got its instance.
    pub(in crate::execution_engine) fn note_acquired(&self, src: Allocation, took: Duration) {
        match src {
            Allocation::Reused => {}
            Allocation::Restored => {
                self.metrics.activation_us.record(took.as_micros() as u64);
                #[cfg(any(test, feature = "test-util"))]
                self.metrics
                    .served_activated
                    .fetch_add(1, Ordering::Relaxed);
            }
            Allocation::Joined => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.served_shared.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
