use crate::runtime_validation::{BuildProfile, RuntimeInput};
use isoplane_contracts::{config::GuestMemoryBytes, identity::RuntimeVersion};
use isoplane_sandbox::wasm_sandbox::SandboxProfile;
use isoplane_sandbox::wasm_sandbox::{
    api::{ModuleInput, ModuleProfile, ModulePurpose},
    WasmSandbox,
};
use std::sync::Arc;

pub(crate) fn baseline() -> BuildProfile {
    let engine = WasmSandbox::new(SandboxProfile {
        pooling: false,
        max_memory_bytes: 8 << 20,
        ..Default::default()
    })
    .unwrap();
    BuildProfile {
        engine: Arc::new(engine),
        module: ModuleProfile {
            module_bytes_compressed: None,
            runtime: RuntimeVersion::SharedRuntime {
                sdk_version: "1.0.0".into(),
            },
            purpose: ModulePurpose::Baseline,
            memory_limit: GuestMemoryBytes::new(4 << 20).unwrap(),
            guest_memory_bytes: None,
            limits: Default::default(),
        },
    }
}

pub(crate) fn portable(code: &str) -> RuntimeInput {
    let module = wat::parse_str(format!(
        r#"(module
        (memory (export "memory") 2 64)
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 128)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_initialize_runtime") (result i64) {code} i64.const 0)
        (func (export "isoplane_initialize") (result i64) i64.const 0))"#
    ))
    .unwrap();
    RuntimeInput(ModuleInput::new(&module))
}
