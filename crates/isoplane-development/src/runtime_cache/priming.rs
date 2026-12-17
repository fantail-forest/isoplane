use super::developer_cache;
use isoplane_contracts::identity::RuntimeVersion;
use isoplane_local::artifacts::ProjectBaselines;
use isoplane_runtime_build::{
    administration::{AdminError, CacheAdministration},
    baseline::{BaselineBuildError, RuntimePair, RuntimePreparation},
    compilation_cache::ProjectCompiler,
    runtime_validation::{SdkRuntime, RUNTIME_MODULE},
};
use isoplane_sandbox::wasm_sandbox::{
    api::ModuleInput, image::application::ApplicationBundle, SandboxProfile,
};
use sha2::Digest;

fn module(marker: &str, runtime: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module {marker}
        (memory (export "memory") 2 64)
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 128)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_initialize_runtime") (result i64) {runtime} i64.const 0)
        (func (export "isoplane_initialize") (result i64) unreachable))"#
    ))
    .unwrap()
}

fn pair(ordinary: &[u8], debug: &[u8]) -> RuntimePair<ProjectBaselines> {
    let json = serde_json::json!({
        "runtimeContract":"1.0.0","requiresRuntime":"^1","requiresHost":"^0.1","sdkVersion":"1.0.0",
        "modules":{(RUNTIME_MODULE):{"sha256":format!("{:x}",sha2::Sha256::digest(ordinary))}}
    });
    let identity = SdkRuntime::from_json(&serde_json::to_vec(&json).unwrap()).unwrap();
    let profile = SandboxProfile {
        pooling: false,
        ..Default::default()
    };
    let manifest =
        serde_json::from_str(r#"{"name":"prime","guest_memory_bytes":4194304}"#).unwrap();
    let ordinary = ApplicationBundle::new(
        ModuleInput::new(ordinary),
        profile,
        RuntimeVersion::SharedRuntime {
            sdk_version: identity.sdk_version.clone(),
        },
        &manifest,
        Default::default(),
        None,
        Default::default(),
    )
    .baseline();
    RuntimePair {
        identity,
        ordinary,
        debug: ModuleInput::new(debug),
        baselines: ProjectBaselines::default(),
    }
}

fn cache(root: &tempfile::TempDir) -> CacheAdministration<ProjectCompiler> {
    let host = root.path().join("library");
    std::fs::write(&host, b"test native build").unwrap();
    developer_cache(&root.path().join("runtimes"), &host).unwrap()
}

#[tokio::test]
async fn a_bad_debug_profile_preserves_the_ordinary_winner_and_retry_only_compiles_debug() {
    let root = tempfile::tempdir().unwrap();
    let cache = cache(&root);
    let wasm = module("", "");
    let valid_debug = module(
        &format!(
            "(@custom \"{}\")",
            isoplane_contracts::guest::LOCAL_DEBUG_SECTION
        ),
        "unreachable",
    );
    assert!(matches!(
        cache.prepare_runtime(pair(&wasm, &wasm)).await,
        Err(AdminError::InvalidRuntime)
    ));
    let inspect = CacheAdministration::at(&root.path().join("runtimes")).unwrap();
    assert_eq!(inspect.inventory().unwrap().entries.len(), 1);
    for expected in [true, false] {
        let prepared = cache
            .prepare_runtime(pair(&wasm, &valid_debug))
            .await
            .unwrap();
        assert_eq!(
            prepared,
            RuntimePreparation {
                baseline_compiled: false,
                debug_compiled: expected
            }
        );
        assert_eq!(inspect.inventory().unwrap().entries.len(), 2);
    }
}

#[tokio::test]
async fn module_and_sdk_identity_are_checked_before_acquiring_either_entry() {
    let root = tempfile::tempdir().unwrap();
    let cache = cache(&root);
    let wasm = module("", "");
    let mut mismatch = pair(&wasm, &[]);
    mismatch.ordinary.source.module = ModuleInput::new(&module("", "nop"));
    assert!(matches!(
        cache.prepare_runtime(mismatch).await,
        Err(AdminError::InvalidRuntime)
    ));
    let mut mismatch = pair(&wasm, &[]);
    mismatch.identity.sdk_version = "2.0.0".into();
    assert!(matches!(
        cache.prepare_runtime(mismatch).await,
        Err(AdminError::InvalidRuntime)
    ));
    let mut mismatch = pair(&wasm, &[]);
    mismatch.identity.requires_host = ">=90".parse().unwrap();
    assert!(matches!(
        cache.prepare_runtime(mismatch).await,
        Err(AdminError::InvalidRuntime)
    ));
    assert!(!root.path().join("runtimes").exists());
}

#[tokio::test]
async fn a_failing_ordinary_stage_is_reported_before_an_unmarked_debug_module() {
    let root = tempfile::tempdir().unwrap();
    let cache = cache(&root);
    let wasm = module("", "unreachable");
    assert!(matches!(
        cache.prepare_runtime(pair(&wasm, &wasm)).await,
        Err(AdminError::Preparation(BaselineBuildError::Initialization(
            _
        )))
    ));
}
