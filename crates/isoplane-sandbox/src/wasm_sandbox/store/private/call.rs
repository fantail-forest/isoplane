//! A synchronous call borrows only the exports, argument window and
//! Wasmtime call context of an already claimed store.
use super::{PrivateStore, StoreState};
use crate::wasm_sandbox::{
    abi::{self, GuestFailure, GuestTrap},
    api::RemainingBudget,
    entry::{SliceMeter, SliceTiming},
    guest::GuestInterface,
    Completion, SliceReport,
};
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
    pub(in crate::wasm_sandbox) timing: SliceTiming,
    pub(in crate::wasm_sandbox) growth_refused: bool,
    pub(in crate::wasm_sandbox) storage_failed: bool,
    pub(in crate::wasm_sandbox) memory_bytes: u64,
}

impl PrivateStore {
    /// Only the scoped invocation borrows the exports and memory window.
    /// Never lend an unarmed guard or let the caller control epoch deadlines.
    pub(in crate::wasm_sandbox) fn with_call<T>(
        &mut self,
        export: &'static str,
        start_ns: u64,
        budget: RemainingBudget,
        enter: impl FnOnce(&GuestInterface, CallGuard<'_>) -> T,
    ) -> Result<(T, CallEvidence), GuestFailure> {
        if let Some(why) = self.discarded {
            return Err(GuestFailure {
                kind: GuestTrap::Discarded,
                message: format!(
                    "`{export}` called on a discarded instance, discarded because {why}"
                ),
            });
        }
        let pages = &mut self.mapping.pages;
        let clock_ms = pages.store.data_mut().begin_call()?;
        let _hot = self.runtime.watchdog().enter();
        let meter = SliceMeter::new(start_ns, budget);
        pages.store.data_mut().begin_slice(clock_ms, meter);
        pages.store.set_epoch_deadline(1);
        let returned = enter(
            &self.mapping.exports,
            CallGuard::new(&mut pages.store, pages.memory),
        );
        let (timing, growth_refused) = pages.store.data_mut().disarm();
        pages.store.set_epoch_deadline(u64::MAX / 2);
        Ok((
            returned,
            CallEvidence {
                timing,
                growth_refused,
                memory_bytes: pages.memory_len() as u64,
                storage_failed: pages.state.faulted(),
            },
        ))
    }

    #[cfg(test)]
    pub(in crate::wasm_sandbox) fn watchdog(
        &self,
    ) -> std::sync::Arc<crate::wasm_sandbox::entry::watchdog::Shared> {
        self.runtime.watchdog().shared().clone()
    }

    pub(in crate::wasm_sandbox) fn end_call(
        &mut self,
        report: &SliceReport,
        collecting: bool,
        request_grace: bool,
    ) {
        let completion = report.completion;
        let pages = &mut self.mapping.pages;
        if report
            .trap
            .as_ref()
            .is_some_and(|trap| trap.kind == GuestTrap::StorageFault)
        {
            pages.template.report_storage_failure();
        }
        self.last_violation = pages.store.data_mut().end_call(request_grace);
        // A successful GC hint preserves the last resumable boundary.
        let survives = completion.instance_survives();
        if !collecting || !survives {
            self.last = Some(completion);
        }
        if !survives {
            self.discarded = Some(match completion {
                Completion::BudgetKill => {
                    "it was still executing at the B+G hard deadline and was terminated without unwinding"
                }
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
