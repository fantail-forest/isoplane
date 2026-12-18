use isoplane_harness::logging::GuestLogs;
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::config::{AppManifest, Bindings};
use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_sandbox::wasm_sandbox::{Completion, SandboxProfile, WasmSandbox};

use isoplane_harness::fakes::*;
use isoplane_sandbox::wasm_sandbox::testing::ActivationImage;
use isoplane_sandbox::wasm_sandbox::ConnectionSettings;
use isoplane_test_support::wait_for;
use {isoplane_contracts::identity::Revision, isoplane_sandbox::wasm_sandbox::Resolver};
use {
    isoplane_execution::execution_engine::{
        testing::{InvocationReply, RequestRoute},
        ExecutionEngine,
    },
    isoplane_sandbox::wasm_sandbox::OperationServices,
};

/// Large enough that the grace window takes its 10% branch rather than the
/// floor: B = 40 ms, G = 4 ms.
const B_MS: u32 = 40;

struct NoDns;
#[async_trait::async_trait]
impl Resolver for NoDns {
    async fn resolve(
        &self,
        _h: &str,
        _p: u16,
    ) -> Result<Vec<std::net::SocketAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
        Ok(vec![])
    }
}

fn misbehaver_wasm() -> Vec<u8> {
    isoplane_fixtures::rust("misbehaver")
}

fn services() -> Arc<OperationServices> {
    Arc::new(
        OperationServices::new(ConnectionSettings::new(
            Box::new(NoDns),
            isoplane_harness::uniform_connection_limits(1024),
        ))
        .with_http(Arc::new(FakeFetcher::default())),
    )
}

fn manifest(name: &str) -> AppManifest {
    AppManifest {
        guest_memory_bytes: None,
        resource_limits: Default::default(),
        validation_limits: Default::default(),
        name: name.into(),
        bindings: Bindings::default(),
    }
}

fn rig() -> (Arc<ExecutionEngine>, Revision) {
    let engine = Arc::new(
        WasmSandbox::new(SandboxProfile {
            max_instances: 64,
            max_memory_bytes: 32 << 20,
            guard_size_bytes: 64 << 20,
            ..SandboxProfile::default()
        })
        .expect("engine"),
    );
    let module = Revision::new("misbehaver", "v1");
    let act = engine
        .load_template(&misbehaver_wasm())
        .map(|template| ActivationImage::new(engine, template, module.clone()))
        .expect("misbehaver.wasm must compile: it is the subject of these tests");
    executor_with(Arc::new(act))
}

fn executor_with(
    act: Arc<dyn isoplane_sandbox::wasm_sandbox::testing::InstanceSource>,
) -> (Arc<ExecutionEngine>, Revision) {
    isoplane_harness::logging::LogCapture::global();
    let module = act.module().clone();
    let executor = ExecutionEngine::new(
        isoplane_harness::fakes::execution_config("isoplane-kill"),
        services(),
    )
    .expect("an executor starts");
    executor
        .register_module("acme", act, manifest("misbehaver"))
        .expect("register");
    (executor, module)
}

/// Whether `instance` has left the executor. The response precedes its release,
/// so this waits for it, within a deadline.
fn evicted(executor: &ExecutionEngine, instance: isoplane_contracts::identity::InstanceId) -> bool {
    wait_for(
        || executor.slot(instance).is_none(),
        Duration::from_secs(10),
    )
}

fn get(executor: &ExecutionEngine, module: &Revision, path: &str) -> InvocationReply {
    let mut rec = executor.http_record(
        module,
        HttpRequest {
            method: "GET".into(),
            url: format!("http://app.example{path}"),
            path: path.into(),
            query: vec![],
            headers: vec![],
        },
    );
    rec.occupancy_budget_ms = B_MS;
    executor
        .dispatch_blocking(
            module,
            RequestRoute::Handler { route: path.into() },
            rec,
            Duration::from_secs(30),
        )
        .expect("dispatch")
}

/// wasmtime does not poison a store after a budget trap, so the executor has to
/// make sure nothing calls into it again: it evicts the instance.
#[test]
fn conformance_1_a_killed_instance_is_evicted_and_never_called_again() {
    let (executor, module) = rig();

    let killed = get(&executor, &module, "/spin");
    assert_eq!(
        killed.completion,
        Completion::BudgetKill,
        "trap: {:?}",
        killed.trap
    );
    assert_eq!(killed.status, 503, "a kill is a 503");

    assert!(
        evicted(&executor, killed.instance),
        "a killed instance must be evicted"
    );

    let m = executor.metrics();
    assert_eq!(m.budget_kills, 1, "one kill");
    assert_eq!(m.budget_exits, 0, "no exit");

    let ok = get(&executor, &module, "/ok");
    assert_eq!(
        ok.status, 200,
        "a killed instance must not take the module down: {:?}",
        ok.trap
    );
    assert_ne!(
        ok.instance, killed.instance,
        "the killed instance must never be reused"
    );

    executor.shutdown_blocking();
}

