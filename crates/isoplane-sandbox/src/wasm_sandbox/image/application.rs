//! Portable application inputs and the exact code over which they can run.
//! A plan can only travel on a preparation capability. No guest configuration
//! or private content belongs in a runtime baseline or a compilation key.
use super::{
    capture::{CaptureBasis, CaptureOutput},
    format::PreparedIdentity,
    runtime::{BaselineRequest, RuntimeImage, RuntimeSource},
    RestoredImage, TemplateImage,
};
use crate::wasm_sandbox::{
    api::PreparationNetwork,
    api::{CaptureError, ModuleInput, ModuleProfile, ModulePurpose},
    GuestFiles, SandboxProfile, WasmSandbox,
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
        let mut identity = self.runtime.identity().map_err(CaptureError::Encoding)?;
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
            bundle: bundle_digest(&identity, &self.files),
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
        code: super::executable::CompiledModule,
        compiled: bool,
    },
}

impl ApplicationBase {
    pub fn sandbox(&self) -> &Arc<WasmSandbox> {
        match self {
            Self::Shared(image) => image.engine(),
            #[cfg(feature = "rust-guests")]
            Self::Whole { sandbox, .. } => sandbox,
        }
    }

    pub fn baseline_hash(&self) -> Option<[u8; 32]> {
        self.baseline().map(|image| image.identity().0)
    }

    pub fn compiled(&self) -> bool {
        match self {
            Self::Shared(_) => false,
            #[cfg(feature = "rust-guests")]
            Self::Whole { compiled, .. } => *compiled,
        }
    }
}

/// Only a successfully admitted plan can supply the code and capture
/// basis. The file binding runs on the worker holding the memory grant.
pub(in crate::wasm_sandbox) struct ApplicationSource {
    code: TemplateImage,
    basis: CaptureBasis,
    files: GuestFiles,
}

impl ApplicationSource {
    pub(in crate::wasm_sandbox) fn mount(
        self,
    ) -> Result<(TemplateImage, CaptureBasis), CaptureError> {
        let image = self
            .code
            .with_application_files(self.files)
            .map_err(CaptureError::State)?;
        Ok((image, self.basis))
    }
}

/// The immutable input for one application stage. The execution owner
/// reserves memory before passing this to the sandbox with its I/O scope.
pub struct ApplicationInitialization {
    source: ApplicationSource,
    identity: PreparedIdentity,
    settings: InitializationSettings,
}

pub(in crate::wasm_sandbox) struct InitializationSettings {
    pub values: GuestSettings,
    pub memory_limit: u64,
    pub log_bytes: usize,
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
    pub fn fixture(code: TemplateImage, identity: PreparedIdentity, memory_limit: u64) -> Self {
        Self {
            source: ApplicationSource {
                code,
                basis: CaptureBasis::Whole,
                files: GuestFiles::default(),
            },
            identity,
            settings: InitializationSettings {
                values: GuestSettings::default(),
                memory_limit,
                log_bytes: 0,
            },
        }
    }
}

/// An immutable, private attempt. Storage holds temporary verified mappings.
/// The storage lease stays with the provider until publication or cleanup.
#[derive(Clone)]
pub struct ApplicationPlan {
    pub bundle: ApplicationBundle,
    pub base: ApplicationBase,
    pub storage: PathBuf,
}

impl ApplicationPlan {
    pub fn condition(
        &self,
        settings: &SettingsSnapshot,
        record_version: u64,
    ) -> Result<PublicationCondition, CaptureError> {
        let mut condition = self.bundle.staged_condition(settings, record_version)?;
        condition.baseline = self.base.baseline_hash();
        Ok(condition)
    }

