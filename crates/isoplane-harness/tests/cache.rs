#![cfg(target_os = "linux")]

mod common;
#[path = "common/guest.rs"]
mod guest;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use {
    isoplane_contracts::identity::RuntimeVersion,
    isoplane_harness::preparation::{FixtureCompiler, FixturePlan},
};

const CACHE_SUBDIRECTORY: &str = "cache";

fn setup() -> (tempfile::TempDir, FixtureCompiler) {
    let directory = tempfile::tempdir().expect("owned compiler cache");
    // SAFETY: this unique empty directory is written only by the cache's atomic compiler path.
    let cache = unsafe {
        isoplane_runtime_build::compilation_cache::CompilationCache::from_trusted_directory(
            directory.path().join(CACHE_SUBDIRECTORY),
        )
    }
    .expect("owned cache");
    let provider = FixtureCompiler::new(Arc::new(cache));
    (directory, provider)
}
fn wasm(value: u32) -> Vec<u8> {
    guest::guest(
        r#"(import "isoplane" "entropy_fill" (func $entropy (param i32 i32)))
        (import "isoplane" "runtime_config_get" (func $settings (param i32 i32) (result i32)))"#,
        &format!("(call $entropy (i32.const 64) (i32.const 16)) (drop (call $settings (i32.const 128) (i32.const 32))) (global.set $state (i32.const {value}))"),
    )
}
fn request(wasm: &[u8]) -> FixturePlan {
    FixturePlan {
        guest_memory_bytes: None,
        validation_limits: Default::default(),
        application_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem::default(),
        engine: common::engine_config(),
        runtime: RuntimeVersion::RawWasm,
        memory_limit: isoplane_contracts::config::GuestMemoryBytes::default(),
        initialization: common::request(),
        module: isoplane_sandbox::wasm_sandbox::api::ModuleInput::new(wasm),
    }
}
fn files(directory: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<_> = std::fs::read_dir(directory.join(CACHE_SUBDIRECTORY))
        .expect("cache entries")
        .map(|entry| entry.expect("cache entry").path())
        .collect();
    paths.sort();
    paths
}

#[cfg(unix)]
#[tokio::test]
async fn compiled_input_is_reused_while_each_initialization_draws_fresh_entropy_and_applies_configuration(
) {
    use std::os::unix::fs::MetadataExt;
    let (directory, provider) = setup();
    let wasm = wasm(42);
    const FIRST: &[u8] = br#"{"name":"first"}"#;
    const SECOND: &[u8] = br#"{"name":"second"}"#;
    let mut request = request(&wasm);
    request.initialization.runtime_config = FIRST.to_vec();
    let first = provider
        .prepare(&request, &CancellationToken::new())
        .await
        .expect("first preparation");
    let entries = files(directory.path());
    assert_eq!(
        entries.len(),
        2,
        "one instrumented input produces one metadata/native pair"
    );
    let inodes: Vec<_> = entries
        .iter()
        .map(|path| std::fs::metadata(path).expect("cache inode").ino())
        .collect();
    request.initialization.runtime_config = SECOND.to_vec();
    let second = provider
        .prepare(&request, &CancellationToken::new())
        .await
        .expect("new initialization context");
    for (path, inode) in entries.iter().zip(inodes) {
        assert_eq!(
            std::fs::metadata(path).expect("reused inode").ino(),
            inode,
            "a cache hit must not replace its compiled input with another compile"
        );
    }
    let mut draws = Vec::new();
    for (product, config) in [(first, FIRST), (second, SECOND)] {
        let engine = common::engine();
        let mut expected = request.clone();
        expected.initialization.runtime_config = config.to_vec();
        // SAFETY: the local preparation provider above produced this native code.
        let prepared = unsafe {
            engine.decode_builder_output(product.prepared_bytes(), expected.identity().unwrap())
        }
        .unwrap();
        let template = engine
            .load_prepared_product_in(&prepared, &std::env::temp_dir())
            .unwrap();
        let memory = template.memory_image_arc().to_dense();
        draws.push(memory[64..80].to_vec());
        assert_eq!(
            &memory[128..128 + config.len()],
            config,
            "every initialization must apply its own configuration"
        );
    }
    assert_ne!(
        draws[0], draws[1],
        "compilation reuse must not reuse initialized random state"
    );
}

