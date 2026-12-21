//! Keep the native store private from instantiation through capture.
//! Dropping the guest exports leaves only the operations needed by the codec.
use super::{GuestInterface, LiveMapping, MappedMemory, MappedState, StoreState, TemplateImage};
use crate::wasm_sandbox::image::state::CapturedState;
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use wasmtime::{Memory, Store};

impl LiveMapping {
    pub(in crate::wasm_sandbox) fn bind(
        state: MappedState,
        store: Store<StoreState>,
        memory: Memory,
        instance: wasmtime::Instance,
        template: &TemplateImage,
    ) -> Result<Self> {
        let mut pages = MappedMemory {
            state,
            store,
            memory,
            template: template.clone(),
        };
        let exports = GuestInterface::bind(
            instance,
            &mut pages.store,
            memory,
            template.has_initialize(),
        )?;
        Ok(Self { exports, pages })
    }

    pub(in crate::wasm_sandbox) fn into_memory(self) -> MappedMemory {
        self.pages
    }

    pub(in crate::wasm_sandbox) fn backing_failed(&self) -> bool {
        self.pages.backing_failed()
    }

    pub(super) fn has_runtime_initializer(&self) -> bool {
        self.exports.has_runtime_initializer()
    }
    #[cfg(target_os = "linux")]
    pub(super) fn prepare_growth(&mut self) -> Result<()> {
        let ceiling_bytes = self.pages.store.data().growth_ceiling_bytes();
        self.pages
            .memory
            .prepare_growth(&mut self.pages.store, ceiling_bytes)
            .map_err(anyhow::Error::from)
            .context("preparing guest memory growth before admission")?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn discard_private_pages(&mut self) -> Result<()> {
        let length = self.pages.memory.data_size(&self.pages.store);
        if length != 0 {
            // SAFETY: exclusive ownership of the idle store excludes guest entry.
            // The full page-aligned range is owned by its private template mapping;
            // callers have saved the mutable state they keep.
            let result = unsafe {
                libc::madvise(
                    self.pages.memory.data_ptr(&self.pages.store).cast(),
                    length,
                    libc::MADV_DONTNEED,
                )
            };
            if result != 0 {
                return Err(std::io::Error::last_os_error()).context("discarding guest pages");
            }
        }
        Ok(())
    }

    pub(super) fn rebind(&mut self, data: StoreState) -> Result<()> {
        let footprint = self.pages.memory_len();
        self.pages.store.data_mut().rebind(data, footprint)?;
        self.pages
            .state
            .reset_globals(&mut self.pages.store, &self.pages.template)
    }
}

impl MappedMemory {
    pub(in crate::wasm_sandbox) fn template(&self) -> &TemplateImage {
        &self.template
    }

    pub(super) fn memory_len(&self) -> usize {
        self.memory.data_size(&self.store)
    }

    pub(in crate::wasm_sandbox) fn memory(&self) -> &[u8] {
        self.memory.data(&self.store)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn memory_mut(&mut self) -> &mut [u8] {
        self.memory.data_mut(&mut self.store)
    }

    pub(in crate::wasm_sandbox) fn capture_mutable_state(&mut self) -> Result<CapturedState> {
        self.state
            .capture(&mut self.store, self.memory, &self.template)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn restore_mutable_state(&mut self, img: &CapturedState) -> Result<()> {
        self.state.restore(&mut self.store, self.memory, img)
    }

    /// Reading a mapped page can also fail during capture and verification,
    /// when there is no active guest call to classify the failure.
    pub(in crate::wasm_sandbox) fn backing_failed(&self) -> bool {
        if self.state.faulted() {
            self.template.report_storage_failure();
        }
        self.template.storage_failed()
    }
}
