//! Readers are bound to one verified installation or one local session.
//! The index holds no strong references. The caller hands the initial lease
//! to the engine, which keeps the descriptor reachable through final drain.
use isoplane_contracts::{
    identity::{Revision, RuntimeVersion},
    lifecycle::{SelectionVerifier, TemplateScope},
};
use isoplane_providers::artifact_manager::{
    ArtifactError, ArtifactManager, Executable, TemplateLease,
};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

#[cfg(unix)]
use super::loader::ExecutableLoader;
#[cfg(unix)]
use crate::catalog::{DeploymentPin, DeploymentRecords};
use isoplane_sandbox::wasm_sandbox::image::InstanceSource;

pub(super) type Image = Arc<dyn InstanceSource>;
pub(super) type ImageLease = TemplateLease<Image>;

/// Read authority and preparation authority are distinct type parameters.
pub struct LocalArtifactStore<Access = Serving>(pub(super) Access);

pub struct Serving {
    scope: TemplateScope,
    verifier: Option<SelectionVerifier>,
    available: Mutex<HashMap<Revision, Weak<ImageLease>>>,
    #[cfg(unix)]
    loader: Option<Arc<ExecutableLoader>>,
}

impl LocalArtifactStore {
    pub fn session() -> Self {
        Self(Serving {
            scope: TemplateScope::Session,
            verifier: None,
            available: Default::default(),
            #[cfg(unix)]
            loader: None,
        })
    }

    /// # Safety
    /// Only the controlled builder or verified runtime publisher can write
    /// to this installation. No submitted package may contain native code.
    #[cfg(unix)]
    pub unsafe fn installed(
        records: &DeploymentRecords,
        owner: &str,
        engine: Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox>,
        policies: HashMap<String, isoplane_providers::artifact_manager::ReleaseAuthority>,
    ) -> Result<Self, ArtifactError> {
        // SAFETY: this constructor requires a trusted registry as above.
        let loader = unsafe {
            ExecutableLoader::installed(
                records.registry(),
                owner,
                engine,
                isoplane_sandbox::wasm_sandbox::image::format::NativeLoad::ShareVerified,
                policies
                    .into_iter()
                    .map(|(app, policy)| {
                        (
                            app,
                            super::release::InstalledRelease::at(records.registry(), policy),
                        )
                    })
                    .collect(),
            )
        }?;
        Ok(Self(Serving {
            scope: TemplateScope::Installation,
            verifier: Some(records.verifier()),
            available: Default::default(),
            loader: Some(Arc::new(loader)),
        }))
    }

    /// Resolve a deployment pin without access to any compiler, settings
    /// source file or producer credential.
    #[cfg(unix)]
    pub async fn load(&self, pin: DeploymentPin) -> Result<Arc<ImageLease>, ArtifactError> {
        let loader = self.0.loader.as_ref().ok_or(ArtifactError::Denied)?;
        self.bind(Self::readback(loader, pin).await?)
    }

    #[cfg(unix)]
    pub(super) async fn readback(
        loader: &Arc<ExecutableLoader>,
        pin: DeploymentPin,
    ) -> Result<ImageLease, ArtifactError> {
        use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
        let source = loader.metadata(pin.receipt())?;
        let revision = pin.receipt().revision();
        let descriptor = source.describe(&revision).await?;
        let reference = descriptor.template.as_ref().ok_or(ArtifactError::Missing)?;
        let grant = source.host_grant(&revision, reference).await?;
        loader.load(descriptor, grant, pin).await
    }

    pub(super) fn bind_session(
        &self,
        lease: TemplateLease<Image>,
    ) -> Result<Arc<TemplateLease<Image>>, ArtifactError> {
        if self.0.scope != TemplateScope::Session {
            return Err(ArtifactError::Denied);
        }
        self.bind(lease)
    }

    fn bind(
        &self,
        lease: TemplateLease<Image>,
    ) -> Result<Arc<TemplateLease<Image>>, ArtifactError> {
        let revision = &lease.reference.revision;
        if lease.reference.scope != self.0.scope {
            return Err(ArtifactError::Denied);
        }
        lease.verify(revision, &lease.reference.runtime)?;
        let mut index = self.0.available.lock();
        if let Some(current) = index.get(revision).and_then(Weak::upgrade) {
            if current.reference == lease.reference
                && current.owner == lease.owner
                && current.policy == lease.policy
                && current.tier == lease.tier
                && current.grant.epoch() == lease.grant.epoch()
            {
                return Ok(current);
            }
            return Err(ArtifactError::Conflict);
        }
        if index.len() == index.capacity() {
            index.retain(|_, lease| lease.strong_count() != 0);
        }
        let lease = Arc::new(lease);
        index.insert(lease.reference.revision.clone(), Arc::downgrade(&lease));
        Ok(lease)
    }
}

#[async_trait::async_trait]
impl ArtifactManager<Image> for LocalArtifactStore {
    fn verifier(&self) -> Option<SelectionVerifier> {
        self.0.verifier.clone()
    }

    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<Image>, ArtifactError> {
        let Some(lease) = self
            .0
            .available
            .lock()
            .get(revision)
            .and_then(Weak::upgrade)
        else {
            return Ok(Executable::Unprepared);
        };
        lease.verify(revision, runtime)?;
        Ok(Executable::Ready(lease))
    }
}
