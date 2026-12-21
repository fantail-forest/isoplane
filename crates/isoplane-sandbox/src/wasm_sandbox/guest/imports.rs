//! Lower both allowlists using their declared signatures. GuestInterface
//! owns Wasmtime value conversion. No service or policy is selected here.
use super::GuestInterface;
use crate::wasm_sandbox::{
    abi::ImportContext,
    platform::{HostCall, HostResult, PlatformAbstractionLayer},
    store::context::StoreState,
};
use isoplane_contracts::guest::{
    imports::{ImportDef, Sig, Ty, HOST_MODULE, IMPORTS},
    invocation::INVALID_FUTURE,
    native_io::canonical::{Definition, MAX_ARGUMENTS},
    pal::PAL_IMPORTS,
};
use wasmtime::{Engine, FuncType, Linker, Result, Val, ValType};

#[derive(Clone, Copy)]
enum Import {
    Service(&'static ImportDef),
    Native(&'static Definition),
}

impl GuestInterface {
    pub(in crate::wasm_sandbox) fn link(engine: &Engine) -> Result<Linker<StoreState>> {
        let mut linker = Linker::new(engine);
        for def in IMPORTS {
            define(
                &mut linker,
                HOST_MODULE,
                def.name,
                def.sig,
                Import::Service(def),
            )?;
        }
        for def in PAL_IMPORTS {
            define(
                &mut linker,
                def.module,
                def.func,
                def.sig(),
                Import::Native(def.operation),
            )?;
        }
        Ok(linker)
    }
}

fn define(
    linker: &mut Linker<StoreState>,
    module: &str,
    name: &str,
    signature: Sig,
    import: Import,
) -> Result<()> {
    wasmtime::ensure!(
        signature.params.len() <= MAX_ARGUMENTS && signature.results.len() <= 1,
        "unsupported signature for {module}::{name}"
    );
    let value_type = |ty: &Ty| match ty {
        Ty::I32 => ValType::I32,
        Ty::I64 => ValType::I64,
    };
    let ty = FuncType::new(
        linker.engine(),
        signature.params.iter().map(value_type),
        signature.results.iter().map(value_type),
    );
    linker.func_new(module, name, ty, move |caller, args, results| {
        let mut scalars = [0; MAX_ARGUMENTS];
        for (slot, val) in scalars.iter_mut().zip(args) {
            *slot = match val {
                Val::I32(value) => *value as u32 as u64,
                Val::I64(value) => *value as u64,
                _ => wasmtime::bail!("expected integer import parameter"),
            };
        }
        let raw = &scalars[..args.len()];
        let call = match import {
            Import::Service(def) => HostCall::Service(def, raw),
            Import::Native(def) => HostCall::Native(def, raw),
        };
        let result = PlatformAbstractionLayer::invoke(&mut ImportContext::new(caller), call)?;
        if let Some(slot) = results.first_mut() {
            let value = match result {
                HostResult::Immediate(value) => value,
                HostResult::Pending(id) => id.number(),
                HostResult::Refused => INVALID_FUTURE,
            };
            *slot = match signature.results[0] {
                Ty::I32 => Val::I32(value as i32),
                Ty::I64 => Val::I64(value as i64),
            };
        }
        Ok(())
    })?;
    Ok(())
}
