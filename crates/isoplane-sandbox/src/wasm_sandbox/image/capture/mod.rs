//! The sandbox owns the mutable initializer and admits exactly one call
//! per entry. The scheduler decides when that call can run. Capture consumes
//! the private store and verifies the reconstructed state in isolation.
mod bindings;
pub(crate) mod mutable;
use super::format::{PreparedIdentity, PreparedTemplate};
use crate::wasm_sandbox::{
    api::{
        ApplicationInitialization, ApplicationSource, CaptureError, InitializationStep,
        InitializationTurn, PreparationId, PreparationOperations, RuntimeInitialization,
    },
    store::InstanceStore,
    Completion, ExecutionLimit, GuestFileSystem, SliceBudget, SliceReport, StoreBackend,
    TemplateImage, TrapKind, UnsharedStore, WasmSandbox,
};
use bindings::Bindings;
use isoplane_providers::application_secret_source::GuestSettings;
use std::path::Path;
use std::sync::Arc;

enum Source {
    Runtime,
    Over(TemplateImage),
    #[cfg(feature = "rust-guests")]
    Whole,
}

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
    source: Source,
    template: TemplateImage,
    guest: UnsharedStore,
    bindings: Bindings,
    boundary: Boundary,
}

/// Only a fully verified capture reaches this type.
pub struct VerifiedCapture {
    prepared: PreparedTemplate,
    restored: TemplateImage,
    pal_calls: Vec<isoplane_contracts::lifecycle::CapabilityCount>,
    logs: Vec<String>,
}

impl VerifiedCapture {
    /// The image restored and checked while the initializer still owned
    /// the original store.
    pub fn restored(&self) -> &TemplateImage {
        &self.restored
    }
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
}

impl WasmSandbox {
    /// Bind a disposable baseline without any application capability.
    pub fn initialize_runtime(
        &self,
        input: RuntimeInitialization,
        owner: PreparationId,
    ) -> Result<InstanceStore<Initializing>, CaptureError> {
        if !input.code.inner.application_files.files().is_empty() {
            return Err(CaptureError::InvalidRequest(
                "baseline cannot include application files",
            ));
        }
        self.bind_initializer(
            owner,
            input.identity,
            input.code,
            Source::Runtime,
            Bindings::runtime(input.memory_limit, input.log_bytes),
        )
    }

    /// A preparation store cannot be promoted to a serving instance.
    pub fn begin_initialization(
        &self,
        input: ApplicationInitialization,
        owner: PreparationId,
    ) -> Result<InstanceStore<Initializing>, CaptureError> {
        let identity = input.identity;
        let (bindings, source, files) = Bindings::application(owner, input)?;
        let (code, source) = match source {
            ApplicationSource::Baseline(base) => (base.clone(), Source::Over(base)),
            #[cfg(feature = "rust-guests")]
            ApplicationSource::Whole(code) => (code, Source::Whole),
        };
        let code = code
            .with_application_files(files)
            .map_err(CaptureError::State)?;
        self.bind_initializer(owner, identity, code, source, bindings)
    }

