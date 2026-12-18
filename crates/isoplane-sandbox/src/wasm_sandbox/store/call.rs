//! A synchronous call borrows only the exports, argument window and
//! Wasmtime call context of an already claimed store.
use super::{
    context::{Kill, Meter, StoreState},
    PrivateStore,
};
use crate::wasm_sandbox::{
    abi::{self, GuestFailure, GuestTrap},
    entry::watchdog::Shared,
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
    pub(in crate::wasm_sandbox) fn new(
        store: &'store mut Store<StoreState>,
        memory: Memory,
    ) -> Self {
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
    pub(in crate::wasm_sandbox) kill: Option<Kill>,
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
        let state = self.mapping.context_mut();
        let depth = state.wasm_depth;
        if depth != 0 {
            return Err(GuestFailure {
                kind: GuestTrap::Reentrant,
                message: format!("entry with {depth} guest frames still on the stack"),
            });
        }
        let platform = state.platform_mut().ok_or_else(|| GuestFailure {
            kind: GuestTrap::Discarded,
            message: "unbound store".into(),
        })?;
        Ok(platform.begin_slice())
    }

    pub(in crate::wasm_sandbox) fn watchdog(&self) -> Arc<Shared> {
        self.runtime.watchdog()
    }

    pub(in crate::wasm_sandbox) fn arm_call(
        &mut self,
        clock_ms: u64,
        meter: Meter,
    ) -> (&GuestInterface, CallGuard<'_>) {
        self.mapping.context_mut().begin_slice(clock_ms, meter);
        self.mapping.set_deadline(meter.check_ticks);
        self.mapping.call_window()
    }

    pub(in crate::wasm_sandbox) fn disarm_call(&mut self) -> CallEvidence {
        self.mapping.set_deadline(u64::MAX / 2);
        let state = self.mapping.context();
        CallEvidence {
            kill: state.kill,
            growth_refused: state.limits.oom,
            entered_grace: state.grace_at_ns.is_some(),
            memory_bytes: self.mapping.pages().memory_len() as u64,
            storage_failed: self.mapping.pages().faulted(),
        }
    }

    pub(in crate::wasm_sandbox) fn end_call(
        &mut self,
        completion: Completion,
        collecting: bool,
        request_grace: bool,
    ) {
        if let Some(platform) = self.mapping.context_mut().platform_mut() {
            self.last_violation = platform.violation();
            if request_grace {
                platform.enter_grace();
            }
            platform.end_slice();
        }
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
        self.mapping.epoch_driver()
    }

    #[cfg(test)]
    pub(in crate::wasm_sandbox) fn discarded(&self) -> bool {
        self.discarded.is_some()
    }
}
