//! One private mapping. Wasmtime handles, mutable exports and the backing
//! watch always refer to this same allocation.
use super::{MappedMemory, TemplateImage};
use crate::wasm_sandbox::{CapturedState, Result};

impl MappedMemory {
    pub(in crate::wasm_sandbox) fn template(&self) -> &TemplateImage {
        &self.template
    }

    pub(in crate::wasm_sandbox) fn memory_len(&self) -> usize {
        self.memory.data_size(&self.store)
    }

    pub(in crate::wasm_sandbox) fn memory(&self) -> &[u8] {
        self.memory.data(&self.store)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) fn memory_mut(&mut self) -> &mut [u8] {
        self.memory.data_mut(&mut self.store)
    }

    pub(in crate::wasm_sandbox) fn capture_mutable_state(&mut self) -> Result<CapturedState> {
        self.mutable
            .capture(&mut self.store, self.memory, &self.template)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) fn restore_mutable_state(
        &mut self,
        img: &CapturedState,
    ) -> Result<()> {
        self.mutable.restore(&mut self.store, self.memory, img)
    }

    pub(in crate::wasm_sandbox) fn faulted(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self
            .storage
            .as_ref()
            .is_some_and(super::super::fault::Watch::faulted);
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// Reading a mapped page can also fail during capture and verification,
    /// when there is no active guest call to classify the failure.
    pub(in crate::wasm_sandbox) fn backing_failed(&self) -> bool {
        if self.faulted() {
            self.template.report_storage_failure();
        }
        self.template.storage_failed()
    }
}
