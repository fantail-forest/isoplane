//! Bind the supported guest lifecycle and translate one host invocation.
mod imports;
mod status;
use crate::wasm_sandbox::abi::{AbiFault, MemoryExports};
use status::GuestStatus;

use crate::wasm_sandbox::entry::Entry;
use crate::wasm_sandbox::store::{context::StoreState, CallGuard};
use crate::wasm_sandbox::Result;

use isoplane_contracts::guest::exports as guest_exports;
use isoplane_contracts::guest::status::PollStatus;

use wasmtime::{Memory, Store, TypedFunc, WasmParams, WasmResults};

pub(super) struct GuestInterface {
    f_alloc: TypedFunc<(i32, i32), i32>,
    f_handle: TypedFunc<(i32, i32), i64>,
    f_wake: TypedFunc<(i64, i32, i32), i64>,
    f_gc_hint: Option<TypedFunc<i32, ()>>,
    f_initialize: Option<TypedFunc<(), i64>>,
    f_initialize_runtime: Option<TypedFunc<(), i64>>,
}

impl GuestInterface {
    pub(super) fn bind(
        inst: wasmtime::Instance,
        store: &mut Store<StoreState>,
        initialize: bool,
    ) -> Result<(Memory, Self)> {
        use anyhow::Context;
        fn optional<P: WasmParams, R: WasmResults>(
            inst: wasmtime::Instance,
            store: &mut Store<StoreState>,
            name: &str,
        ) -> wasmtime::Result<Option<TypedFunc<P, R>>> {
            inst.get_func(&mut *store, name)
                .map(|function| function.typed(&*store))
                .transpose()
        }

        let memory = inst
            .get_memory(&mut *store, guest_exports::MEMORY)
            .context("module does not export memory")?;
        let interface = Self {
            f_alloc: inst.get_typed_func(&mut *store, guest_exports::ALLOC)?,
            f_handle: inst.get_typed_func(&mut *store, guest_exports::HANDLE)?,
            f_wake: inst.get_typed_func(&mut *store, guest_exports::WAKE)?,
            f_gc_hint: optional(inst, store, guest_exports::GC_HINT)?,
            f_initialize_runtime: optional(inst, store, guest_exports::INITIALIZE_RUNTIME)?,
            f_initialize: if initialize {
                optional(inst, store, guest_exports::INITIALIZE)?
            } else {
                None
            },
        };
        let allocate = optional(inst, store, guest_exports::FS_ALLOC)?;
        let free = optional(inst, store, guest_exports::FS_FREE)?;
        let fallback = if allocate.is_some() && free.is_some() {
            Ok(None)
        } else {
            optional(inst, store, "cabi_realloc")
        };
        store
            .data_mut()
            .bind_memory(MemoryExports::new(memory, allocate, free, fallback));
        Ok((memory, interface))
    }

    pub(super) fn has_runtime_initializer(&self) -> bool {
        self.f_initialize_runtime.is_some()
    }

    /// Decode the packed word in the same adapter that owns the exports.
    /// The caller can stop the meter before asking for a trap diagnostic.
    pub(super) fn enter(&self, guard: CallGuard<'_>, entry: Entry<'_>) -> GuestStatus {
        GuestStatus::decode(self.call(guard, entry))
    }

    fn call(&self, mut guard: CallGuard<'_>, entry: Entry<'_>) -> wasmtime::Result<u64> {
        match entry {
            Entry::Handle(rec) => {
                use wasmtime::error::Context;
                let bytes = postcard::to_allocvec(rec)
                    .map_err(wasmtime::Error::new)
                    .context("encoding dispatch record")?;
                let (ptr, len) = self.handoff(&mut guard, &bytes)?;
                Ok(guard.invoke(&self.f_handle, (ptr, len))? as u64)
            }
            Entry::Wake(dispatch, operation, res) => {
                let record = isoplane_contracts::guest::result::WakeRecord {
                    dispatch: dispatch.number(),
                    result: res,
                };
                use wasmtime::error::Context;
                let bytes = postcard::to_allocvec(&record)
                    .map_err(wasmtime::Error::new)
                    .context("encoding wake record")?;
                let (ptr, len) = self.handoff(&mut guard, &bytes)?;
                Ok(guard.invoke(&self.f_wake, (operation.number() as i64, ptr, len))? as u64)
            }
            Entry::GcHint(pressure) => {
                if let Some(f) = &self.f_gc_hint {
                    guard.invoke(f, pressure as i32)?;
                }
                Ok(PollStatus::Done { response: 0 }.encode())
            }
            Entry::Initialize => match &self.f_initialize {
                Some(f) => Ok(guard.invoke(f, ())? as u64),
                None => Ok(PollStatus::Done { response: 0 }.encode()),
            },
            Entry::InitializeRuntime => match &self.f_initialize_runtime {
                Some(f) => Ok(guard.invoke(f, ())? as u64),
                None => Ok(PollStatus::Done { response: 0 }.encode()),
            },
        }
    }
    /// The guest owns the allocation after the checked copy.
    fn handoff(&self, guard: &mut CallGuard<'_>, bytes: &[u8]) -> wasmtime::Result<(i32, i32)> {
        let len = i32::try_from(bytes.len())
            .map_err(|_| AbiFault::InvalidMemory("record too large for the guest ABI"))?;
        let ptr = guard.invoke(&self.f_alloc, (len, 8))?;
        if ptr == 0 {
            return Err(AbiFault::Allocation(bytes.len()).into());
        }
        guard.copy_record(ptr as u32, bytes)?;
        Ok((ptr, len))
    }
}
