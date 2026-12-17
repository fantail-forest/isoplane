//! Only an authorized preparation read can issue a base. This binding
//! retains the producer lock throughout compilation and durable staging.
use super::{
    ArtifactError, ArtifactWriter, BoundInputs, ExecutableLoader, LocalArtifactStore, Production,
    Target,
};
use crate::artifacts::{release::InstalledRelease, LocalBaselineCache, RuntimeProvision};
use isoplane_contracts::{
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
};
use isoplane_providers::application_secret_source::SettingsSnapshot;
use isoplane_sandbox::wasm_sandbox::{
    image::application::{ApplicationBase, ApplicationBundle, ApplicationPlan},
    WasmSandbox,
};
use std::{path::PathBuf, sync::Arc};

pub(crate) struct InstallationInput {
    pub owner: String,
    pub registry: PathBuf,
    pub producer: Arc<crate::catalog::DeploymentLock>,
    pub policy: AppManifest,
    pub engine: Arc<WasmSandbox>,
    pub provision: RuntimeProvision,
    pub settings: SettingsSnapshot,
    pub bundle: ApplicationBundle,
}

impl InstallationInput {
    pub(super) async fn bind(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<BoundInputs, ArtifactError> {
        self.settings.authorize(&self.owner, revision)?;
        if self.bundle.runtime.policy.runtime != *runtime {
            return Err(ArtifactError::Incompatible);
        }
        let base = if runtime.shared_runtime_sdk_version().is_some() {
            // SAFETY: DeploymentInstallation::begin requires a protected
            // trusted installation. This request retains the producer lock.
            let cache = unsafe {
                LocalBaselineCache::installed(
                    self.engine.clone(),
                    &self.registry,
                    self.provision.clone(),
                )
            }?;
            let lease = cache.acquire(self.bundle.baseline()).await?;
            ApplicationBase::Shared(lease.image)
        } else {
            self.whole().await?
        };
        let (storage, release) = match &self.provision {
            RuntimeProvision::Local(compiler) => (compiler.directory().to_owned(), None),
            RuntimeProvision::Released(authority) => (
                self.registry.clone(),
                Some(InstalledRelease::at(&self.registry, authority.clone())),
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
                &self.registry,
                &self.owner,
                self.engine.clone(),
                isoplane_sandbox::wasm_sandbox::image::format::NativeLoad::VerifyPublication,
                release
                    .clone()
                    .map(|policy| (self.policy.name.clone(), policy))
                    .into_iter()
                    .collect(),
            )
        }?;
        let writer = ArtifactWriter::new(&self.registry, self.producer.clone(), release);
        LocalArtifactStore::<Production>::authorized(
            self.owner.clone(),
            self.policy.clone(),
            self.settings.clone(),
            plan,
            Target::Installation {
                loader: Arc::new(loader),
                writer: Arc::new(writer),
            },
        )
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
