use isoplane_contracts::identity::DispatchId;
use isoplane_harness::execution;
use std::sync::Arc;
use std::time::Duration;

use isoplane_test_support::wait_for;

use isoplane_contracts::guest::result::ResultRecord;
use isoplane_sandbox::wasm_sandbox::Completion;

use isoplane_execution::execution_engine::{
    testing::RequestRoute, ExecutionConfig, ExecutionEngine,
};
use isoplane_harness::fakes::*;
use {
    isoplane_contracts::identity::Revision, isoplane_sandbox::wasm_sandbox::testing::InstanceSource,
};

use isoplane_harness::execution::{http, manifest};

const T: Duration = Duration::from_secs(10);

/// A host timer that will not fire during any test; parking on it holds an
/// instance Parked for as long as a test needs to look at it.
const PARK_MS: u64 = 600_000;

#[test]
fn a_budget_killed_spinner_does_not_block_another_tenants_wake() {
    let executor = execution::start(ExecutionConfig {
        exec_threads: 1,
        ..isoplane_harness::fakes::execution_config("c7")
    });

    let spinner = Arc::new(FakeActivator::named(
        Revision::new("spinner", "v1"),
        FakeBehaviour::program([Step::HardKill]),
    ));
    let spin_mod = spinner.module().clone();
    executor
        .register_module("noisy", spinner, manifest("spinner"))
        .unwrap();

    // One park-then-wake round trip per `wake_once`; the second continues the
    // program on the instance the first left warm.
    let round_trip = [
        Step::Park {
            imports: vec![("clock_deadline_in", PARK_MS)],
        },
        Step::Done {
            status: 200,
            body: b"woken".to_vec(),
        },
    ];
    let victim = Arc::new(FakeActivator::named(
        Revision::new("victim", "v1"),
        FakeBehaviour::program(round_trip.iter().cloned().chain(round_trip.iter().cloned())),
    ));
    let victim_mod = victim.module().clone();
    executor
        .register_module("quiet", victim, manifest("victim"))
        .unwrap();

    wake_once(&executor, &victim_mod);

    let mut spins = Vec::new();
    for i in 0..2 {
        let mut rec = http(&executor, &spin_mod, "/spin");
        rec.dispatch_id = DispatchId::from_number(1000 + i);
        rec.occupancy_budget_ms = 50;
        spins.push(
            executor
                .submit(
                    &spin_mod,
                    RequestRoute::Handler {
                        route: "/spin".into(),
                    },
                    rec,
                )
                .unwrap(),
        );
    }
    for s in spins {
        let out = s.recv_timeout(T).expect("spinner never finished");
        assert_eq!(
            out.completion,
            Completion::BudgetKill,
            "the spinner was not killed at its budget"
        );
        assert_eq!(out.status, 503, "a kill is a 503");
        let trap = out.trap.expect("a kill names its trap");
        assert!(trap.starts_with("budget_exceeded"), "wrong trap: {trap}");
        assert!(
            trap.contains("without unwinding"),
            "kill was not abrupt: {trap}"
        );
    }

    wake_once(&executor, &victim_mod);

    let m = executor.metrics();
    assert_eq!(
        m.traps, 0,
        "budget kills are not guest traps, and the victim never trapped"
    );
    assert_eq!(m.budget_kills, 2, "both spinners were killed at budget");
    executor.shutdown_blocking();
}

/// One park-then-wake round trip for the victim tenant.
fn wake_once(executor: &ExecutionEngine, module: &Revision) {
    let before: std::collections::HashSet<u64> =
        executor.futures().live_future_ids().into_iter().collect();
    let rec = http(executor, module, "/wake");
    let rx = executor
        .submit(
            module,
            RequestRoute::Handler {
                route: "/wake".into(),
            },
            rec,
        )
        .unwrap();

    // Wait for it to park with a future outstanding. Parking is a *return*
    // (invariant 3), so from here the victim holds no thread at all.
    let id = {
        let mut found = None;
        assert!(
            wait_for(
                || {
                    found = executor
                        .futures()
                        .live_future_ids()
                        .into_iter()
                        .find(|i| !before.contains(i));
                    found.is_some()
                },
                Duration::from_secs(5)
            ),
            "the victim never registered a future"
        );
        found.unwrap()
    };

    executor.complete_future(id, ResultRecord::Ok(b"v".to_vec()));
    let out = rx.recv_timeout(T).expect("the victim never woke");
    assert_eq!(out.status, 200, "victim failed: {:?}", out.trap);
    assert_eq!(out.slices, 2, "expected dispatch + one wake");
}

