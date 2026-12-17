//! A single authorized revision. The catalog owns binding, the writer owns
//! durability, and only this handle can connect a private capture to both.
use super::{
    baseline::read_error,
    project::ProjectLayers,
    store::{Image, ImageLease},
    LocalArtifactStore,
};
#[cfg(unix)]
use super::{loader::ExecutableLoader, writer::ArtifactWriter};
#[cfg(unix)]
use crate::catalog::DeploymentPin;
use crate::catalog::{LocalApplicationCatalog, RevisionMetadata};
use isoplane_contracts::{
    config::AppManifest,
    identity::{CodeTier, Revision, RuntimeVersion},
    lifecycle::{PublicationCondition, SettingsDigest, TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::{ApplicationMetadataSource, PreparationRecord},
    application_secret_source::SettingsSnapshot,
    artifact_manager::{ArtifactError, ArtifactManager, Capture, Executable, PreparationInputs},
};
use isoplane_sandbox::wasm_sandbox::{
    image::{
        application::{ApplicationCapture, ApplicationPlan},
        format::PreparedTemplate,
        ActivationImage,
    },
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
    Pending,
    Published(Box<Publication>),
    Released,
}

/// Possession authorizes exactly this descriptor and its pinned inputs.
/// No selection proofs, route table or serving registrations are accessible.
pub struct Production {
    initialized: tokio::sync::OnceCell<BoundInputs>,
    #[cfg(unix)]
    installation: Option<InstallationInput>,
    state: Mutex<State>,
}

struct BoundInputs {
    catalog: LocalApplicationCatalog<RevisionMetadata>,
    plan: ApplicationPlan,
    target: Target,
}

#[cfg(unix)]
mod installation;
#[cfg(unix)]
pub(crate) use installation::InstallationInput;

type Product = Executable<Image, ApplicationPlan>;

impl LocalArtifactStore<Production> {
    /// # Safety
    /// The user-private project layer cache must be populated only by the
    /// controlled local producer, never by files from an application.
    pub unsafe fn project(
        owner: String,
        policy: AppManifest,
        settings: SettingsSnapshot,
        mut plan: ApplicationPlan,
    ) -> Result<Self, ArtifactError> {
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
        let inputs = Self::authorized(owner, policy, settings, plan, target)?;
        Ok(Self(Production {
            initialized: tokio::sync::OnceCell::new_with(Some(inputs)),
            #[cfg(unix)]
            installation: None,
            state: Mutex::new(State::Pending),
        }))
    }

    #[cfg(unix)]
    pub(crate) fn producer(installation: InstallationInput) -> Self {
        Self(Production {
            initialized: tokio::sync::OnceCell::new(),
            installation: Some(installation),
            state: Mutex::new(State::Pending),
        })
    }

    async fn bound(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<&BoundInputs, ArtifactError> {
        let inputs = self
            .0
            .initialized
            .get_or_try_init(|| async {
                #[cfg(unix)]
                {
                    let staged = self.0.installation.as_ref().ok_or(ArtifactError::Denied)?;
                    staged.bind(revision, runtime).await
                }
                #[cfg(not(unix))]
                {
                    Err(ArtifactError::Denied)
                }
            })
            .await?;
        if inputs.plan.bundle.runtime.policy.runtime != *runtime {
            return Err(ArtifactError::Incompatible);
        }
        if inputs.catalog.describe(revision).await?.condition.revision != *revision {
            return Err(ArtifactError::Denied);
        }
        Ok(inputs)
    }

    fn authorized(
        owner: String,
        policy: AppManifest,
        settings: SettingsSnapshot,
        plan: ApplicationPlan,
        target: Target,
    ) -> Result<BoundInputs, ArtifactError> {
        // A local revision is immutable, so its creation is the only record version.
        let condition = plan
            .condition(&settings, 1)
            .map_err(|_| ArtifactError::Corrupt)?;
        let scope = match &target {
            Target::Project(_) => TemplateScope::Session,
            #[cfg(unix)]
            Target::Installation { .. } => TemplateScope::Installation,
        };
        let catalog =
            LocalApplicationCatalog::production(owner, policy, condition, settings, scope)?;
        Ok(BoundInputs {
            catalog,
            plan,
            target,
        })
    }

    /// Transfer the verified output once. The issuing producer lock must
    /// still be held. The installed backing then follows its selection pin.
    #[cfg(unix)]
    pub(crate) async fn take_publication(
        &self,
        expected: &TemplateReference,
    ) -> Result<DeploymentPin, ArtifactError> {
        if !matches!(
            self.0.initialized.get().map(|source| &source.target),
            Some(Target::Installation { .. })
        ) {
            return Err(ArtifactError::Denied);
        }
        let mut state = self.0.state.lock().await;
        let State::Published(publication) = &mut *state else {
            return Err(ArtifactError::Missing);
        };
        if &publication.lease.reference != expected || expected.scope != TemplateScope::Installation
        {
            return Err(ArtifactError::Conflict);
        }
        let pin = publication.pin.take().ok_or(ArtifactError::Missing)?;
        *state = State::Released;
        Ok(pin)
    }

    /// Bind a session-only lease into the serving reader. That reader
    /// never gains permission to read inputs or call publish.
    pub async fn handoff(
        &self,
        reader: &LocalArtifactStore,
        expected: &TemplateReference,
    ) -> Result<Arc<ImageLease>, ArtifactError> {
        if !matches!(
            self.0.initialized.get().map(|source| &source.target),
            Some(Target::Project(_))
        ) {
            return Err(ArtifactError::Denied);
        }
        let mut state = self.0.state.lock().await;
        let State::Published(publication) = &*state else {
            return Err(ArtifactError::Missing);
        };
        let lease = &publication.lease;
        if &lease.reference != expected || expected.scope != TemplateScope::Session {
            return Err(ArtifactError::Conflict);
        }
        let bound = reader.bind_session(ImageLease {
            reference: expected.clone(),
            owner: lease.owner.clone(),
            policy: lease.policy.clone(),
            grant: lease.grant.clone(),
            tier: lease.tier,
            image: lease.image.clone(),
        })?;
        *state = State::Released;
        Ok(bound)
    }
}

impl BoundInputs {
    async fn session(
        &self,
        layers: &ProjectLayers,
        record: PreparationRecord,
        mut template: TemplateImage,
        digest: [u8; 32],
    ) -> Result<Publication, ArtifactError> {
        let descriptor = record.descriptor;
        let condition = descriptor.condition;
        if !template.matches_application(&condition, self.plan.base.baseline()) {
            return Err(ArtifactError::Corrupt);
        }
        let reference = TemplateReference {
            revision: condition.revision.clone(),
            runtime: condition.runtime.clone(),
            scope: TemplateScope::Session,
            settings: SettingsDigest(record.settings.epoch().0),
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
            lease: Arc::new(ImageLease {
                reference,
                owner: descriptor.owner,
                policy: descriptor.policy,
                grant,
                tier: CodeTier::Fast,
                image,
            }),
            #[cfg(unix)]
            pin: None,
        })
    }

    async fn inputs(&self, revision: &Revision) -> Result<PreparationRecord, ArtifactError> {
        let record = self.catalog.preparation(revision).await?;
        let descriptor = &record.descriptor;
        record.settings.authorize(&descriptor.owner, revision)?;
        let expected = self
            .plan
            .condition(&record.settings, descriptor.condition.record_version)
            .map_err(|_| ArtifactError::Corrupt)?;
        if descriptor.condition != expected || descriptor.template.is_some() {
            return Err(ArtifactError::Conflict);
        }
        Ok(record)
    }

    async fn write(
        &self,
        record: PreparationRecord,
        product: PreparedTemplate,
        template: TemplateImage,
        digest: [u8; 32],
    ) -> Result<Publication, ArtifactError> {
        match &self.target {
            Target::Project(layers) => {
                let writer = layers.clone();
                tokio::task::spawn_blocking(move || writer.keep(product))
                    .await
                    .map_err(|_| ArtifactError::Unavailable)?;
                self.session(layers, record, template, digest).await
            }
            #[cfg(unix)]
            Target::Installation { writer, loader } => {
                let writer = writer.clone();
                let plan = self.plan.clone();
                let expected = record.descriptor.condition.clone();
                let pin = tokio::task::spawn_blocking(move || {
                    let mut staged = writer.stage(product, &plan, &record.descriptor)?;
                    let digest = crate::settings::SettingsCapture::seal(
                        &record.settings,
                        staged.seal_target(),
                    )?;
                    writer.finish(staged, digest)
                })
                .await
                .map_err(|_| ArtifactError::Unavailable)??;
                let lease = LocalArtifactStore::readback(loader, pin.readback()).await?;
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
        if matches!(*state, State::Released) {
            return Err(ArtifactError::Denied);
        }
        let access = self.bound(revision, runtime).await?;
        let descriptor = access.catalog.describe(revision).await?;
        if &descriptor.condition.runtime != runtime {
            return Err(ArtifactError::Incompatible);
        }
        match &*state {
            State::Published(publication) => {
                if descriptor.template.as_ref() != Some(&publication.lease.reference) {
                    return Err(ArtifactError::Corrupt);
                }
                publication.lease.verify(revision, runtime)?;
                return Ok(Executable::Ready(publication.lease.clone()));
            }
            State::Released => return Err(ArtifactError::Denied),
            State::Pending => {}
        }
        let record = access.inputs(revision).await?;
        match &access.target {
            Target::Project(layers) => {
                let plan = access.plan.clone();
                let reader = layers.clone();
                let hit = tokio::task::spawn_blocking(move || reader.load(&plan))
                    .await
                    .map_err(|_| ArtifactError::Unavailable)??;
                if let Some((template, digest)) = hit {
                    let publication = access.session(layers, record, template, digest).await?;
                    let lease = publication.lease.clone();
                    *state = State::Published(Box::new(publication));
                    return Ok(Executable::Ready(lease));
                }
            }
            #[cfg(unix)]
            Target::Installation { .. } => {}
        }
        Ok(Executable::Inputs(Box::new(PreparationInputs {
            owner: record.descriptor.owner,
            policy: record.descriptor.policy,
            condition: record.descriptor.condition,
            settings: record.settings,
            bundle: access.plan.clone(),
        })))
    }

    async fn publish(
        &self,
        capture: Capture<ApplicationCapture>,
        expected: PublicationCondition,
    ) -> Result<TemplateReference, ArtifactError> {
        let mut state = self.0.state.lock().await;
        let access = self.0.initialized.get().ok_or(ArtifactError::Denied)?;
        let descriptor = access.catalog.describe(&capture.revision).await?;
        if matches!(*state, State::Released) {
            return Err(ArtifactError::Denied);
        }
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
        if let State::Published(winner) = &*state {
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
        let record = access.inputs(&capture.revision).await?;
        let publication = access.write(record, product, template, digest).await?;
        let reference = publication.lease.reference.clone();
        *state = State::Published(Box::new(publication));
        Ok(reference)
    }
}
