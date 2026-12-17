//! Admission of one live store. A capacity refusal preserves the original
//! reservation for the instance manager's single bounded retry.
use super::super::{image::ServingTemplate, store::StoreResources};
use isoplane_contracts::identity::InstanceId;
use isoplane_providers::artifact_manager::TemplateLease;
use std::sync::Arc;

pub type ExecutableLease = TemplateLease<Arc<ServingTemplate>>;

/// The instance manager owns placement. Only successful activation moves
/// the physical reservation into the returned store.
pub struct StoreRequest {
    pub(in crate::wasm_sandbox) instance: InstanceId,
    pub(in crate::wasm_sandbox) resources: Arc<dyn StoreResources>,
    pub(in crate::wasm_sandbox) backing: Option<Box<dyn Send>>,
}

impl StoreRequest {
    pub fn new<E: super::ExecutionControl>(
        instance: InstanceId,
        resources: Arc<E>,
        backing: impl Send + 'static,
    ) -> Self {
        Self::reserve(instance, resources, backing)
    }

    pub(in crate::wasm_sandbox) fn reserve(
        instance: InstanceId,
        resources: Arc<dyn StoreResources>,
        backing: impl Send + 'static,
    ) -> Self {
        Self {
            instance,
            resources,
            backing: Some(Box::new(backing)),
        }
    }
}

impl Drop for StoreRequest {
    fn drop(&mut self) {
        if self.backing.is_some() {
            self.resources.release();
        }
    }
}

/// Safe classifications. Underlying faults stay on the host.
#[derive(Debug, thiserror::Error)]
pub enum ActivationError {
    #[error("invalid executable or activation binding")]
    Corrupt(#[source] anyhow::Error),
    #[error("incompatible executable")]
    Incompatible,
    #[error("restored guest exceeds its application memory limit")]
    MemoryLimit,
    #[error("unable to read the backing image")]
    StorageFault(#[source] anyhow::Error),
    #[error("no sandbox capacity available")]
    Capacity,
}

impl ActivationError {
    pub(in crate::wasm_sandbox) fn classify(error: anyhow::Error) -> Self {
        use isoplane_providers::artifact_manager::ArtifactError;
        let error = match error.downcast::<Self>() {
            Ok(typed) => return typed,
            Err(other) => other,
        };
        match error.downcast_ref::<ArtifactError>() {
            Some(ArtifactError::Storage | ArtifactError::Unavailable) => {
                return Self::StorageFault(error)
            }
            Some(ArtifactError::Incompatible) => return Self::Incompatible,
            _ => {}
        }
        if error.is::<wasmtime::PoolConcurrencyLimitError>() {
            return Self::Capacity;
        }
        if error.is::<super::super::BackingFault>()
            || error.chain().any(|cause| cause.is::<std::io::Error>())
        {
            return Self::StorageFault(error);
        }
        Self::Corrupt(error)
    }
}
