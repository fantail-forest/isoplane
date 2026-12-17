use isoplane_contracts::guest::imports::{
    ImportDef, ImportKind, Ty, HOST_MODULE, IMPORTS, MAX_ABORT_MESSAGE_BYTES, MAX_IN_BUFFER_BYTES,
    MAX_OUT_BUFFER_BYTES,
};
use wasmtime::error::Context;
use wasmtime::{bail, Caller, Engine, Linker, Result};

use super::layout;
use crate::wasm_sandbox::api::GuestImport;
use crate::wasm_sandbox::store::context::{CapabilityViolation, GuestAbort, StoreState};

pub(crate) fn build_linker(engine: &Engine) -> Result<Linker<StoreState>> {
    let mut l: Linker<StoreState> = Linker::new(engine);
    for def in IMPORTS {
        define(&mut l, def).with_context(|| format!("defining import `{}`", def.name))?;
    }
    crate::wasm_sandbox::platform::PlatformAbstractionLayer::install(&mut l)
        .map_err(wasmtime::Error::from_anyhow)
        .context("defining the WASI imports")?;
    Ok(l)
}

/// The shapes are enumerated rather than generated because the set is small
/// and closed: a new shape in `IMPORTS` is a decision here, not a guess.
fn define(l: &mut Linker<StoreState>, def: &'static ImportDef) -> Result<()> {
    use Ty::{I32, I64};
    let m = HOST_MODULE;
    let n = def.name;

    macro_rules! wrap {
        (|$c:ident $(, $a:ident : $t:ty)*| -> $ret:ty { $body:expr }) => {
            l.func_wrap(m, n, move |mut $c: Caller<'_, StoreState>, $($a: $t),*| -> Result<$ret> {
                $body
            })?
        };
    }

    match (def.sig.params, def.sig.results) {
        ([], [I32]) => wrap!(|c| -> i32 { Ok(invoke(&mut c, def, &[])? as u32 as i32) }),
        ([], [I64]) => wrap!(|c| -> i64 { Ok(invoke(&mut c, def, &[])? as i64) }),
        ([I32], []) => {
            wrap!(|c, a: i32| -> () { invoke(&mut c, def, &[a as u32 as u64]).map(|_| ()) })
        }
        ([I32], [I32]) => {
            wrap!(|c, a: i32| -> i32 { Ok(invoke(&mut c, def, &[a as u32 as u64])? as u32 as i32) })
        }
        ([I32], [I64]) => {
            wrap!(|c, a: i32| -> i64 { Ok(invoke(&mut c, def, &[a as u32 as u64])? as i64) })
        }
        ([I64], []) => wrap!(|c, a: i64| -> () { invoke(&mut c, def, &[a as u64]).map(|_| ()) }),
        ([I64], [I64]) => {
            wrap!(|c, a: i64| -> i64 { Ok(invoke(&mut c, def, &[a as u64])? as i64) })
        }
        ([I64], [I32]) => {
            wrap!(|c, dispatch: i64| -> i32 { Ok(invoke(&mut c, def, &[dispatch as u64])? as i32) })
        }
        ([I32, I64], [I64]) => wrap!(|c, size: i32, dispatch: i64| -> i64 {
            Ok(invoke(&mut c, def, &[size as u32 as u64, dispatch as u64])? as i64)
        }),
        ([I32, I32, I64], [I32]) => wrap!(|c, ptr: i32, len: i32, dispatch: i64| -> i32 {
            Ok(invoke(
                &mut c,
                def,
                &[ptr as u32 as u64, len as u32 as u64, dispatch as u64],
            )? as i32)
        }),
        ([I32, I32], []) => wrap!(|c, a: i32, b: i32| -> () {
            invoke(&mut c, def, &[a as u32 as u64, b as u32 as u64]).map(|_| ())
        }),
        ([I32, I32], [I32]) => wrap!(|c, a: i32, b: i32| -> i32 {
            Ok(invoke(&mut c, def, &[a as u32 as u64, b as u32 as u64])? as u32 as i32)
        }),
        ([I32, I32], [I64]) => wrap!(|c, a: i32, b: i32| -> i64 {
            Ok(invoke(&mut c, def, &[a as u32 as u64, b as u32 as u64])? as i64)
        }),
        ([I32, I32, I32], []) => wrap!(|c, a: i32, b: i32, d: i32| -> () {
            invoke(
                &mut c,
                def,
                &[a as u32 as u64, b as u32 as u64, d as u32 as u64],
            )
            .map(|_| ())
        }),
        ([I32, I32, I32], [I64]) => wrap!(|c, a: i32, b: i32, d: i32| -> i64 {
            Ok(invoke(
                &mut c,
                def,
                &[a as u32 as u64, b as u32 as u64, d as u32 as u64],
            )? as i64)
        }),
        ([I32, I32, I64], []) => wrap!(|c, a: i32, b: i32, d: i64| -> () {
            invoke(&mut c, def, &[a as u32 as u64, b as u32 as u64, d as u64]).map(|_| ())
        }),
        (p, r) => bail!("no lowering for signature {p:?} -> {r:?}"),
    };
    Ok(())
}

