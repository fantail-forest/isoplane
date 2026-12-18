use isoplane_harness::execution;
use std::sync::Arc;
use std::time::Duration;

use isoplane_test_support::wait_for;

use isoplane_contracts::guest::status::TrapCode;
use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::{
    testing::RequestRoute, ExecutionConfig, ExecutionEngine,
};
use isoplane_harness::fakes::*;
use isoplane_sandbox::wasm_sandbox::testing::InstanceSource;

use isoplane_harness::execution::{http, manifest};

const T: Duration = Duration::from_secs(10);
/// A host timer that never fires during a test.
const PARK_MS: u64 = 600_000;

fn app(executor: &Arc<ExecutionEngine>, name: &str, behaviour: FakeBehaviour) -> Revision {
    let act = Arc::new(FakeActivator::named(Revision::new(name, "v1"), behaviour));
    let module = act.module().clone();
    executor
        .register_module("acme", act, manifest(name))
        .unwrap();
    module
}

#[test]
fn a_hard_kill_is_not_counted_as_a_trap() {
    let executor = execution::start(ExecutionConfig {
        exec_threads: 4,
        ..isoplane_harness::fakes::execution_config("traps")
    });
    let trapper = app(
        &executor,
        "trapper",
        FakeBehaviour::program([Step::Trap(TrapCode::Panic)]),
    );
    let spinner = app(
        &executor,
        "spinner",
        FakeBehaviour::program([Step::HardKill]),
    );

    let mut rec = http(&executor, &trapper, "/trap");
    rec.occupancy_budget_ms = 50;
    let out = executor
        .dispatch_blocking(
            &trapper,
            RequestRoute::Handler {
                route: "/trap".into(),
            },
            rec,
            T,
        )
        .unwrap();
    assert_eq!(out.status, 500, "a trap is a 500");

    let mut rec = http(&executor, &spinner, "/spin");
    rec.occupancy_budget_ms = 50;
    let out = executor
        .dispatch_blocking(
            &spinner,
            RequestRoute::Handler {
                route: "/spin".into(),
            },
            rec,
            T,
        )
        .unwrap();
    assert_eq!(
        (out.completion, out.status),
        (isoplane_sandbox::wasm_sandbox::Completion::BudgetKill, 503),
        "the spin was killed at its budget, which is a 503"
    );

    assert_eq!(
        executor.metrics().traps,
        1,
        "the budget kill was counted as a trap as well as a kill"
    );
    executor.shutdown_blocking();
}

#[test]
fn a_trapped_instance_is_evicted() {
    let executor = execution::start(isoplane_harness::fakes::execution_config("trap-eviction"));
    let module = app(
        &executor,
        "trapper",
        FakeBehaviour::program([Step::Trap(TrapCode::Panic)]),
    );

    let rec = http(&executor, &module, "/trap");
    let out = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler {
                route: "/trap".into(),
            },
            rec,
            T,
        )
        .unwrap();
    assert_eq!(out.status, 500, "a trap is a 500");
    // The response precedes the instance's release.
    assert!(
        wait_for(
            || executor.slot(out.instance).is_none(),
            Duration::from_secs(10)
        ),
        "a trapped instance is no longer in the executor"
    );
    assert_eq!(
        executor.idle_instances(&module),
        Some(0),
        "and nothing of it is kept for reuse"
    );
    executor.shutdown_blocking();
}

/// A lost owner still counts a dropped wake and releases its payload.
#[test]
fn an_unreachable_completion_is_counted_and_released() {
    let executor = execution::start(isoplane_harness::fakes::execution_config("wake-dropped"));
    // Never resident, so the wake router cannot reach it.
    let ghost = isoplane_contracts::identity::InstanceId::issue().unwrap();
    let fid = executor
        .futures()
        .alloc(ghost, 1, "clock_deadline_in", 8)
        .expect("the per-dispatch cap cannot refuse the first future");

    assert_eq!(
        executor.metrics().wakes_dropped,
        0,
        "nothing has been dropped yet"
    );
    executor.complete_future(
        fid,
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
    );

    let m = executor.metrics();
    assert_eq!(
        m.wakes_dropped, 1,
        "a completion arrived for an unreachable instance and nothing counted it"
    );
    assert_eq!(m.wakes, 0, "no wake was enqueued, so none may be counted");
    assert!(
        !executor.futures().has_ready(ghost),
        "a failed notification must release the payload"
    );
    assert_eq!(executor.futures().live_futures(), 0);
    executor.shutdown_blocking();
}

/// The control: a deliverable completion moves `wakes` and not the drop
/// count.
#[test]
fn a_deliverable_completion_moves_wakes_and_not_the_drop_count() {
    let executor = execution::start(isoplane_harness::fakes::execution_config("wake-delivered"));
    let module = app(
        &executor,
        "parker",
        FakeBehaviour::program([Step::Park {
            imports: vec![("clock_deadline_in", PARK_MS)],
        }]),
    );
    let rx = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/x".into() },
            http(&executor, &module, "/x"),
        )
        .unwrap();
    assert!(
        wait_for(
            || executor.futures().live_futures() > 0,
            Duration::from_secs(5)
        ),
        "the guest never parked, so there was no completion to deliver"
    );
    let fid = executor
        .futures()
        .live_future_ids()
        .into_iter()
        .next()
        .expect("one pending future");
    executor.complete_future(
        fid,
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
    );
    let out = rx
        .recv_timeout(T)
        .expect("the woken dispatch never answered");
    assert_eq!(out.status, 200, "the dispatch was served");

    let m = executor.metrics();
    assert_eq!(m.wakes, 1, "the wake was enqueued and must be counted");
    assert_eq!(
        m.wakes_dropped, 0,
        "a live instance's completion was counted as undeliverable"
    );
    executor.shutdown_blocking();
}
