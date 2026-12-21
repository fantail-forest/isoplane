//! A project revision publishes only a live lease. Its private cache can
//! supply a verified application layer before initialization is requested.
use super::{
    BoundInputs, Destination, ExecutableLoader, LocalArtifactStore, PreparationArtifacts,
    Production, Publication, VerifiedOutput,
};
use crate::artifacts::{
    project::ProjectLayers,
    store::{Image, ImageLease, ProjectImage},
};
use isoplane_contracts::{
    config::AppManifest,
    identity::CodeTier,
    lifecycle::{TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::Descriptor,
    application_secret_source::SettingsSnapshot,
    artifact_manager::{ArtifactError, ArtifactManager, PreparationInputs, TemplateLease},
};
use isoplane_sandbox::wasm_sandbox::{
    ApplicationBase, ApplicationBundle, ApplicationPlan, RestoredImage, RuntimeImage,
};
use std::sync::Arc;

struct Project {
    inputs: BoundInputs,
    layers: Arc<ProjectLayers>,
}

/// Retain the handoff right while the engine prepares one project revision.
pub struct ProjectPreparation {
    provider: Arc<LocalArtifactStore<Production<Project>>>,
}

/// Keep the verified backing live through registration. The serving engine
/// has no access to project inputs or the right to publish a second capture.
pub struct ProjectPublication {
    reader: Arc<dyn ArtifactManager<Image>>,
    lease: Arc<ImageLease>,
}

impl ProjectPublication {
    /// A reader for just this revision. Keep the publication until registration succeeds.
    pub fn artifacts(&self) -> Arc<dyn ArtifactManager<Image>> {
        self.reader.clone()
    }

    /// Verified reference to present at registration.
    pub fn template(&self) -> &TemplateReference {
        &self.lease.reference
    }
}

/// Open one revision for local preparation with no installation authority.
///
/// # Safety
/// The user-private project layer cache must be populated only by the
/// controlled local producer, never by files from an application.
pub unsafe fn project(
    owner: String,
    policy: AppManifest,
    settings: SettingsSnapshot,
    bundle: ApplicationBundle,
    base: RuntimeImage,
    cache: &std::path::Path,
) -> Result<ProjectPreparation, ArtifactError> {
    settings.authorize(&owner, settings.revision())?;
    let storage = ProjectLayers::reserve(cache)?;
    let identity = bundle
        .identity(settings.configuration())
        .map_err(|_| ArtifactError::Corrupt)?;
    let plan = ApplicationPlan::new(
        bundle,
        ApplicationBase::Shared(base),
        storage.directory().to_owned(),
    );
    // SAFETY: the caller established this private cache's native provenance.
    let layers = Arc::new(unsafe { ProjectLayers::new(storage, identity) });
    let condition = plan
        .condition(&settings, 1)
        .map_err(|_| ArtifactError::Corrupt)?;
    let catalog = crate::catalog::session_revision(owner, policy, condition, settings)?;
    let inputs = BoundInputs {
        catalog,
        loader: ExecutableLoader::preparation(plan),
    };
    Ok(ProjectPreparation {
        provider: LocalArtifactStore::producer(Project { inputs, layers }),
    })
}

impl ProjectPreparation {
    /// Allow the engine to prepare this project revision and publish its result.
    pub fn artifacts(&self) -> Arc<PreparationArtifacts> {
        self.provider.clone()
    }

    /// Bind a session-only lease into the serving reader. That reader
    /// never gains permission to read inputs or call publish.
    pub async fn handoff(
        self,
        expected: &TemplateReference,
    ) -> Result<ProjectPublication, ArtifactError> {
        let Publication { lease, proof } = self.provider.handoff(expected).await?;
        Ok(ProjectPublication {
            reader: Arc::new(proof),
            lease,
        })
    }
}

/// The verified session reader is the only proof a project may hand off.
/// It cannot be presented to an installation for selection.
type SessionReader = LocalArtifactStore<ProjectImage>;

impl Project {
    async fn session(
        &self,
        descriptor: Descriptor,
        template: RestoredImage,
        digest: [u8; 32],
    ) -> Result<Publication<SessionReader>, ArtifactError> {
        let condition = descriptor.condition;
        let reference = TemplateReference {
            revision: condition.revision.clone(),
            runtime: condition.runtime.clone(),
            scope: TemplateScope::Session,
            settings: condition.settings.session_digest(),
            manifest_sha256: digest,
        };
        self.inputs
            .catalog
            .commit_template(condition, reference.clone())
            .await?;
        let grant = self
            .inputs
            .catalog
            .host_grant(&reference.revision, &reference)
            .await?;
        let lease = Arc::new(self.inputs.loader.session(
            &self.layers,
            TemplateLease {
                reference,
                owner: descriptor.owner,
                policy: descriptor.policy,
                grant,
                tier: CodeTier::Fast,
                image: template,
            },
        )?);
        Ok(Publication {
            proof: LocalArtifactStore::session(&lease)?,
            lease,
        })
    }
}

#[async_trait::async_trait]
impl Destination for Project {
    type Proof = SessionReader;
    const SCOPE: TemplateScope = TemplateScope::Session;

    fn bound(&self) -> Result<&BoundInputs, ArtifactError> {
        Ok(&self.inputs)
    }

    async fn cached(
        &self,
        descriptor: Descriptor,
    ) -> Result<Option<Publication<SessionReader>>, ArtifactError> {
        let hit = self
            .inputs
            .loader
            .project(self.layers.clone(), &descriptor.condition)
            .await?;
        let Some((template, digest)) = hit else {
            return Ok(None);
        };
        self.session(descriptor, template, digest).await.map(Some)
    }

    async fn write(
        &self,
        _inputs: PreparationInputs<ApplicationPlan>,
        output: VerifiedOutput,
    ) -> Result<Publication<SessionReader>, ArtifactError> {
        let VerifiedOutput {
            descriptor,
            product,
            template,
            digest,
        } = output;
        let writer = self.layers.clone();
        tokio::task::spawn_blocking(move || writer.keep(product))
            .await
            .map_err(|_| ArtifactError::Unavailable)?;
        self.session(descriptor, template, digest).await
    }
}
