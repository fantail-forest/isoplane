//! A private preparation has one linear sequence of calls. Only a store
//! at its final boundary can transfer its state to the image encoder.
use super::{InstanceStore, MappedState};
use crate::wasm_sandbox::{
    api::{
        ApplicationInitialization, ApplicationSource, CaptureError, InitializationStep,
        InitializationTurn, PreparationId,
    },
    image::{
        capture::{CaptureBasis, CaptureState},
        format::PreparedIdentity,
    },
    platform::InitializationPlatform,
    Completion, ExecutionLimit, GuestTrap, SliceReport, TemplateImage, WasmSandbox,
};
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Stage {
    Runtime,
    Application,
}

#[derive(Clone, Copy)]
enum Boundary {
    Begin(Stage),
    Resume(Stage),
    Collect(Stage),
    Complete,
    Failed,
}

/// Private state, inaccessible to serving entry and pool operations.
pub struct Initializing {
    owner: PreparationId,
    identity: PreparedIdentity,
    source: CaptureBasis,
    template: TemplateImage,
    guest: MappedState,
    bindings: InitializationPlatform,
    boundary: Boundary,
}

impl InstanceStore<Initializing> {
    pub fn turn(&self) -> Result<InitializationTurn, CaptureError> {
        Ok(match self.content.boundary {
            Boundary::Begin(Stage::Runtime) => InitializationTurn::Runtime,
            Boundary::Begin(Stage::Application) => InitializationTurn::Application,
            Boundary::Resume(_) => InitializationTurn::Resume,
            Boundary::Collect(_) => InitializationTurn::Collect,
            Boundary::Complete => InitializationTurn::Complete,
            Boundary::Failed => {
                return Err(CaptureError::InvalidRequest(
                    "initialization store was discarded",
                ))
            }
        })
    }

    pub(in crate::wasm_sandbox) fn begin(
        sandbox: &WasmSandbox,
        input: ApplicationInitialization,
        owner: PreparationId,
    ) -> Result<Self, CaptureError> {
        let identity = input.identity;
        let (bindings, source, files) = InitializationPlatform::application(owner, input)?;
        let (code, basis) = match source {
            ApplicationSource::Baseline(base) => (base.clone(), CaptureBasis::Over(base)),
            #[cfg(feature = "rust-guests")]
            ApplicationSource::Whole(code) => (code, CaptureBasis::Whole),
        };
        let template = code
            .with_application_files(files)
            .map_err(CaptureError::State)?;
        Self::open(sandbox, owner, identity, template, basis, bindings)
    }

    pub(in crate::wasm_sandbox) fn begin_runtime(
        sandbox: &WasmSandbox,
        template: TemplateImage,
        identity: PreparedIdentity,
        memory_limit: u64,
        log_bytes: usize,
    ) -> Result<Self, CaptureError> {
        Self::open(
            sandbox,
            PreparationId::issue()?,
            identity,
            template,
            CaptureBasis::Runtime,
            InitializationPlatform::runtime(memory_limit, log_bytes),
        )
    }

    fn open(
        sandbox: &WasmSandbox,
        owner: PreparationId,
        identity: PreparedIdentity,
        template: TemplateImage,
        source: CaptureBasis,
        bindings: InitializationPlatform,
    ) -> Result<Self, CaptureError> {
        let guest = template
            .map(
                sandbox,
                crate::wasm_sandbox::image::MapAccess::Initialization(Box::new(bindings.clone())),
            )
            .map_err(CaptureError::mapping)?;
        let boundary = match &source {
            CaptureBasis::Runtime
                if !template.has_initialize() || !guest.has_initialize_runtime() =>
            {
                return Err(CaptureError::InvalidRequest(
                    "a runtime baseline requires both initialization exports",
                ))
            }
            CaptureBasis::Runtime => Boundary::Begin(Stage::Runtime),
            CaptureBasis::Over(_) if !template.has_initialize() => {
                return Err(CaptureError::InvalidRequest(
                    "application initializer is missing",
                ))
            }
            CaptureBasis::Over(_) => Boundary::Begin(Stage::Application),
            #[cfg(feature = "rust-guests")]
            CaptureBasis::Whole if !template.has_initialize() => Boundary::Complete,
            #[cfg(feature = "rust-guests")]
            CaptureBasis::Whole if guest.has_initialize_runtime() => {
                Boundary::Begin(Stage::Runtime)
            }
            #[cfg(feature = "rust-guests")]
            CaptureBasis::Whole => Boundary::Begin(Stage::Application),
        };
        Ok(InstanceStore {
            content: Initializing {
                owner,
                identity,
                source,
                template,
                guest,
                bindings,
                boundary,
            },
        })
    }

