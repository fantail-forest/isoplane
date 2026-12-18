//! Bind live services only for the entry path chosen by the store.
//! Prefetch has no services. Its first activation uses the same restoration
//! of prepared resources as an ordinary serving store.
use super::{context::StoreState, PrivateStore};
use crate::wasm_sandbox::{
    api::{ActivationError, InitializationBindings, PlatformServices},
    image::{ImageResources, MappedMemory, MappedState, TemplateImage},
    platform::PlatformAbstractionLayer,
    runtime::StoreRuntime,
};
use std::sync::Arc;

pub(super) fn serving(
    runtime: &StoreRuntime,
    resources: ImageResources<'_>,
    bindings: Box<dyn PlatformServices>,
) -> Result<StoreState, ActivationError> {
    let mut platform = PlatformAbstractionLayer::runtime(bindings, resources.files.clone());
    platform
        .restore_prepared_resources(resources.prepared)
        .map_err(|error| ActivationError::classify(error.into()))?;
    Ok(runtime.bind(platform))
}

impl PrivateStore {
    pub(super) fn restore(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<Self, ActivationError> {
        let mapping = template.map(runtime, |runtime, resources| {
            serving(runtime, resources, bindings)
        })?;
        Ok(Self::from_mapping(runtime, mapping))
    }

    pub(super) fn initializing(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        bindings: Box<dyn InitializationBindings>,
    ) -> Result<Self, ActivationError> {
        let mapping = initialization(runtime, template, bindings)?;
        Ok(Self::from_mapping(runtime, mapping))
    }
}

fn initialization(
    runtime: &Arc<StoreRuntime>,
    template: &TemplateImage,
    bindings: Box<dyn InitializationBindings>,
) -> Result<MappedState, ActivationError> {
    template.map(runtime, |runtime, resources| {
        Ok(runtime.bind(PlatformAbstractionLayer::initializing(
            bindings,
            resources.files.clone(),
        )))
    })
}

/// Verify with the same bindings as initialization. A probe has no
/// operation channel and the caller receives no guest entry points.
pub(in crate::wasm_sandbox) fn probe(
    runtime: &Arc<StoreRuntime>,
    template: &TemplateImage,
    bindings: crate::wasm_sandbox::platform::InitializationPlatform,
) -> Result<MappedMemory, ActivationError> {
    Ok(initialization(runtime, template, Box::new(bindings))?.into_memory())
}

#[cfg(any(test, feature = "test-util"))]
impl crate::wasm_sandbox::WasmSandbox {
    pub fn open_fixture(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<PrivateStore> {
        Ok(PrivateStore::restore(self.stores(), template, bindings)?)
    }

    pub fn activate_initialization(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn InitializationBindings>,
    ) -> anyhow::Result<PrivateStore> {
        Ok(PrivateStore::initializing(
            self.stores(),
            template,
            bindings,
        )?)
    }
}
