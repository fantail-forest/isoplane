//! Portable application inputs and the exact code over which they can run.
//! A plan can only travel on a preparation capability. No guest configuration
//! or private content belongs in a runtime baseline or a compilation key.
use super::{BaselineRequest, RuntimeImage, RuntimeSource, WasmSandbox};
use crate::wasm_sandbox::{
    api::InitializationSettings,
    image::{ApplicationSource, CaptureTarget},
    CaptureError, GuestFiles, ModuleInput, ModuleProfile, ModulePurpose, PreparationNetwork,
    PreparedIdentity, RestoredImage, SandboxProfile,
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
    Whole(Arc<WholeApplication>),
}

/// A self-contained guest is compiled under the application's own policy.
/// Keep that admission on the code without retaining a second Wasm buffer.
#[cfg(feature = "rust-guests")]
pub struct WholeApplication {
    sandbox: Arc<WasmSandbox>,
    source: crate::wasm_sandbox::ModuleHash,
    policy: ModuleProfile,
    template: crate::wasm_sandbox::image::TemplateImage,
    compiled: bool,
}

#[cfg(feature = "rust-guests")]
impl WasmSandbox {
    /// Bind an application cache hit or fresh output to its issuer and
    /// the immutable profile used for this deployment.
    pub fn whole_application(
        self: &Arc<Self>,
        admission: crate::wasm_sandbox::AdmittedModule,
        code: super::CompiledModule,
        compiled: bool,
    ) -> Option<ApplicationBase> {
        let (template, policy) = code.bind(self, &admission, ModulePurpose::Application)?;
        Some(ApplicationBase::Whole(Arc::new(WholeApplication {
            sandbox: self.clone(),
            source: admission.source_digest(),
            policy,
            template,
            compiled,
        })))
    }
}

/// The immutable input for one application stage. The execution owner
/// reserves memory before passing this to the sandbox with its I/O scope.
pub struct ApplicationInitialization {
    source: ApplicationSource,
    target: CaptureTarget,
    settings: InitializationSettings,
}

impl ApplicationInitialization {
    pub fn memory_limit(&self) -> u64 {
        self.settings.memory_limit
    }

    pub(in crate::wasm_sandbox) fn into_parts(
        self,
    ) -> (ApplicationSource, CaptureTarget, InitializationSettings) {
        (self.source, self.target, self.settings)
    }

    #[cfg(all(feature = "rust-guests", any(test, feature = "test-util")))]
    pub fn fixture(
        code: crate::wasm_sandbox::image::TemplateImage,
        identity: PreparedIdentity,
        memory_limit: u64,
        storage: PathBuf,
    ) -> Self {
        Self {
            source: ApplicationSource::Whole(code, GuestFiles::default()),
            target: CaptureTarget::new(identity, storage),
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
            ApplicationBase::Whole(image) => &image.sandbox,
        }
    }

    pub fn baseline(&self) -> Option<&RestoredImage> {
        match &self.base {
            ApplicationBase::Shared(runtime) => Some(runtime.restored()),
            #[cfg(feature = "rust-guests")]
            ApplicationBase::Whole(_) => None,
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

    /// Check application authority on every attempt. Shared code was
    /// admitted as a baseline and needs a separate application admission.
    /// A whole image already carries its exact application approval.
    pub fn admit(self, settings: GuestSettings) -> Result<AdmittedApplication, CaptureError> {
        let sandbox = self.sandbox().clone();
        let source = &self.bundle.runtime;
        if source.policy.purpose != ModulePurpose::Application {
            return Err(CaptureError::InvalidRequest(
                "the admitted module and application differ",
            ));
        }
        let runtime = source.identity().map_err(CaptureError::Encoding)?;
        let (backing, compiled) = match self.base {
            ApplicationBase::Shared(image) => {
                sandbox
                    .admission()
                    .admit_layer(&source.module, &source.policy)
                    .map_err(|error| CaptureError::Input(error.into()))?;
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
            ApplicationBase::Whole(image) => {
                if image.policy != source.policy
                    || image.source != source.module.digest()
                    || source.bound_identity(&sandbox)? != runtime
                {
                    return Err(CaptureError::InvalidRequest(
                        "the whole image does not match the admitted code",
                    ));
                }
                (
                    ApplicationSource::Whole(image.template.clone(), self.bundle.files.clone()),
                    image.compiled,
                )
            }
        };
        let identity = self.bundle.private_identity(runtime, &settings)?;
        let limits = self.bundle.limits;
        let input = ApplicationInitialization {
            source: backing,
            target: CaptureTarget::new(identity, self.storage),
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
            compiled,
        })
    }
}
