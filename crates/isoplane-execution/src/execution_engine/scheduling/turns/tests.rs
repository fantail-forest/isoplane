use super::*;
use isoplane_contracts::identity::DispatchId;
use std::collections::BTreeMap;

use isoplane_contracts::identity::Revision;
use isoplane_sandbox::wasm_sandbox::Completion;
use isoplane_test_support::wait_for;
use parking_lot::Mutex;

use crate::{
    execution_engine::{
        admission::fixtures::RequestRoute,
        admission::fixtures::ScriptedExchange,
        completion::InvocationReply,
        fixtures::{app, executor, http},
        instances::fixtures::{LifecycleTier, ResidentInstance},
        route_breaker::{RouteBreakerConfig, RouteKeyId},
        state::UnstartedInvocation,
        EngineSource, ExecutionConfig, ExecutionEngine,
    },
    fakes::{FakeBehaviour, Step},
};

type Answer = std::sync::mpsc::Receiver<InvocationReply>;

fn job(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
    did: u64,
    stream: Option<Arc<isoplane_sandbox::wasm_sandbox::ReplyStream>>,
) -> (UnstartedInvocation, Answer, Arc<InvocationOwner>) {
    let rec = http(did);
    let owner = executor.completion_owner(module, &rec).expect("owner");
    let (sender, response) = std::sync::mpsc::sync_channel(1);
    let job = UnstartedInvocation::fixture(
        rec,
        owner.clone(),
        sender.into(),
        ScriptedExchange {
            stream,
            upload: None,
        },
    );
    (job, response, owner)
}

/// Runs a dispatch to its park, has its requester leave before any
/// response headers, and runs the wake that tells the guest.
fn wake_after_the_requester_leaves(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
) -> (Arc<ResidentInstance>, Answer) {
    use futures::FutureExt;
    let stream = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1);
    let (job, response, owner) = job(executor, module, 1, Some(stream.clone()));
    executor.scheduler.run_dispatch(job);
    let slot = executor
        .slot(owner.instance().expect("instance acquired"))
        .expect("resident");
    assert_eq!(slot.state(), LifecycleTier::Parked, "the dispatch parked");
    assert!(
        stream.exchange().now_or_never().is_none(),
        "no response headers exist for the requester to receive"
    );
    assert!(stream.is_cancelled(), "the requester left before headers");
    let Visit::Wake(wake) = executor
        .scheduler
        .ready
        .pop(0)
        .expect("the departure wakes the instance")
    else {
        panic!("wake expected")
    };
    executor.scheduler.run_reserved_wake(wake, &mut None);
    (slot, response)
}

#[test]
fn a_trap_in_the_slice_that_stops_for_a_departed_requester_discards_the_instance_once() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("departed-requester-trap")
    });
    let module = app(
        &executor,
        "departed-requester-trap",
        FakeBehaviour::program([
            Step::Park { imports: vec![] },
            // Requesting a synchronous clock as a future latches a protocol
            // trap, even though the guest continues and returns a response.
            Step::RespondLeaving {
                imports: vec![("clock_now_coarse", 0)],
            },
        ]),
    );
    let (slot, response) = wake_after_the_requester_leaves(&executor, &module);

    assert_eq!(
        response
            .try_recv()
            .expect("the requester is answered")
            .status,
        499,
        "the departed requester is answered for its own departure"
    );
    assert_eq!(
        slot.state(),
        LifecycleTier::Discarded,
        "an instance whose slice latched a trap is not kept"
    );
    assert!(
        executor.slot(slot.id()).is_none(),
        "the discarded instance leaves the executor"
    );
    assert_eq!(executor.idle_instances(&module), Some(0), "and its pool");
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "nothing of the dispatch outlives it"
    );
    assert_eq!(executor.metrics().traps, 1, "the trap is counted");
    assert_eq!(
        executor.metrics().refused_transitions,
        0,
        "nothing tried to park the discarded instance"
    );
    executor.shutdown_blocking();
    assert_eq!(
        executor.counters().dispatch_outcomes(),
        BTreeMap::from([(("request_cancelled", 499), 1)]),
        "the requester's departure ended the one dispatch before the trap"
    );
}

#[test]
fn a_guest_that_answers_a_departed_requester_keeps_its_instance() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("departed-requester-answer")
    });
    let module = app(
        &executor,
        "departed-requester-answer",
        FakeBehaviour {
            response_streaming: true,
            ..FakeBehaviour::program([
                Step::Park { imports: vec![] },
                Step::Done {
                    status: 499,
                    body: b"cancelled".to_vec(),
                },
            ])
        },
    );
    let (slot, response) = wake_after_the_requester_leaves(&executor, &module);

    assert_eq!(
        response
            .try_recv()
            .expect("the requester is answered")
            .status,
        499,
        "the departed requester is answered for its own departure"
    );
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "the instance did nothing wrong and stays"
    );
    assert_eq!(
        executor.idle_instances(&module),
        Some(1),
        "and serves the next dispatch"
    );
    assert_eq!(executor.metrics().traps, 0, "no trap is counted");
    assert_eq!(executor.futures().live_futures(), 0);
    executor.shutdown_blocking();
    assert_eq!(
        executor.counters().dispatch_outcomes(),
        BTreeMap::from([(("request_cancelled", 499), 1)]),
        "one completion for the one dispatch"
    );
}

/// Runs a dispatch on its own thread up to the slice `entered` reports,
/// which stays open until the test lets go of the step's `release`.
fn hold_the_last_slice(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
    did: u64,
    entered: &std::sync::mpsc::Receiver<()>,
) -> (std::thread::JoinHandle<()>, Arc<ResidentInstance>, Answer) {
    let (job, response, owner) = job(executor, module, did, None);
    let running = {
        let executor = executor.clone();
        let subscriber = tracing::dispatcher::get_default(Clone::clone);
        std::thread::spawn(move || {
            tracing::dispatcher::with_default(&subscriber, || executor.scheduler.run_dispatch(job))
        })
    };
    entered
        .recv_timeout(Duration::from_secs(10))
        .expect("the slice must start");
    let slot = executor
        .slot(owner.instance().expect("instance acquired"))
        .expect("resident");
    (running, slot, response)
}

