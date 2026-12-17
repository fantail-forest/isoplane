//! Only an authorized preparation read can issue a base. This binding
//! retains the producer lock throughout compilation and durable staging.
use super::{
    ArtifactError, ArtifactWriter, BoundInputs, ExecutableLoader, LocalApplicationCatalog, Target,
};
use crate::{
    artifacts::{release::InstalledRelease, LocalBaselineCache, RuntimeProvision},
    catalog::StagedRecord,
};
use isoplane_contracts::identity::{Revision, RuntimeVersion};
use isoplane_providers::application_secret_source::SettingsSnapshot;
use isoplane_sandbox::wasm_sandbox::{
    image::application::{ApplicationBase, ApplicationBundle, ApplicationPlan},
    WasmSandbox,
};
use std::sync::Arc;

pub(crate) struct InstallationInput {
    record: StagedRecord,
    engine: Arc<WasmSandbox>,
    provision: RuntimeProvision,
    settings: SettingsSnapshot,
    bundle: ApplicationBundle,
}

impl InstallationInput {
    pub(crate) fn new(
        record: StagedRecord,
        settings: SettingsSnapshot,
        bundle: ApplicationBundle,
        engine: Arc<WasmSandbox>,
        provision: RuntimeProvision,
    ) -> Self {
        Self {
            record,
            settings,
            bundle,
            engine,
            provision,
        }
    }

    pub(super) async fn bind(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<BoundInputs, ArtifactError> {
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
        let base = if runtime.shared_runtime_sdk_version().is_some() {
            // SAFETY: DeploymentInstallation::begin requires a protected
            // trusted installation. This request retains the producer lock.
            let cache = unsafe {
                LocalBaselineCache::installed(self.engine.clone(), registry, self.provision.clone())
            }?;
            let lease = cache.acquire(self.bundle.baseline()).await?;
            ApplicationBase::Shared(lease.image)
        } else {
            self.whole().await?
        };
        let (storage, release) = match &self.provision {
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
                isoplane_sandbox::wasm_sandbox::image::format::NativeLoad::VerifyPublication,
                release
                    .clone()
                    .map(|policy| (descriptor.policy.name.clone(), policy))
                    .into_iter()
                    .collect(),
            )
        }?;
        let writer = ArtifactWriter::new(self.record.producer(), release);
        let condition = plan
            .condition(&self.settings, descriptor.condition.record_version)
            .map_err(|_| ArtifactError::Corrupt)?;
        let catalog = LocalApplicationCatalog::staged_revision(
            &self.record,
            &condition,
            self.settings.clone(),
        )?;
        Ok(BoundInputs {
            catalog,
            plan,
            target: Target::Installation {
                loader: Arc::new(loader),
                writer: Arc::new(writer),
            },
            publication: None,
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
                let image = compiler
                    .load(&engine, admitted.compiler_input())
                    .map_err(|error| {
                        tracing::warn!(%error,"self-contained application compilation failed");
                        ArtifactError::Storage
                    })?;
                Ok(ApplicationBase::Whole {
                    sandbox: engine,
                    code: image.template,
                    compiled: image.compilation.compiled(),
                })
            })
            .await
            .map_err(|_| ArtifactError::Unavailable)?
        }
    }
}
