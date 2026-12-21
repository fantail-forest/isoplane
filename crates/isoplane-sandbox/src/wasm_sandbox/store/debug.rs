//! Open a raw mapping for one debug session. The slice executor owns the
//! initialization and handler sequence after the store has been claimed.
use crate::wasm_sandbox::{
    api::{DebugFault, DebugStop},
    entry::DebugDispatch,
    platform::{DebugWait, PlatformAbstractionLayer, Services},
    runtime::StoreRuntime,
    TemplateImage,
};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{store::InstanceSource, PlatformServices, StoreBackend, WasmSandbox};
use isoplane_contracts::identity::Revision;
use std::sync::Arc;

pub struct DebugProgram {
    runtime: Arc<StoreRuntime>,
    revision: Revision,
    code: TemplateImage,
    wait: DebugWait,
}

impl DebugProgram {
    pub(in crate::wasm_sandbox) fn raw(
        runtime: Arc<StoreRuntime>,
        revision: Revision,
        code: TemplateImage,
    ) -> Result<Self, DebugFault> {
        if !code.has_initialize() {
            return Err(DebugFault::MissingInitialize);
        }
        Ok(Self {
            runtime,
            revision,
            code,
            wait: DebugWait::default(),
        })
    }

    pub(in crate::wasm_sandbox) fn interrupt(&self) -> DebugStop {
        self.wait.interrupt()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fixture(
        engine: Arc<WasmSandbox>,
        revision: Revision,
        code: TemplateImage,
    ) -> Result<Self, DebugFault> {
        Self::raw(engine.stores().clone(), revision, code)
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
        let instance = self.code.map(&self.runtime, |runtime, resources| {
            // A debugger starts from the raw module and owns its wait endpoint.
            if resources.prepared != &Default::default() {
                return Err(crate::wasm_sandbox::ActivationError::Incompatible);
            }
            Ok(runtime.bind(PlatformAbstractionLayer::debugging(
                bindings,
                resources.files.clone(),
                self.wait.clone(),
            )))
        })?;
        Ok(Box::new(DebugDispatch::new(
            super::PrivateStore::from_mapping(&self.runtime, instance),
        )))
    }
}

#[cfg(test)]
mod tests;
