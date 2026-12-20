use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_contracts::{
    config::AppManifest,
    guest::{filesystem::DEBUG_AGENT_PATH, LOCAL_DEBUG_SECTION},
    identity::RuntimeVersion,
    lifecycle::LifecycleError,
};
use isoplane_execution::execution_engine::DebugRegistration;
use isoplane_harness::execution;
use isoplane_providers::application_secret_source::SettingsSnapshot;
use isoplane_sandbox::wasm_sandbox::{Completion, SandboxProfile, WasmSandbox};
use isoplane_sandbox::wasm_sandbox::{
    DebugCapability, DebugFault, DebugModule, GuestFile, GuestFiles, ModuleInput, ModuleProfile,
    ModulePurpose, DEBUG_BUDGET_MS,
};
use std::sync::Arc;
use std::time::Duration;
use {
    isoplane_contracts::{config::LifecycleTier, identity::Revision},
    isoplane_execution::execution_engine::{
        testing::RequestRoute, ExecutionConfig, ExecutionEngine,
    },
};

struct Rig {
    executor: Arc<ExecutionEngine>,
    module: Revision,
    debug: Option<DebugRegistration>,
}
impl Drop for Rig {
    fn drop(&mut self) {
        drop(self.debug.take());
        self.executor.shutdown_blocking();
    }
}

const ENDPOINT: &str = "127.0.0.1:54121";

fn manifest() -> AppManifest {
    let mut policy = execution::manifest("debug-executor");
    policy.guest_memory_bytes = Some((2u64 << 20).try_into().unwrap());
    policy
}

fn capability(endpoint: &str) -> Result<DebugCapability, DebugFault> {
    let settings = SettingsSnapshot::freeze(
        "owner",
        Revision::new("debug-executor", "v1"),
        Default::default(),
        vec![],
    )
    .unwrap();
    DebugCapability::for_session(
        endpoint.parse().unwrap(),
        "owner".into(),
        manifest(),
        settings,
    )
}

fn sandbox(pooling: bool) -> Arc<WasmSandbox> {
    Arc::new(
        WasmSandbox::new(SandboxProfile {
            max_instances: 4,
            max_memory_bytes: isoplane_contracts::config::memory_ceiling_bytes(
                manifest().memory_max_bytes(),
            ),
            guard_size_bytes: 65536,
            pooling,
            platform_files: GuestFiles::new(vec![GuestFile {
                path: DEBUG_AGENT_PATH.into(),
                bytes: ENDPOINT.as_bytes().into(),
                modified_ns: 0,
            }])
            .unwrap(),
            ..Default::default()
        })
        .expect("start sandbox"),
    )
}

fn wasm(park: bool) -> Vec<u8> {
    let handler = if park {
        "i64.const 600000 call $timer drop i64.const 1"
    } else {
        "i64.const 0"
    };
    wat::parse_str(format!(
        r#"(module
        (@custom "{LOCAL_DEBUG_SECTION}")
        (import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))
        (memory (export "memory") 2 2)
        (global $initialized (export "initialized") (mut i32) (i32.const 0))
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
        (func (export "isoplane_initialize") (result i64) i32.const 42 global.set $initialized i64.const 0)
        (func (export "isoplane_handle") (param i32 i32) (result i64)
            global.get $initialized i32.const 42 i32.ne if unreachable end {handler})
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_gc_hint") (param i32) unreachable))"#
    ))
    .expect("assemble debug module")
}

fn profile() -> ModuleProfile {
    let manifest = manifest();
    ModuleProfile::for_application(
        RuntimeVersion::SharedRuntime {
            sdk_version: "1.0.0".into(),
        },
        &manifest,
        ModulePurpose::Debug,
    )
}

fn program(park: bool) -> DebugModule {
    let wasm = wasm(park);
    let engine = sandbox(false);
    let admitted = engine
        .admit_module(ModuleInput::new(&wasm), &profile())
        .expect("validate debug guest");
    engine
        .debug_module(&admitted, engine.compile_fixture(&wasm).unwrap())
        .unwrap()
}

