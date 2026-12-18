use isoplane_harness::execution;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use isoplane_contracts::config::LifecycleTier;
use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_execution::execution_engine::{
    testing::{InvocationReply, RequestRoute},
    ExecutionConfig, ExecutionEngine,
};
use isoplane_harness::fakes::{FakeActivator, FakeBehaviour, Step};
use isoplane_test_support::wait_for;
use {
    isoplane_contracts::identity::{InstanceId, Revision},
    isoplane_sandbox::wasm_sandbox::testing::InstanceSource,
};

const GRACE_MS: u64 = 200;

/// Long enough that a dispatch waiting on it is still waiting when the test
/// looks.
const WAIT_MS: u64 = 60_000;

fn rig(program: Vec<Step>) -> (Arc<ExecutionEngine>, Revision) {
    rig_with_grace(program, GRACE_MS)
}

fn rig_with_grace(program: Vec<Step>, grace_ms: u64) -> (Arc<ExecutionEngine>, Revision) {
    let (executor, _) = execution::start_resolving(
        ExecutionConfig {
            cancellation_grace_ms: grace_ms,
            ..isoplane_harness::fakes::execution_config("cancellation-grace")
        },
        "93.184.216.34:80",
    );
    let activator = Arc::new(FakeActivator::new(FakeBehaviour::program(program)));
    let module = activator.module().clone();
    executor
        .register_module("acme", activator, execution::manifest(&module.app))
        .expect("register the scripted guest");
    (executor, module)
}

fn submit(executor: &ExecutionEngine, module: &Revision) -> Receiver<InvocationReply> {
    let record = executor.http_record(
        module,
        HttpRequest {
            method: "GET".into(),
            url: "http://app.example/".into(),
            path: "/".into(),
            query: vec![],
            headers: vec![],
        },
    );
    executor
        .submit(module, RequestRoute::Handler { route: "/".into() }, record)
        .expect("the executor must admit the dispatch")
}

fn result(dispatch: &Receiver<InvocationReply>) -> InvocationReply {
    dispatch
        .recv_timeout(Duration::from_secs(30))
        .expect("the dispatch must be answered")
}

/// Waits, within a deadline that fails a hung test, until the executor's only
/// instance has run a slice and parked, and returns it.
fn parked(executor: &ExecutionEngine) -> InstanceId {
    let mut parked = None;
    assert!(
        wait_for(
            || {
                if let [id] = executor.resident_ids()[..] {
                    if executor.slot(id).is_some_and(|slot| {
                        slot.parks() > 0 && slot.state() == LifecycleTier::Parked
                    }) {
                        parked = Some(id);
                    }
                }
                parked.is_some()
            },
            Duration::from_secs(30)
        ),
        "the instance never parked"
    );
    parked.expect("the wait ended with the parked instance")
}

#[test]
fn a_dispatch_still_waiting_when_its_grace_runs_out_is_killed_with_its_instance() {
    let (executor, module) = rig(vec![
        // The first dispatch waits on a timer.
        Step::Park {
            imports: vec![("clock_deadline_in", WAIT_MS)],
        },
        // The second runs out of budget, then ignores the cancellation and
        // waits on nothing at all.
        Step::EnterGrace,
        Step::Park { imports: vec![] },
    ]);
    let waiting = submit(&executor, &module);
    let instance = parked(&executor);
    let ignoring = submit(&executor, &module);

    let killed = result(&ignoring);
    assert_eq!(
        (killed.status, killed.trap.as_deref()),
        (503, Some("cancellation_grace_expired")),
        "the dispatch that outlived its grace must fail for it"
    );
    let discarded = result(&waiting);
    assert_eq!(
        (discarded.status, discarded.trap.as_deref()),
        (503, Some("instance_discarded")),
        "the other dispatch on the instance must fail with it"
    );
    assert_eq!(
        killed.instance, instance,
        "both dispatches ran on one instance"
    );
    assert!(
        wait_for(
            || executor.slot(instance).is_none(),
            Duration::from_secs(30)
        ),
        "the killed dispatch's instance must be evicted"
    );
    assert_eq!(executor.metrics().cancellation_grace_kills, 1);
    executor.shutdown_blocking();
}

#[test]
fn a_dispatch_that_finishes_inside_its_grace_keeps_its_instance() {
    let (executor, module) = rig(vec![
        Step::EnterGrace,
        Step::Done {
            status: 200,
            body: b"stopped".to_vec(),
        },
    ]);
    let first = result(&submit(&executor, &module));
    assert_eq!(
        first.status, 200,
        "the dispatch finished after cancellation"
    );

    assert!(
        wait_for(
            || executor.idle_instances(&module) == Some(1),
            Duration::from_secs(30)
        ),
        "the instance must return to its pool once its dispatch has finished"
    );
    let next = result(&submit(&executor, &module));
    assert_eq!(
        (next.status, next.instance, next.acquired),
        (200, first.instance, "warm"),
        "a dispatch that finished inside its grace must leave its instance to the next"
    );
    assert_eq!(executor.metrics().cancellation_grace_kills, 0);
    let metrics = executor.metrics();
    assert_eq!(
        (metrics.instance_holds, metrics.activations_for_holds),
        (1, 0),
        "the grace held the instance until its dispatch finished"
    );
    executor.shutdown_blocking();
}

#[test]
fn a_dispatch_goes_to_another_instance_while_one_in_its_grace_holds_the_first() {
    // Long enough that nothing is killed while the test looks.
    let (executor, module) = rig_with_grace(
        vec![Step::EnterGrace, Step::Park { imports: vec![] }],
        WAIT_MS,
    );
    let _ignoring = submit(&executor, &module);
    assert!(
        wait_for(
            || executor.metrics().instance_holds > 0,
            Duration::from_secs(30)
        ),
        "the dispatch never entered its grace"
    );
    let held = executor.resident_ids()[0];
    let _next = submit(&executor, &module);
    // The next dispatch enters a grace of its own on the instance it gets,
    // so the executor is at rest once both holds exist.
    assert!(
        wait_for(
            || executor.metrics().instance_holds == 2,
            Duration::from_secs(30)
        ),
        "the next dispatch never got an instance"
    );
    let metrics = executor.metrics();
    assert_eq!(
        (
            metrics.served_activated,
            metrics.served_shared,
            metrics.activations_for_holds
        ),
        (2, 0, 1),
        "the next dispatch must not join the held instance"
    );
    assert_eq!(
        executor
            .resident_ids()
            .into_iter()
            .filter(|id| *id != held)
            .count(),
        1,
        "the next dispatch runs on a second instance"
    );
    let meters = executor.meters(&module).expect("module meters");
    assert_eq!(
        (meters.instance_holds(), meters.activations_for_holds()),
        (2, 1)
    );
    executor.shutdown_blocking();
}
