use super::*;
use isoplane_contracts::identity::{Revision, RuntimeVersion};
use isoplane_sandbox::wasm_sandbox::api::{ModuleInput, ModuleProfile, ModulePurpose};
use std::sync::Arc;

#[test]
fn an_active_rebuild_does_not_pin_previous_compilation_entries() {
    let directory = tempfile::tempdir().unwrap();
    let library = directory.path().join("runtime");
    std::fs::write(&library, b"runtime").unwrap();
    let root = directory.path().join("runtimes");
    let cache = developer_cache(&root, &library).unwrap().into_compiler();
    let runtime_cache = |id: &[u8]| cache.lease(blake3::hash(id).as_bytes());
    let previous = runtime_cache(b"previous").unwrap();
    let old = previous.directory().to_path_buf();
    std::fs::write(old.join("artifact"), b"compiled").unwrap();
    let current = runtime_cache(b"current").unwrap();
    std::fs::write(current.directory().join("artifact"), b"compiled").unwrap();
    drop(previous);
    isoplane_runtime_build::compilation_cache::retention::Retention::new(
        root,
        isoplane_runtime_build::compilation_cache::retention::CacheBytes(0),
    )
    .unwrap()
    .prune()
    .unwrap();
    assert!(
        !old.exists(),
        "the active rebuild must not pin an obsolete artifact from the same runtime"
    );
    assert!(
        current.directory().exists(),
        "retention must preserve the current rebuild's storage"
    );
}

#[test]
fn shared_runtime_growth_obeys_local_application_limits_above_the_default() {
    use isoplane_sandbox::wasm_sandbox::{Completion, RemainingBudget, StoreBackend, WasmSandbox};
    use {
        isoplane_execution::execution_engine::testing::{InstanceExecution, LivePlatform},
        isoplane_sandbox::wasm_sandbox::platform::ApplicationPolicy,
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
            ..profile(&policy, Default::default())
        })
        .unwrap();
        let validate = |runtime| {
            engine.admit_module(
                ModuleInput::new(&wasm),
                &ModuleProfile {
                    runtime,
                    purpose: ModulePurpose::Application,
                    memory_limit: policy.memory_limit(),
                    guest_memory_bytes: policy.guest_memory_bytes,
                    limits: policy.validation_limits,
                },
            )
        };
        validate(RuntimeVersion::SharedRuntime {
            sdk_version: "test-sdk".into(),
        })
        .unwrap();
        let template = engine.load_template(&wasm).unwrap();
        let mut context = InstanceExecution::new(
            isoplane_contracts::identity::InstanceId(1),
            ApplicationPolicy {
                module: Revision::new("app", "test"),
                tenant: "test".into(),
                limits: policy.effective_limits(),
                allowlist: None,
            },
            Arc::default(),
            None,
        );
        context.platform.limits = policy.effective_limits();
        let mut instance = engine
            .open_fixture(&template, LivePlatform::boxed(Arc::new(context)))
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
