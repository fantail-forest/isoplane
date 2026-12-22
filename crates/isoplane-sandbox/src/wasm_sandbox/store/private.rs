//! Execution state of one private store. Only a completed initializer can
//! surrender its mapping, and that handoff drops the callable guest exports.
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{
    api::InitializationStep, entry::SliceExecutor, guest::GuestCall, image::CapturedState,
    RemainingBudget, SliceReport,
};
use crate::wasm_sandbox::{
    api::{CaptureError, Completion, InitializationRecord},
    guest::GuestInterface,
    image::{MappedState, TemplateImage},
    runtime::StoreRuntime,
    store::StoreState,
};
#[cfg(any(test, feature = "test-util"))]
use anyhow::Result;
use std::sync::Arc;
use wasmtime::{Memory, Store};

mod call;
mod mapping;
pub(in crate::wasm_sandbox) use call::{CallEvidence, CallGuard};
#[cfg(any(test, feature = "test-util"))]
pub(in crate::wasm_sandbox::store) mod inspection;
pub(super) mod reservation;

pub(in crate::wasm_sandbox) struct LiveMapping {
    exports: GuestInterface,
    pages: MappedMemory,
}

/// Drop the watch before Wasmtime releases the address range and retain
/// the backing until after the store is gone.
pub(in crate::wasm_sandbox) struct MappedMemory {
    state: MappedState,
    store: Store<StoreState>,
    memory: Memory,
    template: TemplateImage,
}

pub struct PrivateStore {
    mapping: LiveMapping,
    runtime: Arc<StoreRuntime>,
    /// A terminal trap or kill is sticky. Successful collection preserves
    /// the last guest boundary for both capture and resumption.
    last: Option<Completion>,
    last_violation: Option<&'static str>,
}

#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::lifecycle::CapabilityCount;

impl PrivateStore {
    pub(super) fn from_mapping(runtime: &Arc<StoreRuntime>, mapping: LiveMapping) -> Self {
        Self {
            mapping,
            runtime: runtime.clone(),
            last: None,
            last_violation: None,
        }
    }

    fn discard_reason(&self) -> Option<&'static str> {
        match self.last? {
            completion if completion.instance_survives() => None,
            Completion::BudgetKill => Some("it was still executing at the B+G hard deadline and was terminated without unwinding"),
            _ => Some("it trapped; traps are never retried on the same memory"),
        }
    }

    pub(super) fn belongs_to(&self, runtime: &Arc<StoreRuntime>) -> bool {
        Arc::ptr_eq(&self.runtime, runtime)
    }

    pub(in crate::wasm_sandbox) fn backing_failed(&self) -> bool {
        self.mapping.backing_failed()
    }

    pub(super) fn initialization_failure(&self, detail: String) -> String {
        match self.mapping.pages.store.data().platform() {
            Some(host) => host.initialization_failure(detail),
            None => detail,
        }
    }

    pub(super) fn into_capture(
        mut self,
    ) -> std::result::Result<(MappedMemory, InitializationRecord), CaptureError> {
        // A self-contained module without an initializer has no guest turn.
        if self.discard_reason().is_some()
            || !self.mapping.pages.store.data().idle()
            || (self.mapping.pages.template().has_initialize()
                && self.last != Some(Completion::Done))
        {
            return Err(CaptureError::InvalidRequest(
                "capture requires completed initialization",
            ));
        }
        let record = self
            .mapping
            .pages
            .store
            .data_mut()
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
        Ok(&mut self.mapping.pages)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn initialization_pal_calls(&self) -> Result<Vec<CapabilityCount>> {
        self.mapping
            .pages
            .store
            .data()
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
        SliceExecutor::private(self, InitializationStep::Application.into(), budget)
    }

    /// Run `isoplane_initialize_runtime`, which starts only the guest's runtime,
    /// before any application code or data loads. A guest without the export
    /// has no separate runtime stage and completes at once.
    #[cfg(any(test, feature = "test-util"))]
    pub fn run_initialize_runtime(&mut self, budget: RemainingBudget) -> SliceReport {
        SliceExecutor::private(self, InitializationStep::Runtime.into(), budget)
    }

    /// Whether the guest supplies a separate runtime stage.
    pub(super) fn has_initialize_runtime(&self) -> bool {
        self.mapping.has_runtime_initializer()
    }

    /// Run `isoplane_gc_hint` under `budget`, which preparation charges to
    /// initialization. A guest without the export completes at once.
    #[cfg(any(test, feature = "test-util"))]
    pub fn run_gc_hint(&mut self, pressure: u8, budget: RemainingBudget) -> SliceReport {
        SliceExecutor::private(self, GuestCall::gc_hint(pressure), budget)
    }
}

impl PrivateStore {
    pub(in crate::wasm_sandbox) fn memory_len(&self) -> usize {
        self.mapping.pages.memory_len()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl PrivateStore {
    pub(in crate::wasm_sandbox) fn is_capture_eligible(&self) -> bool {
        self.mapping.pages.store.data().idle() && self.last.is_some_and(|c| c.instance_survives())
    }

    pub(in crate::wasm_sandbox) fn memory(&mut self) -> &mut [u8] {
        self.mapping.pages.memory_mut()
    }

    pub(in crate::wasm_sandbox) fn capture_mutable_state(&mut self) -> Result<CapturedState> {
        if let Some(why) = self.discard_reason() {
            anyhow::bail!("refusing to capture a discarded instance ({why}); its memory is a state no execution produced");
        }
        self.mapping.pages.capture_mutable_state()
    }
}
