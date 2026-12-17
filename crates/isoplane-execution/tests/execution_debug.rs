mod common;

use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_execution::execution_engine::{DebugTemplate, DEBUG_BUDGET_MS};
use isoplane_sandbox::wasm_sandbox::{Completion, SandboxProfile, WasmSandbox};
use std::sync::Arc;
use std::time::Duration;
use {
    isoplane_contracts::{config::LifecycleTier, identity::Revision},
    isoplane_execution::execution_engine::{
        testing::RequestRoute, ExecutionConfig, ExecutionEngine,
    },
};

struct Rig {
    cell: Arc<ExecutionEngine>,
    module: Revision,
}
impl Drop for Rig {
    fn drop(&mut self) {
        self.cell.shutdown_blocking();
    }
}

fn rig(park: bool) -> Rig {
    let handler = if park {
        "i64.const 600000 call $timer drop i64.const 1"
    } else {
        "i64.const 0"
    };
    let wasm = wat::parse_str(format!(
        r#"(module
        (import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))
        (memory (export "memory") 2 2)
        (global $initialized (mut i32) (i32.const 0))
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
        (func (export "isoplane_initialize") (result i64) i32.const 42 global.set $initialized i64.const 0)
        (func (export "isoplane_handle") (param i32 i32) (result i64)
            global.get $initialized i32.const 42 i32.ne if unreachable end {handler})
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_gc_hint") (param i32) unreachable))"#
    ))
    .expect("the raw cell fixture must assemble");
    let engine = Arc::new(
        WasmSandbox::new(SandboxProfile {
            max_instances: 4,
            max_memory_bytes: 2 << 20,
            guard_size_bytes: 65536,
            ..Default::default()
        })
        .expect("the real engine must start"),
    );
    let module = Revision::new("debug-cell", "v1");
    let activator = Arc::new(
        DebugTemplate::new(
            engine.clone(),
            module.clone(),
            engine
                .load_template(&wasm)
                .expect("the raw debug fixture must compile"),
        )
        .expect("the raw debug fixture must load"),
    );
    let (cell, _) = common::rig_resolving(
        ExecutionConfig {
            slice_wall_ms_cap: DEBUG_BUDGET_MS,
            ..isoplane_harness::fakes::execution_config("debug-cell")
        },
        "93.184.216.34:80",
    );
    cell.stage_debug(
        "owner",
        activator.clone(),
        common::manifest("debug-cell"),
        grant(&module),
    )
    .expect("debug registration must succeed under the debug wall backstop");
    Rig { cell, module }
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
    let record = rig.cell.http_record(&rig.module, request());
    assert_eq!(
        record.occupancy_budget_ms, DEBUG_BUDGET_MS,
        "debugger pauses must use the explicit local execution backstop"
    );
    let result = rig
        .cell
        .dispatch_blocking(
            &rig.module,
            RequestRoute::Handler { route: "/".into() },
            record,
            Duration::from_secs(30),
        )
        .expect("the shared cell must complete the debug dispatch");
    assert_eq!(
        result.completion,
        Completion::Done,
        "raw initialization must precede the handler"
    );
    assert_eq!(result.status, 204, "the fixture has no response body");
    await_terminal_cleanup(&rig.cell, result.instance).await;
    assert!(
        rig.cell.resident_ids().is_empty(),
        "debug state must not enter an idle reuse pool"
    );
    assert!(
        rig.cell.futures().live_guest_future_ids().is_empty(),
        "completion must release every debug dispatch future"
    );
}

#[tokio::test]
async fn an_awaiting_debug_guest_wakes_through_the_cell() {
    let rig = rig(true);
    let receiver = rig
        .cell
        .submit(
            &rig.module,
            RequestRoute::Handler { route: "/".into() },
            rig.cell.http_record(&rig.module, request()),
        )
        .expect("the debug dispatch must be admitted");
    let future = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(instance) = rig.cell.resident_ids().first().copied() {
                if rig.cell.instance_state(instance) == Some(LifecycleTier::Parked) {
                    if let Some(future) =
                        rig.cell.futures().live_guest_future_ids().first().copied()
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
    rig.cell.complete_future(future, ResultRecord::Ok(vec![]));
    let result =
        tokio::task::spawn_blocking(move || receiver.recv_timeout(Duration::from_secs(30)))
            .await
            .expect("response wait must not panic")
            .expect("the completed future must wake the guest");
    assert_eq!(
        result.completion,
        Completion::Done,
        "the shared cell must deliver the debug continuation"
    );
    await_terminal_cleanup(&rig.cell, result.instance).await;
    assert!(
        rig.cell.resident_ids().is_empty(),
        "the resumed debug guest must be discarded"
    );
    assert!(
        rig.cell.futures().live_guest_future_ids().is_empty(),
        "the timer and cancellation ownership must end"
    );
}

async fn await_terminal_cleanup(
    cell: &ExecutionEngine,
    instance: isoplane_contracts::identity::InstanceId,
) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while cell.resident_ids().contains(&instance) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the execution owner never released the completed debug instance");
}

#[test]
fn debug_registration_refuses_a_production_wall_backstop() {
    let raw = wat::parse_str(
        r#"(module
        (memory (export "memory") 1 1)
        (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 1024)
        (func (export "isoplane_initialize") (result i64) i64.const 0)
        (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
        (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0))"#,
    )
    .expect("raw registration fixture must assemble");
    let engine = Arc::new(
        WasmSandbox::new(SandboxProfile {
            max_instances: 1,
            max_memory_bytes: 65536,
            guard_size_bytes: 65536,
            ..Default::default()
        })
        .expect("the registration engine must start"),
    );
    let module = Revision::new("debug-registration", "v1");
    let activator = Arc::new(
        DebugTemplate::new(
            engine.clone(),
            module.clone(),
            engine
                .load_template(&raw)
                .expect("the debug fixture must compile"),
        )
        .expect("the debug fixture must load"),
    );
    let (cell, _) = common::rig_resolving(
        isoplane_harness::fakes::execution_config("ordinary"),
        "93.184.216.34:80",
    );
    let rig = Rig { cell, module };
    assert!(
        rig.cell
            .stage_debug(
                "owner",
                activator,
                common::manifest("debug-registration"),
                grant(&rig.module)
            )
            .is_err(),
        "debug registration must not silently inherit production wall limits"
    );
}

fn grant(module: &Revision) -> isoplane_providers::application_secret_source::HostGrant {
    isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
        "owner",
        module.clone(),
        Default::default(),
        vec![],
    )
    .unwrap()
    .authorize("owner", module)
    .unwrap()
}