    /// Consume the expected step before entering. If a turn fails or
    /// unwinds the store can neither be called again nor captured.
    pub(in crate::wasm_sandbox) fn with_initializer(
        &mut self,
        sandbox: &WasmSandbox,
        step: InitializationStep<'_>,
        run: impl FnOnce(&mut MappedState, InitializationStep<'_>) -> Result<SliceReport, CaptureError>,
    ) -> Result<SliceReport, CaptureError> {
        let state = &mut self.content;
        state.verify_engine(sandbox)?;
        let boundary = std::mem::replace(&mut state.boundary, Boundary::Failed);
        let stage = match (boundary, &step) {
            (Boundary::Begin(Stage::Runtime), InitializationStep::Runtime) => Stage::Runtime,
            (Boundary::Begin(Stage::Application), InitializationStep::Application) => {
                Stage::Application
            }
            (Boundary::Resume(stage), InitializationStep::Resume { owner, .. })
                if *owner == state.owner =>
            {
                stage
            }
            (Boundary::Collect(stage), InitializationStep::Collect) => stage,
            _ => {
                return Err(CaptureError::InvalidRequest(
                    "unexpected initialization step or completion owner",
                ))
            }
        };
        let report = run(&mut state.guest, step)?;
        state.boundary = match report.completion {
            Completion::Parked => Boundary::Resume(stage),
            Completion::Done if !matches!(boundary, Boundary::Collect(_)) => {
                Boundary::Collect(stage)
            }
            #[cfg(feature = "rust-guests")]
            Completion::Done
                if matches!(
                    (&state.source, stage),
                    (CaptureBasis::Whole, Stage::Runtime)
                ) =>
            {
                Boundary::Begin(Stage::Application)
            }
            Completion::Done => Boundary::Complete,
            _ => return Err(state.failure(report)),
        };
        Ok(report)
    }

    pub(in crate::wasm_sandbox) fn into_capture_state(
        self,
        sandbox: &WasmSandbox,
    ) -> Result<CaptureState, CaptureError> {
        let state = self.content;
        state.verify_engine(sandbox)?;
        if !matches!(state.boundary, Boundary::Complete) {
            return Err(CaptureError::InvalidRequest(
                "capture requires completed initialization",
            ));
        }
        CaptureState::seal(
            state.template,
            state.source,
            state.identity,
            state.guest,
            state.bindings,
        )
    }
}

impl Initializing {
    fn verify_engine(&self, sandbox: &WasmSandbox) -> Result<(), CaptureError> {
        if !Arc::ptr_eq(&self.guest.engine, &sandbox.inner) {
            return Err(CaptureError::InvalidRequest(
                "initialization belongs to a different sandbox",
            ));
        }
        if self.guest.backing_failed() {
            return Err(CaptureError::StorageFault);
        }
        Ok(())
    }

    fn failure(&self, report: SliceReport) -> CaptureError {
        if let Some(limit) = report.execution_limit {
            return match limit {
                ExecutionLimit::Wall => CaptureError::Deadline,
                ExecutionLimit::Occupancy => CaptureError::Budget {
                    completion: Some(report.completion),
                },
            };
        }
        if report
            .trap
            .as_ref()
            .is_some_and(|trap| trap.kind == GuestTrap::StorageFault)
        {
            return CaptureError::StorageFault;
        }
        if let Some(import) = self.guest.last_capability_violation() {
            if matches!(self.source, CaptureBasis::Runtime) {
                return CaptureError::Baseline("reached a forbidden capability");
            }
            return CaptureError::ForbiddenCapability {
                completion: report.completion,
                import: import.to_string(),
                detail: report
                    .trap
                    .map(|trap| trap.message)
                    .unwrap_or_else(|| "forbidden initialization capability".into()),
            };
        }
        let detail = report
            .trap
            .map(|trap| trap.message)
            .unwrap_or_else(|| "initializer did not return successfully".into());
        CaptureError::Initialization {
            completion: report.completion,
            detail: self.bindings.failure(detail),
        }
    }
}
