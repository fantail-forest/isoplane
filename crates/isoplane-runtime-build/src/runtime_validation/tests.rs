use super::*;
use crate::compilation_cache::{ArtifactPaths, CacheError, Compilation, CompilationCache};
use isoplane_contracts::{config::GuestMemoryBytes, identity::RuntimeVersion};
use isoplane_sandbox::wasm_sandbox::SandboxProfile;

fn baseline() -> BuildProfile {
    let engine = WasmSandbox::new(SandboxProfile {
        pooling: false,
        max_memory_bytes: 8 << 20,
        ..Default::default()
    })
    .unwrap();
    BuildProfile {
        engine: Arc::new(engine),
        module: ModuleProfile {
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

fn portable(code: &str) -> RuntimeInput {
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

#[test]
fn validation_respects_the_approved_profile_and_reports_the_first_rejected_stage() {
    let profile = baseline();
    let check = RuntimeValidation::for_profile(&profile);
    let invalid = || RuntimeInput(ModuleInput::new(b"invalid"));
    let mut changed = profile.clone();
    changed.module.guest_memory_bytes = Some(GuestMemoryBytes::new(20 << 20).unwrap());
    assert!(matches!(
        check.validate(invalid(), &changed),
        Err(ValidationError::UnauthorizedProfile)
    ));
    assert!(matches!(
        check.validate(invalid(), &profile),
        Err(ValidationError::InvalidModule(_))
    ));
    let restricted = RuntimeValidation::for_profile(&changed);
    let simd =
        portable("v128.const i32x4 0 0 0 0 v128.const i32x4 0 0 0 0 i8x16.relaxed_swizzle drop");
    assert!(matches!(
        restricted.validate(simd, &changed),
        Err(ValidationError::UnsupportedFeature(_))
    ));
    assert!(matches!(
        restricted.validate(portable(""), &changed),
        Err(ValidationError::MemoryCeiling(_))
    ));
    let runtime = check.validate(portable(""), &profile).unwrap();
    assert!(runtime.admitted().report().has_initialize());
}

#[test]
fn partial_native_entries_complete_only_for_identical_content() {
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: this private cache has only the compiler and this test's
    // controlled, never mapped metadata mutations as writers.
    let cache = unsafe { CompilationCache::from_trusted_directory(directory.path().join("cache")) }
        .unwrap();
    let profile = baseline();
    let check = RuntimeValidation::for_profile(&profile);
    let runtime = check.validate(portable(""), &profile).unwrap();
    let other = check.validate(portable("nop"), &profile).unwrap();
    let paths = |runtime: &ValidatedRuntime| {
        ArtifactPaths::new(
            cache.directory(),
            &CompilationCache::key(&profile.engine, runtime.admitted().compiler_input()),
        )
    };
    let first = cache.get_or_compile(&runtime).unwrap();
    assert_eq!(first.compilation(), Compilation::Compiled);
    drop(first);
    assert_eq!(
        cache.get_or_compile(&runtime).unwrap().compilation(),
        Compilation::Reused
    );
    let entry = paths(&runtime);
    std::fs::remove_file(&entry.cwasm).unwrap();
    assert_eq!(
        cache.get_or_compile(&runtime).unwrap().compilation(),
        Compilation::Compiled
    );
    let _other = cache.get_or_compile(&other).unwrap();
    std::fs::copy(paths(&other).meta, &entry.meta).unwrap();
    assert!(matches!(
        cache.get_or_compile(&runtime),
        Err(CacheError::Incompatible)
    ));
    std::fs::write(&entry.meta, b"invalid").unwrap();
    std::fs::remove_file(&entry.cwasm).unwrap();
    assert!(matches!(
        cache.get_or_compile(&runtime),
        Err(CacheError::Corrupt(_))
    ));
    assert!(
        !entry.cwasm.exists(),
        "corrupt sidecar permitted native publication"
    );
    assert_eq!(std::fs::read(&entry.meta).unwrap(), b"invalid");
}
