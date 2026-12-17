//! Local debugger registration has no durable selection or first-use vote.
//! The guard owns both the route and the right to interrupt host waits.
use super::*;
use isoplane_contracts::identity::RegistrationTarget;
use isoplane_sandbox::wasm_sandbox::api::{DebugFault, DebugStop};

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
    pub(in crate::execution_engine) fn register_debug(
        self: &Arc<Self>,
        capability: DebugCapability,
        module: DebugModule,
    ) -> Result<DebugRegistration, LifecycleError> {
        let _exclusive = self.serving.register.lock();
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        if !self.serving.dedicated_debug || !self.serving.current.read().is_empty() {
            return Err(LifecycleError::Denied);
        }
        let authorized = module.bind(capability).map_err(|error| match error {
            DebugFault::Endpoint | DebugFault::Denied => LifecycleError::Denied,
            DebugFault::Incompatible | DebugFault::MissingInitialize => {
                LifecycleError::Incompatible
            }
        })?;
        let registration = self.admit_image(Arc::new(authorized.image), RegistrationMode::Debug)?;
        Ok(DebugRegistration {
            registration,
            interrupt: authorized.interrupt,
        })
    }
}
