//! Execution state of one private store. Only a completed initializer can
//! surrender its mapping, and that handoff drops the callable guest exports.
use crate::wasm_sandbox::{
    api::{CaptureError, Completion, InitializationRecord},
    image::{MappedMemory, MappedState},
    runtime::StoreRuntime,
};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{
    entry::{Entry, SliceExecutor},
    CapturedState, RemainingBudget, Result, SliceReport,
};
use std::sync::Arc;

pub struct PrivateStore {
    pub(super) mapping: MappedState,
    pub(super) runtime: Arc<StoreRuntime>,
    /// Set when a call ended in a way [`Completion::instance_survives`] says leaves
    /// the instance inconsistent. wasmtime does not poison a store after a
    /// trap, so every entry point checks this and refuses.
    pub(super) discarded: Option<&'static str>,
    pub(super) last: Option<Completion>,
    pub(super) last_violation: Option<&'static str>,
}

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::lifecycle::CapabilityCount;

impl PrivateStore {
    pub(super) fn from_mapping(runtime: &Arc<StoreRuntime>, mapping: MappedState) -> Self {
        Self {
            mapping,
            runtime: runtime.clone(),
            discarded: None,
            last: None,
            last_violation: None,
        }
    }

    pub(in crate::wasm_sandbox) fn report_storage_failure(&self) {
        self.mapping.pages().template().report_storage_failure();
    }

    pub(in crate::wasm_sandbox) fn backing_failed(&self) -> bool {
        self.mapping.pages().backing_failed()
    }

    pub(super) fn initialization_failure(&self, detail: String) -> String {
        match self.mapping.context().platform() {
            Some(host) => host.initialization_failure(detail),
            None => detail,
        }
    }

    pub(super) fn into_capture(
        mut self,
    ) -> std::result::Result<(MappedMemory, InitializationRecord), CaptureError> {
        // A self-contained module without an initializer has no guest turn.
        if self.discarded.is_some()
            || self.mapping.context().wasm_depth != 0
            || (self.mapping.pages().template().has_initialize()
                && self.last != Some(Completion::Done))
        {
            return Err(CaptureError::InvalidRequest(
                "capture requires completed initialization",
            ));
        }
        let record = self
            .mapping
            .context_mut()
            .detach()
            .ok_or(CaptureError::InvalidRequest(
                "capture requires a bound initializer",
            ))?
            .finish_initialization()?;
        Ok((self.mapping.into_memory(), record))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) fn completed_mapping(
        &mut self,
    ) -> std::result::Result<&mut MappedMemory, crate::wasm_sandbox::PreparedError> {
        if !self.is_capture_eligible() || self.last != Some(Completion::Done) {
            return Err(crate::wasm_sandbox::PreparedError::Invalid(
                "layer requires its own successfully completed initializer",
            ));
        }
        Ok(self.mapping.pages_mut())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn initialization_pal_calls(&self) -> Result<Vec<CapabilityCount>> {
        self.mapping
            .context()
            .platform()
            .map(|platform| platform.initialization_calls())
            .ok_or_else(|| anyhow::anyhow!("unbound store"))
    }

    /// The import that tripped capability policy on the last call, if any.
    pub fn last_capability_violation(&self) -> Option<&'static str> {
        self.last_violation
    }

    /// Run `isoplane_initialize`, for pre-initialisation. Ordinary activation
    /// never calls this; the template already ran it.
    #[cfg(any(test, feature = "test-util"))]
    pub fn run_initialize(&mut self, budget: RemainingBudget) -> SliceReport {
        SliceExecutor::private(self, Entry::Initialize, budget)
    }

    /// Run `isoplane_initialize_runtime`, which starts only the guest's runtime,
    /// before any application code or data loads. A guest without the export
    /// has no separate runtime stage and completes at once.
    #[cfg(any(test, feature = "test-util"))]
    pub fn run_initialize_runtime(&mut self, budget: RemainingBudget) -> SliceReport {
        SliceExecutor::private(self, Entry::InitializeRuntime, budget)
    }

    /// Whether the guest supplies a separate runtime stage.
    pub fn has_initialize_runtime(&self) -> bool {
        self.mapping.has_runtime_initializer()
    }

    /// Run `isoplane_gc_hint` under `budget`, which preparation charges to
    /// initialization. A guest without the export completes at once.
    #[cfg(any(test, feature = "test-util"))]
    pub fn run_gc_hint(&mut self, pressure: u8, budget: RemainingBudget) -> SliceReport {
        SliceExecutor::private(self, Entry::GcHint(pressure), budget)
    }
}

impl PrivateStore {
    pub(in crate::wasm_sandbox) fn memory_len(&self) -> usize {
        self.mapping.pages().memory_len()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl PrivateStore {
    pub(in crate::wasm_sandbox) fn is_capture_eligible(&self) -> bool {
        self.discarded.is_none()
            && self.mapping.context().wasm_depth == 0
            && self.last.is_some_and(|c| c.instance_survives())
    }

    pub(in crate::wasm_sandbox) fn memory(&mut self) -> &mut [u8] {
        self.mapping.pages_mut().memory_mut()
    }

    pub(in crate::wasm_sandbox) fn capture_mutable_state(&mut self) -> Result<CapturedState> {
        if let Some(why) = self.discarded {
            anyhow::bail!("refusing to capture a discarded instance ({why}); its memory is a state no execution produced");
        }
        self.mapping.pages_mut().capture_mutable_state()
    }
}
