//! Only an authorized preparation read can issue a base. This binding
//! retains the producer lock throughout compilation and durable staging.
use super::{
    ArtifactError, BoundInputs, Destination, ExecutableLoader, LocalArtifactStore,
    PreparationArtifacts, Production, Publication, VerifiedOutput,
};
use crate::artifacts::DeploymentPin;
use crate::artifacts::{loader::InstalledLoader, writer::ArtifactWriter};
use crate::{
    artifacts::{release::InstalledRelease, LocalBaselineCache, RuntimeProvision},
    catalog::StagedRecord,
};
use isoplane_contracts::identity::{Revision, RuntimeVersion};
use isoplane_contracts::lifecycle::{TemplateReference, TemplateScope};
use isoplane_providers::application_secret_source::{SettingsError, SettingsSnapshot};
use isoplane_providers::artifact_manager::{read_pinned, PreparationInputs};
use isoplane_sandbox::wasm_sandbox::{
    ApplicationBase, ApplicationBundle, ApplicationPlan, WasmSandbox,
};
use std::sync::Arc;

mod target;
pub use target::InstallationRequest;

pub(crate) struct InstallationInput {
    record: StagedRecord,
    engine: Arc<WasmSandbox>,
    provision: RuntimeProvision,
    settings: SettingsSnapshot,
    bundle: ApplicationBundle,
}

impl InstallationInput {
    async fn bind(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Installed, ArtifactError> {
        let descriptor = self.record.descriptor();
        let directory = self.record.registry()?;
        let registry = directory.path();
        if descriptor.condition.revision != *revision {
            return Err(ArtifactError::Denied);
        }
        self.settings.authorize(&descriptor.owner, revision)?;
        if descriptor.condition.runtime != *runtime
            || self.bundle.runtime.policy.runtime != *runtime
        {
            return Err(ArtifactError::Incompatible);
        }
        let (base, stored) = if runtime.shared_runtime_sdk_version().is_some() {
            // SAFETY: DeploymentInstallation::begin requires a protected
            // trusted installation. This request retains the producer lock.
            let cache = unsafe {
                LocalBaselineCache::installed(self.engine.clone(), registry, self.provision.clone())
            }?;
            let (lease, stored) = cache.acquire(self.bundle.baseline()).await?;
            (ApplicationBase::Shared(lease.image), stored)
        } else {
            (self.whole().await?, None)
        };
        let (storage, release) = match &self.provision {
            #[cfg(feature = "local-build")]
            RuntimeProvision::Local(compiler) => (compiler.directory().to_owned(), None),
            RuntimeProvision::Released(authority) => (
                registry.to_owned(),
                Some(InstalledRelease::at(registry, authority.clone())),
            ),
        };
        let plan = ApplicationPlan {
            base,
            storage,
            bundle: self.bundle.clone(),
        };
        // SAFETY: preparation readback opens only the private registry
        // bound at begin. A bundle supplies no location or native bytes.
        let loader = unsafe {
            ExecutableLoader::installed(
                directory,
                &descriptor.owner,
                self.engine.clone(),
                isoplane_sandbox::wasm_sandbox::NativeLoad::VerifyPublication,
                release
                    .map(|policy| (descriptor.policy.name.clone(), policy))
                    .into_iter()
                    .collect(),
            )
        }?;
        let writer = ArtifactWriter::new(self.record.producer(), stored);
        let condition = plan
            .condition(&self.settings, descriptor.condition.record_version)
            .map_err(|_| ArtifactError::Corrupt)?;
        let catalog =
            crate::catalog::staged_revision(&self.record, &condition, self.settings.clone())?;
        Ok(Installed {
            inputs: BoundInputs {
                catalog,
                loader: ExecutableLoader::preparation(plan),
            },
            loader: Arc::new(loader),
            writer: Arc::new(writer),
        })
    }

    async fn whole(&self) -> Result<ApplicationBase, ArtifactError> {
        #[cfg(not(feature = "rust-guests"))]
        {
            Err(ArtifactError::Incompatible)
        }
        #[cfg(feature = "rust-guests")]
        {
            let RuntimeProvision::Local(compiler) = self.provision.clone() else {
                return Err(ArtifactError::Denied);
            };
            let engine = self.engine.clone();
            let source = self.bundle.runtime.clone();
            tokio::task::spawn_blocking(move || {
                let admitted = engine
                    .admit_module(source.module, &source.policy)
                    .map_err(|_| ArtifactError::Incompatible)?;
                let image = compiler.application(&engine, &admitted).map_err(|error| {
                    tracing::warn!(%error,"self-contained application compilation failed");
                    ArtifactError::Storage
                })?;
                Ok(ApplicationBase::Whole {
                    sandbox: engine,
                    code: image.code,
                    compiled: image.compilation.compiled(),
                })
            })
            .await
            .map_err(|_| ArtifactError::Unavailable)?
        }
    }
}

/// Only the installation holding the original lock can take a durable result.
pub(crate) struct InstallationPreparation(Arc<LocalArtifactStore<Production<Installation>>>);

impl InstallationPreparation {
    pub(crate) fn new(staged: InstallationInput) -> Self {
        Self(LocalArtifactStore::producer(Installation::Staged(
            Box::new(staged),
        )))
    }

