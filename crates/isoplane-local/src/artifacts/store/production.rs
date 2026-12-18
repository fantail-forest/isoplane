//! The provider holds one attempt through verification and publication.
//! A session may accept a live mapping. An installation must produce the
//! verified pin from durable readback. The engine sees the same contract.
use super::{Image, ImageLease, LocalArtifactStore};
use crate::artifacts::loader::{ExecutableLoader, VerifiedOutput};
use isoplane_contracts::{
    identity::{Revision, RuntimeVersion},
    lifecycle::{PublicationCondition, TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::{ApplicationMetadataSource, Descriptor},
    artifact_manager::{ArtifactError, ArtifactManager, Capture, Executable, PreparationInputs},
};
use isoplane_sandbox::wasm_sandbox::{ApplicationCapture, ApplicationPlan};
use std::sync::Arc;
use tokio::sync::Mutex;

#[cfg(feature = "development")]
mod project;
#[cfg(feature = "development")]
pub use project::{project, ProjectPreparation, ProjectPublication};
#[cfg(unix)]
mod installation;
#[cfg(unix)]
pub use installation::InstallationRequest;
#[cfg(unix)]
pub(crate) use installation::{InstallationPreparation, InstallationTarget};

type Product = Executable<Image, ApplicationPlan>;

/// Only the preparation lifecycle can use the bound plan and accept a capture.
pub type PreparationArtifacts = dyn ArtifactManager<Image, ApplicationPlan, ApplicationCapture>;

struct BoundInputs {
    catalog: Box<dyn ApplicationMetadataSource>,
    loader: ExecutableLoader<ApplicationPlan>,
}

struct Publication<P> {
    lease: Arc<ImageLease>,
    proof: P,
}

#[async_trait::async_trait]
trait Destination: Send + Sync {
    type Proof: Send + Sync;
    const SCOPE: TemplateScope;

    /// An installation opens its baseline on the first authorized read.
    /// A publication alone cannot trigger this step.
    async fn bind(
        &mut self,
        _revision: &Revision,
        _runtime: &RuntimeVersion,
    ) -> Result<&BoundInputs, ArtifactError> {
        self.bound()
    }

    fn bound(&self) -> Result<&BoundInputs, ArtifactError>;

    async fn cached(
        &self,
        _descriptor: Descriptor,
    ) -> Result<Option<Publication<Self::Proof>>, ArtifactError> {
        Ok(None)
    }

    async fn write(
        &self,
        inputs: PreparationInputs<ApplicationPlan>,
        output: VerifiedOutput,
    ) -> Result<Publication<Self::Proof>, ArtifactError>;
}

struct Attempt<D: Destination> {
    destination: D,
    publication: Option<Publication<D::Proof>>,
}

struct Production<D: Destination> {
    state: Mutex<Option<Attempt<D>>>,
}

impl<D: Destination> LocalArtifactStore<Production<D>> {
    fn producer(destination: D) -> Arc<Self> {
        Arc::new(Self {
            access: Production {
                state: Mutex::new(Some(Attempt {
                    destination,
                    publication: None,
                })),
            },
        })
    }

    /// Transfer the proof once. Even if the engine retains its handle,
    /// a completed attempt holds neither the inputs nor the producer lock.
    async fn handoff(
        &self,
        expected: &TemplateReference,
    ) -> Result<Publication<D::Proof>, ArtifactError> {
        let mut state = self.access.state.lock().await;
        let attempt = state.as_mut().ok_or(ArtifactError::Denied)?;
        attempt.destination.bound()?;
        let publication = attempt.publication.as_ref().ok_or(ArtifactError::Missing)?;
        if &publication.lease.reference != expected || expected.scope != D::SCOPE {
            return Err(ArtifactError::Conflict);
        }
        let publication = attempt.publication.take().ok_or(ArtifactError::Missing)?;
        *state = None;
        Ok(publication)
    }
}

#[async_trait::async_trait]
impl<D: Destination> ArtifactManager<Image, ApplicationPlan, ApplicationCapture>
    for LocalArtifactStore<Production<D>>
{
    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Product, ArtifactError> {
        let mut state = self.access.state.lock().await;
        let attempt = state.as_mut().ok_or(ArtifactError::Denied)?;
        let access = attempt.destination.bind(revision, runtime).await?;
        let descriptor = access.catalog.describe(revision).await?;
        if &descriptor.condition.runtime != runtime {
            return Err(ArtifactError::Incompatible);
        }
        if let Some(publication) = &attempt.publication {
            if descriptor.template.as_ref() != Some(&publication.lease.reference) {
                return Err(ArtifactError::Corrupt);
            }
            publication.lease.verify(revision, runtime)?;
            return Ok(Executable::Ready(publication.lease.clone()));
        }
        let record = access.catalog.preparation(revision).await?;
        let inputs = access.loader.load(&descriptor, record)?;
        if let Some(publication) = attempt.destination.cached(descriptor).await? {
            let lease = publication.lease.clone();
            attempt.publication = Some(publication);
            return Ok(Executable::Ready(lease));
        }
        Ok(Executable::Inputs(Box::new(inputs)))
    }

    async fn publish(
        &self,
        capture: Capture<ApplicationCapture>,
        expected: PublicationCondition,
    ) -> Result<TemplateReference, ArtifactError> {
        let mut state = self.access.state.lock().await;
        let attempt = state.as_mut().ok_or(ArtifactError::Denied)?;
        let access = attempt.destination.bound()?;
        let descriptor = access.catalog.describe(&capture.revision).await?;
        if expected != descriptor.condition || capture.runtime != expected.runtime {
            return Err(ArtifactError::Conflict);
        }
        let output = access.loader.capture(capture.payload, descriptor).await?;
        if let Some(winner) = &attempt.publication {
            let reference = &winner.lease.reference;
            if output.digest != reference.manifest_sha256 {
                return Err(ArtifactError::Conflict);
            }
            access
                .catalog
                .commit_template(expected, reference.clone())
                .await?;
            return Ok(reference.clone());
        }
        let record = access.catalog.preparation(&capture.revision).await?;
        let inputs = access.loader.load(&output.descriptor, record)?;
        let publication = attempt.destination.write(inputs, output).await?;
        let reference = publication.lease.reference.clone();
        attempt.publication = Some(publication);
        Ok(reference)
    }
}
