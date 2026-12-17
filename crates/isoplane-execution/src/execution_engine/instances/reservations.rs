//! Serving acquisition cannot wait on capacity. Keep partial leases local
//! through activation so every unsuccessful path rolls back in reverse order.
use super::*;
use futures::FutureExt;
use isoplane_contracts::capacity::{
    CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
};

/// Declaration order returns memory before removing the resident charge.
pub(crate) struct Residency {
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
        || error.is::<isoplane_sandbox::wasm_sandbox::PoolConcurrencyLimitError>()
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
    pub(super) fn reserve_residency(
        &self,
        engine: &ExecutionEngine,
        entry: &Arc<Registration>,
        instance: InstanceId,
        expires: Option<tokio::time::Instant>,
    ) -> anyhow::Result<Residency> {
        if engine.capacity.starts_paused() {
            return Err(MemoryCapacityUnavailable.into());
        }
        let revision = entry.lease.image.module();
        let reserve = || {
            reserve_now(
                engine.capacity.as_ref(),
                CapacityRequest::Instance {
                    revision: revision.clone(),
                    instance,
                },
                expires,
            )
        };
        let grant = match reserve() {
            Err(CapacityError::Exhausted) if engine.capacity.starts_paused() => {
                return Err(MemoryCapacityUnavailable.into())
            }
            Err(CapacityError::Exhausted) if self.recover_room(engine, entry) => reserve(),
            first => first,
        };
        let resident = match grant {
            Err(CapacityError::Exhausted) => return Err(InstanceLimitReached.into()),
            grant => grant?,
        };
        let bytes =
            isoplane_contracts::config::memory_ceiling_bytes(entry.lease.policy.memory_max_bytes());
        let memory = match reserve_now(
            engine.capacity.as_ref(),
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

    fn recover_room(&self, engine: &ExecutionEngine, entry: &Arc<Registration>) -> bool {
        let limit = engine.cfg.instances_per_application;
        if limit == 0 {
            return false;
        }
        if self.discard_idle_sibling(engine, entry) {
            return true;
        }
        let app = &entry.lease.image.module().app;
        let count = self
            .residents
            .lock()
            .values()
            .filter(|resident| resident.module.app == *app)
            .count();
        count < limit as usize && engine.reclaim_idle_engine_slot()
    }

    pub(in crate::execution_engine) fn reserve_request(
        &self,
        engine: &ExecutionEngine,
        slot: &ResidentInstance,
        owner: &InvocationCompletion,
    ) -> Result<CapacityLease, PlacementError> {
        let request = CapacityRequest::RequestSlot {
            revision: owner.entry.lease.image.module().clone(),
            instance: slot.id,
            invocation: owner.invocation.ok_or_else(|| {
                PlacementError::Acquisition(anyhow::anyhow!("request slot requires an invocation"))
            })?,
        };
        reserve_now(engine.capacity.as_ref(), request, owner.expiry()).map_err(PlacementError::from)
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