/// Holds a dispatch's last slice open while `discard` ends its instance
/// from outside, then lets the slice return.
fn discard_during_the_last_slice(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
    did: u64,
    entered: &std::sync::mpsc::Receiver<()>,
    release: std::sync::mpsc::Sender<()>,
) -> (Arc<ResidentInstance>, InvocationReply) {
    let (running, slot, response) = hold_the_last_slice(executor, module, did, entered);
    slot.discard();
    drop(release);
    running.join().expect("the worker must not panic");
    let result = response.try_recv().expect("the dispatch is answered");
    (slot, result)
}

/// Asserts that a dispatch which never began on its instance was told the
/// instance is gone.
fn assert_refused_for_a_discarded_instance(response: &Answer, did: u64) {
    let refused = response
        .try_recv()
        .unwrap_or_else(|_| panic!("dispatch {did} must be answered"));
    assert_eq!(
        (refused.status, refused.body.as_ref()),
        (503, b"instance_discarded".as_slice()),
        "dispatch {did} is refused for the instance it could not start on"
    );
}

/// Asserts that nothing of an ended instance remains in the executor or its
/// pool.
fn assert_instance_fully_released(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
    slot: &Arc<ResidentInstance>,
) {
    assert!(
        !executor.instances.occupied(slot.id()),
        "no dispatch or reserved place stays on the lost instance"
    );
    assert!(
        !executor.instances.has_starts(slot.id()),
        "no start stays queued for it"
    );
    assert!(
        executor.slot(slot.id()).is_none(),
        "the discarded instance leaves the executor"
    );
    assert_eq!(executor.idle_instances(module), Some(0), "and its pool");
    assert_eq!(executor.futures().live_futures(), 0);
}

#[test]
fn joins_queued_behind_the_last_slice_of_a_discarded_instance_are_all_refused() {
    use crate::execution_engine::fixtures::manifest;
    use crate::fakes::FakeActivator;
    let events = crate::test_events::Events::new("discarded-with-joins");
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        instances_per_application: 1,
        ..crate::fakes::execution_config("discarded-with-joins")
    });
    let (step, entered, release) = hold();
    let module = Revision::new(events.app(), "v1");
    // One instance at most, so the second join queues behind the first
    // rather than activating an instance of its own.
    let manifest = manifest(&module.app);

    executor
        .register_module(
            "acme",
            Arc::new(FakeActivator::named(
                module.clone(),
                FakeBehaviour::program([step]),
            )),
            manifest,
        )
        .expect("register");

    let (running, slot, last) = hold_the_last_slice(&executor, &module, 1, &entered);
    let joins = [2, 3].map(|did| {
        let (job, response, _) = job(&executor, &module, did, None);
        executor.scheduler.run_dispatch(job);
        (did, response)
    });
    assert_eq!(
        executor.instances.waiting_starts(slot.id()),
        Some(2),
        "both joins wait on the instance for its running slice"
    );
    slot.discard();
    drop(release);
    running.join().expect("the worker must not panic");

    assert_eq!(
        last.try_recv().expect("the dispatch is answered").status,
        200,
        "the finished dispatch keeps its answer"
    );
    for (did, response) in &joins {
        assert_refused_for_a_discarded_instance(response, *did);
    }
    assert_eq!(
        executor.metrics().refused_transitions,
        1,
        "the refused park is counted once"
    );
    assert_instance_fully_released(&executor, &module, &slot);
    executor.scheduler.run_queued_wake(&slot);
    assert_instance_fully_released(&executor, &module, &slot);
    executor.shutdown_blocking();
    let mut outcomes: Vec<_> = events
        .records()
        .iter()
        .map(|record| record["outcome"].as_str().expect("outcome").to_owned())
        .collect();
    outcomes.sort();
    assert_eq!(
        outcomes,
        ["instance_discarded", "instance_discarded", "success"],
        "each dispatch completes exactly once"
    );
}

#[tokio::test(start_paused = true)]
async fn pressure_returns_unstarted_joins_in_order_only_when_the_queue_can_hold_them() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        instances_per_application: 1,
        queue_depth_per_worker: 2,
        ..crate::fakes::execution_config("reclaim-starts")
    });
    let (step, entered, release) = hold();
    let module = app(&executor, "reclaim-starts", FakeBehaviour::program([step]));
    let (running, slot, first) = hold_the_last_slice(&executor, &module, 1, &entered);
    let joined = [2, 3].map(|id| {
        let (job, answer, _) = job(&executor, &module, id, None);
        executor.scheduler.run_dispatch(job);
        answer
    });
    assert!(executor.reclamation_candidates().is_empty());
    let waited = Duration::from_millis(120);
    tokio::time::advance(waited).await;
    drop(release);
    running.join().expect("the first request finishes");
    assert_eq!(first.try_recv().unwrap().status, 200);
    let candidate = executor
        .reclamation_candidates()
        .pop()
        .expect("two unstarted joins");
    let (extra, _, _) = job(&executor, &module, 4, None);
    assert!(executor
        .scheduler
        .ready
        .push_dispatch(
            crate::execution_engine::scheduling::ScheduledInvocation::waiting(Box::new(extra))
        )
        .is_ok());
    assert!(!executor.reclaim_candidate(candidate));
    assert_eq!(executor.instances.waiting_starts(slot.id()), Some(2));
    // Hold the queued wake while taking the extra dispatch out of the queue.
    let wake = match executor.scheduler.ready.pop(0) {
        Some(Visit::Wake(wake)) => Some(wake),
        Some(Visit::Dispatch(_)) => None,
        None => panic!("expected work"),
    };
    if wake.is_some() {
        assert!(matches!(
            executor.scheduler.ready.pop(0),
            Some(Visit::Dispatch(_))
        ));
    }
    assert!(executor.reclaim_candidate(candidate));
    assert_eq!(slot.state(), LifecycleTier::Discarded);
    drop(wake);
    for (id, answer) in [2, 3].into_iter().zip(joined) {
        let queued = loop {
            match executor.scheduler.ready.pop(0).unwrap() {
                Visit::Dispatch(job) => break job,
                Visit::Wake(wake) => executor.scheduler.run_reserved_wake(wake, &mut None),
            }
        };
        assert_eq!(queued.owner().dispatch_id().number(), id);
        assert_eq!(
            queued.owner().usage().thread_wait_ns,
            waited.as_nanos() as u64,
            "returning a reserved start must preserve the time spent waiting on the instance"
        );
        executor.scheduler.run_dispatch(*queued);
        assert_eq!(answer.try_recv().unwrap().status, 200);
    }
    executor.shutdown_blocking();
}

