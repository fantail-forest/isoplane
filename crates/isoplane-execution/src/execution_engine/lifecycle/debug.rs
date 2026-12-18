//! Local debugger registration has no durable selection or first-use vote.
//! The guard owns both the route and the right to interrupt host waits.
use std::sync::{atomic::Ordering, Arc};

use isoplane_contracts::{
    identity::RegistrationTarget,
    lifecycle::{LifecycleError, RevisionRegistration},
};
use isoplane_sandbox::wasm_sandbox::{DebugCapability, DebugModule, DebugStop};

use super::{DeploymentLifecycle, RegistrationMode};

#[must_use = "dropping the registration closes the debug session"]
pub struct DebugRegistration {
    registration: RevisionRegistration,
    interrupt: DebugStop,
}

impl DebugRegistration {
    pub fn target(&self) -> &RegistrationTarget {
        self.registration.target()
    }
    pub fn stop(&self) {
        self.interrupt.stop();
        self.registration.retire();
    }
}

impl Drop for DebugRegistration {
    fn drop(&mut self) {
        self.stop();
    }
}

impl DeploymentLifecycle {
    pub(in crate::execution_engine) fn stage_debug(
        self: &Arc<Self>,
        capability: DebugCapability,
        module: DebugModule,
    ) -> Result<DebugRegistration, LifecycleError> {
        let _exclusive = self.serving.register.lock();
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        if !self.serving.source.debug_only() || !self.serving.current.read().is_empty() {
            return Err(LifecycleError::Denied);
        }
        let (generation, interrupt) = self.serving.instances.stage_debug(capability, module)?;
        let registration = self.publish_generation(generation, RegistrationMode::Debug)?;
        Ok(DebugRegistration {
            registration,
            interrupt,
        })
    }
}