fn invoke(c: &mut Caller<'_, StoreState>, def: &'static ImportDef, raw: &[u64]) -> Result<u64> {
    // Refuse this call before its side effect.
    if c.data().is_init_sandbox()
        && !def.init_visible
        && !c.data().init_runtime_capability(def.name)
    {
        c.data_mut().violation = Some(def.name);
        return Err(CapabilityViolation {
            import: def.name,
            init_sandbox: true,
        }
        .into());
    }

    if c.data().is_init_sandbox() && !def.init_visible {
        *c.data_mut().init_pal_calls.entry(def.name).or_default() += 1;
    }

    match def.name {
        "memory_limit_bytes" => return Ok(c.data().limits.memory_limit_bytes as u64),
        "socket_call" | "poll_call" => {
            return crate::wasm_sandbox::platform::canonical::packet(
                c,
                def.name,
                raw[0] as u32,
                raw[1] as u32,
                raw[2] as u32,
            )
            .map_err(wasmtime::Error::from_anyhow);
        }
        "filesystem_call" => {
            let files = c.data().platform_files.clone();
            crate::wasm_sandbox::filesystem::packet(
                &files,
                &mut crate::wasm_sandbox::filesystem::CallerMemory(c),
                raw[0] as u32,
                raw[1] as u32,
                raw[2] as u32,
            )
            .map_err(wasmtime::Error::from_anyhow)?;
            return Ok(0);
        }
        // Engine-owned: a host-sourced value here would hand the guest back
        // the timing primitive the freeze removes.
        "clock_now_coarse" => return Ok(c.data().clock_ms),
        #[cfg(feature = "rust-guests")]
        "unsafe_to_trap" => {
            c.data_mut().unsafe_to_trap = raw[0] != 0;
            return Ok(0);
        }
        "abort" => {
            let bytes = c
                .data()
                .memory
                .and_then(|mem| guest_slice(mem.data(&*c), raw[0] as usize, raw[1] as usize).ok())
                .unwrap_or_default();
            let message =
                String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_ABORT_MESSAGE_BYTES)])
                    .into_owned();
            return Err(GuestAbort { message }.into());
        }
        _ => {}
    }

    let scalars = layout::scalars_of(def, raw);

    use isoplane_contracts::guest::imports::BufSpec;
    match def.buf {
        BufSpec::None => call_value(c.data_mut(), def, scalars, &[]),
        BufSpec::In(i) => {
            let i = usize::from(i);
            let (ptr, len) = (raw[i] as usize, raw[i + 1] as usize);
            // Response bindings admit retained copies against the instance byte budget.
            // Borrowing their input lets large writes use that budget directly.
            if !matches!(def.name, "resp_new" | "resp_write") && len > MAX_IN_BUFFER_BYTES {
                bail!(
                    "`{}` in-buffer of {len} bytes exceeds the {MAX_IN_BUFFER_BYTES} byte cap",
                    def.name
                );
            }
            let mem = c.data().memory.context("instance has no `memory` export")?;
            let (data, state) = mem.data_and_store_mut(c);
            call_value(state, def, scalars, guest_slice(data, ptr, len)?)
        }
        BufSpec::Out(i) => {
            let i = usize::from(i);
            let (ptr, cap) = (raw[i] as usize, raw[i + 1] as usize);
            if cap > MAX_OUT_BUFFER_BYTES {
                bail!(
                    "`{}` out-buffer of {cap} bytes exceeds the {MAX_OUT_BUFFER_BYTES} byte cap",
                    def.name
                );
            }
            let mem = c.data().memory.context("instance has no `memory` export")?;
            let (data, state) = mem.data_and_store_mut(c);
            let bindings = state
                .bindings
                .as_mut()
                .context("instance has no import bindings")?;
            state.scratch.clear();
            state.scratch.resize(cap, 0);
            let ret = bindings.call_fill(
                GuestImport {
                    import: def.name,
                    payload: &[],
                    scalars,
                },
                &mut state.scratch,
            )? as u64;
            if def.name == "entropy_fill" && ret != cap as u64 {
                bail!(
                    "the host failed to fill an entropy draw (reported {} of {cap} bytes)",
                    ret as i64
                );
            }
            let end = ptr
                .checked_add(cap)
                .context("out-buffer address overflow")?;
            data.get_mut(ptr..end)
                .with_context(|| format!("out-buffer [{ptr}, {end}) is outside linear memory"))?
                .copy_from_slice(&state.scratch);
            Ok(ret)
        }
    }
}

fn call_value(
    state: &mut StoreState,
    def: &ImportDef,
    scalars: [u64; 3],
    payload: &[u8],
) -> Result<u64> {
    let bindings = state
        .bindings
        .as_mut()
        .context("instance has no import bindings")?;
    let call = GuestImport {
        import: def.name,
        scalars,
        payload,
    };
    match def.kind {
        ImportKind::Future => {
            let result = bindings.call_future(call);
            state.clock_ms = state.clock_ms.max(bindings.slice_clock_ms());
            Ok(result?)
        }
        ImportKind::Sync => Ok(bindings.call_sync(call)? as u64),
    }
}

fn guest_slice(data: &[u8], ptr: usize, len: usize) -> Result<&[u8]> {
    let end = ptr
        .checked_add(len)
        .context("import buffer address overflow")?;
    data.get(ptr..end).with_context(|| {
        format!(
            "import buffer [{ptr}, {end}) is outside a {} byte linear memory",
            data.len()
        )
    })
}
