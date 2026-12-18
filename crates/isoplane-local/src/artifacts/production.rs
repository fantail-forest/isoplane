//! A single authorized revision. The catalog owns binding, the writer owns
//! durability, and only this handle can connect a private capture to both.
use super::loader::ExecutableLoader;
#[cfg(unix)]
use super::writer::ArtifactWriter;
use super::{
    baseline::read_error,
    project::ProjectLayers,
    store::{Image, ImageLease},
    LocalArtifactStore,
};
#[cfg(unix)]
use crate::catalog::DeploymentPin;
use crate::catalog::{LocalApplicationCatalog, RevisionMetadata};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, Revision, RuntimeVersion},
    lifecycle::{PublicationCondition, SettingsDigest, TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::{ApplicationMetadataSource, Descriptor},
    application_secret_source::SettingsSnapshot,
    artifact_manager::{
        ArtifactError, ArtifactManager, Capture, Executable, PreparationInputs, TemplateLease,
    },
};
use isoplane_sandbox::wasm_sandbox::{
    ActivationImage, ApplicationCapture, ApplicationPlan, PreparedTemplate, ServingTemplate,
    TemplateImage,
};
use std::sync::Arc;
use tokio::sync::Mutex;

enum Target {
    Project(Arc<ProjectLayers>),
    #[cfg(unix)]
    Installation {
        loader: Arc<ExecutableLoader>,
        writer: Arc<ArtifactWriter>,
    },
}

struct Publication {
    lease: Arc<ImageLease>,
    #[cfg(unix)]
    pin: Option<DeploymentPin>,
}

enum State {
    #[cfg(unix)]
    Staged(Box<InstallationInput>),
    Open(Box<BoundInputs>),
    Released,
}

impl State {
    fn open(&mut self) -> Result<&mut BoundInputs, ArtifactError> {
        match self {
            Self::Open(inputs) => Ok(inputs),
            _ => Err(ArtifactError::Denied),
        }
    }
}

/// The producer owns inputs and its exclusive lock only until handoff.
/// Keeping an exhausted capability cannot pin the next installation.
pub(crate) struct Production {
    state: Mutex<State>,
}

struct BoundInputs {
    catalog: LocalApplicationCatalog<RevisionMetadata>,
    plan: ApplicationPlan,
    target: Target,
    publication: Option<Publication>,
}

#[cfg(unix)]
mod installation;
#[cfg(unix)]
pub(crate) use installation::InstallationInput;

type Product = Executable<Image, ApplicationPlan>;

/// Only the preparation lifecycle can use the bound plan and accept a capture.
pub type PreparationArtifacts = dyn ArtifactManager<Image, ApplicationPlan, ApplicationCapture>;

/// Retain the handoff right while the engine prepares one project revision.
pub struct ProjectPreparation {
    provider: Arc<LocalArtifactStore<Production>>,
}

/// Keep the verified backing live through registration. The serving engine
/// has no access to project inputs or the right to publish a second capture.
pub struct ProjectPublication {
    reader: Arc<dyn ArtifactManager<Image>>,
    lease: Arc<ImageLease>,
}

impl ProjectPublication {
    pub fn artifacts(&self) -> Arc<dyn ArtifactManager<Image>> {
        self.reader.clone()
    }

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
    mut plan: ApplicationPlan,
) -> Result<ProjectPreparation, ArtifactError> {
    settings.authorize(&owner, settings.revision())?;
    if plan.base.baseline().is_none() {
        return Err(ArtifactError::Incompatible);
    }
    let storage = ProjectLayers::reserve(&plan.storage)?;
    plan.storage = storage.directory().to_owned();
    let identity = plan
        .bundle
        .identity(settings.configuration())
        .map_err(|_| ArtifactError::Corrupt)?;
    // SAFETY: the caller established this private cache's native provenance.
    let target = Target::Project(Arc::new(unsafe { ProjectLayers::new(storage, identity) }));
    let condition = plan
        .condition(&settings, 1)
        .map_err(|_| ArtifactError::Corrupt)?;
    let catalog = LocalApplicationCatalog::session_revision(owner, policy, condition, settings)?;
    let inputs = BoundInputs {
        catalog,
        plan,
        target,
        publication: None,
    };
    Ok(ProjectPreparation {
        provider: Arc::new(LocalArtifactStore(Production {
            state: Mutex::new(State::Open(Box::new(inputs))),
        })),
    })
}

