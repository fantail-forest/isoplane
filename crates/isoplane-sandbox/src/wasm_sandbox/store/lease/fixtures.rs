//! Additional sources used by the component harness.
use super::{ActivationImage, PublishedImage};
use crate::wasm_sandbox::{
    api::ActivationError,
    image::TemplateImage,
    platform::PlatformServices,
    store::{reservation::ReservedMapping, StoreBackend},
    WasmSandbox,
};
use isoplane_contracts::identity::Revision;
use std::sync::Arc;

/// A harness may supply its own store in place of a published image.
pub trait InstanceSource: Send + Sync + 'static {
    fn check_compatibility(&self, _memory_limit: u64) -> Result<(), ActivationError> {
        Ok(())
    }

    /// Raw debugger code must never be admitted as an ordinary artifact.
    #[cfg(feature = "local-debug")]
    fn requires_debug_session(&self) -> bool {
        false
    }

    /// Pre-map one captured instance at registration when supported.
    fn map_activation(
        &self,
        _memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<ReservedMapping>>> {
        Ok(None)
    }
    fn module(&self) -> &Revision;

    /// Brings the template's working set into the page cache, so instances
    /// activated from it fault in memory rather than storage. An activator
    /// with no template files has nothing to warm.
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn activate(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>>;
}

impl ActivationImage {
    pub fn new(engine: Arc<WasmSandbox>, template: TemplateImage, module: Revision) -> Self {
        Self {
            runtime: engine.stores().clone(),
            source: PublishedImage::fixture(template, module, None),
        }
    }
}

impl InstanceSource for ActivationImage {
    fn check_compatibility(&self, memory_limit: u64) -> Result<(), ActivationError> {
        self.check_compatibility(memory_limit)
    }
    fn map_activation(
        &self,
        memory: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<ReservedMapping>>> {
        self.map_activation(memory)
    }
    fn module(&self) -> &Revision {
        self.source.revision()
    }
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.source.warm_page_cache()
    }
    fn activate(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
        Ok(Box::new(self.map(super::Services::Fixture(bindings))?))
    }
}
