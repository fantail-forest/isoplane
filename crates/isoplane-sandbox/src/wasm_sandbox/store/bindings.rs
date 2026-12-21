//! Bind live services only for the entry path chosen by the store.
//! Prefetch has no services. Its first activation uses the same restoration
//! of prepared resources as an ordinary serving store.
use super::{context::StoreState, PrivateStore};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::platform::{InitializationBindings, PlatformServices};
use crate::wasm_sandbox::{
    api::ActivationError,
    image::{ImageResources, MappedMemory, MappedState, TemplateImage},
    platform::{InitializationPlatform, PlatformAbstractionLayer, Services},
    runtime::StoreRuntime,
};
use std::sync::Arc;

pub(super) fn bind(
    runtime: &StoreRuntime,
    resources: ImageResources<'_>,
    services: Services,
) -> Result<StoreState, ActivationError> {
    let platform =
        PlatformAbstractionLayer::bind(services, resources.files.clone(), resources.prepared)
            .map_err(|error| ActivationError::classify(error.into()))?;
    Ok(runtime.bind(platform))
}

fn map(
    runtime: &Arc<StoreRuntime>,
    template: &TemplateImage,
    services: Services,
) -> Result<MappedState, ActivationError> {
    template.map(runtime, |runtime, resources| {
        bind(runtime, resources, services)
    })
}

impl PrivateStore {
    pub(super) fn restore(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        services: Services,
    ) -> Result<Self, ActivationError> {
        let mapping = map(runtime, template, services)?;
        Ok(Self::from_mapping(runtime, mapping))
    }
}

/// Verify with the same bindings as initialization. A probe has no
/// operation channel and the caller receives no guest entry points.
pub(in crate::wasm_sandbox) fn probe(
    runtime: &Arc<StoreRuntime>,
    template: &TemplateImage,
    bindings: InitializationPlatform,
) -> Result<MappedMemory, ActivationError> {
    Ok(map(runtime, template, Services::Initialization(bindings))?.into_memory())
}

#[cfg(any(test, feature = "test-util"))]
impl crate::wasm_sandbox::WasmSandbox {
    pub fn open_fixture(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<PrivateStore> {
        Ok(PrivateStore::restore(
            self.stores(),
            template,
            Services::Fixture(bindings),
        )?)
    }

    pub fn activate_initialization(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn InitializationBindings>,
    ) -> anyhow::Result<PrivateStore> {
        Ok(PrivateStore::restore(
            self.stores(),
            template,
            Services::InitializationFixture(bindings),
        )?)
    }
}
