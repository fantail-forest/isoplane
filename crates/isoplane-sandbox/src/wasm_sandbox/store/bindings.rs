//! Bind live services only for the entry path chosen by the store.
//! Prefetch has no services. Its first activation uses the same restoration
//! of prepared resources as an ordinary serving store.
use super::{private::LiveMapping, PrivateStore, StoreState};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::platform::{InitializationBindings, PlatformServices};
use crate::wasm_sandbox::{
    api::ActivationError,
    image::{ImageResources, TemplateImage},
    platform::{PlatformAbstractionLayer, Services},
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

impl PrivateStore {
    pub(super) fn restore(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        services: Services,
    ) -> Result<Self, ActivationError> {
        let mapping = LiveMapping::restore(runtime, template, |runtime, resources| {
            bind(runtime, resources, services)
        })?;
        Ok(Self::from_mapping(runtime, mapping))
    }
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
