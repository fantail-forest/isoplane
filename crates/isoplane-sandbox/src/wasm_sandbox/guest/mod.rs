//! Bind the supported guest lifecycle and translate one host invocation.
mod imports;
mod status;
use crate::wasm_sandbox::abi::{AbiFault, MemoryExports};
pub(super) use status::GuestStatus;

use crate::wasm_sandbox::api::{InitializationStep, SliceEntry};
use crate::wasm_sandbox::store::{context::StoreState, CallGuard};
use anyhow::Result;

use isoplane_contracts::guest::exports as guest_exports;
use isoplane_contracts::guest::{
    invocation::GuestDispatch,
    result::{ResultRecord, WakeRecord},
};
use isoplane_contracts::identity::DispatchId;

use wasmtime::{Memory, Store, TypedFunc, WasmParams, WasmResults};

pub(super) enum GuestCall<'a> {
    Handle(&'a GuestDispatch),
    /// The dispatch the slice runs, the completed future and its result.
    Wake(
        DispatchId,
        crate::wasm_sandbox::OperationId,
        &'a ResultRecord,
    ),
    GcHint(u8),
    Initialize,
    InitializeRuntime,
}

impl GuestCall<'_> {
    pub(super) fn export_name(&self) -> &'static str {
        match self {
            GuestCall::Handle(_) => guest_exports::HANDLE,
            GuestCall::Wake(..) => guest_exports::WAKE,
            GuestCall::GcHint(_) => guest_exports::GC_HINT,
            GuestCall::Initialize => guest_exports::INITIALIZE,
            GuestCall::InitializeRuntime => guest_exports::INITIALIZE_RUNTIME,
        }
    }
}

impl<'a> From<SliceEntry<'a>> for GuestCall<'a> {
    fn from(call: SliceEntry<'a>) -> Self {
        match call {
            SliceEntry::Start(record) => Self::Handle(record),
            SliceEntry::Resume {
                dispatch,
                operation,
                result,
            } => Self::Wake(dispatch, operation, result),
            SliceEntry::Background { operation, result } => {
                Self::Wake(DispatchId::BACKGROUND, operation, result)
            }
        }
    }
}

impl<'a> From<InitializationStep<'a>> for GuestCall<'a> {
    fn from(step: InitializationStep<'a>) -> Self {
        match step {
            InitializationStep::Runtime => Self::InitializeRuntime,
            InitializationStep::Application => Self::Initialize,
            InitializationStep::Resume {
                operation, result, ..
            } => Self::Wake(DispatchId::NONE, operation, result),
            InitializationStep::Collect => Self::GcHint(guest_exports::GC_HINT_SNAPSHOT),
        }
    }
}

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
        memory: Memory,
        initialize: bool,
    ) -> Result<Self> {
        fn optional<P: WasmParams, R: WasmResults>(
            inst: wasmtime::Instance,
            store: &mut Store<StoreState>,
            name: &str,
        ) -> wasmtime::Result<Option<TypedFunc<P, R>>> {
            inst.get_func(&mut *store, name)
                .map(|function| function.typed(&*store))
                .transpose()
        }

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
        Ok(interface)
    }

    pub(super) fn has_runtime_initializer(&self) -> bool {
        self.f_initialize_runtime.is_some()
    }

    /// Decode the packed word in the same adapter that owns the exports.
    /// The caller can stop the meter before asking for a trap diagnostic.
    pub(super) fn enter(&self, guard: CallGuard<'_>, entry: GuestCall<'_>) -> GuestStatus {
        GuestStatus::decode(self.call(guard, entry))
    }

    fn call(
        &self,
        mut guard: CallGuard<'_>,
        entry: GuestCall<'_>,
    ) -> wasmtime::Result<Option<i64>> {
        match entry {
            GuestCall::Handle(record) => {
                let range = self.handoff(&mut guard, record, "encoding dispatch record")?;
                guard.invoke(&self.f_handle, range).map(Some)
            }
            GuestCall::Wake(dispatch, operation, result) => {
                let record = WakeRecord {
                    dispatch: dispatch.number(),
                    result,
                };
                let (ptr, len) = self.handoff(&mut guard, &record, "encoding wake record")?;
                guard
                    .invoke(&self.f_wake, (operation.number() as i64, ptr, len))
                    .map(Some)
            }
            GuestCall::GcHint(pressure) => {
                if let Some(f) = &self.f_gc_hint {
                    guard.invoke(f, i32::from(pressure))?;
                }
                Ok(None)
            }
            GuestCall::Initialize => self
                .f_initialize
                .as_ref()
                .map(|f| guard.invoke(f, ()))
                .transpose(),
            GuestCall::InitializeRuntime => self
                .f_initialize_runtime
                .as_ref()
                .map(|f| guard.invoke(f, ()))
                .transpose(),
        }
    }

    /// The guest owns the allocation after the checked copy.
    fn handoff(
        &self,
        guard: &mut CallGuard<'_>,
        record: &impl serde::Serialize,
        diagnostic: &'static str,
    ) -> wasmtime::Result<(i32, i32)> {
        use wasmtime::error::Context;
        let bytes = postcard::to_allocvec(record)
            .map_err(wasmtime::Error::new)
            .context(diagnostic)?;
        let len = i32::try_from(bytes.len())
            .map_err(|_| AbiFault::InvalidMemory("record too large for the guest ABI"))?;
        let ptr = guard.invoke(&self.f_alloc, (len, 8))?;
        if ptr == 0 {
            return Err(AbiFault::Allocation(bytes.len()).into());
        }
        guard.copy_record(ptr as u32, &bytes)?;
        Ok((ptr, len))
    }
}
