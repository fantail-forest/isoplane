//! Private memory and mappings used for initialization, capture and guest entry.
use std::sync::Arc;

use wasmtime::{Global, Memory, Store, Table};

use isoplane_contracts::guest::invocation::DispatchRecord;
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_contracts::guest::status::PollStatus;

use crate::wasm_sandbox::entry::{Entry, SliceExecutor};
use crate::wasm_sandbox::guest::GuestInterface;
use crate::wasm_sandbox::image::ImageBacking;
use crate::wasm_sandbox::store::context::StoreState;
use crate::wasm_sandbox::{CapturedState, Result, SandboxRuntime, SliceBudget, SliceReport};

/// The wasmtime side of an activation.
pub(crate) struct LiveState {
    /// Watches memory mapped from the template's storage; declared first so
    /// the range is released before the store frees it.
    #[cfg(target_os = "linux")]
    pub(crate) storage: Option<crate::wasm_sandbox::image::fault::Watch>,
    pub(crate) store: Store<StoreState>,
    pub(crate) memory: Memory,
    pub(crate) exports: GuestInterface,
    pub(crate) globals: Vec<Global>,
    pub(crate) tables: Vec<Table>,
    pub(crate) table_baseline: crate::wasm_sandbox::image::capture::mutable::TableBaseline,
}

/// A freshly restored store. Preparation can inspect and seal it. Once bound
/// to a serving instance only the single-use call API can reach this state.
pub struct UnsharedStore {
    pub(crate) live: LiveState,
    // Unmap the live store before the template releases its storage leases.
    pub(crate) template: Arc<ImageBacking>,
    pub(crate) engine: Arc<SandboxRuntime>,
    /// Set when a call ended in a way [`Completion::instance_survives`] says leaves
    /// the instance inconsistent. wasmtime does not poison a store after a
    /// trap, so every entry point checks this and refuses.
    pub(crate) discarded: Option<&'static str>,
    pub(crate) last: Option<Completion>,
    pub(crate) last_violation: Option<&'static str>,
}

use isoplane_contracts::lifecycle::CapabilityCount;

impl UnsharedStore {
    /// Runtime capabilities answered during initialization, counted at the engine boundary.
    pub fn initialization_pal_calls(&self) -> Result<Vec<CapabilityCount>> {
        Ok(self
            .live
            .store
            .data()
            .init_pal_calls
            .iter()
            .map(|(import, calls)| CapabilityCount {
                import: import.to_string(),
                calls: *calls,
            })
            .collect())
    }

    /// The import that tripped capability policy on the last call, if any.
    pub fn last_capability_violation(&self) -> Option<&'static str> {
        self.last_violation
    }

    /// Run `isoplane_initialize`, for pre-initialisation. Ordinary activation
    /// never calls this; the template already ran it.
    pub fn run_initialize(&mut self, budget: SliceBudget) -> SliceReport {
        SliceExecutor::borrow(self).run(budget, Entry::Initialize)
    }

    /// Run `isoplane_initialize_runtime`, which starts only the guest's runtime,
    /// before any application code or data loads. A guest without the export
    /// has no separate runtime stage and completes at once.
    pub fn run_initialize_runtime(&mut self, budget: SliceBudget) -> SliceReport {
        SliceExecutor::borrow(self).run(budget, Entry::InitializeRuntime)
    }

    /// Whether the guest exports `isoplane_initialize_runtime`, so that
    /// [`UnsharedStore::run_initialize_runtime`] runs guest code.
    pub fn has_initialize_runtime(&self) -> bool {
        self.live.exports.has_runtime_initializer()
    }

    /// Run `isoplane_gc_hint` under `budget`, which preparation charges to
    /// initialization. A guest without the export completes at once.
    pub fn run_gc_hint(&mut self, pressure: u8, budget: SliceBudget) -> SliceReport {
        SliceExecutor::borrow(self).run(budget, Entry::GcHint(pressure))
    }
}

/// Low-level storage operations for a private store, including initialization
/// and image capture. Serving workers never borrow a backend directly.
pub trait StoreBackend {
    /// Discard resident linear-memory pages after a checkpoint has been saved.
    /// Returns retained mappings when supported, otherwise releases the instance.
    #[cfg(any(test, feature = "test-util"))]
    fn evict(self: Box<Self>) -> Option<Box<dyn crate::wasm_sandbox::ReservedMapping>> {
        None
    }
    /// Run a dispatch to completion, park, or kill.
    fn dispatch(&mut self, rec: &DispatchRecord, budget: SliceBudget) -> SliceReport;
    /// Deliver a completed host future to the dispatch that owns it, in a
    /// slice of that dispatch.
    fn wake(
        &mut self,
        dispatch: u64,
        future: u64,
        res: &ResultRecord,
        budget: SliceBudget,
    ) -> SliceReport;
    /// Called before hibernation capture so the guest GC can compact and zero
    /// the freed tail; zeroed pages compress out of the delta.
    #[cfg(any(test, feature = "test-util"))]
    fn gc_hint(&mut self, pressure: u8) -> SliceReport;
    /// True only when the last slice returned `pending` and wasmtime reports
    /// no wasm frame on the native stack.
    #[cfg(any(test, feature = "test-util"))]
    fn is_parked(&self) -> bool;
    /// True when the instance may be captured: the stack is empty, the last
    /// slice ended in a state the instance survives, and it is not discarded.
    /// This includes idle stores whose last call returned successfully.
    fn is_capture_eligible(&self) -> bool;
    /// Linear memory.
    fn memory(&mut self) -> &mut [u8];
    /// Whether host code read storage beneath this instance after it failed,
    /// so its memory, or a comparison against its template, is no longer what
    /// execution produced. Hibernation asks after reading memory.
    #[cfg(any(test, feature = "test-util"))]
    fn storage_failed(&self) -> bool;
    fn memory_len(&self) -> usize;
    /// Byte ranges of linear memory that may differ from the template, in
    /// ascending order, or `None` when the instance cannot tell and every page
    /// has to be compared with the template.
    #[cfg(any(test, feature = "test-util"))]
    fn changed_ranges(&mut self) -> Option<Vec<std::ops::Range<u64>>> {
        None
    }
    /// Globals and tables. Linear memory is diffed by the checkpoint codec.
    fn capture_mutable_state(&mut self) -> Result<CapturedState>;
    #[cfg(any(test, feature = "test-util"))]
    fn restore_mutable_state(&mut self, img: &CapturedState) -> Result<()>;
}