    pub(crate) fn artifacts(&self) -> Arc<PreparationArtifacts> {
        self.0.clone()
    }

    pub(crate) async fn handoff(
        self,
        expected: &TemplateReference,
    ) -> Result<DeploymentPin, ArtifactError> {
        Ok(self.0.handoff(expected).await?.proof)
    }
}

enum Installation {
    Staged(Box<InstallationInput>),
    Bound(Box<Installed>),
}

struct Installed {
    inputs: BoundInputs,
    loader: Arc<InstalledLoader>,
    writer: Arc<ArtifactWriter>,
}

impl Installation {
    fn active(&self) -> Result<&Installed, ArtifactError> {
        match self {
            Self::Staged(_) => Err(ArtifactError::Denied),
            Self::Bound(active) => Ok(active),
        }
    }
}

#[async_trait::async_trait]
impl Destination for Installation {
    type Proof = DeploymentPin;
    const SCOPE: TemplateScope = TemplateScope::Installation;

    async fn bind(
        &mut self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<&BoundInputs, ArtifactError> {
        if let Self::Staged(staged) = self {
            // A cancelled or failed read leaves the staged inputs available.
            let active = staged.bind(revision, runtime).await?;
            *self = Self::Bound(Box::new(active));
        }
        self.bound()
    }

    fn bound(&self) -> Result<&BoundInputs, ArtifactError> {
        Ok(&self.active()?.inputs)
    }

    async fn write(
        &self,
        inputs: PreparationInputs<ApplicationPlan>,
        output: VerifiedOutput,
    ) -> Result<Publication<DeploymentPin>, ArtifactError> {
        let active = self.active()?;
        let writer = active.writer.clone();
        let VerifiedOutput {
            descriptor,
            product,
            template: _verified,
            digest,
        } = output;
        let expected = descriptor.condition.clone();
        let pin = tokio::task::spawn_blocking(move || {
            let mut staged = writer.stage(product, inputs.bundle.base.sandbox(), &descriptor)?;
            let digest =
                crate::settings::SettingsCapture::seal(&inputs.settings, staged.seal_target())
                    .map_err(|error| match error {
                        SettingsError::Unavailable => ArtifactError::Storage,
                        other => other.into(),
                    })?;
            writer.finish(staged, digest)
        })
        .await
        .map_err(|_| ArtifactError::Unavailable)??;
        // Retry the candidate read only. It keeps its original pin and
        // cannot repeat the write or follow a changed selection.
        let candidate = pin.readback().registration();
        let lease = read_pinned(
            || LocalArtifactStore::readback(&active.loader, candidate.clone()),
            tokio::time::sleep,
        )
        .await?;
        if lease.reference.manifest_sha256 != digest || pin.receipt().condition() != expected {
            return Err(ArtifactError::Corrupt);
        }
        active
            .inputs
            .catalog
            .commit_template(expected, lease.reference.clone())
            .await?;
        Ok(Publication {
            lease: Arc::new(lease),
            proof: pin,
        })
    }
}