#[tokio::test]
async fn changed_transformed_input_uses_another_compilation_key() {
    let (directory, provider) = setup();
    for value in [41, 42] {
        let wasm = wasm(value);
        provider
            .prepare(&request(&wasm), &CancellationToken::new())
            .await
            .expect("distinct source preparation");
    }
    assert_eq!(
        files(directory.path()).len(),
        4,
        "different transformed modules must retain separate native entries"
    );
}

#[tokio::test]
async fn changed_engine_configuration_uses_another_compilation_key() {
    let (directory, provider) = setup();
    let wasm = wasm(42);
    let mut request = request(&wasm);
    provider
        .prepare(&request, &CancellationToken::new())
        .await
        .expect("initial engine");
    request.engine.guard_size_bytes *= 2;
    provider
        .prepare(&request, &CancellationToken::new())
        .await
        .expect("another engine profile");
    assert_eq!(
        files(directory.path()).len(),
        4,
        "incompatible engines must never consume the same native entry"
    );
}

#[tokio::test]
async fn a_partial_cache_entry_is_recompiled_before_use() {
    let (directory, provider) = setup();
    let wasm = wasm(42);
    let request = request(&wasm);
    provider
        .prepare(&request, &CancellationToken::new())
        .await
        .expect("initial cache fill");
    let metadata = files(directory.path())
        .into_iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "meta"))
        .expect("metadata path");
    std::fs::remove_file(&metadata).expect("simulate incomplete publication");
    let product = provider
        .prepare(&request, &CancellationToken::new())
        .await
        .expect("partial entry repair");
    assert_eq!(
        product.initialized.pal_calls,
        vec![isoplane_contracts::lifecycle::CapabilityCount {
            import: "entropy_fill".into(),
            calls: 1,
        }],
        "a repaired entry must initialize successfully"
    );
    assert!(
        metadata.is_file(),
        "repair must republish a complete metadata/native pair"
    );
}

#[tokio::test]
async fn malformed_cache_metadata_is_refused_without_recompilation() {
    let (directory, provider) = setup();
    let wasm = wasm(42);
    let request = request(&wasm);
    provider
        .prepare(&request, &CancellationToken::new())
        .await
        .expect("initial cache fill");
    let metadata = files(directory.path())
        .into_iter()
        .find(|path| path.extension().is_some_and(|ext| ext == "meta"))
        .expect("metadata path");
    std::fs::write(&metadata, b"invalid")
        .expect("malformed test metadata, with no live mapped entry");
    let error = provider
        .prepare(&request, &CancellationToken::new())
        .await
        .err()
        .expect("corrupt metadata must fail closed");
    assert!(
        matches!(error, isoplane_harness::preparation::CaptureError::State(_)),
        "a malformed cache entry must refuse initialization: {error}"
    );
    assert_eq!(
        std::fs::read(&metadata).expect("refused entry"),
        b"invalid",
        "refusal must not silently replace a corrupted cache entry"
    );
}

#[test]
fn preparation_identity_binds_the_independent_memory_authorization() {
    let wasm = wasm(42);
    let mut input = request(&wasm);
    let before = input.identity().expect("original identity");
    input.guest_memory_bytes =
        Some(isoplane_contracts::config::GuestMemoryBytes::new(512 << 20).expect("valid budget"));
    assert_ne!(
        before,
        input.identity().expect("new identity"),
        "different memory authorizations must not reuse the same prepared identity"
    );
    assert_eq!(
        input.memory_limit,
        isoplane_contracts::config::GuestMemoryBytes::default(),
        "declaration authorization must preserve the explicit soft memory limit"
    );
}

#[tokio::test]
async fn preparation_rejects_memory_authorization_above_worker_capacity() {
    let wasm = wasm(42);
    let mut input = request(&wasm);
    input.engine.max_memory_bytes = 128 << 20;
    input.guest_memory_bytes =
        Some(isoplane_contracts::config::GuestMemoryBytes::new(512 << 20).expect("valid budget"));
    let (_directory, provider) = setup();
    let result = provider.prepare(&input, &CancellationToken::new()).await;
    assert!(
        matches!(
            result,
            Err(isoplane_harness::preparation::CaptureError::Input(_))
        ),
        "an incompatible worker must refuse preparation before executing the guest"
    );
}

