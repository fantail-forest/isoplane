//! A synchronous call borrows only the exports, argument window and
//! Wasmtime call context of an already claimed store.
use super::{PrivateStore, StoreState};
use crate::wasm_sandbox::{
    abi::{self, GuestFailure, GuestTrap},
    api::Interruption,
    entry::{watchdog::Shared, SliceMeter},
    guest::GuestInterface,
    Completion,
};
use std::sync::Arc;
use wasmtime::{Memory, Store, TypedFunc, WasmParams, WasmResults};

pub(in crate::wasm_sandbox) struct CallGuard<'store> {
    store: &'store mut Store<StoreState>,
    memory: Memory,
}

impl<'store> CallGuard<'store> {
    fn new(store: &'store mut Store<StoreState>, memory: Memory) -> Self {
        Self { store, memory }
    }

    pub(in crate::wasm_sandbox) fn invoke<P: WasmParams, R: WasmResults>(
        &mut self,
        export: &TypedFunc<P, R>,
        parameters: P,
    ) -> wasmtime::Result<R> {
        export.call(&mut *self.store, parameters)
    }

    pub(in crate::wasm_sandbox) fn copy_record(
        &mut self,
        address: u32,
        bytes: &[u8],
    ) -> wasmtime::Result<()> {
        let memory = self.memory.data_mut(&mut *self.store);
        let target = abi::region(address as usize, bytes.len(), memory.len())?;
        memory[target].copy_from_slice(bytes);
        Ok(())
    }
}

/// Latched observations survive the end of metering. Trap translation
/// never needs to take another borrow of the store or its backing.
pub(in crate::wasm_sandbox) struct CallEvidence {
    pub(in crate::wasm_sandbox) interruption: Option<Interruption>,
    pub(in crate::wasm_sandbox) growth_refused: bool,
    pub(in crate::wasm_sandbox) storage_failed: bool,
    pub(in crate::wasm_sandbox) entered_grace: bool,
    pub(in crate::wasm_sandbox) memory_bytes: u64,
}

impl PrivateStore {
    pub(in crate::wasm_sandbox) fn begin_call(
        &mut self,
        export: &'static str,
    ) -> Result<u64, GuestFailure> {
        if let Some(why) = self.discarded {
            return Err(GuestFailure {
                kind: GuestTrap::Discarded,
                message: format!(
                    "`{export}` called on a discarded instance, discarded because {why}"
                ),
            });
        }
        self.mapping.pages.store.data_mut().begin_call()
    }

    pub(in crate::wasm_sandbox) fn watchdog(&self) -> Arc<Shared> {
        self.runtime.watchdog()
    }

    pub(in crate::wasm_sandbox) fn arm_call(
        &mut self,
        clock_ms: u64,
        meter: SliceMeter,
    ) -> (&GuestInterface, CallGuard<'_>) {
        let pages = &mut self.mapping.pages;
        pages.store.data_mut().begin_slice(clock_ms, meter);
        pages.store.set_epoch_deadline(1);
        (
            &self.mapping.exports,
            CallGuard::new(&mut pages.store, pages.memory),
        )
    }

    pub(in crate::wasm_sandbox) fn disarm_call(&mut self) -> CallEvidence {
        let pages = &mut self.mapping.pages;
        pages.store.set_epoch_deadline(u64::MAX / 2);
        let memory_bytes = pages.memory_len() as u64;
        let failed = pages.state.faulted();
        pages.store.data_mut().disarm(memory_bytes, failed)
    }

    pub(in crate::wasm_sandbox) fn end_call(
        &mut self,
        completion: Completion,
        collecting: bool,
        request_grace: bool,
    ) {
        self.last_violation = self.mapping.pages.store.data_mut().end_call(request_grace);
        // A successful GC hint preserves the last resumable boundary.
        if !collecting || !completion.instance_survives() {
            self.last = Some(completion);
        }
        if !completion.instance_survives() {
            self.discarded=Some(match completion {
                Completion::BudgetKill => "it was still executing at the B+G hard deadline and was terminated without unwinding",
                _ => "it trapped; traps are never retried on the same memory",
            });
        }
    }

    #[cfg(test)]
    pub(in crate::wasm_sandbox) fn epoch_driver(&self) -> wasmtime::Engine {
        self.mapping.pages.store.engine().clone()
    }

    #[cfg(test)]
    pub(in crate::wasm_sandbox) fn discarded(&self) -> bool {
        self.discarded.is_some()
    }
}
