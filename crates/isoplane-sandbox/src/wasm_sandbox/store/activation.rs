//! Restore or open one guest. The instance manager can reserve another
//! attempt after a capacity failure, but never sees the backend.
use super::super::{
    api::{ActivationError, ExecutableLease, StoreRequest},
    image::{Prefetched, ServingTemplate},
    WasmSandbox,
};
use super::InstanceStore;
use std::sync::Arc;

/// A private view of the serving scope. The caller supplies scheduling
/// callbacks. Only the sandbox can install the platform implementation.
pub(in crate::wasm_sandbox) trait StoreResources:
    Send + Sync + 'static
{
    fn instance(&self) -> isoplane_contracts::identity::InstanceId;
    fn belongs_to(&self, lease: &Arc<ExecutableLease>) -> bool;
    fn bindings(self: Arc<Self>) -> Box<dyn super::super::PlatformServices>;
    fn has_trap(&self) -> bool;
    fn release(&self);
}

impl<E: super::super::api::ExecutionControl> StoreResources for E {
    fn instance(&self) -> isoplane_contracts::identity::InstanceId {
        self.platform().instance
    }
    fn belongs_to(&self, lease: &Arc<ExecutableLease>) -> bool {
        self.platform().belongs_to(lease)
    }
    fn bindings(self: Arc<Self>) -> Box<dyn super::super::PlatformServices> {
        super::super::platform::PlatformAbstractionLayer::boxed(self)
    }
    fn has_trap(&self) -> bool {
        self.platform().has_trap()
    }
    fn release(&self) {
        super::super::api::ExecutionControl::release(self)
    }
}

impl WasmSandbox {
    pub fn activate(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
        prefetch: Option<Prefetched>,
    ) -> Result<InstanceStore, ActivationError> {
        #[cfg(feature = "local-debug")]
        if lease.image.requires_debug_session() {
            return Err(ActivationError::Incompatible);
        }
        InstanceStore::restore(lease, request, prefetch)
    }

    #[cfg(feature = "local-debug")]
    pub fn open_debug(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
    ) -> Result<InstanceStore, ActivationError> {
        if !lease.image.requires_debug_session() {
            return Err(ActivationError::Incompatible);
        }
        InstanceStore::restore(lease, request, None)
    }
}

impl InstanceStore {
    fn restore(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
        prefetch: Option<Prefetched>,
    ) -> Result<InstanceStore, ActivationError> {
        if request.backing.is_none()
            || request.instance != request.resources.instance()
            || !request.resources.belongs_to(lease)
        {
            return Err(ActivationError::Corrupt(anyhow::anyhow!(
                "invalid store reservation"
            )));
        }
        ServingTemplate::verify(lease)?;
        let platform = request.resources.clone().bindings();
        let guest = lease.image.restore(prefetch, platform)?;
        if guest.memory_len() as u64 > lease.policy.memory_max_bytes() {
            return Err(ActivationError::MemoryLimit);
        }
        let charge = request.backing.take().expect("checked reservation");
        Ok(InstanceStore::bind(
            request.instance,
            guest,
            request.resources.clone(),
            (lease.clone(), charge),
        ))
    }
}

#[cfg(any(test, feature = "test-util"))]
impl InstanceStore {
    pub fn fixture<E: super::super::api::ExecutionControl>(
        resources: Arc<E>,
        guest: Box<dyn super::StoreBackend + Send>,
    ) -> Self {
        Self::bind(resources.instance(), guest, resources, ())
    }
}

#[cfg(test)]
mod tests;
