//! Readers are bound to one preparation plan or one installation.
//! A plan can verify a capture and pin a project layer. A serving
//! installation can only open a descriptor with a verified backing lease.
use super::failure::read_error;
#[cfg(feature = "development")]
use super::{project::ProjectLayers, store::ImageLease};
use isoplane_contracts::lifecycle::PublicationCondition;
#[cfg(feature = "development")]
use isoplane_providers::artifact_manager::TemplateLease;
use isoplane_providers::{
    application_metadata_source::{Descriptor, PreparationRecord},
    artifact_manager::{ArtifactError, PreparationInputs},
};
#[cfg(feature = "development")]
use isoplane_sandbox::wasm_sandbox::ServingTemplate;
#[cfg(unix)]
use isoplane_sandbox::wasm_sandbox::WasmSandbox;
use isoplane_sandbox::wasm_sandbox::{
    ApplicationCapture, ApplicationPlan, PreparedTemplate, RestoredImage,
};
use std::sync::Arc;

#[cfg(unix)]
mod installed;
#[cfg(unix)]
pub(super) type InstalledLoader = ExecutableLoader<installed::Installation>;

/// The descriptor checked for this capture travels with the immutable
/// product through publication. The writer need not reconstruct it.
pub(super) struct VerifiedOutput {
    descriptor: Descriptor,
    product: PreparedTemplate,
    digest: [u8; 32],
    #[cfg(unix)]
    engine: Arc<WasmSandbox>,
    // Project sessions reuse the capture directly. Installed deployments
    // open their own mapping from the staged, verified backing.
    #[cfg(feature = "development")]
    template: RestoredImage,
}

impl VerifiedOutput {
    pub(super) fn descriptor(&self) -> &Descriptor {
        &self.descriptor
    }

    pub(super) fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Staging must measure its stored manifest on the same target that
    /// verified the capture. A session mapping cannot stand in for readback.
    #[cfg(unix)]
    pub(super) fn into_installation(self) -> (Descriptor, PreparedTemplate, Arc<WasmSandbox>) {
        (self.descriptor, self.product, self.engine)
    }

    #[cfg(feature = "development")]
    pub(super) fn into_session(self) -> (Descriptor, PreparedTemplate, RestoredImage) {
        (self.descriptor, self.product, self.template)
    }
}

pub(super) struct ExecutableLoader<Source> {
    source: Source,
}

impl ExecutableLoader<ApplicationPlan> {
    pub(super) fn preparation(plan: ApplicationPlan) -> Self {
        Self { source: plan }
    }

    /// A descriptor alone cannot authorize preparation. Match the
    /// record, its settings and the inputs of the bound plan.
    pub(super) fn load(
        &self,
        descriptor: &Descriptor,
        record: PreparationRecord,
    ) -> Result<PreparationInputs<ApplicationPlan>, ArtifactError> {
        self.check_preparation(descriptor, &record)?;
        Ok(PreparationInputs {
            owner: record.descriptor.owner,
            policy: record.descriptor.policy,
            condition: record.descriptor.condition,
            settings: record.settings,
            bundle: self.source.clone(),
        })
    }

    /// Publication rechecks the frozen record without issuing another
    /// set of preparation inputs.
    pub(super) fn check_preparation(
        &self,
        descriptor: &Descriptor,
        record: &PreparationRecord,
    ) -> Result<(), ArtifactError> {
        let plan = &self.source;
        record
            .settings
            .preparation_grant(&descriptor.owner, &descriptor.condition.revision)?;
        if &record.descriptor != descriptor || descriptor.template.is_some() {
            return Err(ArtifactError::Conflict);
        }
        let expected = plan
            .condition(&record.settings, descriptor.condition.record_version)
            .map_err(|_| ArtifactError::Corrupt)?;
        if descriptor.condition != expected {
            return Err(ArtifactError::Conflict);
        }
        Ok(())
    }

    /// Load an optional cached application for the same baseline and
    /// frozen inputs. Publication still belongs to the calling store.
    #[cfg(feature = "development")]
    pub(super) async fn project(
        &self,
        layers: Arc<ProjectLayers>,
        expected: &PublicationCondition,
    ) -> Result<Option<(RestoredImage, [u8; 32])>, ArtifactError> {
        let plan = self.source.clone();
        let hit = tokio::task::spawn_blocking(move || layers.load(&plan))
            .await
            .map_err(|_| ArtifactError::Unavailable)??;
        if let Some((template, _)) = &hit {
            self.verify(template, expected)?;
        }
        Ok(hit)
    }

    /// Decode only the immutable output paired with this verified
    /// mapping. A repeated publication must still prove its contents.
    pub(super) async fn capture(
        &self,
        payload: ApplicationCapture,
        descriptor: Descriptor,
    ) -> Result<VerifiedOutput, ArtifactError> {
        let (output, template) = payload.into_parts();
        self.verify(&template, &descriptor.condition)?;
        let engine = self.source.sandbox().clone();
        let baseline = self.source.baseline().cloned();
        let identity = template.prepared_identity();
        tokio::task::spawn_blocking(move || {
            let product = engine
                .decode_capture(&output, identity, baseline.as_ref())
                .map_err(read_error)?;
            let digest = product.manifest_sha256().map_err(read_error)?;
            Ok(VerifiedOutput {
                descriptor,
                product,
                #[cfg(unix)]
                engine,
                #[cfg(feature = "development")]
                template,
                digest,
            })
        })
        .await
        .map_err(|_| ArtifactError::Unavailable)?
    }

    fn verify(
        &self,
        template: &RestoredImage,
        expected: &PublicationCondition,
    ) -> Result<(), ArtifactError> {
        if !template.matches_application(expected, self.source.baseline()) {
            return Err(ArtifactError::Corrupt);
        }
        Ok(())
    }

    #[cfg(feature = "development")]
    pub(super) fn session(
        &self,
        layers: &ProjectLayers,
        mut lease: TemplateLease<RestoredImage>,
    ) -> Result<ImageLease, ArtifactError> {
        layers.pin(&mut lease.image);
        if let Some(baseline) = self.source.baseline() {
            lease.image.retain_storage(Arc::new(baseline.clone()));
        }
        ServingTemplate::prepared(lease, self.source.sandbox().clone(), None)
    }
}