#[tokio::test]
async fn structural_admission_policy_binds_preparation_identity_and_is_enforced() {
    let wasm = wasm(42);
    let mut input = request(&wasm);
    let before = input.identity().expect("original identity");
    input.validation_limits.max_functions = 0;
    assert_ne!(
        before,
        input.identity().expect("restricted identity"),
        "changing structural admission policy must invalidate prepared cache identity"
    );
    let (_directory, provider) = setup();
    let result = provider.prepare(&input, &CancellationToken::new()).await;
    assert!(matches!(result, Err(isoplane_harness::preparation::CaptureError::Input(_))),
        "the preparation worker must reject functions forbidden by the supplied policy before initialization");
}

#[tokio::test]
async fn initialization_without_a_memory_maximum_obeys_the_application_budget() {
    let budget_bytes = isoplane_contracts::config::Limits::default().instance_memory_max;
    let ceiling_pages = isoplane_contracts::config::memory_ceiling_bytes(budget_bytes) / (64 << 10);
    let wasm = wat::parse_str(format!(
        r#"(module
        (memory (export "memory") 1)
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 0)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_initialize") (result i64)
            (if (i32.ne (memory.grow (i32.const {ceiling_pages})) (i32.const -1)) (then unreachable)) i64.const 0))"#
    ))
    .expect("bounded initialization fixture assembles");
    let mut input = request(&wasm);
    input.engine.max_memory_bytes = 2 * budget_bytes;
    input.memory_limit = isoplane_contracts::config::GuestMemoryBytes::default();
    let (_directory, provider) = setup();
    assert!(
        provider.prepare(&input, &CancellationToken::new()).await.is_ok(),
        "initialization must refuse growth past the ceiling of the application's {budget_bytes}-byte budget on an engine allowing twice that"
    );
}

#[tokio::test]
async fn a_module_that_carries_its_application_may_declare_only_the_memory_it_is_allowed() {
    let wasm = wat::parse_str(
        r#"(module
        (memory (export "memory") 1 16384)
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 0)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_initialize") (result i64) i64.const 0))"#,
    )
    .expect("the one-gibibyte fixture assembles");
    let mut input = request(&wasm);
    let (_directory, provider) = setup();
    let refused = provider.prepare(&input, &CancellationToken::new()).await;
    assert!(
        matches!(
            refused,
            Err(isoplane_harness::preparation::CaptureError::Input(_))
        ),
        "a declared gibibyte must be refused under the default memory limit before the module runs"
    );
    input.guest_memory_bytes =
        Some(isoplane_contracts::config::GuestMemoryBytes::new(1 << 30).expect("valid budget"));
    input.engine.max_memory_bytes = isoplane_contracts::config::memory_ceiling_bytes(1 << 30);
    assert!(
        provider
            .prepare(&input, &CancellationToken::new())
            .await
            .is_ok(),
        "an application allowed a gibibyte must be able to declare it"
    );
}

#[test]
fn preparation_identity_binds_the_fallback_memory_budget() {
    let wasm = wasm(42);
    let mut input = request(&wasm);
    let before = input.identity().expect("original identity");
    input.memory_limit = isoplane_contracts::config::GuestMemoryBytes::new(128 << 20).unwrap();
    assert_ne!(
        before,
        input.identity().expect("changed memory identity"),
        "different implicit memory budgets must not share preparation identity"
    );
}

#[test]
fn preparation_identity_binds_the_guest_visible_engine_memory_ceiling() {
    let wasm = wasm(42);
    let mut input = request(&wasm);
    let before = input.identity().expect("original memory identity");
    input.engine.max_memory_bytes *= 2;
    assert_ne!(before, input.identity().expect("changed memory identity"),
        "a runtime initialized with another visible memory ceiling must not reuse captured GC state");
}

#[tokio::test]
async fn cancellation_before_preparation_refuses_to_enter_the_initializer() {
    let wasm = guest::guest("", "unreachable");
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let (_directory, provider) = setup();
    let result = provider.prepare(&request(&wasm), &cancellation).await;
    assert!(matches!(
        result,
        Err(isoplane_harness::preparation::CaptureError::Cancelled)
    ));
}
