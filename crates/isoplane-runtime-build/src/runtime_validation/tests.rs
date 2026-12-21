use super::*;
use crate::compilation_cache::{
    ArtifactPaths, CacheError, Compilation, CompilationCache, NativeStorage,
};
use isoplane_contracts::config::GuestMemoryBytes;

use crate::test_runtime::{baseline, portable};

#[test]
fn validation_respects_the_approved_profile_and_reports_the_first_rejected_stage() {
    let profile = baseline();
    let check = RuntimeValidation::baseline(profile.clone()).unwrap();
    let invalid = || RuntimeInput::new(b"invalid");
    let mut changed = profile.clone();
    changed.module.guest_memory_bytes = Some(GuestMemoryBytes::new(20 << 20).unwrap());
    assert!(matches!(
        RuntimeValidation::for_release(profile, &changed.module)
            .and_then(|check| check.validate(invalid())),
        Err(ValidationError::UnauthorizedProfile)
    ));
    assert!(matches!(
        check.validate(invalid()),
        Err(ValidationError::InvalidModule(_))
    ));
    let restricted = RuntimeValidation::baseline(changed).unwrap();
    let simd =
        portable("v128.const i32x4 0 0 0 0 v128.const i32x4 0 0 0 0 i8x16.relaxed_swizzle drop");
    assert!(matches!(
        restricted.validate(simd),
        Err(ValidationError::UnsupportedFeature(_))
    ));
    assert!(matches!(
        restricted.validate(portable("")),
        Err(ValidationError::MemoryCeiling(_))
    ));
    let runtime = check.validate(portable("")).unwrap();
    assert!(runtime.input.report().has_initialize());
}

#[test]
fn partial_native_entries_complete_only_for_identical_content() {
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: this private cache has only the compiler and this test's
    // controlled, never mapped metadata mutations as writers.
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("cache")) }.unwrap();
    let profile = baseline();
    let check = RuntimeValidation::baseline(profile.clone()).unwrap();
    let runtime = check.validate(portable("")).unwrap();
    let other = check.validate(portable("nop")).unwrap();
    let paths = |runtime: &ValidatedRuntime| {
        ArtifactPaths::new(
            compiler.directory(),
            &NativeStorage::key(&profile.engine, runtime.input.compiler_input()),
        )
    };
    let cache = CompilationCache::native(&compiler);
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
    use isoplane_sandbox::wasm_sandbox::{BaselineRequest, RuntimeImage, RuntimeSource};
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: only this test's compiler writes to the private directory.
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("compiler")) }
            .unwrap();
    let profile = baseline();
    let source = portable("i32.const 42 i32.const 13 i32.store");
    let request = BaselineRequest {
        source: RuntimeSource {
            module: source.clone(),
            policy: profile.module.clone(),
            engine: profile.engine.configuration(),
        },
        limits: Default::default(),
    };
    let authorized = RuntimeValidation::baseline(profile)
        .unwrap()
        .validate(source)
        .unwrap();
    let code = CompilationCache::native(&compiler)
        .get_or_compile(&authorized)
        .unwrap();
    let builder = BaselinePreparation::new(&compiler);
    let mut replaced = request.clone();
    replaced.source.module = portable("nop");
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
    assert!(baseline
        .restored()
        .fixture()
        .memory_image_arc()
        .page_eq(0, &initial));
    assert!(
        RuntimeImage::loaded(
            baseline.engine().clone(),
            baseline.restored().clone(),
            &replaced
        )
        .is_err(),
        "a verified image must retain the identity it actually restored"
    );
}

#[tokio::test]
async fn overlapping_offline_builds_share_the_compiler_reservation() {
    use crate::baseline::{BaselineBuildError, BaselinePreparation};
    use isoplane_sandbox::wasm_sandbox::{BaselineRequest, RuntimeSource};
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: only this test's compiler writes to the private directory.
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("compiler")) }
            .unwrap();
    let profile = baseline();
    let request = BaselineRequest {
        source: RuntimeSource {
            module: portable(""),
            policy: profile.module,
            engine: profile.engine.configuration(),
        },
        limits: Default::default(),
    };
    let builder = BaselinePreparation::new(&compiler);
    let held = compiler.initialization_slot().try_reserve().unwrap();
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
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("cache")) }.unwrap();
    let profile = baseline();
    let engine = &profile.engine;
    let admit = |input: RuntimeInput| engine.admit_module(input, &profile.module).unwrap();
    let source = portable("");
    let first = admit(source.clone());
    let other = admit(portable("i32.const 17 drop"));
    let code = compiler.load(engine, first.compiler_input()).unwrap().code;
    let sibling = baseline().engine;
    let identical = sibling
        .admit_module(source.clone(), &profile.module)
        .unwrap();
    let application = engine
        .admit_module(
            source,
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
    use isoplane_sandbox::wasm_sandbox::{BaselineRequest, CaptureError, RuntimeSource};
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: the compiler alone writes to this fresh directory.
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("cache")) }.unwrap();
    let profile = baseline();
    let source = portable("unreachable");
    let admission = RuntimeValidation::baseline(profile.clone())
        .unwrap()
        .validate(source.clone())
        .unwrap();
    let code = CompilationCache::native(&compiler)
        .get_or_compile(&admission)
        .unwrap()
        .into_code();
    let bind = || {
        let reservation = compiler.initialization_slot().try_reserve().unwrap();
        let request = BaselineRequest {
            source: RuntimeSource {
                module: source.clone(),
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

    let input = bind().unwrap();
    assert!(matches!(
        compiler.initialization_slot().try_reserve(),
        Err(isoplane_contracts::capacity::CapacityError::Exhausted)
    ));
    assert!(matches!(
        baseline().engine.initialize_runtime(input).await,
        Err(CaptureError::InvalidRequest(
            "runtime code belongs to another sandbox"
        ))
    ));
    assert!(matches!(
        profile.engine.initialize_runtime(bind().unwrap()).await,
        Err(CaptureError::Initialization { .. })
    ));
    assert!(compiler.initialization_slot().try_reserve().is_ok());
}
