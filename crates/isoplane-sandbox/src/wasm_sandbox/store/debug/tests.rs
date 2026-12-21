use super::*;
use crate::wasm_sandbox::api::DEBUG_BUDGET_MS;
use crate::wasm_sandbox::{
    image::state::CapturedState, store::inspection::Quiet, Completion, RemainingBudget,
};
use isoplane_contracts::guest::invocation::{DispatchKind, HttpRequest};
use isoplane_contracts::guest::{invocation::GuestDispatch, result::ResultRecord};
use isoplane_contracts::identity::DispatchId;

fn activator(initialize: Option<&str>) -> Result<DebugProgram, DebugFault> {
    activator_with_wake(initialize, "")
}

fn activator_with_wake(initialize: Option<&str>, wake: &str) -> Result<DebugProgram, DebugFault> {
    let initialize = initialize.map_or(String::new(), |body| {
        format!("(func (export \"isoplane_initialize\") (result i64) {body} i64.const 0)")
    });
    let wasm = wat::parse_str(format!(
        r#"(module
            (memory (export "memory") 1 1)
            (global $initialized (mut i32) (i32.const 0))
            (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 1024)
            (func (export "isoplane_handle") (param i32 i32) (result i64)
                global.get $initialized i32.const 42 i32.ne if unreachable end
                i32.const 8 i32.const 7 i32.store i64.const 0)
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64) {wake} i64.const 0)
            {initialize})"#
    ))
    .expect("the debug fixture must assemble");
    let engine = Arc::new(
        WasmSandbox::new(crate::wasm_sandbox::SandboxProfile {
            max_instances: 2,
            max_memory_bytes: 65536,
            guard_size_bytes: 65536,
            ..Default::default()
        })
        .expect("the fixture engine must start"),
    );
    let template = engine
        .load_template(&wasm)
        .expect("the debug fixture must compile");
    DebugProgram::fixture(engine, Revision::new("debug", "v1"), template)
}

fn instance(initialize: &str) -> Box<dyn StoreBackend + Send> {
    let activator = activator(Some(initialize)).expect("the raw fixture must load");
    activate(activator)
}

fn activate(activator: DebugProgram) -> Box<dyn StoreBackend + Send> {
    activator
        .activate(Box::new(Quiet))
        .expect("the raw fixture must activate")
}

fn record() -> GuestDispatch {
    GuestDispatch {
        dispatch_id: DispatchId::from_number(1),
        kind: DispatchKind::Http(HttpRequest {
            method: "GET".into(),
            url: "http://debug.test/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        }),
        cancel_future: isoplane_contracts::identity::OperationId::NONE,
        occupancy_budget_ms: DEBUG_BUDGET_MS,
        pending_futures_limit: 64,
        now_ms: 1,
    }
}

#[test]
fn raw_initialization_runs_before_the_first_dispatch() {
    let mut instance = instance("i32.const 42 global.set $initialized");
    let result = instance.dispatch(&record(), RemainingBudget::default());
    assert_eq!(
        result.completion,
        Completion::Done,
        "the dispatch must observe raw initialization"
    );
    assert_eq!(
        &instance.memory()[8..12],
        &7i32.to_le_bytes(),
        "the initialized dispatch must run"
    );
}

#[test]
fn initialization_failure_prevents_dispatch_execution() {
    let mut instance = instance("unreachable");
    let result = instance.dispatch(&record(), RemainingBudget::default());
    assert_eq!(
        result.completion,
        Completion::Trapped,
        "initialization failure must end the dispatch"
    );
    assert!(
        result.trap.is_some(),
        "initialization failure must remain observable"
    );
}

#[test]
fn asynchronous_initialization_runs_the_saved_dispatch_after_its_final_wake() {
    let mut instance = activate(
        activator_with_wake(
            Some("i64.const 1 return"),
            "global.get $initialized i32.const 1 i32.add global.set $initialized
                 global.get $initialized i32.const 2 i32.lt_u if i64.const 1 return end
                 i32.const 42 global.set $initialized",
        )
        .expect("the asynchronous initialization fixture must load"),
    );
    assert_eq!(
        instance
            .dispatch(&record(), RemainingBudget::default())
            .completion,
        Completion::Parked,
        "asynchronous initialization must park the original dispatch"
    );
    assert_eq!(
        instance
            .wake(
                DispatchId::from_number(1),
                1,
                &ResultRecord::Ok(Vec::new()),
                RemainingBudget::default()
            )
            .completion,
        Completion::Parked,
        "an intermediate initialization wake must keep the dispatch pending"
    );
    assert_eq!(
        &instance.memory()[8..12],
        &0i32.to_le_bytes(),
        "the dispatch cannot run before initialization finishes"
    );
    assert_eq!(
        instance
            .wake(
                DispatchId::from_number(1),
                2,
                &ResultRecord::Ok(Vec::new()),
                RemainingBudget::default()
            )
            .completion,
        Completion::Done,
        "the final initialization wake must run the original dispatch"
    );
    assert_eq!(
        &instance.memory()[8..12],
        &7i32.to_le_bytes(),
        "completion must include the queued handler, not just initialization"
    );
}

#[test]
fn a_failed_initialization_wake_never_runs_the_saved_dispatch() {
    let mut instance = activate(
        activator_with_wake(Some("i64.const 1 return"), "unreachable")
            .expect("the failing asynchronous initialization fixture must load"),
    );
    assert_eq!(
        instance
            .dispatch(&record(), RemainingBudget::default())
            .completion,
        Completion::Parked,
        "the fixture must reach its asynchronous initialization boundary"
    );
    assert_eq!(
        instance
            .wake(
                DispatchId::from_number(1),
                1,
                &ResultRecord::Ok(Vec::new()),
                RemainingBudget::default()
            )
            .completion,
        Completion::Trapped,
        "a failed initialization wake must end the dispatch"
    );
    assert_eq!(
        &instance.memory()[8..12],
        &0i32.to_le_bytes(),
        "failed initialization must not invoke the queued handler"
    );
}

#[test]
fn debugger_instances_refuse_capture_and_a_second_dispatch() {
    let mut instance = instance("i32.const 42 global.set $initialized");
    let result = instance.dispatch(&record(), RemainingBudget::default());
    assert_eq!(
        result.completion,
        Completion::Done,
        "the first dispatch must finish"
    );
    assert!(
        !instance.is_capture_eligible(),
        "debugger state cannot become a checkpoint"
    );
    assert!(
        instance.capture_mutable_state().is_err(),
        "direct capture must also refuse debugger state"
    );
    assert_eq!(
        instance
            .dispatch(&record(), RemainingBudget::default())
            .completion,
        Completion::Trapped,
        "a debugger instance cannot be reused for another dispatch"
    );
}

#[test]
fn debugger_instances_refuse_restoration_and_maintenance_execution() {
    let mut instance = instance("i32.const 42 global.set $initialized");
    assert!(
        instance
            .restore_mutable_state(&CapturedState::default())
            .is_err(),
        "debugger transport state cannot be restored from another session"
    );
    assert_eq!(
        instance.gc_hint(255).completion,
        Completion::Trapped,
        "debugger maintenance callbacks must be refused explicitly"
    );
}

#[test]
fn raw_debug_loading_requires_an_initialization_export() {
    assert!(
        matches!(activator(None), Err(DebugFault::MissingInitialize)),
        "a prepared artifact cannot stand in for raw debug initialization"
    );
}