#[test]
fn starts_queued_after_their_instance_ended_are_all_refused_by_its_next_wake() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("late-joins")
    });
    let (step, entered, release) = hold();
    let module = app(&executor, "late-joins", FakeBehaviour::program([step]));
    let (running, slot, last) = hold_the_last_slice(&executor, &module, 1, &entered);
    let late = [2, 3].map(|did| {
        let (job, response, _) = job(&executor, &module, did, None);
        let lease = executor
            .scheduler
            .reserve_start(job)
            .unwrap_or_else(|(_, cause)| panic!("{cause}"));
        assert!(
            lease.joined() && lease.instance() == slot.id(),
            "dispatch {did} reserves a place on the running instance"
        );
        (did, lease, response)
    });
    slot.discard();
    drop(release);
    running.join().expect("the worker must not panic");
    assert_eq!(
        last.try_recv().expect("the dispatch is answered").status,
        200,
        "the finished dispatch keeps its answer"
    );
    assert!(
        executor.slot(slot.id()).is_none(),
        "the instance does not wait for the places still reserved on it"
    );

    // Both starts find the instance busy, as they would behind the slice
    // that ended it, and so share one wake.
    let answers = {
        let _execution = slot.lock_execution();
        late.map(|(did, job, response)| {
            executor.scheduler.begin_dispatch(job);
            (did, response)
        })
    };
    executor.scheduler.run_queued_wake(&slot);
    for (did, response) in &answers {
        assert_refused_for_a_discarded_instance(response, *did);
    }
    assert_instance_fully_released(&executor, &module, &slot);
    executor.shutdown_blocking();
}

fn hold() -> (
    Step,
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (entered, started) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    let step = Step::Hold {
        entered,
        release: Arc::new(Mutex::new(held)),
    };
    (step, started, release)
}

#[test]
fn an_instance_discarded_during_its_last_slice_is_not_pooled() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("discarded-mid-slice")
    });
    let (step, entered, release) = hold();
    let module = app(
        &executor,
        "discarded-mid-slice",
        FakeBehaviour::program([step]),
    );
    let (slot, result) = discard_during_the_last_slice(&executor, &module, 1, &entered, release);

    assert_eq!(result.status, 200, "the finished dispatch keeps its answer");
    assert_eq!(
        slot.state(),
        LifecycleTier::Discarded,
        "the returning slice must not revive the instance"
    );
    assert_eq!(
        executor.metrics().refused_transitions,
        1,
        "the refused park is counted"
    );
    assert_eq!(
        executor.idle_instances(&module),
        Some(0),
        "a discarded instance is not offered to the next dispatch"
    );
    assert!(
        executor.slot(slot.id()).is_none(),
        "the discarded instance leaves the executor"
    );
    assert_eq!(executor.futures().live_futures(), 0);
    executor.shutdown_blocking();
    assert_eq!(
        executor.counters().dispatch_outcomes(),
        BTreeMap::from([(("success", 200), 1)]),
        "one completion for the one dispatch"
    );
}

#[test]
fn a_refused_park_fails_the_dispatches_still_on_the_instance() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("refused-park")
    });
    let (step, entered, release) = hold();
    let module = app(
        &executor,
        "refused-park",
        FakeBehaviour::program([
            Step::Park {
                imports: vec![("clock_deadline_in", 600_000)],
            },
            step,
        ]),
    );
    let (waiting, waiting_response, waiting_owner) = job(&executor, &module, 1, None);
    executor.scheduler.run_dispatch(waiting);
    let (slot, result) = discard_during_the_last_slice(&executor, &module, 2, &entered, release);
    assert_eq!(
        waiting_owner.instance(),
        Some(slot.id()),
        "both dispatches must share the instance"
    );

    assert_eq!(result.status, 200, "the finished dispatch keeps its answer");
    let failed = waiting_response
        .try_recv()
        .expect("the waiting dispatch is answered");
    assert_eq!(
        (failed.status, failed.trap.as_deref()),
        (503, Some("instance_discarded")),
        "a dispatch waiting on the lost instance fails with it"
    );
    assert_eq!(
        executor.metrics().refused_transitions,
        1,
        "the refused park is counted once"
    );
    assert!(
        !executor.instances.occupied(slot.id()),
        "no dispatch stays on the lost instance"
    );
    assert!(
        executor.slot(slot.id()).is_none(),
        "the discarded instance leaves the executor"
    );
    assert_eq!(executor.futures().live_futures(), 0);
    executor.shutdown_blocking();
    assert_eq!(
        executor.counters().dispatch_outcomes(),
        BTreeMap::from([(("instance_discarded", 503), 1), (("success", 200), 1)]),
        "each dispatch completes exactly once"
    );
}

