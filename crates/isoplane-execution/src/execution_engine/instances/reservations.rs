//! Serving acquisition cannot wait on capacity. Keep partial leases local
//! through activation so every unsuccessful path rolls back in reverse order.
use std::sync::Arc;

use futures::FutureExt;
use isoplane_contracts::{
    capacity::{CapacityError, CapacityLease, CapacityRequest, ReservationPolicy},
    identity::InstanceId,
};

use super::{resident::ResidentInstance, InstanceManager};
use crate::execution_engine::{
    lifecycle::Registration,
    reclamation::{ReclaimProgress, Shortage},
    state::{PlacementError, PlacementRequest},
};

/// Declaration order returns memory before removing the resident charge.
pub(super) struct Residency {
    _memory: CapacityLease,
    _instance: CapacityLease,
}

impl InstanceManager {
    pub(super) fn reserve_now(
        &self,
        request: CapacityRequest,
        expires: Option<tokio::time::Instant>,
    ) -> Result<CapacityLease, CapacityError> {
        self.capacity
            .reserve(request, ReservationPolicy::TryNow(expires))
            .now_or_never()
            .unwrap_or(Err(CapacityError::Unavailable))
    }

    pub(super) fn reserve_residency(
        &self,
        entry: &Arc<Registration>,
        instance: InstanceId,
        expires: Option<tokio::time::Instant>,
    ) -> Result<Residency, PlacementError> {
        let revision = entry.revision();
        let reserve = || {
            self.reserve_now(
                CapacityRequest::Instance {
                    revision: revision.clone(),
                    instance,
                },
                expires,
            )
            // The authority decides closure and expiry before applying
            // pressure. Its advisory gauge only explains a refusal.
            .map_err(|cause| match cause {
                CapacityError::Exhausted if self.capacity.starts_paused() => {
                    PlacementError::Pressure
                }
                other => other.into(),
            })
        };
        let resident = match reserve() {
            Err(PlacementError::Busy) if self.recover_room(entry) => reserve(),
            first => first,
        }?;
        let bytes = entry.generation().residency_bytes();
        let memory = match self.reserve_now(
            CapacityRequest::Memory {
                revision: revision.clone(),
                instance: Some(instance),
                bytes,
            },
            expires,
        ) {
            Err(CapacityError::Exhausted) => return Err(PlacementError::Pressure),
            grant => grant?,
        };
        Ok(Residency {
            _memory: memory,
            _instance: resident,
        })
    }

    fn recover_room(&self, entry: &Registration) -> bool {
        let limit = self.policy.instances_per_application;
        if limit == 0 {
            return false;
        }
        let shortage = Shortage::Application {
            name: &entry.revision().app,
            current: entry.id(),
        };
        if self.reclaim_one(shortage) == ReclaimProgress::Released {
            return true;
        }
        let count = self.residents.count_application(entry);
        count < limit as usize && self.reclaim_one(Shortage::Residency) == ReclaimProgress::Released
    }

    pub(super) fn reserve_request(
        &self,
        slot: &ResidentInstance,
        placement: &PlacementRequest,
    ) -> Result<CapacityLease, PlacementError> {
        let request = CapacityRequest::RequestSlot {
            revision: placement.revision().clone(),
            instance: slot.id(),
            invocation: placement.invocation(),
        };
        self.reserve_now(request, placement.expires())
            .map_err(PlacementError::from)
    }
}

impl From<CapacityError> for PlacementError {
    fn from(error: CapacityError) -> Self {
        match error {
            CapacityError::Stopped => Self::Stopped,
            CapacityError::Expired => Self::Expired,
            CapacityError::Exhausted => Self::Busy,
            CapacityError::Unavailable => Self::CapacityUnavailable,
        }
    }
}

#[cfg(test)]
mod tests;
