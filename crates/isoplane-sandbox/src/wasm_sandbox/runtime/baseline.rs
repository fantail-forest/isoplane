//! Runtime-only preparation has no wake source or application stage. The
//! reservation and the code lease live on the worker through verification.
use crate::wasm_sandbox::store::{Initializing, InstanceStore};
use crate::wasm_sandbox::{
    api::{
        AdmittedModule, CaptureError, InitializationBudget, InitializationStep, InitializationTurn,
        ModuleProfile, ModulePurpose,
    },
    image::{CaptureTarget, TemplateImage},
    BaselineImage, BaselineRequest, ModuleHash, PreparedIdentity, RuntimeImage, WasmSandbox,
};
use isoplane_contracts::capacity::{InitializationLimits, InitializationReservation};
use std::{path::PathBuf, sync::Arc, time::Instant};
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
    identity: PreparedIdentity,
    limits: InitializationLimits,
    _reservation: InitializationReservation,
    directory: PathBuf,
    started: Instant,
    compiled: bool,
}

impl RuntimeCode {
    /// Seal a matching request, its private reconstruction directory and
    /// the occupied worker slot in one single-use initialization input.
    pub fn bind(
        self,
        request: BaselineRequest,
        reservation: InitializationReservation,
        directory: PathBuf,
        started: Instant,
        compiled: bool,
    ) -> Result<RuntimeInitialization, CaptureError> {
        if request.source.module.digest() != self.input || request.source.policy != self.profile {
            return Err(CaptureError::InvalidRequest(
                "runtime code does not match requested baseline",
            ));
        }
        let identity = request.source.check_engine(&self.engine)?;
        Ok(RuntimeInitialization {
            code: self,
            identity,
            limits: request.limits,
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
}

impl WasmSandbox {
    /// Pair an uninitialized native template with its original baseline
    /// admission. Reject other engines, roles, compiler inputs and layers.
    pub fn runtime_code(
        self: &Arc<Self>,
        admission: &AdmittedModule,
        code: crate::wasm_sandbox::CompiledModule,
    ) -> Option<RuntimeCode> {
        let (template, profile) = code.bind(self, admission, ModulePurpose::Baseline)?;
        Some(RuntimeCode {
            engine: self.clone(),
            template,
            input: admission.source_digest(),
            profile,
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

    /// Synchronous entry for a fixture building its baseline on this thread.
    #[cfg(any(test, feature = "test-util"))]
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
        let (store, spent_ns) = self.initialize_baseline(
            input.code,
            CaptureTarget::new(input.identity, input.directory),
            &input.limits,
            cancel,
        )?;
        let result = self
            .capture(store)
            .and_then(|verified| {
                let (product, template) =
                    verified.encode(input.started, spent_ns, input.compiled)?;
                let baseline = RuntimeImage::verified(self.clone(), template, input.identity)?;
                Ok(BaselineImage { baseline, product })
            })
            .map_err(|error| CaptureError::Verification(Box::new(error)))?;
        if cancel.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        Ok(result)
    }

    /// A baseline has no operation receiver. The runtime and collection
    /// turns draw on the same allowance, including the final return check.
    fn initialize_baseline(
        &self,
        code: RuntimeCode,
        target: CaptureTarget,
        limits: &InitializationLimits,
        cancel: &CancellationToken,
    ) -> Result<(InstanceStore<Initializing>, u64), CaptureError> {
        let allowance = InitializationBudget::start(limits)?;
        let mut store = InstanceStore::begin_runtime(
            self.stores(),
            code.template,
            target,
            code.profile.initialization_memory(),
            limits.log_bytes,
        )?;
        let mut spent_ns = 0u64;
        loop {
            if cancel.is_cancelled() {
                return Err(CaptureError::Cancelled);
            }
            let budget = allowance.remaining(spent_ns)?;
            let step = match store.turn()? {
                InitializationTurn::Runtime => InitializationStep::Runtime,
                InitializationTurn::Collect => InitializationStep::Collect,
                InitializationTurn::Complete => return Ok((store, spent_ns)),
                InitializationTurn::Resume => return Err(CaptureError::NoWake),
                InitializationTurn::Application => {
                    return Err(CaptureError::InvalidRequest(
                        "application stage in runtime-only preparation",
                    ))
                }
            };
            let report = self.initialize(&mut store, step, budget)?;
            spent_ns = spent_ns.saturating_add(report.occupancy_ns);
        }
    }
}

impl WasmSandbox {
    /// Derive the full local release target from a prepared identity before
    /// decoding any native bytes.
    pub fn baseline_profile(
        &self,
        identity: PreparedIdentity,
    ) -> isoplane_providers::artifact_manager::BaselineProfile {
        isoplane_providers::artifact_manager::BaselineProfile {
            input_hash: identity.input_hash,
            runtime_profile: identity.runtime_profile,
            initialization_hash: identity.initialization_hash,
            target: env!("ISOPLANE_NATIVE_TARGET").to_owned(),
            engine: self.compiler_fingerprint().to_owned(),
            abi: isoplane_contracts::guest::ABI_REV,
            features: crate::wasm_sandbox::admission::ENGINE_FEATURES.bits(),
        }
    }
}
