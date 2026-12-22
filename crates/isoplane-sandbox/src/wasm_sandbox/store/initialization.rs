//! A private preparation has one linear sequence of calls. Only a store
//! at its final boundary can transfer its state to the image encoder.
use super::{private::LiveMapping, InstanceStore, MappedMemory, PrivateStore};
use crate::wasm_sandbox::{
    api::{
        ActivationError, ApplicationInitialization, CaptureError, InitializationStep,
        InitializationTurn, PreparationId,
    },
    image::{CaptureBasis, CaptureState, CaptureTarget, TemplateImage},
    platform::{InitializationPlatform, Services},
    runtime::StoreRuntime,
    Completion, ExecutionLimit, GuestTrap, SliceReport,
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
    target: CaptureTarget,
    source: CaptureBasis,
    guest: PrivateStore,
    boundary: Boundary,
}

impl InstanceStore<Initializing> {
    /// Restore through the serving export checks, then surrender call access
    /// before the image codec compares the captured state.
    pub(in crate::wasm_sandbox) fn verify(
        runtime: &StoreRuntime,
        template: &TemplateImage,
        limit: u64,
    ) -> Result<MappedMemory, ActivationError> {
        let restored = LiveMapping::restore(runtime, template, |runtime, _| {
            Ok(runtime.verification(limit))
        })?;
        Ok(restored.into_memory())
    }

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
        runtime: &Arc<StoreRuntime>,
        input: ApplicationInitialization,
        owner: PreparationId,
        io: Option<std::sync::Arc<crate::wasm_sandbox::PreparationOperations>>,
    ) -> Result<Self, CaptureError> {
        let (source, target, settings) = input.into_parts();
        let bindings = InitializationPlatform::application(owner, io, settings)?;
        let (template, basis) = source.mount()?;
        Self::open(runtime, owner, target, template, basis, bindings)
    }

    pub(in crate::wasm_sandbox) fn begin_runtime(
        runtime: &Arc<StoreRuntime>,
        template: TemplateImage,
        target: CaptureTarget,
        memory_limit: u64,
        log_bytes: usize,
    ) -> Result<Self, CaptureError> {
        Self::open(
            runtime,
            PreparationId::issue()?,
            target,
            template,
            CaptureBasis::Runtime,
            InitializationPlatform::runtime(memory_limit, log_bytes),
        )
    }

    fn open(
        runtime: &Arc<StoreRuntime>,
        owner: PreparationId,
        target: CaptureTarget,
        template: TemplateImage,
        source: CaptureBasis,
        bindings: InitializationPlatform,
    ) -> Result<Self, CaptureError> {
        let guest = PrivateStore::restore(runtime, &template, Services::Initialization(bindings))
            .map_err(CaptureError::activation)?;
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
                target,
                source,
                guest,
                boundary,
            },
        })
    }

    /// Consume the expected step before entering. If a turn fails or
    /// unwinds the store can neither be called again nor captured.
    pub(in crate::wasm_sandbox) fn with_initializer(
        &mut self,
        runtime: &Arc<StoreRuntime>,
        step: InitializationStep<'_>,
        run: impl FnOnce(&mut PrivateStore, InitializationStep<'_>) -> Result<SliceReport, CaptureError>,
    ) -> Result<SliceReport, CaptureError> {
        let state = &mut self.content;
        state.verify_engine(runtime)?;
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
        runtime: &Arc<StoreRuntime>,
    ) -> Result<CaptureState, CaptureError> {
        let state = self.content;
        state.verify_engine(runtime)?;
        if !matches!(state.boundary, Boundary::Complete) {
            return Err(CaptureError::InvalidRequest(
                "capture requires completed initialization",
            ));
        }
        let (memory, record) = state.guest.into_capture()?;
        Ok(CaptureState::seal(
            state.source,
            state.target,
            memory,
            record,
        ))
    }
}

impl Initializing {
    fn verify_engine(&self, runtime: &Arc<StoreRuntime>) -> Result<(), CaptureError> {
        if !self.guest.belongs_to(runtime) {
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
            detail: self.guest.initialization_failure(detail),
        }
    }
}
