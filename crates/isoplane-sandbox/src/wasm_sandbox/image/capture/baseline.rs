//! Runtime-only preparation has no wake source or application stage. The
//! reservation and the code lease live on the worker through verification.
use super::{Bindings, Source};
use crate::wasm_sandbox::{
    api::{
        remaining_budget, AdmittedModule, CaptureError, InitializationStep, InitializationTurn,
        ModuleProfile, ModulePurpose, PreparationId,
    },
    image::runtime::{BaselineImage, BaselineRequest, RuntimeImage},
    ModuleHash, TemplateImage, WasmSandbox,
};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

/// Native code bound to one admission. There is no public constructor from
/// a template and a caller-provided digest.
#[derive(Clone)]
pub struct RuntimeCode {
    engine: Arc<WasmSandbox>,
    template: TemplateImage,
    input: ModuleHash,
    profile: ModuleProfile,
}

/// A one-use reservation for an exact approved source and host policy.
pub struct RuntimeInitialization {
    code: RuntimeCode,
    request: BaselineRequest,
    _reservation: OwnedSemaphorePermit,
    directory: PathBuf,
    started: Instant,
    compiled: bool,
}

impl RuntimeCode {
    /// Seal a matching request, its private reconstruction directory and
    /// an occupied worker slot. Refuse empty or mismatched reservations.
    pub fn bind(
        self,
        request: BaselineRequest,
        reservation: OwnedSemaphorePermit,
        directory: PathBuf,
        started: Instant,
        compiled: bool,
    ) -> Result<RuntimeInitialization, CaptureError> {
        if request.source.module.digest() != self.input || request.source.policy != self.profile {
            return Err(CaptureError::InvalidRequest(
                "runtime code does not match requested baseline",
            ));
        }
        request.source.check_engine(&self.engine)?;
        if reservation.num_permits() == 0 {
            return Err(CaptureError::Capacity(
                isoplane_contracts::capacity::CapacityError::Exhausted,
            ));
        }
        Ok(RuntimeInitialization {
            code: self,
            request,
            _reservation: reservation,
            directory,
            started,
            compiled,
        })
    }
}

impl RuntimeInitialization {
    /// Return the only sandbox allowed to enter this code.
    pub fn sandbox(&self) -> &Arc<WasmSandbox> {
        &self.code.engine
    }

    fn verify(
        &self,
        store: super::InstanceStore<super::Initializing>,
        spent: u64,
    ) -> Result<BaselineImage, CaptureError> {
        let engine = self.sandbox();
        let verified = engine.capture(store, &self.directory)?;
        let (product, template) = verified.encode(self.started, spent, self.compiled)?;
        let baseline = RuntimeImage::loaded(engine.clone(), template, &self.request)?;
        Ok(BaselineImage { baseline, product })
    }
}

impl WasmSandbox {
    /// Pair an uninitialized native template with its original baseline
    /// admission. Reject other engines, roles, compiler inputs and layers.
    pub fn runtime_code(
        self: &Arc<Self>,
        admission: &AdmittedModule,
        template: TemplateImage,
    ) -> Option<RuntimeCode> {
        let profile = admission.authorizes(self, &template, ModulePurpose::Baseline)?;
        Some(RuntimeCode {
            engine: self.clone(),
            template,
            input: admission.source().digest(),
            profile: profile.clone(),
        })
    }

    /// Run the runtime and collection turns on a bounded disposable store.
    /// Return only a capture that reproduced the original state in isolation.
    pub async fn initialize_runtime(
        self: &Arc<Self>,
        input: RuntimeInitialization,
    ) -> Result<BaselineImage, CaptureError> {
        let cancel = CancellationToken::new();
        let _abandon = cancel.clone().drop_guard();
        let sandbox = self.clone();
        tokio::task::spawn_blocking(move || sandbox.run_runtime(input, &cancel))
            .await
            .map_err(|error| CaptureError::State(error.into()))?
    }

    /// Synchronous entry for SDK builds already on a blocking worker.
    pub fn initialize_runtime_blocking(
        self: &Arc<Self>,
        input: RuntimeInitialization,
    ) -> Result<BaselineImage, CaptureError> {
        self.run_runtime(input, &CancellationToken::new())
    }

    fn run_runtime(
        self: &Arc<Self>,
        input: RuntimeInitialization,
        cancel: &CancellationToken,
    ) -> Result<BaselineImage, CaptureError> {
        if !Arc::ptr_eq(self, input.sandbox()) {
            return Err(CaptureError::InvalidRequest(
                "runtime code belongs to another sandbox",
            ));
        }
        if cancel.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        let source = &input.request.source;
        let identity = source.identity().map_err(CaptureError::Encoding)?;
        let limits = &input.request.limits;
        remaining_budget(limits, 0, Duration::ZERO)?;
        let memory_limit = source
            .policy
            .guest_memory_bytes
            .unwrap_or(source.policy.memory_limit)
            .get();
        let begin = Instant::now();
        let mut store = self.bind_initializer(
            PreparationId::issue()?,
            identity,
            input.code.template.clone(),
            Source::Runtime,
            Bindings::runtime(memory_limit, limits.log_bytes),
        )?;
        let mut spent = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(CaptureError::Cancelled);
            }
            let budget = remaining_budget(limits, spent, begin.elapsed())?;
            let step = match store.turn()? {
                InitializationTurn::Runtime => InitializationStep::Runtime,
                InitializationTurn::Collect => InitializationStep::Collect,
                InitializationTurn::Complete => break,
                InitializationTurn::Resume => return Err(CaptureError::NoWake),
                InitializationTurn::Application => {
                    return Err(CaptureError::InvalidRequest(
                        "application stage in runtime-only preparation",
                    ))
                }
            };
            let report = self.initialize(&mut store, step, budget)?;
            spent = spent.saturating_add(report.occupancy_ns);
        }
        let result = input
            .verify(store, spent)
            .map_err(|error| CaptureError::Verification(Box::new(error)))?;
        if cancel.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        Ok(result)
    }
}
