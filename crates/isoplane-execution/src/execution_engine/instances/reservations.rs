//! Serving acquisition cannot wait on capacity. Keep partial leases local
//! through activation so every unsuccessful path rolls back in reverse order.
use std::sync::Arc;

use futures::FutureExt;
use isoplane_contracts::{
    capacity::{
        CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
    },
    identity::InstanceId,
};

use super::{resident::ResidentInstance, InstanceManager};
use crate::execution_engine::{
    lifecycle::Registration,
    state::{scope::InstanceExecution, PlacementError, PlacementRequest},
};

/// Declaration order returns memory before removing the resident charge.
pub(super) struct Residency {
    _memory: CapacityLease,
    _instance: CapacityLease,
}

#[derive(Debug, thiserror::Error)]
#[error("instance capacity exhausted")]
pub(crate) struct InstanceLimitReached;

#[derive(Debug, thiserror::Error)]
#[error("memory capacity unavailable")]
pub(crate) struct MemoryCapacityUnavailable;

pub(crate) fn instance_capacity_exhausted(error: &anyhow::Error) -> bool {
    error.is::<InstanceLimitReached>()
        || matches!(
            error.downcast_ref::<isoplane_sandbox::wasm_sandbox::ActivationError>(),
            Some(isoplane_sandbox::wasm_sandbox::ActivationError::Capacity)
        )
}

fn reserve_now(
    provider: &dyn ExecutionCapacity,
    request: CapacityRequest,
    expires: Option<tokio::time::Instant>,
) -> Result<CapacityLease, CapacityError> {
    provider
        .reserve(request, ReservationPolicy::TryNow(expires))
        .now_or_never()
        .unwrap_or(Err(CapacityError::Unavailable))
}

impl InstanceManager {
    pub(super) fn reserve_activation(
        &self,
        entry: &Arc<Registration>,
        instance: InstanceId,
        expires: Option<tokio::time::Instant>,
    ) -> anyhow::Result<(Arc<InstanceExecution>, Residency)> {
        let reservation = self.reserve_residency(entry, instance, expires)?;
        let context = self.make_ctx(entry, instance)?;
        Ok((context, reservation))
    }

    fn reserve_residency(
        &self,
        entry: &Arc<Registration>,
        instance: InstanceId,
        expires: Option<tokio::time::Instant>,
    ) -> anyhow::Result<Residency> {
        if self.capacity.starts_paused() {
            return Err(MemoryCapacityUnavailable.into());
        }
        let revision = entry.revision();
        let reserve = || {
            reserve_now(
                self.capacity.as_ref(),
                CapacityRequest::Instance {
                    revision: revision.clone(),
                    instance,
                },
                expires,
            )
        };
        let grant = match reserve() {
            Err(CapacityError::Exhausted) if self.capacity.starts_paused() => {
                return Err(MemoryCapacityUnavailable.into())
            }
            Err(CapacityError::Exhausted) if self.recover_room(entry) => reserve(),
            first => first,
        };
        let resident = match grant {
            Err(CapacityError::Exhausted) => return Err(InstanceLimitReached.into()),
            grant => grant?,
        };
        let bytes = isoplane_contracts::config::memory_ceiling_bytes(
            entry.generation().executable.policy.memory_max_bytes(),
        );
        let memory = match reserve_now(
            self.capacity.as_ref(),
            CapacityRequest::Memory {
                revision: revision.clone(),
                instance: Some(instance),
                bytes,
            },
            expires,
        ) {
            Err(CapacityError::Exhausted) => return Err(MemoryCapacityUnavailable.into()),
            grant => grant?,
        };
        Ok(Residency {
            _memory: memory,
            _instance: resident,
        })
    }

    fn recover_room(&self, entry: &Arc<Registration>) -> bool {
        let limit = self.instances_per_application;
        if limit == 0 {
            return false;
        }
        if self.discard_idle_sibling(entry) {
            return true;
        }
        let app = &entry.revision().app;
        let count = self
            .residents
            .entries
            .lock()
            .values()
            .filter(|resident| resident.module.app == *app)
            .count();
        count < limit as usize && self.reclaim_idle_engine_slot()
    }

    pub(super) fn reserve_request(
        &self,
        slot: &ResidentInstance,
        placement: &PlacementRequest,
    ) -> Result<CapacityLease, PlacementError> {
        let request = CapacityRequest::RequestSlot {
            revision: placement.entry.revision().clone(),
            instance: slot.id,
            invocation: placement.invocation,
        };
        reserve_now(self.capacity.as_ref(), request, placement.expires())
            .map_err(PlacementError::from)
    }
}

impl From<CapacityError> for PlacementError {
    fn from(error: CapacityError) -> Self {
        match error {
            CapacityError::Stopped => Self::Stopped,
            CapacityError::Expired => Self::Expired,
            CapacityError::Exhausted => Self::Busy,
            CapacityError::Unavailable => Self::Acquisition(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
