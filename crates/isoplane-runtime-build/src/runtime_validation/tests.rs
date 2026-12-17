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

#[tokio::test]
async fn a_leased_runtime_cannot_be_substituted_or_relabelled_for_publication() {
    use crate::baseline::{BaselineBuildError, BaselinePreparation};
    use isoplane_sandbox::wasm_sandbox::image::runtime::{
        BaselineRequest, RuntimeImage, RuntimeSource,
    };
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: only this test's compiler writes to the private directory.
    let cache =
        unsafe { CompilationCache::from_trusted_directory(directory.path().join("compiler")) }
            .unwrap();
    let profile = baseline();
    let source = portable("i32.const 42 i32.const 13 i32.store");
    let request = BaselineRequest {
        source: RuntimeSource {
            module: source.0.clone(),
            policy: profile.module.clone(),
            engine: profile.engine.configuration(),
        },
        limits: Default::default(),
    };
    let authorized = RuntimeValidation::for_profile(&profile)
        .validate(source, &profile)
        .unwrap();
    let code = cache.get_or_compile(&authorized).unwrap();
    let builder = BaselinePreparation::new(&cache);
    let mut replaced = request.clone();
    replaced.source.module = portable("nop").0;
    let mut retargeted = request.clone();
    retargeted.source.engine.max_memory_bytes *= 2;
    let mut changed_limits = request.clone();
    changed_limits.source.policy.memory_limit = GuestMemoryBytes::new(2 << 20).unwrap();
    for wrong in [replaced.clone(), retargeted, changed_limits] {
        assert!(matches!(
            builder.initialize(&code, wrong).await,
            Err(BaselineBuildError::Validation(
                ValidationError::UnauthorizedProfile
            ))
        ));
    }
    let image = builder
        .initialize(&code, request)
        .await
        .expect("same admitted code");
    let baseline = &image.baseline;
    let mut initial = [0u8; 46];
    initial[42] = 13;
    assert!(baseline.template().memory_image_arc().page_eq(0, &initial));
    assert!(
        RuntimeImage::loaded(
            baseline.engine().clone(),
            baseline.template().clone(),
            &replaced
        )
        .is_err(),
        "a verified image must retain the identity it actually restored"
    );
}

#[tokio::test]
async fn overlapping_offline_builds_share_the_compiler_reservation() {
    use crate::baseline::{BaselineBuildError, BaselinePreparation};
    use isoplane_sandbox::wasm_sandbox::image::runtime::{BaselineRequest, RuntimeSource};
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: only this test's compiler writes to the private directory.
    let cache =
        unsafe { CompilationCache::from_trusted_directory(directory.path().join("compiler")) }
            .unwrap();
    let profile = baseline();
    let request = BaselineRequest {
        source: RuntimeSource {
            module: portable("").0,
            policy: profile.module,
            engine: profile.engine.configuration(),
        },
        limits: Default::default(),
    };
    let builder = BaselinePreparation::new(&cache);
    let held = cache.reservations().try_acquire_owned().unwrap();
    assert!(matches!(
        builder.build_blocking(request.clone()),
        Err(BaselineBuildError::Capacity)
    ));
    let mut build = Box::pin(builder.build(request.clone()));
    tokio::select! {
        biased;
        _ = &mut build => panic!("a builder ran without its reservation"),
        _ = tokio::task::yield_now() => {}
    }
    drop(build);
    drop(held);
    let mut invalid = request.clone();
    invalid.limits.wall_ms = 0;
    assert!(matches!(
        builder.build(invalid).await,
        Err(BaselineBuildError::Initialization(_))
    ));
    assert!(
        builder.build_blocking(request).is_ok(),
        "every failure must release the reservation"
    );
}

#[test]
fn native_code_requires_the_exact_issuing_sandbox_and_admitted_role() {
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: this test is the only writer and stores only compiler output.
    let cache = unsafe { CompilationCache::from_trusted_directory(directory.path().join("cache")) }
        .unwrap();
    let profile = baseline();
    let engine = &profile.engine;
    let admit = |input: RuntimeInput| engine.admit_module(input.0, &profile.module).unwrap();
    let first = admit(portable(""));
    let other = admit(portable("i32.const 17 drop"));
    let code = cache.load(engine, first.compiler_input()).unwrap().template;
    let sibling = baseline().engine;
    let identical = sibling
        .admit_module(first.source().clone(), &profile.module)
        .unwrap();
    let application = engine
        .admit_module(
            first.source().clone(),
            &ModuleProfile {
                purpose: ModulePurpose::Application,
                ..profile.module.clone()
            },
        )
        .unwrap();

    assert!(
        engine.runtime_code(&identical, code.clone()).is_none(),
        "admitted by another sandbox"
    );
    assert!(
        sibling.runtime_code(&identical, code.clone()).is_none(),
        "compiled by another sandbox"
    );
    assert!(
        engine.runtime_code(&other, code.clone()).is_none(),
        "approved for another source"
    );
    assert!(
        engine.runtime_code(&application, code.clone()).is_none(),
        "approved for application entry"
    );
    assert!(engine.runtime_code(&first, code).is_some());
}

#[tokio::test]
async fn runtime_entry_consumes_a_nonempty_reservation_on_the_issuing_sandbox() {
    use isoplane_sandbox::wasm_sandbox::{
        api::CaptureError,
        image::runtime::{BaselineRequest, RuntimeSource},
    };
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: the compiler alone writes to this fresh directory.
    let cache = unsafe { CompilationCache::from_trusted_directory(directory.path().join("cache")) }
        .unwrap();
    let profile = baseline();
    let admission = RuntimeValidation::for_profile(&profile)
        .validate(portable("unreachable"), &profile)
        .unwrap();
    let code = cache.get_or_compile(&admission).unwrap().into_code();
    let bind = |slots| {
        let reservation = cache.reservations().try_acquire_many_owned(slots).unwrap();
        let request = BaselineRequest {
            source: RuntimeSource {
                module: admission.admitted().source().clone(),
                engine: profile.engine.configuration(),
                policy: profile.module.clone(),
            },
            limits: Default::default(),
        };
        code.clone().bind(
            request,
            reservation,
            directory.path().to_owned(),
            std::time::Instant::now(),
            true,
        )
    };

    assert!(matches!(bind(0), Err(CaptureError::Capacity(_))));
    let input = bind(1).unwrap();
    assert_eq!(cache.reservations().available_permits(), 0);
    assert!(matches!(
        baseline().engine.initialize_runtime(input).await,
        Err(CaptureError::InvalidRequest(
            "runtime code belongs to another sandbox"
        ))
    ));
    assert!(matches!(
        profile.engine.initialize_runtime(bind(1).unwrap()).await,
        Err(CaptureError::Initialization { .. })
    ));
    assert_eq!(cache.reservations().available_permits(), 1);
}
