//! Restore or open one guest. The instance manager can reserve another
//! attempt after a capacity failure, but never sees the backend.
use super::super::{
    api::{ActivationError, ExecutableLease},
    platform::ServingPlatform,
    InstancePlatform, WasmSandbox,
};
use super::{Backing, InstanceStore, Prefetched, PrivateStore, ServingTemplate};
use std::sync::Arc;

use isoplane_contracts::identity::InstanceId;

/// The instance manager owns placement. Only successful activation moves
/// the physical reservation into the returned store.
pub struct StoreRequest {
    instance: InstanceId,
    resources: Arc<InstancePlatform>,
    backing: Option<Box<dyn Send>>,
    #[cfg(test)]
    bindings: Arc<std::sync::atomic::AtomicUsize>,
}

impl StoreRequest {
    pub fn new(
        instance: InstanceId,
        resources: Arc<InstancePlatform>,
        backing: impl Send + 'static,
    ) -> Self {
        Self {
            instance,
            resources,
            backing: Some(Box::new(backing)),
            #[cfg(test)]
            bindings: Default::default(),
        }
    }

    fn bind(&self, lease: &Arc<ExecutableLease>) -> Result<ServingPlatform, ActivationError> {
        if self.backing.is_none()
            || self.instance != self.resources.instance()
            || !self.resources.belongs_to(lease)
        {
            return Err(ActivationError::Corrupt(anyhow::anyhow!(
                "invalid store reservation"
            )));
        }
        ServingTemplate::verify(lease)?;
        let platform = ServingPlatform::new(self.resources.clone());
        #[cfg(test)]
        self.bindings
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(platform)
    }
}

impl Drop for StoreRequest {
    fn drop(&mut self) {
        if self.backing.is_some() {
            self.resources.revoke();
        }
    }
}

/// Only the sandbox can construct a resident. An execution turn can
/// observe its size and enter once, never inspect its memory.
pub(super) enum ResidentGuest {
    Prepared(Box<PrivateStore>),
    #[cfg(feature = "local-debug")]
    Debug(Box<super::super::entry::DebugDispatch>),
    #[cfg(any(test, feature = "test-util"))]
    Fixture(Box<dyn super::StoreBackend + Send>),
}

impl ResidentGuest {
    fn memory_len(&self) -> usize {
        match self {
            Self::Prepared(state) => state.memory_len(),
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => debug.memory_len(),
            #[cfg(any(test, feature = "test-util"))]
            Self::Fixture(guest) => guest.memory_len(),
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
        open: impl FnOnce(ServingPlatform) -> Result<ResidentGuest, ActivationError>,
    ) -> Result<Self, ActivationError> {
        let guest = open(request.bind(lease)?)?;
        let bytes = guest.memory_len() as u64;
        if bytes > lease.policy.memory_max_bytes() {
            return Err(ActivationError::MemoryLimit);
        }
        let charge = request.backing.take().ok_or_else(|| {
            ActivationError::Corrupt(anyhow::anyhow!("store reservation already used"))
        })?;
        Ok(Self::bind(
            guest,
            bytes,
            request.resources.clone(),
            Backing::Leased {
                _image: lease.clone(),
                _charge: charge,
            },
        ))
    }
}

#[cfg(any(test, feature = "test-util"))]
impl InstanceStore {
    pub fn fixture(
        resources: Arc<InstancePlatform>,
        guest: Box<dyn super::StoreBackend + Send>,
    ) -> Self {
        let bytes = guest.memory_len() as u64;
        Self::bind(
            ResidentGuest::Fixture(guest),
            bytes,
            resources,
            Backing::Fixture,
        )
    }
}

#[cfg(test)]
mod tests;
