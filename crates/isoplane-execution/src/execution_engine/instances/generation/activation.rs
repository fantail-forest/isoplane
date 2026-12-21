//! The instance manager owns reservations and bounded retry. A prefetched
//! mapping is speculative and cannot stand in for the serving lease.
use std::sync::Arc;

use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{
    ActivationError, InstancePlatform, ServingTemplate, WasmSandbox,
};

use crate::execution_engine::instances::{
    bindings::ResidentBindings, resident::ResidentInstance, IdleDeadline, InstanceManager,
};
use crate::execution_engine::{
    background::BackgroundLifetime,
    lifecycle::Registration,
    reclamation::{ReclaimProgress, Shortage},
    state::PlacementError,
};

impl InstanceManager {
    pub(in crate::execution_engine) fn prefetch(
        &self,
        entry: &Registration,
    ) -> Result<(), isoplane_contracts::lifecycle::LifecycleError> {
        use isoplane_contracts::lifecycle::LifecycleError;
        let generation = entry.generation();
        generation.mapping.prefetch(self.capacity.as_ref(), || {
            match ServingTemplate::prefetch(&generation.executable) {
                Ok(mapping) => Ok(mapping.map(|mapping| {
                    let bytes = mapping.memory_len() as u64;
                    (mapping, bytes)
                })),
                Err(ActivationError::Capacity) => Ok(None),
                Err(ActivationError::Incompatible) => Err(LifecycleError::Incompatible),
                Err(ActivationError::StorageFault(_)) => Err(LifecycleError::Unavailable),
                Err(ActivationError::Corrupt(_) | ActivationError::MemoryLimit) => {
                    Err(LifecycleError::Verification)
                }
            }
        })
    }

    pub(in crate::execution_engine::instances) fn activate(
        &self,
        entry: &Arc<Registration>,
        expires: Option<tokio::time::Instant>,
        consume_prefetch: bool,
    ) -> Result<Arc<ResidentInstance>, PlacementError> {
        let id = InstanceId::issue().ok_or(PlacementError::IdentifiersExhausted)?;
        let backing = self.reserve_residency(entry, id, expires)?;
        let platform = InstancePlatform::for_lease(
            id,
            self.policy.guest_resources,
            &entry.generation().executable,
        )?;
        let idle = Arc::new(IdleDeadline::new(self.tasks.clock()));
        let bindings = Arc::new(ResidentBindings::on_platform(
            platform,
            entry.usage(),
            self.runtime.clone(),
            self.occupancy.request_limit(),
            BackgroundLifetime::new(idle.clone(), entry.work_source()),
        ));
        let mut request = bindings.reserve(backing);
        let generation = entry.generation();
        let mapping = if consume_prefetch {
            generation.mapping.take()
        } else {
            None
        };
        let mut attempt = |mapping| {
            #[cfg(feature = "local-debug")]
            if entry.single_use() {
                return WasmSandbox::open_debug(&generation.executable, &mut request);
            }
            WasmSandbox::activate(&generation.executable, &mut request, mapping)
        };
        let result = match attempt(mapping) {
            Err(ActivationError::Capacity)
                if self.reclaim_one(Shortage::StorePool) == ReclaimProgress::Released =>
            {
                attempt(None)
            }
            other => other,
        };
        let store = result.map_err(|error| match error {
            ActivationError::Capacity => PlacementError::Busy,
            definitive => PlacementError::Activation(definitive),
        })?;
        Ok(Arc::new(ResidentInstance::new(bindings, store, idle)))
    }
}
