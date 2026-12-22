use super::LiveMapping;
use crate::wasm_sandbox::{
    image::TemplateImage, platform::Services, runtime::StoreRuntime, store::PrivateStore,
};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{platform::PlatformServices, WasmSandbox};
use anyhow::Result;
use std::sync::Arc;

/// An unbound address space. Only a fresh platform can rebind it.
/// A checkpoint restore additionally reapplies the saved page delta.
pub struct ReservedMapping {
    mapping: LiveMapping,
    runtime: Arc<StoreRuntime>,
}

impl ReservedMapping {
    /// Map a captured application before dispatch admission, without host resources.
    /// Returns `None` without Linux pooling or a captured template image.
    /// The retained activation consumes one slot from the engine's capacity.
    pub(in crate::wasm_sandbox::store) fn reserve(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> Result<Option<Box<ReservedMapping>>> {
        if !runtime.pooled() || !template.supports_reservation() {
            return Ok(None);
        }
        let mut mapping = LiveMapping::restore(runtime, template, |runtime, _| {
            Ok(runtime.reserved(memory_limit_bytes.get()))
        })?;
        #[cfg(target_os = "linux")]
        mapping.prepare_growth()?;
        discard_pages(&mut mapping)?;
        Ok(Some(Box::new(Self {
            mapping,
            runtime: runtime.clone(),
        })))
    }
}

#[cfg(any(test, feature = "test-util"))]
pub(super) fn evict(instance: PrivateStore) -> Option<Box<ReservedMapping>> {
    #[cfg(target_os = "linux")]
    let mut instance = instance;
    #[cfg(target_os = "linux")]
    if instance.runtime.pooled()
        && instance.mapping.pages.template().supports_reservation()
        && instance.is_capture_eligible()
    {
        match discard_pages(&mut instance.mapping) {
            Ok(()) => {
                return Some(Box::new(ReservedMapping {
                    mapping: instance.mapping,
                    runtime: instance.runtime,
                }))
            }
            Err(error) => {
                tracing::warn!(%error, "page eviction failed; releasing saved instance mappings")
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    drop(instance);
    None
}

fn discard_pages(mapping: &mut LiveMapping) -> Result<()> {
    anyhow::ensure!(
        mapping.pages.store.data().idle(),
        "cannot evict an executing guest"
    );
    #[cfg(target_os = "linux")]
    mapping.discard_private_pages()?;
    drop(mapping.pages.store.data_mut().detach());
    Ok(())
}

impl ReservedMapping {
    pub fn memory_len(&self) -> usize {
        self.mapping.pages.memory_len()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn activate(
        self: Box<Self>,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<Box<PrivateStore>> {
        self.bind(Services::Fixture(bindings))
    }

    pub(in crate::wasm_sandbox::store) fn bind(
        mut self: Box<Self>,
        bindings: Services,
    ) -> Result<Box<PrivateStore>> {
        let memory = &self.mapping.pages;
        if memory.backing_failed() {
            return Err(crate::wasm_sandbox::image::BackingFault.into());
        }
        let data =
            super::super::bindings::bind(&self.runtime, memory.template().resources(), bindings)?;
        self.mapping.rebind(data)?;
        Ok(Box::new(PrivateStore::from_mapping(
            &self.runtime,
            self.mapping,
        )))
    }
}

#[cfg(any(test, feature = "test-util"))]
impl WasmSandbox {
    pub fn map_activation(
        &self,
        template: &TemplateImage,
        limit: isoplane_contracts::config::GuestMemoryBytes,
    ) -> Result<Option<Box<ReservedMapping>>> {
        ReservedMapping::reserve(self.stores(), template, limit)
    }
}
