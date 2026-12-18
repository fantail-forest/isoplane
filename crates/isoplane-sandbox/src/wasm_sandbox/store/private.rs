//! Private memory and mappings used for initialization, capture and guest entry.
use std::sync::Arc;

use wasmtime::{Memory, Store};

use crate::wasm_sandbox::api::Completion;

#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::entry::{Entry, SliceExecutor};
use crate::wasm_sandbox::guest::GuestInterface;
use crate::wasm_sandbox::image::{MutableExports, TemplateImage};
use crate::wasm_sandbox::store::context::StoreState;
use crate::wasm_sandbox::{runtime::StoreRuntime, CapturedState, Result};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{RemainingBudget, SliceReport};

/// The wasmtime side of an activation.
pub(super) struct LiveState {
    /// Watches memory mapped from the template's storage; declared first so
    /// the range is released before the store frees it.
    #[cfg(target_os = "linux")]
    pub(super) storage: Option<crate::wasm_sandbox::image::fault::Watch>,
    pub(super) store: Store<StoreState>,
    pub(super) memory: Memory,
    pub(super) exports: GuestInterface,
    pub(super) mutable: MutableExports,
}

/// A freshly restored store. Preparation can inspect and seal it. Once bound
/// to a serving instance only the single-use call API can reach this state.
pub struct MappedState {
    pub(super) live: LiveState,
    // Unmap the live store before the template releases its storage leases.
    pub(super) template: TemplateImage,
    pub(super) runtime: Arc<StoreRuntime>,
    /// Set when a call ended in a way [`Completion::instance_survives`] says leaves
    /// the instance inconsistent. wasmtime does not poison a store after a
    /// trap, so every entry point checks this and refuses.
    pub(super) discarded: Option<&'static str>,
    pub(super) last: Option<Completion>,
    pub(super) last_violation: Option<&'static str>,
}

use isoplane_contracts::lifecycle::CapabilityCount;

impl MappedState {
    pub(in crate::wasm_sandbox) fn from_mapping(
        runtime: Arc<StoreRuntime>,
        template: TemplateImage,
        store: Store<StoreState>,
        memory: Memory,
        exports: GuestInterface,
        mutable: MutableExports,
        #[cfg(target_os = "linux")] storage: Option<crate::wasm_sandbox::image::fault::Watch>,
    ) -> Self {
        Self {
            live: LiveState {
                #[cfg(target_os = "linux")]
                storage,
                store,
                memory,
                exports,
                mutable,
            },
            template,
            runtime,
            discarded: None,
            last: None,
            last_violation: None,
        }
    }

    pub(in crate::wasm_sandbox) fn report_storage_failure(&self) {
        self.template.report_storage_failure();
    }

    /// The capture basis always comes from the live mapping. An
    /// initializer carries no independent copy of its template.
    pub(in crate::wasm_sandbox) fn capture_source(&self) -> TemplateImage {
        self.template.clone()
    }

    /// Reconstruct for comparison on this exact runtime. The probe has
    /// no operation channel and never enters a guest export.
    pub(in crate::wasm_sandbox) fn map_probe(
        &self,
        template: &TemplateImage,
        bindings: &crate::wasm_sandbox::platform::InitializationPlatform,
    ) -> Result<Self> {
        template.map(
            &self.runtime,
            crate::wasm_sandbox::image::MapAccess::Initialization(Box::new(bindings.probe())),
        )
    }

    pub(in crate::wasm_sandbox) fn completed_for(&self, template: &TemplateImage) -> bool {
        self.is_capture_eligible()
            && self.last == Some(Completion::Done)
            && self.template.same_backing(template)
    }

    /// Reading a mapped page can also fail during capture and verification,
    /// when there is no active guest call to classify the failure.
    pub(in crate::wasm_sandbox) fn backing_failed(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self
            .live
            .storage
            .as_ref()
            .is_some_and(crate::wasm_sandbox::image::fault::Watch::faulted)
        {
            self.report_storage_failure();
        }
        self.template.storage_failed()
    }
    /// Runtime capabilities answered during initialization, counted at the engine boundary.
    pub fn initialization_pal_calls(&self) -> Result<Vec<CapabilityCount>> {
        self.live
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
        self.live.exports.has_runtime_initializer()
    }

    /// Run `isoplane_gc_hint` under `budget`, which preparation charges to
    /// initialization. A guest without the export completes at once.
    #[cfg(any(test, feature = "test-util"))]
    pub fn run_gc_hint(&mut self, pressure: u8, budget: RemainingBudget) -> SliceReport {
        SliceExecutor::private(self, Entry::GcHint(pressure), budget)
    }
}

impl MappedState {
    pub(in crate::wasm_sandbox) fn is_capture_eligible(&self) -> bool {
        self.discarded.is_none()
            && self.live.store.data().wasm_depth == 0
            && self.last.is_some_and(|c| c.instance_survives())
    }

    pub(in crate::wasm_sandbox) fn memory(&mut self) -> &mut [u8] {
        let live = &mut self.live;
        live.memory.data_mut(&mut live.store)
    }

    pub(in crate::wasm_sandbox) fn memory_len(&self) -> usize {
        self.live.memory.data_size(&self.live.store)
    }

    pub(in crate::wasm_sandbox) fn capture_mutable_state(&mut self) -> Result<CapturedState> {
        if let Some(why) = self.discarded {
            anyhow::bail!("refusing to capture a discarded instance ({why}); its memory is a state no execution produced");
        }
        let live = &mut self.live;
        live.mutable
            .capture(&mut live.store, live.memory, &self.template)
    }
}