#[test]
fn queued_instances_are_joined_only_when_activation_cannot_serve() {
    use crate::execution_engine::fixtures::manifest;
    use crate::fakes::FakeActivator;
    for limit in [1, 2] {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            instances_per_application: limit,
            ..crate::fakes::execution_config("join-fallback")
        });
        let module = Revision::new("join-fallback", "v1");
        let manifest = manifest("join-fallback");

        executor
            .register_module(
                "tenant",
                Arc::new(FakeActivator::named(
                    module.clone(),
                    FakeBehaviour::program([
                        Step::Park {
                            imports: vec![("clock_deadline_in", 600_000)],
                        },
                        Step::Done {
                            status: 200,
                            body: vec![],
                        },
                    ]),
                )),
                manifest,
            )
            .expect("register");
        let make_job = |did| {
            let rec = http(did);
            let completion = executor.completion_owner(&module, &rec).expect("owner");
            let (sender, response) = std::sync::mpsc::sync_channel(1);
            (
                UnstartedInvocation::fixture(
                    rec,
                    completion.clone(),
                    sender.into(),
                    ScriptedExchange::default(),
                ),
                response,
                completion,
            )
        };
        let (first, _first_response, first_owner) = make_job(1);
        executor.scheduler.run_dispatch(first);
        let slot = executor
            .slot(first_owner.instance().expect("first instance"))
            .expect("resident");
        let future = executor
            .futures()
            .pending_of_dispatch(slot.id(), 1, "clock_deadline_in")[0];
        executor.complete_future(
            future,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
        assert!(executor.scheduler.operations.has_runnable(slot.id()));
        let (second, second_response, second_owner) = make_job(2);
        executor.scheduler.run_dispatch(second);
        if limit == 1 {
            assert_eq!(
                second_response.try_recv().expect("joined response").status,
                200
            );
            assert_eq!(second_owner.instance(), Some(slot.id()));
        } else {
            assert_ne!(second_owner.instance(), Some(slot.id()));
            assert!(second_response.try_recv().is_err(), "fresh instance parked");
        }
        executor.shutdown_blocking();
    }
}

#[test]
fn a_queued_join_rechecks_memory_before_starting() {
    use isoplane_contracts::capacity::*;
    use tokio::sync::Semaphore;

    // The first request holds the only grant on this store. A join that
    // became ineligible must move before requesting a slot from this host.
    #[derive(Default)]
    struct SingleSlot(Mutex<BTreeMap<InstanceId, Arc<Semaphore>>>);

    #[async_trait::async_trait]
    impl ExecutionCapacity for SingleSlot {
        async fn reserve(
            &self,
            request: CapacityRequest,
            policy: ReservationPolicy,
        ) -> Result<CapacityLease, CapacityError> {
            policy.check(false)?;
            if let CapacityRequest::RequestSlot { instance, .. } = request {
                return self
                    .0
                    .lock()
                    .entry(instance)
                    .or_insert_with(|| Arc::new(Semaphore::new(1)))
                    .clone()
                    .try_acquire_owned()
                    .map(CapacityLease::hold)
                    .map_err(|_| CapacityError::Exhausted);
            }
            Ok(CapacityLease::hold(()))
        }
    }

    let executor = ExecutionEngine::assemble(
        ExecutionConfig {
            exec_threads: 1,
            ..crate::fakes::execution_config("join-recheck")
        },
        crate::execution_engine::fixtures::services(),
        Arc::new(SingleSlot::default()),
        Default::default(),
        EngineSource::Isolated,
    )
    .expect("executor without workers");
    let wasm = wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
            (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 1)
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64)
                (if (result i64) (i32.eq (memory.size) (i32.const 1))
                    (then (drop (memory.grow (i32.const 1))) (i64.const 1))
                    (else (i64.const 0)))))"#,
    )
    .expect("memory growth guest");
    let engine = Arc::new(
        isoplane_sandbox::wasm_sandbox::WasmSandbox::new(
            isoplane_sandbox::wasm_sandbox::SandboxProfile {
                max_instances: 2,
                max_memory_bytes: 4 * isoplane_contracts::guest::WASM_PAGE_SIZE as u64,
                ..Default::default()
            },
        )
        .expect("engine"),
    );
    let module = Revision::new("join-recheck", "v1");
    let mut manifest = crate::execution_engine::fixtures::manifest("join-recheck");
    manifest.guest_memory_bytes = Some(
        isoplane_contracts::config::GuestMemoryBytes::new(
            2 * isoplane_contracts::guest::WASM_PAGE_SIZE as u64,
        )
        .expect("two pages"),
    );
    executor
        .register_module(
            "tenant",
            Arc::new(
                engine
                    .load_template(&wasm)
                    .map(|template| {
                        isoplane_sandbox::wasm_sandbox::testing::ActivationImage::new(
                            engine,
                            template,
                            module.clone(),
                        )
                    })
                    .expect("template"),
            ),
            manifest,
        )
        .expect("register");
    let (first, _answer, first_owner) = job(&executor, &module, 1, None);
    executor.scheduler.run_dispatch(first);
    let slot = executor
        .slot(first_owner.instance().expect("first instance"))
        .expect("resident instance");
    let execution = slot.lock_execution();
    assert!(slot.below_memory_limit());
    let (second, _response, _) = job(&executor, &module, 2, None);
    executor.scheduler.run_dispatch(second);
    assert!(
        executor.instances.has_starts(slot.id()),
        "join waits for the running slice"
    );
    let resume = |execution: &ExecutionLease<'_>| {
        let guard = WasmSandbox::claim(execution.store()).expect("memory growth slice");
        let result = WasmSandbox::run(
            guard,
            SliceEntry::Resume {
                dispatch: DispatchId::from_number(1),
                operation: 0.into(),
                result: &isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
            },
            first_owner.begin_slice(),
        );
        let completion = result.completion;
        executor.scheduler.completion().settle(
            &executor.instances.settlement(execution),
            Ok((&first_owner, result)),
        );
        completion
    };
    assert_eq!(resume(&execution), Completion::Parked);
    assert!(!slot.below_memory_limit());
    drop(execution);
    executor.scheduler.run_queued_wake(&slot);
    assert_eq!(
        executor.instances.active_dispatch_ids(slot.id()),
        vec![DispatchId::from_number(1)],
        "the join did not start"
    );
    executor.scheduler.close();
    let mut rerouted = executor.scheduler.ready.drain_stopped();
    assert_eq!(
        rerouted.len(),
        1,
        "the original job returns to admission once"
    );
    let job = rerouted.pop().expect("one rerouted job");
    let owner = job.owner().clone();
    executor.scheduler.run_dispatch(job);
    assert_ne!(
        owner.instance().expect("rerouted join entered"),
        slot.id(),
        "another instance handles the request"
    );
    assert_eq!(
        executor.metrics().served_shared,
        0,
        "a rerouted reservation is not served"
    );
    assert_eq!(resume(&slot.lock_execution()), Completion::Done);
    assert!(
        !executor.instances.occupied(slot.id()),
        "the reservation is released when the join returns to scheduling"
    );
    assert_eq!(
        slot.state(),
        LifecycleTier::Discarded,
        "the retired instance leaves after the last started request"
    );
    assert_eq!(
        executor.idle_instances(&module),
        Some(0),
        "a store exactly at its limit cannot become idle"
    );
    executor.shutdown_blocking();
}