#[test]
fn a_budget_exit_is_measured_and_its_instance_serves_the_next_dispatch_warm() {
    let (executor, module) = executor_with(Arc::new(FakeActivator::named(
        Revision::new("misbehaver", "v1"),
        FakeBehaviour::program([Step::BudgetExit { overage_ns: 123 }]),
    )));
    let out = get(&executor, &module, "/cooperative");
    assert_eq!(out.completion, Completion::BudgetExit);
    assert_eq!(out.status, 503);
    assert_eq!(out.occupancy_ns, u64::from(B_MS) * 1_000_000 + 123);
    assert!(
        executor.slot(out.instance).is_some(),
        "a budget exit keeps its instance"
    );
    let metrics = executor.metrics();
    assert_eq!(metrics.budget_exits, 1);
    assert_eq!(metrics.budget_kills, 0);
    assert_eq!(metrics.overage_ns, 123);
    let meters = executor.meters(&module).expect("tenant meters");
    assert_eq!(meters.occupancy_ns(), out.occupancy_ns);
    assert_eq!(meters.budget_exits(), 1);
    assert_eq!(meters.budget_kills(), 0);
    assert_eq!(meters.overage_ns(), 123);
    assert!(
        wait_for(
            || executor.idle_instances(&module) == Some(1),
            Duration::from_secs(30)
        ),
        "the exited instance must return to the pool"
    );
    let next = get(&executor, &module, "/ok");
    assert_eq!(
        (next.status, next.instance, next.acquired),
        (200, out.instance, "warm"),
        "the next dispatch must run on the exited instance as it was left"
    );
    executor.shutdown_blocking();
}

#[test]
fn a_guest_that_awaits_between_chunks_unwinds_on_its_cancellation_and_exits() {
    let (executor, module) = rig();
    let out = get(&executor, &module, "/cooperative");
    assert_eq!(
        (out.completion, out.status),
        (Completion::BudgetExit, 503),
        "trap: {:?}",
        out.trap
    );
    let finally_ran = executor
        .slot(out.instance)
        .expect("a budget exit keeps its instance")
        .test_context()
        .logs()
        .iter()
        .any(|log| log.fields.contains("finally ran"));
    assert!(finally_ran, "the guest's Drop must run before it exits");
    let metrics = executor.metrics();
    assert_eq!((metrics.budget_exits, metrics.budget_kills), (1, 0));
    executor.shutdown_blocking();
}

/// If `/spin` ever exited, the grace window would be a budget extension for
/// everybody.
#[test]
fn negative_control_an_uncooperative_guest_cannot_exit() {
    let (executor, module) = rig();

    for route in ["/spin", "/gc_pin"] {
        let out = get(&executor, &module, route);
        assert_eq!(
            out.completion,
            Completion::BudgetKill,
            "{route} was let exit; trap: {:?}",
            out.trap
        );
        assert_ne!(out.completion, Completion::BudgetExit, "{route} exited");
        assert!(evicted(&executor, out.instance), "{route} must be evicted");
    }

    let m = executor.metrics();
    assert_eq!(m.budget_kills, 2, "both routes were killed");
    assert_eq!(m.budget_exits, 0, "no exit");

    executor.shutdown_blocking();
}

#[test]
fn the_hang_breaker_counts_only_budget_kills() {
    for (step, exits, kills, rejected) in [
        (Step::BudgetExit { overage_ns: 123 }, 6, 0, 0),
        (Step::HardKill, 0, 3, 3),
    ] {
        let (executor, module) = executor_with(Arc::new(FakeActivator::named(
            Revision::new("misbehaver", "v1"),
            FakeBehaviour::program(vec![step; 6]),
        )));
        let completions: Vec<_> = (0..6)
            .map(|_| get(&executor, &module, "/budget").completion)
            .collect();
        let count = |completion| completions.iter().filter(|c| **c == completion).count();
        assert_eq!(count(Completion::BudgetExit), exits);
        assert_eq!(count(Completion::BudgetKill), kills);
        assert_eq!(executor.metrics().breaker_rejections, rejected);
        executor.shutdown_blocking();
    }
}