fn rig(park: bool) -> Rig {
    let module = Revision::new("debug-executor", "v1");
    let cfg = isoplane_harness::fakes::execution_config("debug");
    let capacity = isoplane_execution::execution_engine::testing::capacity(&cfg);
    let (services, _) = execution::services_resolving("93.184.216.34:80");
    let executor = ExecutionEngine::start_debug(
        cfg,
        services,
        capacity,
        Arc::new(tokio::sync::mpsc::channel(1).0),
    )
    .unwrap();
    let debug = executor
        .register_debug(capability(ENDPOINT).unwrap(), program(park))
        .expect("register an approved guest");
    Rig {
        executor,
        module,
        debug: Some(debug),
    }
}

fn request() -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        url: "http://debug.test/".into(),
        path: "/".into(),
        query: vec![],
        headers: vec![],
    }
}

#[tokio::test]
async fn a_debug_dispatch_initializes_raw_state_and_is_discarded_after_completion() {
    let rig = rig(false);
    let record = rig.executor.http_record(&rig.module, request());
    assert_eq!(
        record.occupancy_budget_ms, DEBUG_BUDGET_MS,
        "debugger pauses must use the explicit local execution backstop"
    );
    let result = rig
        .executor
        .dispatch_blocking(
            &rig.module,
            RequestRoute::Handler { route: "/".into() },
            record,
            Duration::from_secs(30),
        )
        .expect("the shared executor must complete the debug dispatch");
    assert_eq!(
        result.completion,
        Completion::Done,
        "raw initialization must precede the handler"
    );
    assert_eq!(result.status, 204, "the fixture has no response body");
    await_terminal_cleanup(&rig.executor, result.instance).await;
    assert!(
        rig.executor.resident_ids().is_empty(),
        "debug state must not enter an idle reuse pool"
    );
    assert!(
        rig.executor.futures().live_guest_future_ids().is_empty(),
        "completion must release every debug dispatch future"
    );
}

