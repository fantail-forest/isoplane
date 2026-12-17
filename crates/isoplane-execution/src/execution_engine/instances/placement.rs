//! Bounded placement. Pressure affects fresh residency only, and a
//! fallback join never changes the cause of a failed acquisition.
use super::*;
use isoplane_contracts::dispatch::Refusal;

impl PlacementError {
    pub(in crate::execution_engine) fn before_entry(
        engine: &ExecutionEngine,
        owner: &InvocationCompletion,
    ) -> Option<Self> {
        if engine.shutdown.load(Ordering::Acquire) {
            return Some(Self::Stopped);
        }
        match owner.pre_entry_refusal() {
            Some(Refusal::Expired) => Some(Self::Expired),
            Some(Refusal::Cancelled) => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub(in crate::execution_engine) fn from_acquisition(error: anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<isoplane_contracts::capacity::CapacityError>() {
            (*error).into()
        } else if error.is::<reservations::MemoryCapacityUnavailable>() {
            Self::Pressure
        } else if reservations::instance_capacity_exhausted(&error) {
            Self::Busy
        } else if error.is::<idle::AcquisitionOperation>() {
            Self::Activation(error)
        } else {
            Self::Acquisition(error)
        }
    }
}

impl InstanceManager {
    pub(in crate::execution_engine) fn acquire(
        &self,
        engine: &ExecutionEngine,
        owner: &InvocationCompletion,
    ) -> Result<InstanceLease, PlacementError> {
        if let Some(cause) = PlacementError::before_entry(engine, owner) {
            return Err(cause);
        }
        let entry = &owner.entry;
        let _acquisition = tracing::info_span!("acquire").entered();
        let started = Instant::now();
        let (idle, held) = match self.place(entry) {
            Placement::Joined(slot) => {
                return Ok(InstanceLease {
                    slot,
                    allocation: Allocation::Joined,
                })
            }
            Placement::Acquire { idle, held } => (idle, held),
        };
        let acquired = self.acquire_resident(engine, entry, idle, owner.expiry());
        let (slot, allocation) = match acquired {
            Ok(v) => v,
            Err(error) => {
                if let Some(cause) = PlacementError::before_entry(engine, owner) {
                    return Err(cause);
                }
                if error.is::<isoplane_contracts::capacity::CapacityError>() {
                    return Err(PlacementError::from_acquisition(error));
                }
                if let Join::Joined(slot) = self.join_shared(entry, true) {
                    return Ok(InstanceLease {
                        slot,
                        allocation: Allocation::Joined,
                    });
                }
                let cause = PlacementError::from_acquisition(error);
                if matches!(cause, PlacementError::Pressure) {
                    engine
                        .metrics
                        .memory_refusals
                        .fetch_add(1, Ordering::Relaxed);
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
                entry.meters.record_activation_for_hold();
            }
            owner.activated_for_hold();
        }
        Ok(InstanceLease { slot, allocation })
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
