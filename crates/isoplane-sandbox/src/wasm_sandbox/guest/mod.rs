//! Bind the supported guest lifecycle and translate one host invocation.
mod imports;
mod status;
use crate::wasm_sandbox::abi::{AbiFault, GuestFailure, GuestTrap};
use status::GuestStatus;

use crate::wasm_sandbox::entry::Entry;
use crate::wasm_sandbox::store::{context::StoreState, LiveState};
use crate::wasm_sandbox::Result;

use isoplane_contracts::guest::imports::exports as guest_exports;
use isoplane_contracts::guest::status::PollStatus;

use wasmtime::{Extern, Memory, Store, TypedFunc};

pub(crate) struct GuestInterface {
    f_alloc: TypedFunc<(i32, i32), i32>,
    f_handle: TypedFunc<(i32, i32), i64>,
    f_wake: TypedFunc<(i64, i32, i32), i64>,
    f_gc_hint: Option<TypedFunc<i32, ()>>,
    f_initialize: Option<TypedFunc<(), i64>>,
    f_initialize_runtime: Option<TypedFunc<(), i64>>,
}

impl GuestInterface {
    pub(crate) fn bind(
        inst: wasmtime::Instance,
        store: &mut Store<StoreState>,
        initialize: bool,
    ) -> Result<(Memory, Self)> {
        use anyhow::Context;
        let mut memory = None;
        let mut f_alloc = None;
        let mut f_handle = None;
        let mut f_wake = None;
        let mut f_gc_hint = None;
        let mut f_initialize = None;
        let mut f_initialize_runtime = None;
        {
            let exports: Vec<(String, Extern)> = inst
                .exports(&mut *store)
                .map(|e| (e.name().to_string(), e.into_extern()))
                .collect();
            for (name, ext) in exports {
                match (name.as_str(), ext) {
                    (guest_exports::MEMORY, Extern::Memory(m)) => memory = Some(m),
                    (guest_exports::ALLOC, Extern::Func(f)) => f_alloc = Some(f),
                    (guest_exports::HANDLE, Extern::Func(f)) => f_handle = Some(f),
                    (guest_exports::WAKE, Extern::Func(f)) => f_wake = Some(f),
                    (guest_exports::GC_HINT, Extern::Func(f)) => f_gc_hint = Some(f),
                    (guest_exports::INITIALIZE, Extern::Func(f)) => f_initialize = Some(f),
                    (guest_exports::INITIALIZE_RUNTIME, Extern::Func(f)) => {
                        f_initialize_runtime = Some(f)
                    }
                    _ => {}
                }
            }
        }

        let memory = memory.with_context(|| {
            format!(
                "module does not export `{}` (required)",
                guest_exports::MEMORY
            )
        })?;
        let want = |o: Option<wasmtime::Func>, n: &str| -> Result<wasmtime::Func> {
            o.with_context(|| format!("module does not export `{n}` (required)"))
        };
        let f_alloc = want(f_alloc, guest_exports::ALLOC)?
            .typed::<(i32, i32), i32>(&*store)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("`{}` must be (i32,i32)->i32", guest_exports::ALLOC))?;
        let f_handle = want(f_handle, guest_exports::HANDLE)?
            .typed::<(i32, i32), i64>(&*store)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("`{}` must be (i32,i32)->i64", guest_exports::HANDLE))?;
        let f_wake = want(f_wake, guest_exports::WAKE)?
            .typed::<(i64, i32, i32), i64>(&*store)
            .map_err(anyhow::Error::from)
            .with_context(|| format!("`{}` must be (i64,i32,i32)->i64", guest_exports::WAKE))?;
        let f_gc_hint = match f_gc_hint {
            Some(f) => Some(
                f.typed::<i32, ()>(&*store)
                    .map_err(anyhow::Error::from)
                    .with_context(|| format!("`{}` must be (i32)->()", guest_exports::GC_HINT))?,
            ),
            None => None,
        };
        let f_initialize_runtime = match f_initialize_runtime {
            Some(f) => Some(
                f.typed::<(), i64>(&*store)
                    .map_err(anyhow::Error::from)
                    .with_context(|| {
                        format!("`{}` must be ()->i64", guest_exports::INITIALIZE_RUNTIME)
                    })?,
            ),
            None => None,
        };
        let f_initialize = match f_initialize {
            Some(f) => Some(
                f.typed::<(), i64>(&*store)
                    .map_err(anyhow::Error::from)
                    .with_context(|| format!("`{}` must be ()->i64", guest_exports::INITIALIZE))?,
            ),
            None => None,
        };

        Ok((
            memory,
            Self {
                f_alloc,
                f_handle,
                f_wake,
                f_gc_hint,
                f_initialize_runtime,
                f_initialize: if initialize { f_initialize } else { None },
            },
        ))
    }

    pub(crate) fn has_runtime_initializer(&self) -> bool {
        self.f_initialize_runtime.is_some()
    }

    pub(super) fn check_entry(live: &LiveState) -> std::result::Result<(), GuestFailure> {
        let depth = live.store.data().wasm_depth;
        if depth != 0 {
            return Err(GuestFailure {
                kind: GuestTrap::Reentrant,
                message: format!("entry with {depth} guest frames still on the stack"),
            });
        }
        Ok(())
    }

    /// Decode the packed word in the same adapter that owns the exports.
    /// The caller can stop the meter before asking for a trap diagnostic.
    pub(super) fn enter(live: &mut LiveState, entry: Entry<'_>) -> GuestStatus {
        GuestStatus::decode(Self::call(live, entry))
    }

    fn call(live: &mut LiveState, entry: Entry<'_>) -> wasmtime::Result<u64> {
        match entry {
            Entry::Handle(rec) => {
                use wasmtime::error::Context;
                let bytes = postcard::to_allocvec(rec)
                    .map_err(wasmtime::Error::new)
                    .context("encoding dispatch record")?;
                let (ptr, len) = handoff(live, &bytes)?;
                let f = live.exports.f_handle.clone();
                Ok(f.call(&mut live.store, (ptr, len))? as u64)
            }
            Entry::Wake(dispatch, future, res) => {
                let record = isoplane_contracts::guest::result::WakeRecord {
                    dispatch,
                    result: res.clone(),
                };
                use wasmtime::error::Context;
                let bytes = postcard::to_allocvec(&record)
                    .map_err(wasmtime::Error::new)
                    .context("encoding wake record")?;
                let (ptr, len) = handoff(live, &bytes)?;
                let f = live.exports.f_wake.clone();
                Ok(f.call(&mut live.store, (future as i64, ptr, len))? as u64)
            }
            Entry::GcHint(pressure) => {
                if let Some(f) = live.exports.f_gc_hint.clone() {
                    f.call(&mut live.store, pressure as i32)?;
                }
                Ok(PollStatus::Done { response: 0 }.encode())
            }
            Entry::Initialize => match live.exports.f_initialize.clone() {
                Some(f) => Ok(f.call(&mut live.store, ())? as u64),
                None => Ok(PollStatus::Done { response: 0 }.encode()),
            },
            Entry::InitializeRuntime => match live.exports.f_initialize_runtime.clone() {
                Some(f) => Ok(f.call(&mut live.store, ())? as u64),
                None => Ok(PollStatus::Done { response: 0 }.encode()),
            },
        }
    }
}

/// Host-to-guest data enters via `isoplane_alloc` plus a copy; the guest owns the
/// allocation.
fn handoff(live: &mut LiveState, bytes: &[u8]) -> wasmtime::Result<(i32, i32)> {
    let len = i32::try_from(bytes.len())
        .map_err(|_| AbiFault::InvalidMemory("record too large for the guest ABI"))?;
    let alloc = live.exports.f_alloc.clone();
    let ptr = alloc.call(&mut live.store, (len, 8))?;
    if ptr == 0 {
        return Err(AbiFault::Allocation(bytes.len()).into());
    }
    let mem = live.memory;
    let data = mem.data_mut(&mut live.store);
    let start = ptr as u32 as usize;
    let target = super::abi::region(start, bytes.len(), data.len())?;
    data[target].copy_from_slice(bytes);
    Ok((ptr, len))
}