#[test]
fn the_breaker_fails_a_repeat_offender_fast_without_entering_the_guest() {
    let executor = execution::start(ExecutionConfig {
        exec_threads: 2,
        ..isoplane_harness::fakes::execution_config("breaker")
    });
    let act = Arc::new(FakeActivator::named(
        Revision::new("hangs", "v1"),
        FakeBehaviour::program([Step::HardKill]),
    ));
    let module = act.module().clone();
    executor
        .register_module("acme", act.clone(), manifest("hangs"))
        .unwrap();

    let mut killed_occupancy = Vec::new();
    for _ in 0..3 {
        let mut rec = http(&executor, &module, "/hang");
        rec.occupancy_budget_ms = 10;
        let out = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler {
                    route: "/hang".into(),
                },
                rec,
                T,
            )
            .unwrap();
        assert_eq!(
            out.completion,
            Completion::BudgetKill,
            "the spinner was killed"
        );
        killed_occupancy.push(out.occupancy_ns);
    }
    assert!(
        killed_occupancy.iter().all(|c| *c > 5_000_000),
        "every kill cost real occupancy: {killed_occupancy:?}"
    );
    let activations_before = act.activation_count();

    let mut rec = http(&executor, &module, "/hang");
    rec.dispatch_id = DispatchId::from_number(99);
    rec.occupancy_budget_ms = 10;
    let out = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler {
                route: "/hang".into(),
            },
            rec,
            T,
        )
        .unwrap();
    assert_eq!(out.status, 503, "the breaker answers 503");
    assert_eq!(out.trap.as_deref(), Some("breaker_open"));
    assert_eq!(
        out.occupancy_ns, 0,
        "the breaker burned occupancy to say no"
    );
    assert_eq!(
        act.activation_count(),
        activations_before,
        "the breaker activated an instance to reject the dispatch"
    );
    assert_eq!(
        executor.metrics().breaker_rejections,
        1,
        "the rejection is counted"
    );
    executor.shutdown_blocking();
}

#[test]
fn many_dispatches_share_one_channel_and_stay_matchable() {
    let executor = execution::start(ExecutionConfig {
        exec_threads: 4,
        queue_depth_per_worker: 64,
        ..isoplane_harness::fakes::execution_config("share")
    });

    let slow = Arc::new(FakeActivator::named(
        Revision::new("slow", "v1"),
        FakeBehaviour::program([
            Step::Park {
                imports: vec![("clock_deadline_in", 250)],
            },
            Step::Done {
                status: 200,
                body: b"slow".to_vec(),
            },
        ]),
    ));
    let slow_mod = slow.module().clone();
    executor
        .register_module("acme", slow, manifest("slow"))
        .unwrap();

    let fast = Arc::new(FakeActivator::named(
        Revision::new("fast", "v1"),
        FakeBehaviour::program([Step::Done {
            status: 200,
            body: b"fast".to_vec(),
        }]),
    ));
    let fast_mod = fast.module().clone();
    executor
        .register_module("acme", fast, manifest("fast"))
        .unwrap();

    const SLOW_ID: u64 = 9_000;
    const FAST: u64 = 50;
    let (tx, rx) = std::sync::mpsc::sync_channel::<
        isoplane_execution::execution_engine::testing::InvocationReply,
    >(1024);

    let mut rec = http(&executor, &slow_mod, "/slow");
    rec.dispatch_id = DispatchId::from_number(SLOW_ID);
    executor
        .submit_with(
            &slow_mod,
            RequestRoute::Handler {
                route: "/slow".into(),
            },
            rec,
            tx.clone(),
        )
        .expect("the slow dispatch is submitted");

    for i in 1..=FAST {
        let mut rec = http(&executor, &fast_mod, "/fast");
        rec.dispatch_id = DispatchId::from_number(i);
        executor
            .submit_with(
                &fast_mod,
                RequestRoute::Handler {
                    route: "/fast".into(),
                },
                rec,
                tx.clone(),
            )
            .expect("a fast dispatch is submitted");
    }
    drop(tx);

    let mut ids = Vec::new();
    for _ in 0..=FAST {
        let res = rx.recv_timeout(Duration::from_secs(10)).expect("result");
        assert_eq!(
            res.status, 200,
            "unexpected status for dispatch {}",
            res.dispatch_id
        );
        ids.push(res.dispatch_id.number());
    }
    assert!(
        rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "extra result on the channel"
    );

    assert_ne!(
        ids[0], SLOW_ID,
        "the slow dispatch was submitted first; if it also answered first, this test is not          exercising out-of-order completion and proves nothing about correlation"
    );
    assert_eq!(
        *ids.last().unwrap(),
        SLOW_ID,
        "the 250 ms park should answer last"
    );

    let unique: std::collections::HashSet<u64> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "a dispatch_id came back twice");
    let mut expected: std::collections::HashSet<u64> = (1..=FAST).collect();
    expected.insert(SLOW_ID);
    assert_eq!(
        unique, expected,
        "the ids that came back are not the ids that went in"
    );

    executor.shutdown_blocking();
}

