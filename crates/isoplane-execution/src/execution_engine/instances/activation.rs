//! The instance manager owns reservations and bounded retry. A prefetched
//! mapping is speculative and cannot stand in for the serving lease.
use std::sync::Arc;

use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{
    ActivationError, InstancePlatform, ServingTemplate, StoreRequest, WasmSandbox,
};

use super::{resident::ResidentInstance, IdleDeadline, InstanceManager};
use crate::execution_engine::{
    lifecycle::Registration,
    state::{scope::InstanceExecution, AcquisitionOperation},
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

    pub(super) fn activate(
        &self,
        entry: &Arc<Registration>,
        expires: Option<tokio::time::Instant>,
        consume_prefetch: bool,
    ) -> anyhow::Result<Arc<ResidentInstance>> {
        let id =
            InstanceId::issue().ok_or_else(|| anyhow::anyhow!("instance identifiers exhausted"))?;
        let backing = self.reserve_residency(entry, id, expires)?;
        let platform =
            InstancePlatform::for_lease(id, self.guest_resources, &entry.generation().executable)?;
        let idle = Arc::new(IdleDeadline::default());
        let ctx = Arc::new(InstanceExecution::on_platform(
            platform,
            entry.usage(),
            Some(self.runtime.clone()),
            self.requests_per_instance,
            idle.clone(),
        ));
        let mut request = StoreRequest::new(id, ctx.clone(), backing);
        let generation = entry.generation();
        let mapping = if consume_prefetch {
            generation.mapping.take()
        } else {
            None
        };
        let mut attempt = |mapping| {
            #[cfg(feature = "local-debug")]
            if self.source.debug_only() {
                return WasmSandbox::open_debug(&generation.executable, &mut request);
            }
            WasmSandbox::activate(&generation.executable, &mut request, mapping)
        };
        let result = match attempt(mapping) {
            Err(ActivationError::Capacity) if self.reclaim_pool_slot() => attempt(None),
            other => other,
        };
        let store = result.map_err(|error| {
            let operation = match error {
                ActivationError::MemoryLimit => "verify_instance",
                _ => "activate_instance",
            };
            anyhow::Error::new(error).context(AcquisitionOperation(operation))
        })?;
        Ok(Arc::new(ResidentInstance::new(id, ctx, store, idle)))
    }
}