fn before_starting_worker(name: &str) -> Arc<ExecutionEngine> {
    ExecutionEngine::build(
        ExecutionConfig {
            exec_threads: 1,
            ..crate::fakes::execution_config(name)
        },
        crate::execution_engine::fixtures::services(),
    )
    .expect("executor without worker threads")
}

#[test]
fn a_worker_serves_another_request_while_a_reserved_wake_waits_for_its_instance() {
    // Drive the owning worker on this thread so the one queue lane deterministically
    // gives its worker the contended wake before the unrelated request.
    let executor = before_starting_worker("wake-handoff");
    let module = app(
        &executor,
        "two-completions",
        FakeBehaviour::program([
            Step::Park {
                imports: vec![("clock_deadline_in", 60_000); 2],
            },
            Step::Park { imports: vec![] },
            Step::Done {
                status: 201,
                body: vec![],
            },
        ]),
    );
    let (start, answer, owner) = job(&executor, &module, 1, None);
    executor.scheduler.run_dispatch(start);
    let slot = executor
        .slot(owner.instance().expect("instance acquired"))
        .expect("parked");
    let futures = executor
        .futures()
        .pending_of_dispatch(slot.id(), 1, "clock_deadline_in");
    let [first, second] = futures[..] else {
        panic!("two pending operations expected")
    };
    executor.complete_future(
        first,
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
    );
    assert_eq!(executor.scheduler.ready.depth(), 1);
    let execution = slot.lock_execution();
    let other = app(&executor, "unrelated", FakeBehaviour::done());
    let (unrelated, response, _) = job(&executor, &other, 2, None);
    assert!(executor
        .scheduler
        .ready
        .push_dispatch(
            crate::execution_engine::scheduling::ScheduledInvocation::waiting(Box::new(unrelated))
        )
        .is_ok());
    executor
        .scheduler
        .start_workers()
        .expect("start the queue worker");
    assert_eq!(
        response
            .recv_timeout(Duration::from_secs(10))
            .expect("unrelated request completes while the instance is busy")
            .status,
        200
    );
    executor.complete_future(
        second,
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
    );
    assert_eq!(
        executor.scheduler.ready.depth(),
        0,
        "the owner retains one deferred wake"
    );
    drop(execution);
    assert_eq!(
        answer
            .recv_timeout(Duration::from_secs(10))
            .expect("both pending completions are served after handoff")
            .status,
        201
    );
    assert_eq!(owner.usage().slices, 3);
    executor.shutdown_blocking();
}

#[test]
fn a_wake_visit_runs_one_slice_and_requeues_remaining_completions() {
    let executor = before_starting_worker("bounded-wake");
    let module = app(
        &executor,
        "bounded-wake",
        FakeBehaviour::program([
            Step::Park {
                imports: vec![("clock_deadline_in", 60_000), ("clock_deadline_in", 60_000)],
            },
            Step::Park { imports: vec![] },
            Step::Done {
                status: 200,
                body: b"done".to_vec(),
            },
        ]),
    );
    let rec = http(1);
    let owner = executor
        .completion_owner(&module, &rec)
        .expect("dispatch owner");
    let (sender, response) = std::sync::mpsc::sync_channel(1);
    executor
        .scheduler
        .run_dispatch(UnstartedInvocation::fixture(
            rec,
            owner.clone(),
            sender.into(),
            ScriptedExchange::default(),
        ));
    let slot = executor
        .slot(owner.instance().expect("instance acquired"))
        .expect("resident");
    let futures = executor
        .futures()
        .pending_of_dispatch(slot.id(), 1, "clock_deadline_in");
    assert_eq!(futures.len(), 2);
    let execution = slot.lock_execution();
    for future in futures {
        executor.complete_future(
            future,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
    }
    assert_eq!(
        executor.scheduler.ready.depth(),
        0,
        "notifications wait with the owner"
    );
    drop(execution);
    assert_eq!(executor.scheduler.ready.depth(), 1);
    let Visit::Wake(wake) = executor.scheduler.ready.pop(0).expect("first wake") else {
        panic!("wake expected")
    };
    executor.scheduler.run_reserved_wake(wake, &mut None);
    assert_eq!(
        owner.usage().slices,
        2,
        "initial dispatch plus one wake slice"
    );
    assert_eq!(
        response.try_recv().unwrap_err(),
        std::sync::mpsc::TryRecvError::Empty
    );
    assert_eq!(
        executor.scheduler.ready.depth(),
        1,
        "remaining completion is requeued"
    );
    let Visit::Wake(wake) = executor.scheduler.ready.pop(0).expect("second wake") else {
        panic!("wake expected")
    };
    executor.scheduler.run_reserved_wake(wake, &mut None);
    assert_eq!(owner.usage().slices, 3);
    assert_eq!(
        response
            .try_recv()
            .expect("completed response")
            .body
            .as_ref(),
        b"done"
    );
    executor.shutdown_blocking();
}

#[test]
fn only_request_dispatches_refresh_instance_demand() {
    let executor = executor(crate::fakes::execution_config("demand-recency"));
    let module = app(&executor, "demand-recency", FakeBehaviour::done());
    let mut request = http(1);
    request.now_ms = 10;
    let result = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            request,
            Duration::from_secs(10),
        )
        .expect("request response");
    let slot = executor.slot(result.instance).expect("request instance");
    assert_eq!(slot.last_used_ms(), 10);
    assert!(wait_for(
        || executor
            .lifecycle
            .current(&module)
            .unwrap()
            .generation()
            .idle()
            == 1,
        Duration::from_secs(10),
    ));
    let mut timer = http(2);
    timer.kind = DispatchKind::Background;
    timer.now_ms = 100;
    let result = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            timer,
            Duration::from_secs(10),
        )
        .expect("timer result");
    assert_eq!(result.instance, slot.id());
    assert_eq!(slot.last_used_ms(), 10);
    executor.shutdown_blocking();
}

