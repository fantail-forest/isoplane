//! Portable application inputs and the exact code over which they can run.
//! A plan can only travel on a preparation capability. No guest configuration
//! or private content belongs in a runtime baseline or a compilation key.
use super::{
    capture::CaptureOutput,
    format::PreparedIdentity,
    runtime::{BaselineRequest, RuntimeImage, RuntimeSource},
    TemplateImage,
};
use crate::wasm_sandbox::{
    api::{ApplicationSource, CaptureError, ModuleInput, ModuleProfile, ModulePurpose},
    network::{
        AdditionalDestinations, DestinationPolicy, LocalDevelopmentDestinations, PublicDestinations,
    },
    GuestFileSystem, SandboxProfile, WasmSandbox,
};
use isoplane_contracts::{
    capacity::InitializationLimits, config::AppManifest, identity::RuntimeVersion,
    lifecycle::PublicationCondition,
};
use isoplane_providers::application_secret_source::{GuestSettings, SettingsSnapshot};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};

/// Application outbound policy copied from its execution configuration.
#[derive(Clone, Serialize, Deserialize)]
pub struct PreparationNetwork {
    /// Established tenant identity for egress attribution.
    pub tenant: String,
    /// Application restrictions intersected with platform destination policy.
    pub allowlist: Option<Vec<String>>,
    /// The destinations initialization may reach, as execution will.
    pub destinations: NetworkAuthority,
    /// Connection and byte limits shared with application execution.
    pub limits: crate::wasm_sandbox::network::NetworkLimits,
    /// Maximum retained native handles.
    pub native_handles: usize,
    /// Maximum pending native futures.
    pub pending_futures: u32,
    /// Application connection cap, also enforced during initialization.
    pub open_connections: u64,
    /// Maximum buffered future-result bytes.
    pub buffered_bytes: usize,
}

/// The destination policy initialization shares with the application's execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkAuthority {
    /// The node's public egress, with exact operator-approved exceptions.
    Public {
        /// Node-wide rules applied outside the approved endpoints.
        baseline: PublicDestinations,
        /// Exact operator-approved endpoints for this application.
        exceptions: Vec<SocketAddr>,
    },
    /// A local development session, which restricts no destination.
    LocalDevelopment,
}

impl NetworkAuthority {
    pub fn policy(&self) -> Arc<dyn DestinationPolicy> {
        match self {
            Self::Public {
                baseline,
                exceptions,
            } => Arc::new(AdditionalDestinations {
                endpoints: exceptions.clone(),
                baseline: Arc::new(baseline.clone()),
            }),
            Self::LocalDevelopment => Arc::new(LocalDevelopmentDestinations),
        }
    }
}

/// The portable input, excluding settings. The provider holds the settings
/// snapshot separately until it authorizes a particular revision.
#[derive(Clone)]
pub struct ApplicationBundle {
    pub runtime: RuntimeSource,
    pub files: GuestFileSystem,
    pub network: Option<PreparationNetwork>,
    pub limits: InitializationLimits,
}

impl ApplicationBundle {
    pub fn new(
        module: ModuleInput,
        engine: SandboxProfile,
        runtime: RuntimeVersion,
        policy: &AppManifest,
        files: GuestFileSystem,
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
        code: TemplateImage,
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
        self.baseline().map(|image| image.hash.0)
    }

    pub fn compiled(&self) -> bool {
        match self {
            Self::Shared(_) => false,
            #[cfg(feature = "rust-guests")]
            Self::Whole { compiled, .. } => *compiled,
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
    ) -> Result<ApplicationSource, CaptureError> {
        let source = &self.bundle.runtime;
        if module.source().digest() != source.module.digest()
            || source.policy.purpose != ModulePurpose::Application
        {
            return Err(CaptureError::InvalidRequest(
                "the admitted module and application differ",
            ));
        }
        let shared = source.policy.runtime.shared_runtime_sdk_version().is_some();
        match &self.base {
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
                Ok(ApplicationSource::Baseline(image.template().clone()))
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
                    || code.hash != super::ModuleHash::of(module.compiler_input())
                    || code.inner.manifest.is_some()
                    || !wasmtime::Engine::same(
                        code.inner.module().engine(),
                        &sandbox.inner.wasmtime,
                    )
                {
                    return Err(CaptureError::InvalidRequest(
                        "the whole image does not match the admitted code",
                    ));
                }
                Ok(ApplicationSource::Whole(code.clone()))
            }
        }
    }
}

/// Both representations come from one verified capture. Session publication
/// can keep the in-memory image even if the optional cache write fails.
pub struct ApplicationCapture {
    product: CaptureOutput,
    template: TemplateImage,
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
    pub fn into_parts(self) -> (CaptureOutput, TemplateImage) {
        (self.product, self.template)
    }
}

fn bundle_digest(identity: &PreparedIdentity, files: &GuestFileSystem) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&identity.input_hash);
    hash.update(&files.content_digest());
    *hash.finalize().as_bytes()
}

impl TemplateImage {
    /// The manifest identity exists only after the sandbox verifies a
    /// prepared product. A compiled module alone has no such identity.
    pub fn prepared_identity(&self) -> Option<PreparedIdentity> {
        self.inner.manifest.map(|m| m.identity)
    }

    /// Compare the verified manifest and the restored file tree with the
    /// frozen descriptor. Only the provider can verify its settings grant.
    pub fn matches_application(
        &self,
        condition: &PublicationCondition,
        base: Option<&TemplateImage>,
    ) -> bool {
        let Some(identity) = self.prepared_identity() else {
            return false;
        };
        !self.has_initialize()
            && base.map(|image| image.hash.0) == condition.baseline
            && condition.runtime.digest().ok() == Some(identity.runtime_profile)
            && condition.initialization == identity.initialization_hash
            && condition.bundle == bundle_digest(&identity, &self.inner.application_files)
    }
}

impl ApplicationBase {
    pub fn baseline(&self) -> Option<&TemplateImage> {
        match self {
            Self::Shared(runtime) => Some(runtime.template()),
            #[cfg(feature = "rust-guests")]
            Self::Whole { .. } => None,
        }
    }
}