impl ProjectPreparation {
    pub fn artifacts(&self) -> Arc<PreparationArtifacts> {
        self.provider.clone()
    }

    /// Bind a session-only lease into the serving reader. That reader
    /// never gains permission to read inputs or call publish.
    pub async fn handoff(
        self,
        expected: &TemplateReference,
    ) -> Result<ProjectPublication, ArtifactError> {
        let mut state = self.provider.0.state.lock().await;
        let access = state.open()?;
        if !matches!(access.target, Target::Project(_)) {
            return Err(ArtifactError::Denied);
        }
        let publication = access.publication.as_ref().ok_or(ArtifactError::Missing)?;
        let lease = &publication.lease;
        if &lease.reference != expected || expected.scope != TemplateScope::Session {
            return Err(ArtifactError::Conflict);
        }
        let reader = Arc::new(LocalArtifactStore::session(lease)?);
        let lease = lease.clone();
        *state = State::Released;
        Ok(ProjectPublication { reader, lease })
    }
}

impl LocalArtifactStore<Production> {
    #[cfg(unix)]
    pub(crate) fn producer(installation: InstallationInput) -> Self {
        Self(Production {
            state: Mutex::new(State::Staged(Box::new(installation))),
        })
    }

    /// Transfer the verified output once. The issuing producer lock must
    /// still be held. The installed backing then follows its selection pin.
    #[cfg(unix)]
    pub(crate) async fn take_publication(
        &self,
        expected: &TemplateReference,
    ) -> Result<DeploymentPin, ArtifactError> {
        let mut state = self.0.state.lock().await;
        let access = state.open()?;
        if !matches!(access.target, Target::Installation { .. }) {
            return Err(ArtifactError::Denied);
        }
        let publication = access.publication.as_mut().ok_or(ArtifactError::Missing)?;
        if &publication.lease.reference != expected || expected.scope != TemplateScope::Installation
        {
            return Err(ArtifactError::Conflict);
        }
        let pin = publication.pin.take().ok_or(ArtifactError::Missing)?;
        *state = State::Released;
        Ok(pin)
    }
}

impl BoundInputs {
    async fn session(
        &self,
        layers: &ProjectLayers,
        descriptor: Descriptor,
        mut template: TemplateImage,
        digest: [u8; 32],
    ) -> Result<Publication, ArtifactError> {
        let condition = descriptor.condition;
        if !template.matches_application(&condition, self.plan.base.baseline()) {
            return Err(ArtifactError::Corrupt);
        }
        let reference = TemplateReference {
            revision: condition.revision.clone(),
            runtime: condition.runtime.clone(),
            scope: TemplateScope::Session,
            settings: SettingsDigest(condition.settings.0),
            manifest_sha256: digest,
        };
        self.catalog
            .commit_template(condition, reference.clone())
            .await?;
        let grant = self
            .catalog
            .host_grant(&reference.revision, &reference)
            .await?;
        layers.pin(&mut template);
        if let Some(base) = self.plan.base.baseline() {
            template.retain_storage(Arc::new(base.clone()))
        }
        let image = Arc::new(ActivationImage::new(
            self.plan.base.sandbox().clone(),
            template,
            reference.revision.clone(),
        ));
        Ok(Publication {
            lease: Arc::new(ServingTemplate::prepared(TemplateLease {
                reference,
                owner: descriptor.owner,
                policy: descriptor.policy,
                grant,
                tier: CodeTier::Fast,
                image,
            })?),
            #[cfg(unix)]
            pin: None,
        })
    }