#[test]
fn a_grace_kill_opens_only_the_responsible_routes_breaker() {
    let executor = executor(ExecutionConfig {
        breaker: RouteBreakerConfig {
            kill_threshold: 1,
            ..Default::default()
        },
        ..crate::fakes::execution_config("grace-breaker")
    });
    let module = app(
        &executor,
        "grace-breaker",
        FakeBehaviour::program([
            Step::Park { imports: vec![] },
            Step::Park { imports: vec![] },
        ]),
    );
    let waiting = executor
        .submit(
            &module,
            RequestRoute::Handler {
                route: "/waiting".into(),
            },
            http(1),
        )
        .expect("first request");
    assert!(wait_for(
        || executor
            .resident_ids()
            .first()
            .and_then(|id| executor.slot(*id))
            .is_some_and(|slot| slot.parks() == 1),
        Duration::from_secs(10)
    ));
    let slot = executor
        .slot(executor.resident_ids()[0])
        .expect("parked instance");
    let ignoring = executor
        .submit(
            &module,
            RequestRoute::Handler {
                route: "/ignoring".into(),
            },
            http(2),
        )
        .expect("second request");
    assert!(wait_for(|| slot.parks() == 2, Duration::from_secs(10)));
    {
        let execution = slot.lock_execution();
        let lease = executor.instances.settlement(&execution);
        let target = lease.grace_target(
            &lease
                .owner(DispatchId::from_number(2))
                .expect("second request"),
        );
        assert!(target.hold(Duration::ZERO).is_some());
        slot.background().request();
    }
    executor.scheduler.queue_wake(slot.clone());
    assert_eq!(
        ignoring
            .recv_timeout(Duration::from_secs(10))
            .expect("grace result")
            .trap
            .as_deref(),
        Some("cancellation_grace_expired")
    );
    assert_eq!(
        waiting
            .recv_timeout(Duration::from_secs(10))
            .expect("collateral result")
            .trap
            .as_deref(),
        Some("instance_discarded")
    );
    let refused = executor
        .submit(
            &module,
            RequestRoute::Handler {
                route: "/ignoring".into(),
            },
            http(3),
        )
        .expect("breaker response");
    assert_eq!(
        refused
            .recv_timeout(Duration::from_secs(10))
            .expect("refused request")
            .trap
            .as_deref(),
        Some("breaker_open")
    );
    assert!(executor
        .admission
        .breaker()
        .check_at(
            &RouteKeyId::new(module, "/waiting".into()),
            crate::execution_engine::accounting::wall_millis()
        )
        .is_ok());
    executor.shutdown_blocking();
}

#[test]
fn a_fatal_background_turn_discards_a_parked_request_without_charging_it_for_the_kill() {
    let engine = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("background-kill")
    });
    let module = app(
        &engine,
        "background-kill",
        FakeBehaviour::program([Step::Park { imports: vec![] }, Step::HardKill]),
    );
    let (job, response, owner) = job(&engine, &module, 7, None);
    engine.scheduler.run_dispatch(job);
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    slot.background().request();
    {
        let execution = slot.lock_execution();
        assert!(engine.scheduler.run_background(&execution, &mut None));
    }
    assert_eq!(response.try_recv().unwrap().status, 503);
    assert_eq!(owner.outcome(), Some(("instance_discarded", 503)));
    assert_eq!(owner.usage().grace_end, None);
    assert_eq!(slot.state(), LifecycleTier::Discarded);
    assert_eq!(engine.futures().live_futures(), 0);
    assert_eq!(
        engine.counters().dispatch_outcomes(),
        BTreeMap::from([
            (("instance_discarded", 503), 1),
            (("occupancy_limit", 503), 1)
        ])
    );
    engine.shutdown_blocking();
}

#[test]
fn a_grace_hold_started_after_reservation_returns_the_unentered_join() {
    let engine = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("held-join")
    });
    let module = app(
        &engine,
        "held-join",
        FakeBehaviour::program([
            Step::Park { imports: vec![] },
            Step::Done {
                status: 201,
                body: vec![],
            },
        ]),
    );
    let (first, _response, active) = job(&engine, &module, 1, None);
    engine.scheduler.run_dispatch(first);
    let slot = engine.slot(active.instance().unwrap()).unwrap();
    let (second, waiting, next) = job(&engine, &module, 2, None);
    {
        let exclusive = slot.lock_execution();
        engine.scheduler.run_dispatch(second);
        assert!(engine.instances.has_starts(slot.id()));
        let target = engine
            .instances
            .settlement(&exclusive)
            .grace_target(&active);
        assert!(target.hold(Duration::from_secs(3600)).is_some());
    }
    engine.scheduler.run_queued_wake(&slot);
    assert_eq!(
        engine.scheduler.ready.depth(),
        1,
        "one unentered join returned"
    );
    let (returned, turn) = engine.scheduler.queued_dispatch();
    assert!(Arc::ptr_eq(&next, returned.owner()));
    assert!(next.instance().is_none());
    assert_eq!(next.usage().slices, 0);
    assert!(waiting.try_recv().is_err());
    engine.scheduler.run_dispatch(*returned);
    assert_ne!(next.instance().unwrap(), slot.id());
    drop(turn);
    engine.shutdown_blocking();
}

