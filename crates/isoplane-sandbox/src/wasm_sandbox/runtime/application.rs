//! Portable application inputs and the exact code over which they can run.
//! A plan can only travel on a preparation capability. No guest configuration
//! or private content belongs in a runtime baseline or a compilation key.
use super::{BaselineRequest, RuntimeImage, RuntimeSource, WasmSandbox};
use crate::wasm_sandbox::{
    api::InitializationSettings, image::application::ApplicationSource, CaptureError, GuestFiles,
    ModuleInput, ModuleProfile, ModulePurpose, PreparationNetwork, PreparedIdentity, RestoredImage,
    SandboxProfile,
};
use isoplane_contracts::{
    capacity::InitializationLimits, config::AppManifest, identity::RuntimeVersion,
    lifecycle::PublicationCondition,
};
use isoplane_providers::application_secret_source::{GuestSettings, SettingsSnapshot};
use std::{path::PathBuf, sync::Arc};

/// The portable input, excluding settings. The provider holds the settings
/// snapshot separately until it authorizes a particular revision.
#[derive(Clone)]
pub struct ApplicationBundle {
    pub runtime: RuntimeSource,
    pub files: GuestFiles,
    pub network: Option<PreparationNetwork>,
    pub limits: InitializationLimits,
}

impl ApplicationBundle {
    pub fn new(
        module: ModuleInput,
        engine: SandboxProfile,
        runtime: RuntimeVersion,
        policy: &AppManifest,
        files: GuestFiles,
        network: Option<PreparationNetwork>,
        limits: InitializationLimits,
    ) -> Self {
        Self {
            runtime: RuntimeSource {
                module,
                engine,
                policy: ModuleProfile::for_application(runtime, policy, ModulePurpose::Application),
            },
            files,
            network,
            limits,
        }
    }

    pub fn baseline(&self) -> BaselineRequest {
        let mut source = self.runtime.clone();
        source.policy.purpose = ModulePurpose::Baseline;
        BaselineRequest {
            source,
            limits: self.limits,
        }
    }

    /// Authorization, content and the target profile determine which captures
    /// are interchangeable. Times, budgets and individual entropy draws do not.
    pub fn identity(&self, settings: &GuestSettings) -> Result<PreparedIdentity, CaptureError> {
        let runtime = self.runtime.identity().map_err(CaptureError::Encoding)?;
        self.private_identity(runtime, settings)
    }

    fn private_identity(
        &self,
        mut identity: PreparedIdentity,
        settings: &GuestSettings,
    ) -> Result<PreparedIdentity, CaptureError> {
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.application.v1\0");
        hash.update(&identity.initialization_hash);
        hash.update(&self.files.content_digest());
        hash.update(&postcard::to_allocvec(&self.network).map_err(CaptureError::Encoding)?);
        settings.write_json(&mut hash).map_err(CaptureError::Io)?;
        identity.initialization_hash = *hash.finalize().as_bytes();
        Ok(identity)
    }

    /// Freeze the portable inputs before local compilation. The provider
    /// adds the exact baseline image hash when it acquires the base.
    pub fn staged_condition(
        &self,
        settings: &SettingsSnapshot,
        record_version: u64,
    ) -> Result<PublicationCondition, CaptureError> {
        let identity = self.identity(settings.configuration())?;
        Ok(PublicationCondition {
            revision: settings.revision().clone(),
            runtime: self.runtime.policy.runtime.clone(),
            bundle: identity.bundle_digest(&self.files),
            baseline: None,
            initialization: identity.initialization_hash,
            settings: settings.epoch(),
            record_version,
        })
    }
}

/// Pinned for at least the lifetime of the disposable store.
#[derive(Clone)]
pub enum ApplicationBase {
    Shared(RuntimeImage),
    #[cfg(feature = "rust-guests")]
    Whole {
        sandbox: Arc<WasmSandbox>,
        code: super::CompiledModule,
        compiled: bool,
    },
}

/// The immutable input for one application stage. The execution owner
/// reserves memory before passing this to the sandbox with its I/O scope.
pub struct ApplicationInitialization {
    source: ApplicationSource,
    identity: PreparedIdentity,
    settings: InitializationSettings,
}

impl ApplicationInitialization {
    pub fn memory_limit(&self) -> u64 {
        self.settings.memory_limit
    }

    pub(in crate::wasm_sandbox) fn into_parts(
        self,
    ) -> (ApplicationSource, PreparedIdentity, InitializationSettings) {
        (self.source, self.identity, self.settings)
    }

    #[cfg(all(feature = "rust-guests", any(test, feature = "test-util")))]
    pub fn fixture(
        code: crate::wasm_sandbox::TemplateImage,
        identity: PreparedIdentity,
        memory_limit: u64,
    ) -> Self {
        Self {
            source: ApplicationSource::Whole(code, GuestFiles::default()),
            identity,
            settings: InitializationSettings {
                values: GuestSettings::default(),
                memory_limit,
                log_bytes: 0,
            },
        }
    }
}

