//! An installation maps a revision only while its catalog pin is live.
//! The index is weak. Verified mappings retain that exact pin through
//! registration, execution and recovery. A project has one private lease.
use isoplane_contracts::{
    identity::{Revision, RuntimeVersion},
    lifecycle::TemplateScope,
};
use isoplane_providers::artifact_manager::{
    ArtifactError, ArtifactManager, Executable, TemplateLease,
};
use isoplane_sandbox::wasm_sandbox::ServingTemplate;
use std::sync::{Arc, Weak};

pub(super) type Image = Arc<ServingTemplate>;
pub(super) type ImageLease = TemplateLease<Image>;

pub struct LocalArtifactStore<Access = Serving>(pub(super) Access);

/// The project handoff keeps the first lease until registration takes it.
pub(super) struct ProjectImage {
    lease: Weak<ImageLease>,
}

impl LocalArtifactStore<ProjectImage> {
    pub(super) fn session(lease: &Arc<ImageLease>) -> Result<Self, ArtifactError> {
        if lease.reference.scope != TemplateScope::Session {
            return Err(ArtifactError::Denied);
        }
        lease.verify(&lease.reference.revision, &lease.reference.runtime)?;
        Ok(Self(ProjectImage {
            lease: Arc::downgrade(lease),
        }))
    }
}

#[async_trait::async_trait]
impl ArtifactManager<Image> for LocalArtifactStore<ProjectImage> {
    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<Image>, ArtifactError> {
        let Some(lease) = self
            .0
            .lease
            .upgrade()
            .filter(|lease| lease.reference.revision == *revision)
        else {
            return Ok(Executable::Unprepared);
        };
        lease.verify(revision, runtime)?;
        Ok(Executable::Ready(lease))
    }
}

#[cfg(unix)]
use super::{loader::ExecutableLoader, RegistrationPin};
#[cfg(unix)]
use crate::catalog::{DeploymentPin, DeploymentRecords};
#[cfg(unix)]
use isoplane_contracts::lifecycle::SelectionVerifier;
#[cfg(unix)]
use std::collections::HashMap;

pub struct Serving {
    #[cfg(unix)]
    verifier: SelectionVerifier,
    #[cfg(unix)]
    loader: Arc<ExecutableLoader>,
    #[cfg(unix)]
    registrations: parking_lot::Mutex<HashMap<Revision, Weak<RegistrationPin>>>,
}

#[cfg(unix)]
impl LocalArtifactStore {
    /// # Safety
    /// Only the controlled builder or verified runtime publisher can write
    /// to this installation. No submitted package may contain native code.
    pub unsafe fn installed(
        records: &DeploymentRecords,
        owner: &str,
        engine: Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox>,
        policies: HashMap<String, isoplane_providers::artifact_manager::ReleaseAuthority>,
    ) -> Result<Self, ArtifactError> {
        // SAFETY: this constructor requires a trusted registry as above.
        let loader = unsafe {
            ExecutableLoader::installed(
                records.artifacts(),
                owner,
                engine,
                isoplane_sandbox::wasm_sandbox::NativeLoad::ShareVerified,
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
            verifier: records.verifier(),
            registrations: Default::default(),
            loader: Arc::new(loader),
        }))
    }

    /// A catalog pin proves that the receipt and file lease came from one
    /// selection read. Hold an existing mapping only for the identical input.
    pub fn offer(&self, pin: DeploymentPin) -> Result<Arc<RegistrationPin>, ArtifactError> {
        let revision = pin.receipt().revision();
        let mut index = self.0.registrations.lock();
        if let Some(existing) = index.get(&revision).and_then(Weak::upgrade) {
            drop(index);
            if !existing.matches(&pin) {
                return Err(ArtifactError::Conflict);
            }
            return Ok(existing);
        }
        if index.len() == index.capacity() {
            index.retain(|_, entry| entry.strong_count() != 0);
        }
        let request = pin.registration();
        index.insert(revision, Arc::downgrade(&request));
        Ok(request)
    }

    pub(super) async fn readback(
        loader: &Arc<ExecutableLoader>,
        pin: Arc<RegistrationPin>,
    ) -> Result<ImageLease, ArtifactError> {
        use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
        let source = loader.metadata(&pin)?;
        let revision = pin.receipt().revision();
        let descriptor = source.describe(&revision).await?;
        let reference = descriptor.template.as_ref().ok_or(ArtifactError::Missing)?;
        let grant = source.host_grant(&revision, reference).await?;
        loader.load(descriptor, grant, pin).await
    }
}

#[cfg(unix)]
#[async_trait::async_trait]
impl ArtifactManager<Image> for LocalArtifactStore {
    fn verifier(&self) -> Option<SelectionVerifier> {
        Some(self.0.verifier.clone())
    }

    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<Image>, ArtifactError> {
        let Some(pin) = self
            .0
            .registrations
            .lock()
            .get(revision)
            .and_then(Weak::upgrade)
        else {
            return Ok(Executable::Unprepared);
        };
        if pin.receipt().runtime_profile != *runtime {
            return Err(ArtifactError::Incompatible);
        }
        let lease = pin
            .acquire(Self::readback(&self.0.loader, pin.clone()))
            .await?;
        Ok(Executable::Ready(lease))
    }
}