#[test]
fn a_host_panic_settles_a_waiting_join_without_another_turn() {
    let engine = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("panic-join")
    });
    let revision = app(
        &engine,
        "panic-join",
        FakeBehaviour::program([Step::Park { imports: vec![] }]),
    );
    let (start, first, active) = job(&engine, &revision, 1, None);
    engine.scheduler.run_dispatch(start);
    let slot = engine.slot(active.instance().unwrap()).unwrap();
    let execution = slot.lock_execution();
    let (join, second, waiting) = job(&engine, &revision, 2, None);
    engine.scheduler.run_dispatch(join);
    assert!(engine.instances.has_starts(slot.id()));
    // Recovery runs after the worker guards have unwound.
    drop(execution);
    engine.scheduler.recover(TurnRecovery::active(&active));
    assert_eq!(first.try_recv().unwrap().status, 500);
    assert_eq!(second.try_recv().unwrap().status, 503);
    assert_eq!(waiting.outcome(), Some(("instance_discarded", 503)));
    assert_eq!(waiting.usage().slices, 0);
    assert!(!engine.instances.has_starts(slot.id()));
    assert!(!engine.instances.occupied(slot.id()));
    assert!(engine.resident_ids().is_empty());
    engine.shutdown_blocking();
}

#[test]
fn clock_loss_with_a_ready_operation_ends_every_affected_owner_once() {
    use isoplane_sandbox::wasm_sandbox::testing::with_clock_failure;
    for joins in [0, 2] {
        let events = crate::test_events::Events::new("clock-loss");
        let engine = executor(ExecutionConfig {
            exec_threads: 0,
            instances_per_application: 1,
            ..crate::fakes::execution_config("clock-loss")
        });
        let module = app(
            &engine,
            events.app(),
            FakeBehaviour::program([Step::Park {
                imports: vec![("clock_deadline_in", 600_000)],
            }]),
        );
        let (start, response, parked) = job(&engine, &module, 1, None);
        engine.scheduler.run_dispatch(start);
        let slot = engine.slot(parked.instance().unwrap()).unwrap();
        let operations = engine
            .futures()
            .pending_of_dispatch(slot.id(), 1, "clock_deadline_in");
        assert_eq!(operations.len(), 1);
        let waiting = {
            let _executing = slot.lock_execution();
            engine.complete_future(
                operations[0],
                isoplane_contracts::guest::result::ResultRecord::Ok(vec![7]),
            );
            (0..joins)
                .map(|n| {
                    let (start, response, owner) = job(&engine, &module, 2 + n, None);
                    engine.scheduler.run_dispatch(start);
                    (response, owner)
                })
                .collect::<Vec<_>>()
        };
        assert!(engine.futures().has_ready(slot.id()));
        assert_eq!(
            engine
                .instances
                .waiting_starts(slot.id())
                .unwrap_or_default() as u64,
            joins
        );
        with_clock_failure(0, || engine.scheduler.run_queued_wake(&slot));
        assert_eq!(response.try_recv().expect("parked caller").status, 500);
        assert_eq!(parked.usage().slices, 1, "the wake was never delivered");
        for (answer, owner) in waiting {
            assert_eq!(answer.try_recv().expect("waiting caller").status, 500);
            assert_eq!(owner.usage().slices, 0);
        }
        assert_eq!(slot.state(), LifecycleTier::Discarded);
        assert_instance_fully_released(&engine, &module, &slot);
        assert_eq!(engine.futures().live_futures(), 0);
        engine.scheduler.queue_wake(slot.clone());
        engine.scheduler.run_queued_wake(&slot);
        assert_eq!(
            engine.counters().dispatch_outcomes(),
            BTreeMap::from([(("occupancy_clock_unavailable", 500), 1)]),
            "only the parked request acquired an instance"
        );
        let expected = (1 + joins) as usize;
        let records = events.completed(expected);
        assert_eq!(
            records.len(),
            expected,
            "terminal event for each accepted owner"
        );
        assert!(
            records
                .iter()
                .all(|r| r["outcome"] == "occupancy_clock_unavailable"),
            "{records:?}"
        );
        engine.shutdown_blocking();
    }
}

#[test]
fn a_retained_poll_spending_the_grant_before_entry_preserves_idle_work_and_request_reuse() {
    use crate::execution_engine::accounting::reactor::PollAccount;
    let engine = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("retained-poll")
    });
    let module = app(&engine, "retained-poll", FakeBehaviour::done());
    let (start, response, first) = job(&engine, &module, 1, None);
    engine.scheduler.run_dispatch(start);
    assert_eq!(response.try_recv().unwrap().status, 200);
    let slot = engine.slot(first.instance().unwrap()).unwrap();

    {
        let work = slot.background();
        work.request();
        assert!(work.clone().enter().is_ok());
        let turn = slot.lock_execution();
        assert!(turn.background().eligible());
        let permit = WasmSandbox::claim(turn.store()).expect("exclusive store");
        // Retained host work and the store can run concurrently.
        work.leave(Some(30_000_000_000));
        assert!(engine
            .instances
            .start_background(&turn, permit, engine.scheduler.wall_cap, &mut None)
            .is_none());
        assert!(work.ready(), "the pending callback must survive throttling");
    }
    assert_eq!(engine.idle_instances(&module), Some(1));
    let (start, response, second) = job(&engine, &module, 2, None);
    engine.scheduler.run_dispatch(start);
    assert_eq!(response.try_recv().unwrap().status, 200);
    assert_eq!(second.instance(), first.instance());
    engine.shutdown_blocking();
}

