//! Bind live services only for the entry path chosen by the store.
//! Prefetch has no services. Its first activation uses the same restoration
//! of prepared resources as an ordinary serving store.
use super::{context::StoreState, MappedState};
use crate::wasm_sandbox::{
    api::{ActivationError, InitializationBindings, PlatformServices},
    image::{ImageResources, TemplateImage},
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

impl MappedState {
    pub(super) fn restore(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        bindings: Box<dyn PlatformServices>,
    ) -> Result<Self, ActivationError> {
        template.map(runtime, |runtime, resources| {
            serving(runtime, resources, bindings)
        })
    }

    pub(super) fn initializing(
        runtime: &Arc<StoreRuntime>,
        template: &TemplateImage,
        bindings: Box<dyn InitializationBindings>,
    ) -> Result<Self, ActivationError> {
        template.map(runtime, |runtime, resources| {
            Ok(runtime.bind(PlatformAbstractionLayer::initializing(
                bindings,
                resources.files.clone(),
            )))
        })
    }
}

#[cfg(any(test, feature = "test-util"))]
impl crate::wasm_sandbox::WasmSandbox {
    pub fn open_fixture(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<MappedState> {
        Ok(MappedState::restore(self.stores(), template, bindings)?)
    }

    pub fn activate_initialization(
        &self,
        template: &TemplateImage,
        bindings: Box<dyn InitializationBindings>,
    ) -> anyhow::Result<MappedState> {
        Ok(MappedState::initializing(
            self.stores(),
            template,
            bindings,
        )?)
    }
}
