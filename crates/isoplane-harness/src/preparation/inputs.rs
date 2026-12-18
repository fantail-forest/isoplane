//! Flexible inputs for guest conformance tests. Deployment code obtains
//! these values only from its own scoped settings and artifact providers.
use isoplane_contracts::{
    capacity::InitializationLimits,
    config::{GuestMemoryBytes, ValidationLimits},
    identity::RuntimeVersion,
};
use isoplane_providers::application_secret_source::GuestSettings;
use std::path::Path;
use {
    isoplane_sandbox::wasm_sandbox::api::CaptureError,
    isoplane_sandbox::wasm_sandbox::api::ModuleInput,
    isoplane_sandbox::wasm_sandbox::api::ModuleProfile,
    isoplane_sandbox::wasm_sandbox::api::ModulePurpose,
    isoplane_sandbox::wasm_sandbox::api::PreparationNetwork,
    isoplane_sandbox::wasm_sandbox::image::application::ApplicationBase,
    isoplane_sandbox::wasm_sandbox::image::application::ApplicationBundle,
    isoplane_sandbox::wasm_sandbox::image::application::ApplicationCapture,
    isoplane_sandbox::wasm_sandbox::image::application::ApplicationPlan,
    isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
    isoplane_sandbox::wasm_sandbox::image::runtime::BaselineRequest,
    isoplane_sandbox::wasm_sandbox::image::runtime::RuntimeImage,
    isoplane_sandbox::wasm_sandbox::image::runtime::RuntimeSource,
    isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    isoplane_sandbox::wasm_sandbox::SandboxProfile,
};

#[derive(Clone)]
pub struct FixtureSettings {
    pub network: Option<PreparationNetwork>,
    pub runtime_config: Vec<u8>,
    pub occupancy_ms: u32,
    pub wall_ms: u32,
    pub log_bytes: usize,
}

impl FixtureSettings {
    pub fn new(runtime_config: Vec<u8>) -> Self {
        let limits = InitializationLimits::default();
        Self {
            network: None,
            runtime_config,
            occupancy_ms: limits.occupancy_ms,
            wall_ms: limits.wall_ms,
            log_bytes: limits.log_bytes,
        }
    }

    fn settings(&self) -> Result<GuestSettings, CaptureError> {
        GuestSettings::from_json(&self.runtime_config).map_err(|_| {
            CaptureError::InvalidRequest(
                "deployment settings must be a bounded JSON object of strings",
            )
        })
    }
}

#[derive(Clone)]
pub struct FixturePlan {
    pub engine: SandboxProfile,
    pub application_files: GuestFileSystem,
    pub runtime: RuntimeVersion,
    pub memory_limit: GuestMemoryBytes,
    pub guest_memory_bytes: Option<GuestMemoryBytes>,
    pub validation_limits: ValidationLimits,
    pub initialization: FixtureSettings,
    pub module: ModuleInput,
}

impl FixturePlan {
    pub(super) fn bundle(&self) -> ApplicationBundle {
        ApplicationBundle {
            runtime: RuntimeSource {
                module: self.module.clone(),
                engine: self.engine.clone(),
                policy: ModuleProfile {
                    module_bytes_compressed: None,
                    purpose: ModulePurpose::Application,
                    runtime: self.runtime.clone(),
                    memory_limit: self.memory_limit,
                    guest_memory_bytes: self.guest_memory_bytes,
                    limits: self.validation_limits,
                },
            },
            files: self.application_files.clone(),
            network: self.initialization.network.clone(),
            limits: InitializationLimits {
                occupancy_ms: self.initialization.occupancy_ms,
                wall_ms: self.initialization.wall_ms,
                log_bytes: self.initialization.log_bytes,
            },
        }
    }

    pub fn identity(&self) -> Result<PreparedIdentity, CaptureError> {
        self.bundle().identity(&self.initialization.settings()?)
    }

    pub fn baseline(&self) -> BaselineRequest {
        self.bundle().baseline()
    }

    pub(super) async fn capture(
        &self,
        base: ApplicationBase,
        storage: &Path,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ApplicationCapture, CaptureError> {
        let plan = ApplicationPlan {
            base,
            bundle: self.bundle(),
            storage: storage.to_owned(),
        };
        isoplane_execution::execution_engine::testing::capture(
            plan,
            self.initialization.settings()?,
            cancel,
        )
        .await
    }

    pub fn over(
        &self,
        base: &RuntimeImage,
        storage: &Path,
    ) -> Result<ApplicationCapture, CaptureError> {
        // Regular tests and tests with their own paused reactor drive the
        // same wall-clock and real I/O path, off the test runtime.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(CaptureError::Io)?
                        .block_on(self.capture(
                            ApplicationBase::Shared(base.clone()),
                            storage,
                            tokio_util::sync::CancellationToken::new(),
                        ))
                })
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}
