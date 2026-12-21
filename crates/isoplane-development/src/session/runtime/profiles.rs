use super::*;
use isoplane_contracts::identity::{Revision, RuntimeVersion};
use isoplane_sandbox::wasm_sandbox::{ModuleInput, ModuleProfile, ModulePurpose};
use std::sync::Arc;

pub(super) fn module(marker: &str, runtime: &str) -> Vec<u8> {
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

#[tokio::test]
async fn an_active_rebuild_does_not_pin_previous_compilation_entries() {
    use isoplane_local::artifacts::ProjectBaselines;
    use isoplane_runtime_build::testing::{CacheBytes, Retention};
    use isoplane_sandbox::wasm_sandbox::ApplicationBundle;

    let directory = tempfile::tempdir().unwrap();
    let library = directory.path().join("runtime");
    std::fs::write(&library, b"runtime").unwrap();
    let root = directory.path().join("runtimes");
    let cache = developer_cache(&root, &library).unwrap();
    let baselines = ProjectBaselines::default();
    let request = |code| {
        ApplicationBundle::new(
            ModuleInput::new(&module("", code)),
            SandboxProfile {
                pooling: false,
                ..Default::default()
            },
            RuntimeVersion::SharedRuntime {
                sdk_version: "1.0.0".to_owned(),
            },
            &serde_json::from_str(r#"{"name":"rebuild","guest_memory_bytes":4194304}"#).unwrap(),
            Default::default(),
            None,
            Default::default(),
        )
        .baseline()
    };
    let entries = || {
        std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
    };
    let previous = cache
        .prepare_baseline(request(""), &baselines)
        .await
        .unwrap();
    let old = entries().next().unwrap();
    let current = cache
        .prepare_baseline(request("nop"), &baselines)
        .await
        .unwrap();
    let active = entries().find(|path| path != &old).unwrap();
    drop(previous);
    drop(baselines);
    Retention::new(root, CacheBytes(0))
        .unwrap()
        .prune()
        .unwrap();
    assert!(
        !old.exists(),
        "the active rebuild must not pin an obsolete artifact from the same runtime"
    );
    assert!(
        active.exists(),
        "retention must preserve the current rebuild's storage"
    );
    drop(current);
}

#[test]
fn shared_runtime_growth_obeys_local_application_limits_above_the_default() {
    use isoplane_sandbox::wasm_sandbox::{
        testing::StoreBackend, Completion, RemainingBudget, WasmSandbox,
    };
    use {
        isoplane_execution::execution_engine::testing::InstanceExecution,
        isoplane_sandbox::wasm_sandbox::testing::ApplicationPolicy,
    };

    for manifest in [
        r#"{"name":"app"}"#,
        r#"{"name":"app","guest_memory_bytes":167772160}"#,
    ] {
        let policy: isoplane_contracts::config::AppManifest =
            serde_json::from_str(manifest).unwrap();
        let limit = policy.memory_max_bytes();
        let wasm = wat::parse_str(format!(
            r#"(module
                (memory (export "memory") 1 65536)
                (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
                (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 1)
                (func (export "isoplane_initialize") (result i64)
                    (if (i32.ne (memory.grow (i32.const 2048)) (i32.const 1))
                        (then unreachable))
                    (if (i32.ne (memory.grow (i32.const {over_limit_pages})) (i32.const -1))
                        (then unreachable))
                    i64.const 0)
                (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 1))"#,
            over_limit_pages = isoplane_contracts::config::memory_ceiling_bytes(limit)
                / isoplane_contracts::guest::WASM_PAGE_SIZE as u64
                - 2048,
        ))
        .unwrap();
        let engine = WasmSandbox::new(isoplane_sandbox::wasm_sandbox::SandboxProfile {
            max_instances: 1,
            pooling: false,
            ..profile(&policy, None).unwrap()
        })
        .unwrap();
        let validate = |runtime| {
            engine.admit_module(
                ModuleInput::new(&wasm),
                &ModuleProfile::for_application(runtime, &policy, ModulePurpose::Application),
            )
        };
        validate(RuntimeVersion::SharedRuntime {
            sdk_version: "test-sdk".into(),
        })
        .unwrap();
        let template = engine.load_template(&wasm).unwrap();
        let context = InstanceExecution::new(
            isoplane_contracts::identity::InstanceId::fixture(1),
            ApplicationPolicy {
                module: Revision::new("app", "test"),
                tenant: "test".into(),
                limits: policy.effective_limits(),
                allowlist: None,
            },
            Arc::default(),
            None,
        );
        let mut instance = engine
            .open_fixture(&template, Box::new(context.bindings()))
            .unwrap();
        let outcome = instance.run_initialize(RemainingBudget::default());
        assert_eq!(outcome.completion, Completion::Done, "{outcome:?}");
        assert_eq!(
            instance.memory().len(),
            2049 * isoplane_contracts::guest::WASM_PAGE_SIZE
        );
        assert!(
            validate(RuntimeVersion::RawWasm).is_err(),
            "raw modules cannot claim the shared runtime's declaration ceiling"
        );
    }
}