#[test]
fn a_background_clock_refusal_withdraws_an_idle_store_without_inventing_a_turn() {
    let engine = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("idle-clock")
    });
    let module = app(&engine, "idle-clock", FakeBehaviour::done());
    let (start, response, owner) = job(&engine, &module, 1, None);
    engine.scheduler.run_dispatch(start);
    assert_eq!(response.try_recv().unwrap().status, 200);
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    assert_eq!(engine.idle_instances(&module), Some(1));
    slot.background().request();
    {
        let execution = slot.lock_execution();
        assert!(isoplane_sandbox::wasm_sandbox::testing::with_clock_failure(
            0,
            || engine.scheduler.run_background(&execution, &mut None)
        ));
    }
    assert_instance_fully_released(&engine, &module, &slot);
    assert_eq!(slot.state(), LifecycleTier::Discarded);
    assert_eq!(
        engine.counters().dispatch_outcomes(),
        BTreeMap::from([(("success", 200), 1)])
    );
    engine.shutdown_blocking();
}

/// Fail only the CPU lease for a resume. The guest's first slice and the
/// instance and request leases are unaffected by this provider.
#[derive(Default)]
struct RefuseWake {
    observed: Mutex<Vec<(InstanceId, isoplane_contracts::capacity::ReservationPolicy)>>,
}

#[async_trait::async_trait]
impl isoplane_contracts::capacity::ExecutionCapacity for RefuseWake {
    async fn reserve(
        &self,
        request: isoplane_contracts::capacity::CapacityRequest,
        policy: isoplane_contracts::capacity::ReservationPolicy,
    ) -> Result<
        isoplane_contracts::capacity::CapacityLease,
        isoplane_contracts::capacity::CapacityError,
    > {
        use isoplane_contracts::capacity::*;
        if let CapacityRequest::WorkerTurn {
            work: WorkClass::Wake(instance),
            ..
        } = request
        {
            self.observed.lock().push((instance, policy));
            return Err(CapacityError::Stopped);
        }
        Ok(CapacityLease::hold(()))
    }
}

impl RefuseWake {
    fn setup(name: &str, program: FakeBehaviour) -> (Arc<Self>, Arc<ExecutionEngine>, Revision) {
        let provider = Arc::new(Self::default());
        let engine = ExecutionEngine::assemble(
            ExecutionConfig {
                exec_threads: 1,
                ..crate::fakes::execution_config(name)
            },
            crate::execution_engine::fixtures::services(),
            provider.clone(),
            Default::default(),
            EngineSource::Isolated,
        )
        .unwrap();
        let module = app(&engine, name, program);
        (provider, engine, module)
    }

    fn drive(&self, engine: &ExecutionEngine, id: InstanceId) {
        let queue = &engine.scheduler.ready;
        assert_eq!(queue.depth(), 1);
        {
            let (selection, _turn) = queue.take_turn(0).expect("queued wake");
            engine.scheduler.run_turn(selection, &mut None);
        }
        assert_eq!(
            &*self.observed.lock(),
            &[(
                id,
                isoplane_contracts::capacity::ReservationPolicy::Wait(None)
            )]
        );
        assert_eq!(queue.depth(), 0);
    }
}

#[test]
fn a_refused_background_turn_withdraws_only_the_idle_owner() {
    let (provider, engine, module) = RefuseWake::setup("refused-idle", FakeBehaviour::done());
    let (start, response, owner) = job(&engine, &module, 1, None);
    engine.scheduler.run_dispatch(start);
    assert_eq!(response.try_recv().unwrap().status, 200);
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    assert_eq!(engine.idle_instances(&module), Some(1));
    slot.background().request();
    engine.scheduler.queue_wake(slot.clone());
    provider.drive(&engine, slot.id());
    assert_instance_fully_released(&engine, &module, &slot);
    assert_eq!(slot.state(), LifecycleTier::Discarded);
    assert_eq!(owner.usage().slices, 1);
    engine.shutdown_blocking();
}

#[test]
fn a_late_worker_refusal_cannot_discard_an_instance_reserved_for_a_new_start() {
    let (provider, engine, module) =
        RefuseWake::setup("refused-reservation", FakeBehaviour::done());
    let (start, response, owner) = job(&engine, &module, 1, None);
    engine.scheduler.run_dispatch(start);
    assert_eq!(response.try_recv().unwrap().status, 200);
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    engine.scheduler.queue_wake(slot.clone());
    let (start, response, owner) = job(&engine, &module, 2, None);
    let lease = engine
        .scheduler
        .reserve_start(start)
        .unwrap_or_else(|(_, cause)| panic!("{cause}"));
    assert_eq!(lease.instance(), slot.id());
    assert_eq!(engine.idle_instances(&module), Some(0));
    provider.drive(&engine, slot.id());
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "the new reservation owns disposal"
    );
    assert!(engine.slot(slot.id()).is_some());
    engine.scheduler.begin_dispatch(lease);
    assert_eq!(response.try_recv().unwrap().status, 200);
    assert_eq!(owner.usage().slices, 1);
    assert_eq!(engine.idle_instances(&module), Some(1));
    engine.shutdown_blocking();
}

#[test]
fn a_refused_resume_cancels_the_parked_operation_without_debiting_a_second_slice() {
    let (provider, engine, module) = RefuseWake::setup(
        "refused-resume",
        FakeBehaviour::program([Step::Park {
            imports: vec![("clock_deadline_in", 600_000)],
        }]),
    );
    let (start, response, owner) = job(&engine, &module, 1, None);
    engine.scheduler.run_dispatch(start);
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    let operations = engine
        .futures()
        .pending_of_dispatch(slot.id(), 1, "clock_deadline_in");
    assert_eq!(operations.len(), 1);
    engine.complete_future(
        operations[0],
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![8]),
    );
    provider.drive(&engine, slot.id());
    assert_eq!(response.try_recv().unwrap().status, 503);
    assert_eq!(owner.usage().slices, 1);
    assert_instance_fully_released(&engine, &module, &slot);
    engine.shutdown_blocking();
}
