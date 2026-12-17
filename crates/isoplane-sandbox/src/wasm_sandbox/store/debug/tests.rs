use super::*;
use crate::wasm_sandbox::api::DEBUG_BUDGET_MS;
use isoplane_contracts::guest::invocation::{DispatchKind, HttpRequest};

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
        .activate(Box::new(Readiness::default()))
        .expect("the raw fixture must activate")
}

fn record() -> DispatchRecord {
    DispatchRecord {
        dispatch_id: 1,
        kind: DispatchKind::Http(HttpRequest {
            method: "GET".into(),
            url: "http://debug.test/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        }),
        cancel_future: 0,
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
                1,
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
                1,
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
                1,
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

#[test]
fn debug_bindings_preserve_the_application_memory_ceiling() {
    let bindings = DebugBindings(
        Box::new(Readiness::default()),
        Arc::new(AtomicBool::new(false)),
    );
    assert_eq!(
        bindings.memory_limit_bytes(),
        Some(isoplane_contracts::config::Limits::default().instance_memory_max),
        "debugging must retain the application's memory limit"
    );
}

#[derive(Default)]
struct Readiness {
    calls: usize,
    malformed: bool,
}
impl PlatformServices for Readiness {
    fn memory_limit_bytes(&self) -> Option<u64> {
        Some(isoplane_contracts::config::Limits::default().instance_memory_max)
    }

    fn begin_slice(&mut self) {}
    fn end_slice(&mut self) {}
    fn native_io(&mut self, request: Request) -> Result<Response, Error> {
        assert!(
            matches!(request, Request::Ready(_)),
            "debug waiting must use existing readiness capabilities"
        );
        self.calls += 1;
        if self.malformed {
            return Ok(Response::Handle(
                isoplane_contracts::guest::native_io::ResourceHandle(1),
            ));
        }
        Ok(Response::Ready(self.calls > 1))
    }
    fn call_future(&mut self, _: GuestImport<'_>) -> u64 {
        panic!("unexpected future")
    }
    fn call_sync(&mut self, _: GuestImport<'_>) -> i64 {
        panic!("unexpected sync")
    }
    fn slice_clock_ms(&self) -> u64 {
        0
    }
}

#[test]
fn local_poll_waits_until_the_host_reports_readiness() {
    let mut bindings = DebugBindings(
        Box::new(Readiness {
            calls: 0,
            malformed: false,
        }),
        Arc::new(AtomicBool::new(false)),
    );
    let result = bindings.native_io(Request::Poll(vec![
        isoplane_contracts::guest::native_io::ResourceHandle(1),
    ]));
    assert!(
        matches!(result, Ok(Response::ReadyIndexes(indexes)) if indexes == vec![0]),
        "local waiting must return the index of a host-ready resource"
    );
}

#[test]
fn stopping_a_debug_session_ends_its_readiness_wait() {
    let mut bindings = DebugBindings(
        Box::new(Readiness {
            calls: 0,
            malformed: false,
        }),
        Arc::new(AtomicBool::new(true)),
    );
    let result = bindings.native_io(Request::Poll(vec![
        isoplane_contracts::guest::native_io::ResourceHandle(1),
    ]));
    assert!(
        matches!(
            result,
            Err(Error::Unsupported("local debugger session stopped"))
        ),
        "a stopped debugger must release its native readiness wait"
    );
}

#[test]
fn an_empty_debug_poll_refuses_instead_of_waiting_forever() {
    let mut bindings = DebugBindings(
        Box::new(Readiness {
            calls: 0,
            malformed: false,
        }),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(
        matches!(
            bindings.native_io(Request::Poll(vec![])),
            Err(Error::Unsupported(_))
        ),
        "a local debugger needs at least one wake source"
    );
}

#[test]
fn malformed_host_readiness_is_refused_instead_of_treated_as_ready() {
    let mut bindings = DebugBindings(
        Box::new(Readiness {
            calls: 0,
            malformed: true,
        }),
        Arc::new(AtomicBool::new(false)),
    );
    assert!(
        matches!(
            bindings.native_io(Request::Poll(vec![
                isoplane_contracts::guest::native_io::ResourceHandle(1)
            ])),
            Err(Error::Unsupported(_))
        ),
        "a malformed readiness reply must fail the local debugger wait"
    );
}