#[tokio::test]
async fn an_awaiting_debug_guest_wakes_through_the_executor() {
    let rig = rig(true);
    let receiver = rig
        .executor
        .submit(
            &rig.module,
            RequestRoute::Handler { route: "/".into() },
            rig.executor.http_record(&rig.module, request()),
        )
        .expect("the debug dispatch must be admitted");
    let future = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(instance) = rig.executor.resident_ids().first().copied() {
                if rig.executor.instance_state(instance) == Some(LifecycleTier::Parked) {
                    if let Some(future) = rig
                        .executor
                        .futures()
                        .live_guest_future_ids()
                        .first()
                        .copied()
                    {
                        break future;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the debug dispatch never parked on its real host timer");
    rig.executor
        .complete_future(future, ResultRecord::Ok(vec![]));
    let result =
        tokio::task::spawn_blocking(move || receiver.recv_timeout(Duration::from_secs(30)))
            .await
            .expect("response wait must not panic")
            .expect("the completed future must wake the guest");
    assert_eq!(
        result.completion,
        Completion::Done,
        "the shared executor must deliver the debug continuation"
    );
    await_terminal_cleanup(&rig.executor, result.instance).await;
    assert!(
        rig.executor.resident_ids().is_empty(),
        "the resumed debug guest must be discarded"
    );
    assert!(
        rig.executor.futures().live_guest_future_ids().is_empty(),
        "the timer and cancellation ownership must end"
    );
}

async fn await_terminal_cleanup(
    executor: &ExecutionEngine,
    instance: isoplane_contracts::identity::InstanceId,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while executor.resident_ids().contains(&instance) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the execution owner never released the completed debug instance");
}

#[test]
fn debug_registration_refuses_a_production_wall_backstop() {
    let (executor, _) = execution::start_resolving(
        isoplane_harness::fakes::execution_config("ordinary"),
        "93.184.216.34:80",
    );
    let rig = Rig {
        executor,
        module: Revision::new("debug-executor", "v1"),
        debug: None,
    };
    assert!(matches!(
        rig.executor
            .register_debug(capability(ENDPOINT).unwrap(), program(false)),
        Err(LifecycleError::Denied)
    ));
}

#[test]
fn debug_registration_requires_matching_loopback_authority_and_an_exclusive_engine() {
    for address in ["0.0.0.0:54121", "[::1]:54121", "127.0.0.1:0"] {
        assert!(matches!(capability(address), Err(DebugFault::Endpoint)));
    }
    assert!(matches!(
        program(false).bind(capability("127.0.0.1:54120").unwrap()),
        Err(DebugFault::Denied)
    ));
    let mut rig = rig(false);
    assert!(matches!(
        rig.executor
            .register_debug(capability(ENDPOINT).unwrap(), program(false)),
        Err(LifecycleError::Denied)
    ));
    let target = rig.debug.as_ref().unwrap().target().clone();
    assert!(target.pin(Arc::new(())).is_some());
    drop(rig.debug.take());
    assert!(target.pin(Arc::new(())).is_none());
    rig.executor.shutdown_blocking();
    assert!(matches!(
        rig.executor
            .register_debug(capability(ENDPOINT).unwrap(), program(false)),
        Err(LifecycleError::Stopped)
    ));
}

#[test]
fn debug_registration_binds_to_one_admitted_source_and_unpooled_sandbox() {
    let wasm1 = wasm(false);
    let first = sandbox(false);
    let second = sandbox(false);
    let admission = first
        .admit_module(ModuleInput::new(&wasm1), &profile())
        .unwrap();
    assert!(matches!(
        second.debug_module(&admission, second.compile_fixture(&wasm1).unwrap()),
        Err(DebugFault::Incompatible)
    ));
    assert!(matches!(
        first.debug_module(&admission, second.compile_fixture(&wasm1).unwrap()),
        Err(DebugFault::Incompatible)
    ));
    assert!(matches!(
        first.debug_module(&admission, first.compile_fixture(&wasm(true)).unwrap()),
        Err(DebugFault::Incompatible)
    ));
    let pooled = sandbox(true);
    let admission = pooled
        .admit_module(ModuleInput::new(&wasm1), &profile())
        .unwrap();
    assert!(matches!(
        pooled.debug_module(&admission, pooled.compile_fixture(&wasm1).unwrap()),
        Err(DebugFault::Incompatible)
    ));
}

#[tokio::test]
async fn a_debug_generation_denies_ordinary_readiness_activation() {
    use isoplane_contracts::lifecycle::ApplicationLifecycle;
    let rig = rig(false);
    let id = rig
        .debug
        .as_ref()
        .unwrap()
        .target()
        .pin(Arc::new(()))
        .unwrap()
        .into_local()
        .unwrap()
        .registration();
    assert!(
        matches!(
            rig.executor
                .check_ready(&id, std::time::Instant::now() + Duration::from_secs(10))
                .await,
            Err(LifecycleError::Denied)
        ),
        "a private probe cannot open an unaccounted debug store"
    );
    assert!(rig.executor.resident_ids().is_empty());
    assert!(rig
        .debug
        .as_ref()
        .unwrap()
        .target()
        .pin(Arc::new(()))
        .is_some());
}

#[test]
fn a_matching_wall_limit_does_not_grant_debug_authority() {
    let (engine, _) = execution::start_resolving(
        ExecutionConfig {
            slice_wall_ms_cap: DEBUG_BUDGET_MS,
            ..isoplane_harness::fakes::execution_config("ordinary")
        },
        "93.184.216.34:80",
    );
    assert!(matches!(
        engine.register_debug(capability(ENDPOINT).unwrap(), program(false)),
        Err(LifecycleError::Denied)
    ));
}
