//! Access to a live mapping. Capturing it or building a verification probe
//! consumes these entry points and leaves only memory and mutable state.
use super::{GuestInterface, MappedState, StoreState};
use crate::wasm_sandbox::{store::CallGuard, Result};
#[cfg(target_os = "linux")]
use anyhow::Context;

impl MappedState {
    pub(in crate::wasm_sandbox) fn has_runtime_initializer(&self) -> bool {
        self.exports.has_runtime_initializer()
    }

    pub(in crate::wasm_sandbox) fn context(&self) -> &StoreState {
        self.pages.store.data()
    }

    pub(in crate::wasm_sandbox) fn context_mut(&mut self) -> &mut StoreState {
        self.pages.store.data_mut()
    }

    pub(in crate::wasm_sandbox) fn set_deadline(&mut self, ticks: u64) {
        self.pages.store.set_epoch_deadline(ticks);
    }

    pub(in crate::wasm_sandbox) fn call_window(&mut self) -> (&GuestInterface, CallGuard<'_>) {
        (
            &self.exports,
            CallGuard::new(&mut self.pages.store, self.pages.memory),
        )
    }

    #[cfg(test)]
    pub(in crate::wasm_sandbox) fn epoch_driver(&self) -> wasmtime::Engine {
        self.pages.store.engine().clone()
    }

    #[cfg(target_os = "linux")]
    pub(in crate::wasm_sandbox) fn prepare_growth(&mut self) -> Result<()> {
        let ceiling_bytes = self.pages.store.data().limits.ceiling_bytes;
        self.pages
            .memory
            .prepare_growth(&mut self.pages.store, ceiling_bytes)
            .map_err(anyhow::Error::from)
            .context("preparing guest memory growth before admission")?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(in crate::wasm_sandbox) fn discard_private_pages(&mut self) -> Result<()> {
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

    /// Rebinding cannot increase either memory ceiling of a reservation.
    pub(in crate::wasm_sandbox) fn rebind(&mut self, mut data: StoreState) -> Result<()> {
        let retained = &self.context().limits;
        data.limits.ceiling_bytes = data.limits.ceiling_bytes.min(retained.ceiling_bytes);
        data.limits.memory_limit_bytes = data
            .limits
            .memory_limit_bytes
            .min(retained.memory_limit_bytes);
        anyhow::ensure!(
            self.pages.memory_len() <= data.limits.memory_limit_bytes,
            "retained memory exceeds the instance's memory limit"
        );
        data.memory = Some(self.pages.memory);
        *self.context_mut() = data;
        self.pages
            .mutable
            .reset_globals(&mut self.pages.store, &self.pages.template)
    }
}