    async fn write(
        &self,
        inputs: PreparationInputs<ApplicationPlan>,
        product: PreparedTemplate,
        template: TemplateImage,
        digest: [u8; 32],
    ) -> Result<Publication, ArtifactError> {
        let descriptor = Descriptor {
            owner: inputs.owner,
            policy: inputs.policy,
            condition: inputs.condition,
            template: None,
        };
        match &self.target {
            Target::Project(layers) => {
                let writer = layers.clone();
                tokio::task::spawn_blocking(move || writer.keep(product))
                    .await
                    .map_err(|_| ArtifactError::Unavailable)?;
                self.session(layers, descriptor, template, digest).await
            }
            #[cfg(unix)]
            Target::Installation { writer, loader } => {
                let writer = writer.clone();
                let expected = descriptor.condition.clone();
                let pin = tokio::task::spawn_blocking(move || {
                    let mut staged = writer.stage(product, &inputs.bundle, &descriptor)?;
                    let digest = crate::settings::SettingsCapture::seal(
                        &inputs.settings,
                        staged.seal_target(),
                    )?;
                    writer.finish(staged, digest)
                })
                .await
                .map_err(|_| ArtifactError::Unavailable)??;
                let lease =
                    LocalArtifactStore::readback(loader, pin.readback().registration()).await?;
                if lease.reference.manifest_sha256 != digest
                    || pin.receipt().condition() != expected
                {
                    return Err(ArtifactError::Corrupt);
                }
                self.catalog
                    .commit_template(expected, lease.reference.clone())
                    .await?;
                Ok(Publication {
                    lease: Arc::new(lease),
                    pin: Some(pin),
                })
            }
        }
    }
}

#[async_trait::async_trait]
impl ArtifactManager<Image, ApplicationPlan, ApplicationCapture>
    for LocalArtifactStore<Production>
{
    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Product, ArtifactError> {
        let mut state = self.0.state.lock().await;
        // A failed or cancelled first read leaves the staged inputs available
        // for another attempt. Successful binding releases the staging record.
        #[cfg(unix)]
        if let State::Staged(staged) = &*state {
            let access = staged.bind(revision, runtime).await?;
            *state = State::Open(Box::new(access));
        }
        let access = state.open()?;
        let descriptor = access.catalog.describe(revision).await?;
        if &descriptor.condition.runtime != runtime {
            return Err(ArtifactError::Incompatible);
        }
        if let Some(publication) = &access.publication {
            if descriptor.template.as_ref() != Some(&publication.lease.reference) {
                return Err(ArtifactError::Corrupt);
            }
            publication.lease.verify(revision, runtime)?;
            return Ok(Executable::Ready(publication.lease.clone()));
        }
        let record = access.catalog.preparation(revision).await?;
        let inputs = ExecutableLoader::preparation(&access.plan, &descriptor, record)?;
        match &access.target {
            Target::Project(layers) => {
                let plan = access.plan.clone();
                let reader = layers.clone();
                let hit = tokio::task::spawn_blocking(move || reader.load(&plan))
                    .await
                    .map_err(|_| ArtifactError::Unavailable)??;
                if let Some((template, digest)) = hit {
                    let publication = access.session(layers, descriptor, template, digest).await?;
                    let lease = publication.lease.clone();
                    access.publication = Some(publication);
                    return Ok(Executable::Ready(lease));
                }
            }
            #[cfg(unix)]
            Target::Installation { .. } => {}
        }
        Ok(Executable::Inputs(Box::new(inputs)))
    }

    async fn publish(
        &self,
        capture: Capture<ApplicationCapture>,
        expected: PublicationCondition,
    ) -> Result<TemplateReference, ArtifactError> {
        let mut state = self.0.state.lock().await;
        let access = state.open()?;
        let descriptor = access.catalog.describe(&capture.revision).await?;
        if expected != descriptor.condition || capture.runtime != expected.runtime {
            return Err(ArtifactError::Conflict);
        }
        let (output, template) = capture.payload.into_parts();
        if !template.matches_application(&expected, access.plan.base.baseline()) {
            return Err(ArtifactError::Corrupt);
        }
        let plan = access.plan.clone();
        let identity = template.prepared_identity().ok_or(ArtifactError::Corrupt)?;
        let product = tokio::task::spawn_blocking(move || {
            output
                .decode(plan.base.sandbox(), identity, plan.base.baseline())
                .map_err(read_error)
        })
        .await
        .map_err(|_| ArtifactError::Unavailable)??;
        let digest = product.manifest_sha256().map_err(read_error)?;
        if let Some(winner) = &access.publication {
            let reference = &winner.lease.reference;
            if digest != reference.manifest_sha256 {
                return Err(ArtifactError::Conflict);
            }
            access
                .catalog
                .commit_template(expected, reference.clone())
                .await?;
            return Ok(reference.clone());
        }
        let record = access.catalog.preparation(&capture.revision).await?;
        let inputs = ExecutableLoader::preparation(&access.plan, &descriptor, record)?;
        let publication = access.write(inputs, product, template, digest).await?;
        let reference = publication.lease.reference.clone();
        access.publication = Some(publication);
        Ok(reference)
    }
}