#[test]
fn a_shed_submission_says_so_rather_than_going_quiet() {
    let executor = execution::start(ExecutionConfig {
        exec_threads: 1,
        queue_depth_per_worker: 1,
        ..isoplane_harness::fakes::execution_config("shed")
    });
    let (entered, observed) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let act = Arc::new(FakeActivator::named(
        Revision::new("spin", "v1"),
        FakeBehaviour::program([Step::Hold {
            entered,
            release: Arc::new(parking_lot::Mutex::new(released)),
        }]),
    ));
    let module = act.module().clone();
    executor
        .register_module("acme", act, manifest("spin"))
        .unwrap();

    let (tx, rx) = std::sync::mpsc::sync_channel::<
        isoplane_execution::execution_engine::testing::InvocationReply,
    >(128);
    let mut rec = http(&executor, &module, "/spin");
    const HELD: u64 = 1;
    rec.dispatch_id = DispatchId::from_number(HELD);
    rec.occupancy_budget_ms = 50;
    executor
        .submit_with(
            &module,
            RequestRoute::Handler {
                route: "/spin".into(),
            },
            rec,
            tx.clone(),
        )
        .expect("the held dispatch is submitted");
    observed
        .recv_timeout(Duration::from_secs(10))
        .expect("worker reached the explicit hold");

    const QUEUED: u64 = HELD + 1;
    for i in QUEUED..=64 {
        let mut rec = http(&executor, &module, "/spin");
        rec.dispatch_id = DispatchId::from_number(i);
        rec.occupancy_budget_ms = 50;
        executor
            .submit_with(
                &module,
                RequestRoute::Handler {
                    route: "/spin".into(),
                },
                rec,
                tx.clone(),
            )
            .expect("the dispatch is submitted");
    }
    drop(tx);
    let shed: Vec<_> = rx.try_iter().collect();
    assert_eq!(
        shed.iter()
            .map(|result| result.dispatch_id.number())
            .collect::<Vec<_>>(),
        (QUEUED + 1..=64).collect::<Vec<_>>(),
        "one Hot and one queued; everything else must be answered at admission"
    );
    for result in &shed {
        assert_eq!(result.status, 503, "dispatch {}", result.dispatch_id);
        assert_eq!(
            result.trap.as_deref(),
            Some("shed"),
            "dispatch {}",
            result.dispatch_id
        );
    }
    assert!(
        executor.metrics().shed >= 62,
        "the executor must count what it shed"
    );

    drop(release);
    let mut accepted: Vec<_> = (HELD..=QUEUED)
        .map(|_| {
            let result = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("accepted work is answered once released");
            (result.dispatch_id.number(), result.status)
        })
        .collect();
    accepted.sort_unstable();
    assert_eq!(
        accepted,
        [(HELD, 200), (QUEUED, 200)],
        "the held and the queued dispatch must each run"
    );
    executor.shutdown_blocking();
}

#[test]
fn async_dispatch_completes_while_the_blocking_pool_is_occupied() {
    let executor = execution::start(isoplane_harness::fakes::execution_config("async-dispatch"));
    let guest = Arc::new(FakeActivator::named(
        Revision::new("async-dispatch", "v1"),
        FakeBehaviour::program([
            Step::Park {
                imports: vec![("clock_deadline_in", 0)],
            },
            Step::Done {
                status: 200,
                body: b"resumed".to_vec(),
            },
        ]),
    ));
    let module = guest.module().clone();
    executor
        .register_module("tenant", guest, manifest("async-dispatch"))
        .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (started, running) = tokio::sync::oneshot::channel();
    let blocker = runtime.spawn_blocking(move || {
        started
            .send(())
            .expect("test must wait for the blocking worker");
        // Dropping the sender also releases this worker if the test fails.
        match wait.recv() {
            Ok(()) | Err(_) => {}
        }
    });
    let result = runtime.block_on(async {
        running.await.expect("blocking worker must start");
        tokio::time::timeout(
            T,
            executor.dispatch(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(&executor, &module, "/"),
                T,
            ),
        )
        .await
        .expect("async dispatch must not hang behind the occupied blocking pool")
    });
    drop(release);
    runtime
        .block_on(blocker)
        .expect("blocking worker must exit");
    let result = result.expect("dispatch must finish without a blocking worker");
    assert_eq!(
        result.body.as_ref(),
        b"resumed",
        "a parked dispatch must resume through the async completion channel"
    );
    assert_eq!(
        result.slices, 2,
        "the regression must exercise a park and wake"
    );
    executor.shutdown_blocking();
}