/// How a slice ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Completion {
    Done,
    /// The dispatch cooperatively cancelled, leaving a reusable instance.
    Cancelled,
    /// An application exception failed the dispatch, leaving a reusable instance.
    Failed,
    /// Returned `pending`: empty stack, futures registered.
    Parked,
    /// Guest fault. The instance is discarded.
    Trapped,
    /// Still executing at B+G and terminated without unwinding. The instance
    /// is discarded: its memory is a state no execution produced.
    BudgetKill,
    /// Entered grace and returned inside it. The dispatch still fails, but
    /// nothing was killed: the instance is consistent and stays.
    BudgetExit,
}

impl Completion {
    pub fn from_status(s: PollStatus) -> Self {
        match s {
            PollStatus::Done { .. } => Completion::Done,
            PollStatus::Cancelled => Completion::Cancelled,
            PollStatus::Failed => Completion::Failed,
            PollStatus::Pending => Completion::Parked,
            PollStatus::Trapped { .. } => Completion::Trapped,
        }
    }
    /// Whether the instance may be reused.
    pub fn instance_survives(self) -> bool {
        matches!(
            self,
            Completion::Done
                | Completion::Cancelled
                | Completion::Failed
                | Completion::Parked
                | Completion::BudgetExit
        )
    }
}

impl StoreBackend for UnsharedStore {
    #[cfg(any(test, feature = "test-util"))]
    fn evict(self: Box<Self>) -> Option<Box<dyn crate::wasm_sandbox::ReservedMapping>> {
        crate::wasm_sandbox::store::reservation::evict(*self)
    }
    fn dispatch(&mut self, rec: &DispatchRecord, budget: SliceBudget) -> SliceReport {
        SliceExecutor::borrow(self).run(budget, Entry::Handle(rec))
    }

    fn wake(
        &mut self,
        dispatch: u64,
        future: u64,
        res: &ResultRecord,
        budget: SliceBudget,
    ) -> SliceReport {
        SliceExecutor::borrow(self).run(budget, Entry::Wake(dispatch, future, res))
    }

    #[cfg(any(test, feature = "test-util"))]
    fn gc_hint(&mut self, pressure: u8) -> SliceReport {
        // The hint runs on the hibernation path with no dispatch budget of its
        // own; the HTTP budget stops a guest turning it into free compute.
        self.run_gc_hint(pressure, SliceBudget::default())
    }

    /// A guest that busy-waits never returns, so its frame never leaves the
    /// stack and it is never a capture candidate; it dies at its occupancy budget.
    #[cfg(any(test, feature = "test-util"))]
    fn is_parked(&self) -> bool {
        self.discarded.is_none()
            && self.live.store.data().wasm_depth == 0
            && self.last == Some(Completion::Parked)
    }

    fn is_capture_eligible(&self) -> bool {
        self.discarded.is_none()
            && self.live.store.data().wasm_depth == 0
            && self.last.is_some_and(|c| c.instance_survives())
    }

    #[cfg(any(test, feature = "test-util"))]
    fn storage_failed(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self
            .live
            .storage
            .as_ref()
            .is_some_and(crate::wasm_sandbox::image::fault::Watch::faulted)
        {
            return true;
        }
        self.template.storage_failed()
    }

    fn memory(&mut self) -> &mut [u8] {
        let live = &mut self.live;
        live.memory.data_mut(&mut live.store)
    }

    fn memory_len(&self) -> usize {
        self.live.memory.data_size(&self.live.store)
    }

    #[cfg(any(test, feature = "test-util"))]
    fn changed_ranges(&mut self) -> Option<Vec<std::ops::Range<u64>>> {
        // A layered template maps its memory privately from the layer file, so
        // a page the guest never wrote still reads the template.
        #[cfg(target_os = "linux")]
        if self.template.initialization_layer.is_some() {
            let live = &self.live;
            let address = live.memory.data_ptr(&live.store) as usize;
            let length_bytes = live.memory.data_size(&live.store);
            match crate::wasm_sandbox::image::pages::ranges(
                address,
                length_bytes,
                crate::wasm_sandbox::image::pages::private_copy,
            ) {
                Ok(ranges) => return Some(ranges),
                Err(error) => tracing::warn!(
                    %error,
                    "reading guest page-table state failed; comparing every page with the template"
                ),
            }
        }
        None
    }

    fn capture_mutable_state(&mut self) -> Result<CapturedState> {
        crate::wasm_sandbox::image::capture::mutable::capture_mutable_state(self)
    }

    #[cfg(any(test, feature = "test-util"))]
    fn restore_mutable_state(&mut self, img: &CapturedState) -> Result<()> {
        crate::wasm_sandbox::image::capture::mutable::restore_mutable_state(self, img)
    }
}