    /// Recheck the native backing against the bytes admitted for this exact
    /// attempt, including a fresh policy check on every cache hit.
    pub fn bind(
        &self,
        module: &crate::wasm_sandbox::api::AdmittedModule,
        settings: GuestSettings,
    ) -> Result<ApplicationInitialization, CaptureError> {
        let source = &self.bundle.runtime;
        if !module.matches(
            self.base.sandbox().admission(),
            &source.module,
            &source.policy,
        ) || source.policy.purpose != ModulePurpose::Application
        {
            return Err(CaptureError::InvalidRequest(
                "the admitted module and application differ",
            ));
        }
        let shared = source.policy.runtime.shared_runtime_sdk_version().is_some();
        let (code, basis) = match &self.base {
            ApplicationBase::Shared(image) => {
                if !shared
                    || image.identity()
                        != self
                            .bundle
                            .baseline()
                            .source
                            .identity()
                            .map_err(CaptureError::Encoding)?
                {
                    return Err(CaptureError::Input(anyhow::anyhow!(
                        "the runtime baseline was prepared for a different runtime, engine or limits"
                    )));
                }
                let base = image.restored();
                (base.template.clone(), CaptureBasis::Over(base.clone()))
            }
            #[cfg(feature = "rust-guests")]
            ApplicationBase::Whole { sandbox, code, .. } => {
                let backing = RuntimeSource {
                    engine: sandbox.configuration(),
                    ..source.clone()
                };
                // TemplatePreparation requires a base for an installed runtime.
                // The sandbox can also initialize that code from its first
                // instruction to compare both capture layouts.
                if backing.identity().map_err(CaptureError::Encoding)?
                    != source.identity().map_err(CaptureError::Encoding)?
                {
                    return Err(CaptureError::InvalidRequest(
                        "the whole image does not match the admitted code",
                    ));
                }
                let (code, _) = code
                    .clone()
                    .bind(sandbox, module, ModulePurpose::Application)
                    .ok_or(CaptureError::InvalidRequest(
                        "the whole image does not match the admitted code",
                    ))?;
                (code, CaptureBasis::Whole)
            }
        };
        let policy = &source.policy;
        Ok(ApplicationInitialization {
            source: ApplicationSource {
                code,
                basis,
                files: self.bundle.files.clone(),
            },
            identity: self.bundle.identity(&settings)?,
            settings: InitializationSettings {
                values: settings,
                memory_limit: policy
                    .guest_memory_bytes
                    .unwrap_or(policy.memory_limit)
                    .get(),
                log_bytes: self.bundle.limits.log_bytes,
            },
        })
    }
}

/// Both representations come from one verified capture. Session publication
/// can keep the in-memory image even if the optional cache write fails.
pub struct ApplicationCapture {
    product: CaptureOutput,
    template: RestoredImage,
}

impl ApplicationCapture {
    /// The transport and the verified memory mapping always originate from
    /// the same sandbox capture.
    pub fn encode(
        capture: super::capture::VerifiedCapture,
        start: std::time::Instant,
        occupied_ns: u64,
        compiled: bool,
    ) -> Result<Self, CaptureError> {
        let (product, template) = capture.encode(start, occupied_ns, compiled)?;
        Ok(Self { product, template })
    }

    pub fn output(&self) -> &CaptureOutput {
        &self.product
    }

    /// Remove private output before transferring a capture for publication.
    pub fn take_statistics(
        &mut self,
    ) -> (Vec<isoplane_contracts::lifecycle::CapabilityCount>, bool) {
        let statistics = &mut self.product.initialized;
        let withheld = !statistics.logs.is_empty();
        statistics.logs.clear();
        (std::mem::take(&mut statistics.pal_calls), withheld)
    }

    /// Transfer both products to the verified image provider.
    pub fn into_parts(self) -> (CaptureOutput, RestoredImage) {
        (self.product, self.template)
    }
}

fn bundle_digest(identity: &PreparedIdentity, files: &GuestFiles) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&identity.input_hash);
    hash.update(&files.content_digest());
    *hash.finalize().as_bytes()
}

impl RestoredImage {
    /// Compare the verified manifest and the restored file tree with the
    /// frozen descriptor. Only the provider can verify its settings grant.
    pub fn matches_application(
        &self,
        condition: &PublicationCondition,
        base: Option<&RestoredImage>,
    ) -> bool {
        let identity = self.prepared_identity();
        !self.has_initialize()
            && base.map(|image| image.identity().0) == condition.baseline
            && condition.runtime.digest().ok() == Some(identity.runtime_profile)
            && condition.initialization == identity.initialization_hash
            && condition.bundle
                == bundle_digest(&identity, self.template.inner.filesystem.application())
    }
}

impl ApplicationBase {
    pub fn baseline(&self) -> Option<&RestoredImage> {
        match self {
            Self::Shared(runtime) => Some(runtime.restored()),
            #[cfg(feature = "rust-guests")]
            Self::Whole { .. } => None,
        }
    }
}
