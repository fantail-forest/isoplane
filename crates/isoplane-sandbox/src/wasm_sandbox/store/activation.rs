//! Restore or open one guest. The instance manager can reserve another
//! attempt after a capacity failure, but never sees the backend.
use super::super::{
    api::{ActivationError, ExecutableLease},
    image::{Prefetched, ServingTemplate},
    WasmSandbox,
};
use super::super::{RemainingBudget, SliceEntry, SliceReport};
use super::{InstanceStore, MappedState};
use std::sync::Arc;

use isoplane_contracts::identity::InstanceId;

/// The instance manager owns placement. Only successful activation moves
/// the physical reservation into the returned store.
pub struct StoreRequest {
    instance: InstanceId,
    resources: Arc<dyn StoreResources>,
    backing: Option<Box<dyn Send>>,
}

impl StoreRequest {
    pub fn new<E: super::super::api::ExecutionControl>(
        instance: InstanceId,
        resources: Arc<E>,
        backing: impl Send + 'static,
    ) -> Self {
        Self::reserve(instance, resources, backing)
    }

    fn reserve(
        instance: InstanceId,
        resources: Arc<dyn StoreResources>,
        backing: impl Send + 'static,
    ) -> Self {
        Self {
            instance,
            resources,
            backing: Some(Box::new(backing)),
        }
    }
    fn authorize(&self, lease: &Arc<ExecutableLease>) -> Result<(), ActivationError> {
        if self.backing.is_none()
            || self.instance != self.resources.instance()
            || !self.resources.belongs_to(lease)
        {
            return Err(ActivationError::Corrupt(anyhow::anyhow!(
                "invalid store reservation"
            )));
        }
        Ok(())
    }
}

impl Drop for StoreRequest {
    fn drop(&mut self) {
        if self.backing.is_some() {
            self.resources.release();
        }
    }
}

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
        self.platform().instance()
    }
    fn belongs_to(&self, lease: &Arc<ExecutableLease>) -> bool {
        self.platform().belongs_to(lease)
    }
    fn bindings(self: Arc<Self>) -> Box<dyn super::super::PlatformServices> {
        super::super::platform::ServingPlatform::boxed(self)
    }
    fn has_trap(&self) -> bool {
        self.platform().has_trap()
    }
    fn release(&self) {
        super::super::api::ExecutionControl::release(self)
    }
}

/// Only the sandbox can construct a resident. An execution turn can
/// observe its size and enter once, never inspect its memory.
pub(in crate::wasm_sandbox) enum ResidentGuest {
    Prepared(Box<MappedState>),
    #[cfg(feature = "local-debug")]
    Debug(Box<super::debug::DebugStore>),
    #[cfg(any(test, feature = "test-util"))]
    Fixture(Box<dyn super::StoreBackend + Send>),
}

impl ResidentGuest {
    pub(super) fn memory_len(&self) -> usize {
        match self {
            Self::Prepared(state) => state.memory_len(),
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => debug.memory_len(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture(guest) => guest.memory_len(),
        }
    }

    pub(super) fn enter(
        &mut self,
        call: SliceEntry<'_>,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        match self {
            Self::Prepared(state) => {
                super::super::entry::SliceExecutor::execute(state, call.into(), budget, started_ns)
            }
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => debug.enter(call, budget, started_ns),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture(guest) => guest.enter(call, budget, started_ns),
        }
    }
}

impl WasmSandbox {
    pub fn activate(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
        prefetch: Option<Prefetched>,
    ) -> Result<InstanceStore, ActivationError> {
        InstanceStore::restore(lease, request, prefetch)
    }

    #[cfg(feature = "local-debug")]
    pub fn open_debug(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
    ) -> Result<InstanceStore, ActivationError> {
        InstanceStore::open_debug(lease, request)
    }
}

impl InstanceStore {
    fn restore(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
        prefetch: Option<Prefetched>,
    ) -> Result<Self, ActivationError> {
        #[cfg(feature = "local-debug")]
        if lease.image.requires_debug_session() {
            return Err(ActivationError::Incompatible);
        }
        Self::admit(lease, request, |bindings| {
            lease.image.restore(prefetch, bindings)
        })
    }

    #[cfg(feature = "local-debug")]
    fn open_debug(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
    ) -> Result<Self, ActivationError> {
        if !lease.image.requires_debug_session() {
            return Err(ActivationError::Incompatible);
        }
        Self::admit(lease, request, |bindings| {
            lease.image.start_debugger(bindings)
        })
    }

    fn admit(
        lease: &Arc<ExecutableLease>,
        request: &mut StoreRequest,
        open: impl FnOnce(
            Box<dyn super::super::PlatformServices>,
        ) -> Result<ResidentGuest, ActivationError>,
    ) -> Result<Self, ActivationError> {
        request.authorize(lease)?;
        ServingTemplate::verify(lease)?;
        let guest = open(request.resources.clone().bindings())?;
        if guest.memory_len() as u64 > lease.policy.memory_max_bytes() {
            return Err(ActivationError::MemoryLimit);
        }
        let charge = request.backing.take().ok_or_else(|| {
            ActivationError::Corrupt(anyhow::anyhow!("store reservation already used"))
        })?;
        Ok(Self::bind(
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
        Self::bind(
            resources.instance(),
            ResidentGuest::Fixture(guest),
            resources,
            (),
        )
    }
}

#[cfg(test)]
mod tests;