    fn bind_initializer(
        &self,
        owner: PreparationId,
        identity: PreparedIdentity,
        template: TemplateImage,
        source: Source,
        bindings: Bindings,
    ) -> Result<InstanceStore<Initializing>, CaptureError> {
        let guest = self
            .activate_initialization(&template, Box::new(bindings.clone()))
            .map_err(CaptureError::State)?;
        let boundary = match &source {
            Source::Runtime if !template.has_initialize() || !guest.has_initialize_runtime() => {
                return Err(CaptureError::InvalidRequest(
                    "a runtime baseline requires both initialization exports",
                ))
            }
            Source::Runtime => Boundary::Begin(Stage::Runtime),
            Source::Over(_) if !template.has_initialize() => {
                return Err(CaptureError::InvalidRequest(
                    "application initializer is missing",
                ))
            }
            Source::Over(_) => Boundary::Begin(Stage::Application),
            #[cfg(feature = "rust-guests")]
            Source::Whole if !template.has_initialize() => Boundary::Complete,
            #[cfg(feature = "rust-guests")]
            Source::Whole if guest.has_initialize_runtime() => Boundary::Begin(Stage::Runtime),
            #[cfg(feature = "rust-guests")]
            Source::Whole => Boundary::Begin(Stage::Application),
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

    /// Run exactly one bounded entry. A failed or unwound step consumes
    /// permission to enter, including when the caller still holds the store.
    pub fn initialize(
        &self,
        store: &mut InstanceStore<Initializing>,
        step: InitializationStep<'_>,
        budget: SliceBudget,
    ) -> Result<SliceReport, CaptureError> {
        let state = &mut store.content;
        state.verify_engine(self)?;
        let boundary = std::mem::replace(&mut state.boundary, Boundary::Failed);
        if budget.slice_wall_ms_cap == 0 {
            return Err(CaptureError::Deadline);
        }
        if budget.spent_ns >= budget.budget_ns() {
            return Err(CaptureError::Budget { completion: None });
        }
        let (stage, report) = match (boundary, step) {
            (Boundary::Begin(Stage::Runtime), InitializationStep::Runtime) => {
                (Stage::Runtime, state.guest.run_initialize_runtime(budget))
            }
            (Boundary::Begin(Stage::Application), InitializationStep::Application) => {
                (Stage::Application, state.guest.run_initialize(budget))
            }
            (
                Boundary::Resume(stage),
                InitializationStep::Resume {
                    owner,
                    operation,
                    result,
                },
            ) if owner == state.owner => (stage, state.guest.wake(0, operation, result, budget)),
            (Boundary::Collect(stage), InitializationStep::Collect) => (
                stage,
                state
                    .guest
                    .run_gc_hint(isoplane_contracts::guest::exports::GC_HINT_SNAPSHOT, budget),
            ),
            _ => {
                return Err(CaptureError::InvalidRequest(
                    "unexpected initialization step or completion owner",
                ))
            }
        };
        state.boundary = match report.completion {
            Completion::Parked => Boundary::Resume(stage),
            Completion::Done if !matches!(boundary, Boundary::Collect(_)) => {
                Boundary::Collect(stage)
            }
            #[cfg(feature = "rust-guests")]
            Completion::Done
                if matches!((&state.source, stage), (Source::Whole, Stage::Runtime)) =>
            {
                Boundary::Begin(Stage::Application)
            }
            Completion::Done => Boundary::Complete,
            _ => return Err(state.failure(report)),
        };
        Ok(report)
    }

    /// Reinstantiate from the encoded payload, including backing layers,
    /// without calling either initializer. Compare memory and mutable state.
    pub fn capture(
        &self,
        store: InstanceStore<Initializing>,
        storage: &Path,
    ) -> Result<VerifiedCapture, CaptureError> {
        let mut state = store.content;
        state.verify_engine(self)?;
        if !matches!(state.boundary, Boundary::Complete) {
            return Err(CaptureError::InvalidRequest(
                "capture requires completed initialization",
            ));
        }
        let resources = state.bindings.resources()?;
        let guest = &mut state.guest;
        let prepared = match &state.source {
            Source::Runtime => {
                self.prepare_runtime_baseline(&state.template, guest, state.identity, resources)
            }
            Source::Over(_) => self.prepare_initialized_template_over(
                &state.template,
                guest,
                state.identity,
                resources,
            ),
            #[cfg(feature = "rust-guests")]
            Source::Whole if !state.template.has_initialize() => {
                self.prepare_unchanged(&state.template, state.identity)
            }
            #[cfg(feature = "rust-guests")]
            Source::Whole => {
                self.prepare_initialized_template(&state.template, guest, state.identity, resources)
            }
        }
        .map_err(|e| CaptureError::State(e.into()))?;
        let captured = guest.capture_mutable_state().map_err(CaptureError::State)?;
        let restored = if let Source::Over(base) = &state.source {
            self.load_prepared_product_over_in(base, &prepared, storage)
        } else {
            self.load_prepared_product_in(&prepared, storage)
        }
        .map_err(|e| CaptureError::State(e.into()))?;
        let mut probe = self
            .activate_initialization(&restored, Box::new(state.bindings.clone()))
            .map_err(CaptureError::State)?;
        if probe.memory() != guest.memory() {
            return Err(CaptureError::RestoreMismatch("memory"));
        }
        let loaded = probe.capture_mutable_state().map_err(CaptureError::State)?;
        if postcard::to_allocvec(&captured).map_err(CaptureError::Encoding)?
            != postcard::to_allocvec(&loaded).map_err(CaptureError::Encoding)?
        {
            return Err(CaptureError::RestoreMismatch("mutable state"));
        }
        let pal_calls = guest
            .initialization_pal_calls()
            .map_err(CaptureError::State)?;
        Ok(VerifiedCapture {
            prepared,
            restored,
            pal_calls,
            logs: state.bindings.logs(),
        })
    }
}

impl Initializing {
    fn verify_engine(&self, sandbox: &WasmSandbox) -> Result<(), CaptureError> {
        if !Arc::ptr_eq(&self.guest.engine, &sandbox.inner) {
            return Err(CaptureError::InvalidRequest(
                "initialization belongs to a different sandbox",
            ));
        }
        if self.template.storage_failed() {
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
            .is_some_and(|trap| trap.kind == TrapKind::StorageFault)
        {
            return CaptureError::StorageFault;
        }
        if let Some(import) = self.guest.last_capability_violation() {
            if matches!(self.source, Source::Runtime) {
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

mod output;
pub use output::{CaptureOutput, PreparationStatistics};
