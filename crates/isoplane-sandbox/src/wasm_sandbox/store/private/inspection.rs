//! Inspection, snapshot exercises and custom store implementations for tests.
use super::PrivateStore;
use crate::wasm_sandbox::{
    entry::SliceExecutor, CapturedState, Completion, RemainingBudget, Result, SliceEntry,
    SliceReport,
};
use isoplane_contracts::guest::{invocation::GuestDispatch, result::ResultRecord};
use isoplane_contracts::identity::DispatchId;

pub trait StoreBackend {
    /// Discard resident linear-memory pages after a checkpoint has been saved.
    /// Returns retained mappings when supported, otherwise releases the instance.
    fn evict(self: Box<Self>) -> Option<Box<crate::wasm_sandbox::ReservedMapping>> {
        None
    }
    /// One synchronous call on the loan from InstanceStore. The backend
    /// must preserve the start reading obtained before accepting a payload.
    fn enter(
        &mut self,
        entry: SliceEntry<'_>,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport;

    fn dispatch(&mut self, record: &GuestDispatch, budget: RemainingBudget) -> SliceReport {
        self.exercise(SliceEntry::Start(record), budget)
    }

    fn wake(
        &mut self,
        dispatch: DispatchId,
        operation: u64,
        result: &ResultRecord,
        budget: RemainingBudget,
    ) -> SliceReport {
        self.exercise(
            SliceEntry::Resume {
                dispatch,
                operation: operation.into(),
                result,
            },
            budget,
        )
    }

    fn exercise(&mut self, entry: SliceEntry<'_>, budget: RemainingBudget) -> SliceReport {
        match crate::wasm_sandbox::entry::clock::occupancy_nanos() {
            Ok(started_ns) => self.enter(entry, budget, started_ns),
            Err(error) => SliceExecutor::refuse(
                crate::wasm_sandbox::GuestTrap::ClockFailure,
                error.to_string(),
            ),
        }
    }

    /// Called before hibernation capture so the guest GC can compact and zero
    /// the freed tail; zeroed pages compress out of the delta.
    fn gc_hint(&mut self, pressure: u8) -> SliceReport;
    /// True only when the last slice returned `pending` and wasmtime reports
    /// no wasm frame on the native stack.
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
    fn storage_failed(&self) -> bool;
    fn memory_len(&self) -> usize;
    /// Byte ranges of linear memory that may differ from the template, in
    /// ascending order, or `None` when the instance cannot tell and every page
    /// has to be compared with the template.
    fn changed_ranges(&mut self) -> Option<Vec<std::ops::Range<u64>>> {
        None
    }
    /// Globals and tables. Linear memory is diffed by the checkpoint codec.
    fn capture_mutable_state(&mut self) -> Result<CapturedState>;
    fn restore_mutable_state(&mut self, img: &CapturedState) -> Result<()>;
}

impl StoreBackend for PrivateStore {
    fn evict(self: Box<Self>) -> Option<Box<crate::wasm_sandbox::ReservedMapping>> {
        crate::wasm_sandbox::store::reservation::evict(*self)
    }
    fn enter(
        &mut self,
        entry: SliceEntry<'_>,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        SliceExecutor::execute(self, entry.into(), budget, started_ns)
    }

    fn gc_hint(&mut self, pressure: u8) -> SliceReport {
        // The hint runs on the hibernation path with no dispatch budget of its
        // own; the HTTP budget stops a guest turning it into free compute.
        self.run_gc_hint(pressure, RemainingBudget::default())
    }

    /// A guest that busy-waits never returns, so its frame never leaves the
    /// stack and it is never a capture candidate; it dies at its occupancy budget.
    fn is_parked(&self) -> bool {
        self.discarded.is_none()
            && self.mapping.pages.store.data().idle()
            && self.last == Some(Completion::Parked)
    }

    fn is_capture_eligible(&self) -> bool {
        PrivateStore::is_capture_eligible(self)
    }

    fn storage_failed(&self) -> bool {
        self.backing_failed()
    }

    fn memory(&mut self) -> &mut [u8] {
        PrivateStore::memory(self)
    }

    fn memory_len(&self) -> usize {
        PrivateStore::memory_len(self)
    }

    fn changed_ranges(&mut self) -> Option<Vec<std::ops::Range<u64>>> {
        // A layered template maps its memory privately from the layer file, so
        // a page the guest never wrote still reads the template.
        #[cfg(target_os = "linux")]
        if self.mapping.pages.template().supports_reservation() {
            let memory = self.mapping.pages.memory();
            let address = memory.as_ptr() as usize;
            let length_bytes = memory.len();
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
        PrivateStore::capture_mutable_state(self)
    }

    fn restore_mutable_state(&mut self, img: &CapturedState) -> Result<()> {
        if self.discarded.is_some() {
            anyhow::bail!("refusing to restore into a discarded instance");
        }
        self.mapping.pages.restore_mutable_state(img)
    }
}

#[cfg(test)]
use crate::wasm_sandbox::{GuestImport, PlatformServices};
#[cfg(test)]
pub(in crate::wasm_sandbox::store) struct Quiet;
#[cfg(test)]
impl PlatformServices for Quiet {
    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn call_future(
        &mut self,
        _: GuestImport<'_>,
    ) -> Option<isoplane_contracts::identity::OperationId> {
        panic!("unexpected host call")
    }
    fn call_sync(&mut self, _: GuestImport<'_>) -> i64 {
        panic!("unexpected host call")
    }
    fn slice_clock_ms(&self) -> u64 {
        0
    }
}
