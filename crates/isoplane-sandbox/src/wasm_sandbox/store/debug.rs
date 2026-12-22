//! Open a raw mapping for one debug session. The slice executor owns the
//! initialization and handler sequence after the store has been claimed.
use crate::wasm_sandbox::{
    api::{DebugFault, DebugStop},
    entry::DebugDispatch,
    image::TemplateImage,
    platform::{DebugWait, PlatformAbstractionLayer, Services},
    runtime::StoreRuntime,
    ModuleHash,
};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{
    platform::PlatformServices,
    store::{InstanceSource, StoreBackend},
    WasmSandbox,
};
use isoplane_contracts::{guest::filesystem::DEBUG_AGENT_PATH, identity::Revision};
use std::sync::Arc;

/// The raw module and the engine that admitted it cannot be separated
/// while the session is waiting for registration.
pub(in crate::wasm_sandbox) struct DebugImage {
    runtime: Arc<StoreRuntime>,
    code: TemplateImage,
}

impl DebugImage {
    pub(in crate::wasm_sandbox) fn new(
        runtime: Arc<StoreRuntime>,
        code: TemplateImage,
    ) -> Result<Self, DebugFault> {
        if !code.has_initialize() {
            return Err(DebugFault::MissingInitialize);
        }
        Ok(Self { runtime, code })
    }

    pub(in crate::wasm_sandbox) fn identity_for(
        &self,
        address: &str,
    ) -> Result<ModuleHash, DebugFault> {
        if !self
            .runtime
            .platform_files()
            .contains_exact(DEBUG_AGENT_PATH, address.as_bytes())
        {
            return Err(DebugFault::Denied);
        }
        Ok(self.code.identity())
    }

    pub(in crate::wasm_sandbox) fn register(self, revision: Revision) -> DebugProgram {
        DebugProgram {
            image: self,
            revision,
            wait: DebugWait::default(),
        }
    }
}

pub struct DebugProgram {
    image: DebugImage,
    revision: Revision,
    wait: DebugWait,
}

impl DebugProgram {
    pub(in crate::wasm_sandbox) fn interrupt(&self) -> DebugStop {
        self.wait.interrupt()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fixture(
        engine: Arc<WasmSandbox>,
        revision: Revision,
        code: TemplateImage,
    ) -> Result<Self, DebugFault> {
        Ok(DebugImage::new(engine.stores().clone(), code)?.register(revision))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn stop(&self) {
        self.interrupt().stop()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl InstanceSource for DebugProgram {
    fn requires_debug_session(&self) -> bool {
        true
    }
    fn module(&self) -> &Revision {
        &self.revision
    }
    fn activate(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
        Ok(self.open(Services::Fixture(bindings))?)
    }
}

impl DebugProgram {
    pub(in crate::wasm_sandbox) fn revision(&self) -> &Revision {
        &self.revision
    }

    pub(in crate::wasm_sandbox) fn open(
        &self,
        bindings: Services,
    ) -> anyhow::Result<Box<DebugDispatch>> {
        anyhow::ensure!(!self.wait.stopped(), "debug session closed");
        let instance = super::private::LiveMapping::restore(
            &self.image.runtime,
            &self.image.code,
            |runtime, resources| {
                // A debugger starts from the raw module and owns its wait endpoint.
                if resources.prepared != &Default::default() {
                    return Err(crate::wasm_sandbox::ActivationError::Incompatible);
                }
                Ok(runtime.bind(PlatformAbstractionLayer::debugging(
                    bindings,
                    resources.files.clone(),
                    self.wait.clone(),
                )))
            },
        )?;
        Ok(Box::new(DebugDispatch::new(
            super::PrivateStore::from_mapping(&self.image.runtime, instance),
        )))
    }
}

#[cfg(test)]
mod tests;