/// A provider chooses the exact backing and storage before the attempt.
/// Cloning this plan keeps the selected backing pinned.
#[derive(Clone)]
pub struct ApplicationPlan {
    bundle: ApplicationBundle,
    base: ApplicationBase,
    storage: PathBuf,
}

/// The sandbox has accepted this code and settings. Execution owns the
/// budget, operation scope, and memory grant for the disposable store.
pub struct AdmittedApplication {
    pub sandbox: Arc<WasmSandbox>,
    pub input: ApplicationInitialization,
    pub limits: InitializationLimits,
    pub network: Option<PreparationNetwork>,
    pub storage: PathBuf,
    pub compiled: bool,
}

impl ApplicationPlan {
    pub fn new(bundle: ApplicationBundle, base: ApplicationBase, storage: PathBuf) -> Self {
        Self {
            bundle,
            base,
            storage,
        }
    }

    pub fn sandbox(&self) -> &Arc<WasmSandbox> {
        match &self.base {
            ApplicationBase::Shared(image) => image.engine(),
            #[cfg(feature = "rust-guests")]
            ApplicationBase::Whole { sandbox, .. } => sandbox,
        }
    }

    pub fn baseline(&self) -> Option<&RestoredImage> {
        match &self.base {
            ApplicationBase::Shared(runtime) => Some(runtime.restored()),
            #[cfg(feature = "rust-guests")]
            ApplicationBase::Whole { .. } => None,
        }
    }

    /// Verify the module policy and deployment layout promised to execution.
    pub fn matches_deployment(&self, runtime: &RuntimeVersion, policy: &AppManifest) -> bool {
        self.bundle.runtime.policy
            == ModuleProfile::for_application(runtime.clone(), policy, ModulePurpose::Application)
            && self.baseline().is_some() == runtime.shared_runtime_sdk_version().is_some()
    }

    pub fn network(&self) -> Option<&PreparationNetwork> {
        self.bundle.network.as_ref()
    }

    pub fn condition(
        &self,
        settings: &SettingsSnapshot,
        record_version: u64,
    ) -> Result<PublicationCondition, CaptureError> {
        let mut condition = self.bundle.staged_condition(settings, record_version)?;
        condition.baseline = self.baseline().map(|image| image.identity().0);
        Ok(condition)
    }

    /// Re-admit the exact input on every attempt, even on a cache hit.
    /// Only the worker with the memory grant will mount application files.
    pub fn admit(self, settings: GuestSettings) -> Result<AdmittedApplication, CaptureError> {
        let sandbox = self.sandbox().clone();
        let source = &self.bundle.runtime;
        if source.policy.purpose != ModulePurpose::Application {
            return Err(CaptureError::InvalidRequest(
                "the admitted module and application differ",
            ));
        }
        let admission = sandbox
            .admit_module(source.module.clone(), &source.policy)
            .map_err(|error| CaptureError::Input(error.into()))?;
        let runtime = source.identity().map_err(CaptureError::Encoding)?;
        let (backing, compiled) = match self.base {
            ApplicationBase::Shared(image) => {
                drop(admission);
                if source.policy.runtime.shared_runtime_sdk_version().is_none()
                    || image.identity() != runtime
                {
                    return Err(CaptureError::Input(anyhow::anyhow!(
                        "the runtime baseline was prepared for a different runtime, engine or limits"
                    )));
                }
                (
                    ApplicationSource::Over(image.restored().clone(), self.bundle.files.clone()),
                    false,
                )
            }
            #[cfg(feature = "rust-guests")]
            ApplicationBase::Whole { code, compiled, .. } => {
                // The harness can compare full initialization with a shared
                // baseline. Installed layouts are checked before admission.
                let mismatch = CaptureError::InvalidRequest(
                    "the whole image does not match the admitted code",
                );
                if source.bound_identity(&sandbox)? != runtime {
                    return Err(mismatch);
                }
                let (code, _) = code
                    .bind(&sandbox, &admission, ModulePurpose::Application)
                    .ok_or(mismatch)?;
                (
                    ApplicationSource::Whole(code, self.bundle.files.clone()),
                    compiled,
                )
            }
        };
        let identity = self.bundle.private_identity(runtime, &settings)?;
        let limits = self.bundle.limits;
        let input = ApplicationInitialization {
            source: backing,
            identity,
            settings: InitializationSettings {
                values: settings,
                memory_limit: source.policy.initialization_memory(),
                log_bytes: limits.log_bytes,
            },
        };
        Ok(AdmittedApplication {
            sandbox,
            input,
            limits,
            network: self.bundle.network,
            storage: self.storage,
            compiled,
        })
    }
}
