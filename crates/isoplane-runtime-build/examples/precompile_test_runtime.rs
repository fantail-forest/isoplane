//! Compiles the shared runtime, instrumented as preparation does, for the
//! engine tests load it under, and writes the instrumented module beside it.
//!
//! Usage: precompile_test_runtime <Isoplane.MonoRuntime.wasm> <directory>

use isoplane_contracts::identity::RuntimeVersion;
use isoplane_runtime_build::{compilation_cache::CompilationCache, runtime_validation::SdkRuntime};
use isoplane_sandbox::wasm_sandbox::{
    api::{ModuleInput, ModuleProfile, ModulePurpose},
    WasmSandbox,
};

fn main() -> anyhow::Result<()> {
    let [runtime, directory] = std::env::args_os()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| {
            anyhow::anyhow!("usage: precompile_test_runtime <runtime.wasm> <directory>")
        })?;
    let directory = std::path::PathBuf::from(directory);
    let runtime = std::path::PathBuf::from(runtime);
    let sdk = SdkRuntime::from_json(&std::fs::read(runtime.with_file_name("runtime.json"))?)?;
    let wasm = std::fs::read(runtime)?;
    anyhow::ensure!(
        sdk.matches(&wasm),
        "the fixture runtime does not match runtime.json"
    );
    let engine = WasmSandbox::new(isoplane_fixtures::engine_config(1))?;
    let admitted = engine.admit_module(
        ModuleInput::new(&wasm),
        &ModuleProfile {
            runtime: RuntimeVersion::SharedRuntime {
                sdk_version: sdk.sdk_version,
            },
            purpose: ModulePurpose::Baseline,
            memory_limit: Default::default(),
            guest_memory_bytes: None,
            module_bytes_compressed: None,
            limits: Default::default(),
        },
    )?;
    CompilationCache::write(&engine, admitted.compiler_input(), &directory)?;
    std::fs::write(directory.join("runtime.wasm"), admitted.compiler_input())?;
    Ok(())
}
