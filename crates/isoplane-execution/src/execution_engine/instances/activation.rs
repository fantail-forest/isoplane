//! The instance manager owns reservations and bounded retry. A prefetched
//! mapping is speculative and cannot stand in for the serving lease.
use super::*;
use crate::execution_engine::state::AcquisitionOperation;
use isoplane_sandbox::wasm_sandbox::{
    api::{ActivationError, StoreRequest},
    image::Prefetched,
    WasmSandbox,
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct ReservedMappings {
    mappings: Mutex<BTreeMap<u64, Prefetched>>,
    next: AtomicU64,
}

impl ReservedMappings {
    pub(super) fn release_oldest(&self) -> bool {
        let mapping = self.mappings.lock().pop_first();
        mapping.is_some()
    }
}

/// Every speculative mapping has one owner, including a failed publication.
pub(super) struct MappingSlot {
    cache: Arc<ReservedMappings>,
    sequence: std::sync::OnceLock<u64>,
}

impl MappingSlot {
    pub(super) fn new(cache: Arc<ReservedMappings>) -> Self {
        Self {
            cache,
            sequence: Default::default(),
        }
    }

    fn store(&self, mapping: Prefetched) {
        let mut mappings = self.cache.mappings.lock();
        if let Ok(key) = self
            .cache
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        {
            if self.sequence.set(key).is_ok() {
                mappings.insert(key, mapping);
            }
        }
    }

    pub(super) fn take(&self) -> Option<Prefetched> {
        self.cache.mappings.lock().remove(self.sequence.get()?)
    }
}

impl Drop for MappingSlot {
    fn drop(&mut self) {
        drop(self.take());
    }
}

impl InstanceManager {
    pub(in crate::execution_engine) fn prefetch(
        &self,
        entry: &Registration,
    ) -> Result<(), isoplane_contracts::lifecycle::LifecycleError> {
        if self.capacity.starts_paused() {
            return Ok(());
        }
        let generation = entry.generation();
        match ServingTemplate::prefetch(&generation.executable) {
            Ok(Some(mapping)) => generation.mapping.store(mapping),
            Ok(None) | Err(ActivationError::Capacity) => (),
            Err(_) => return Err(isoplane_contracts::lifecycle::LifecycleError::Verification),
        }
        Ok(())
    }

    pub(super) fn activate(
        &self,
        entry: &Arc<Registration>,
        expires: Option<tokio::time::Instant>,
        consume_prefetch: bool,
    ) -> anyhow::Result<Arc<ResidentInstance>> {
        let id =
            InstanceId::issue().ok_or_else(|| anyhow::anyhow!("instance identifiers exhausted"))?;
        let (ctx, backing) = self.reserve_activation(entry, id, expires)?;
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
            Err(ActivationError::Capacity)
                if self.activation_cache.release_oldest() || self.reclaim_idle_engine_slot() =>
            {
                attempt(None)
            }
            other => other,
        };
        let store = result.map_err(|error| {
            let operation = match error {
                ActivationError::MemoryLimit => "verify_instance",
                _ => "activate_instance",
            };
            anyhow::Error::new(error).context(AcquisitionOperation(operation))
        })?;
        Ok(Arc::new(ResidentInstance::new(id, ctx, store)))
    }
}
