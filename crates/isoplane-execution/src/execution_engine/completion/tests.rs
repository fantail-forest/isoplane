use super::*;
use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http, manifest};
use crate::fakes::*;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Weak,
};

use isoplane_contracts::{guest::status::PollStatus, identity::Revision};
use isoplane_sandbox::wasm_sandbox::{testing::InstanceSource, SliceEntry};
use isoplane_test_support::{wait_for, WAT_DISPATCH_ID};

use crate::{
    execution_engine::{
        accounting::wall_millis,
        admission::fixtures::RequestRoute,
        route_breaker::{RouteBreakerConfig, RouteKeyId},
        scheduling::{SliceScheduler, Visit},
        ExecutionConfig, ExecutionEngine,
    },
    test_events::Events,
};

#[test]
fn terminal_dispatches_release_the_breaker_probe_before_their_last_reference() {
    let executor = executor(crate::fakes::execution_config("probe-completion"));
    let module = app(&executor, "probe-completion", FakeBehaviour::done());
    let key = crate::execution_engine::route_breaker::RouteKeyId::new(module.clone(), "/".into());
    for now in 0..3 {
        executor
            .admission
            .breaker()
            .check_at(&key, now)
            .unwrap()
            .record_at(RouteOutcome::Killed, now);
    }
    for reason in [
        TerminalReason::RequestFailed,
        TerminalReason::RequestCancelled,
        TerminalReason::TransportFailure,
        TerminalReason::OccupancyLimit,
        TerminalReason::GuestTrap,
        TerminalReason::AcquisitionFailed,
    ] {
        let owner = executor.completion_owner(&module, &http(1)).expect("owner");
        owner.protect(
            executor
                .admission
                .breaker()
                .check_at(&key, 6_000)
                .expect("probe"),
        );
        assert!(executor.admission.breaker().check_at(&key, 6_000).is_err());
        owner.select(reason, 500);
        owner.finish();
        assert!(executor.admission.breaker().check_at(&key, 6_000).is_ok());
    }
    let owner = executor.completion_owner(&module, &http(2)).expect("owner");
    owner.protect(
        executor
            .admission
            .breaker()
            .check_at(&key, 6_000)
            .expect("probe"),
    );
    owner.reject(AdmissionRejection::Queue(Refusal::Overloaded));
    assert!(executor.admission.breaker().check_at(&key, 6_000).is_ok());
    executor.shutdown_blocking();
}

/// Stands in for a host assertion firing during a slice.
struct PanicsOnDispatch {
    first: Option<Box<dyn isoplane_sandbox::wasm_sandbox::testing::StoreBackend + Send>>,
    end_clock_unavailable: bool,
}

#[derive(Clone, Copy)]
enum FaultPoint {
    EndClock,
    AcquireIo,
    Dispatch,
    Wake,
    AcquireError,
    AcquirePanic,
}

impl isoplane_sandbox::wasm_sandbox::testing::StoreBackend for PanicsOnDispatch {
    fn enter(
        &mut self,
        entry: SliceEntry<'_>,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> isoplane_sandbox::wasm_sandbox::SliceReport {
        if !matches!(entry, SliceEntry::Start(_)) {
            panic!("a host assertion fired underneath a wake");
        }
        if let Some(first) = &mut self.first {
            let mut outcome = first.enter(entry, budget, started_ns);
            if self.end_clock_unavailable {
                outcome.occupancy_ns = 0;
                outcome.occupancy_measurement =
                    isoplane_sandbox::wasm_sandbox::Metering::Incomplete;
            }
            return outcome;
        }
        panic!("a host assertion fired underneath a dispatch");
    }
    fn gc_hint(&mut self, _p: u8) -> isoplane_sandbox::wasm_sandbox::SliceReport {
        unreachable!("dispatch tests do not run the preparation GC hint")
    }
    fn is_parked(&self) -> bool {
        self.first
            .as_ref()
            .is_some_and(|instance| instance.is_parked())
    }
    fn is_capture_eligible(&self) -> bool {
        self.first
            .as_ref()
            .is_some_and(|instance| instance.is_capture_eligible())
    }
    fn memory(&mut self) -> &mut [u8] {
        &mut []
    }
    fn memory_len(&self) -> usize {
        0
    }
    fn storage_failed(&self) -> bool {
        false
    }
    fn capture_mutable_state(
        &mut self,
    ) -> anyhow::Result<isoplane_sandbox::wasm_sandbox::testing::CapturedState> {
        Ok(Default::default())
    }
    fn restore_mutable_state(
        &mut self,
        _i: &isoplane_sandbox::wasm_sandbox::testing::CapturedState,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

struct PanicActivator {
    module: Revision,
    fault: FaultPoint,
}

impl InstanceSource for PanicActivator {
    fn module(&self) -> &Revision {
        &self.module
    }
    fn activate(
        &self,
        _b: Box<dyn isoplane_sandbox::wasm_sandbox::testing::PlatformServices>,
    ) -> anyhow::Result<Box<dyn isoplane_sandbox::wasm_sandbox::testing::StoreBackend + Send>> {
        let first = match self.fault {
            FaultPoint::AcquireIo => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "private activation detail",
                )
                .into())
            }
            FaultPoint::EndClock => Some(FakeActivator::new(FakeBehaviour::done()).activate(_b)?),
            FaultPoint::AcquireError => {
                return Err(
                    isoplane_sandbox::wasm_sandbox::testing::ReloadedTemplateDiffers {
                        module: self.module.clone(),
                    }
                    .into(),
                )
            }
            FaultPoint::AcquirePanic => panic!("controlled activation panic"),
            FaultPoint::Dispatch => None,
            FaultPoint::Wake => {
                let mut behaviour = FakeBehaviour::program([Step::Park {
                    imports: vec![("clock_deadline_in", 0)],
                }]);
                behaviour.slice_occupancy = Some(Duration::from_nanos(11));
                Some(FakeActivator::new(behaviour).activate(_b)?)
            }
        };
        Ok(Box::new(PanicsOnDispatch {
            first,
            end_clock_unavailable: matches!(self.fault, FaultPoint::EndClock),
        }))
    }
}

pub(in crate::execution_engine) fn panic_activator(module: Revision) -> Arc<dyn InstanceSource> {
    Arc::new(PanicActivator {
        module,
        fault: FaultPoint::Dispatch,
    })
}

#[test]
fn completion_events_keep_queue_and_park_wall_separate_from_hot_occupancy() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        reactor_threads: 1,
        ..crate::fakes::execution_config("completion-clock")
    });
    let (release_reactor, released) = std::sync::mpsc::channel::<()>();
    let (holding, reactor_held) = std::sync::mpsc::sync_channel(0);
    executor.reactor().spawn(async move {
        holding.send(()).expect("the test waits for the hold");
        released
            .recv()
            .expect_err("the hold ends when the test drops its sender");
    });
    reactor_held
        .recv_timeout(Duration::from_secs(10))
        .expect("the reactor's one thread is held");
    let now = Arc::new(AtomicU64::new(100));
    let clock = now.clone();
    let mut behaviour = FakeBehaviour::program([
        Step::Park {
            imports: vec![("clock_deadline_in", 600_000)],
        },
        Step::Park {
            imports: vec![("clock_deadline_in", 600_000)],
        },
        Step::Done {
            status: 200,
            body: vec![],
        },
    ]);
    behaviour.slice_occupancy = Some(Duration::from_nanos(11));
    let events = Events::new("completion-clock");
    let module = app(&executor, events.app(), behaviour);
    executor
        .lifecycle
        .current(&module)
        .unwrap()
        .accounting()
        .use_clock(move || Some(clock.load(Ordering::SeqCst)));
    let rx = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(42),
        )
        .expect("admitted");
    now.store(200, Ordering::SeqCst);
    let Visit::Dispatch(job) = executor.scheduler.ready().pop(0).expect("queued dispatch") else {
        panic!("expected dispatch");
    };
    executor.scheduler.run_dispatch(*job);
    assert!(
        events.records().is_empty(),
        "a parked slice is not dispatch completion"
    );
    let slot = executor
        .slot(executor.resident_ids()[0])
        .expect("parked owner");
    for end in [400, 900] {
        now.store(end, Ordering::SeqCst);
        let future = executor
            .futures()
            .live_guest_future_ids()
            .into_iter()
            .next()
            .expect("owned timer");
        executor.complete_future(
            future,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
        executor.scheduler.run_queued_wake(&slot);
        if end == 400 {
            assert!(
                events.records().is_empty(),
                "a second park must retain the original event owner"
            );
        }
    }
    let response = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("completed response");
    let records = events.completed(1);
    assert_eq!(
        records.len(),
        1,
        "all hot slices must produce one terminal event"
    );
    assert_eq!(
        records[0]["slice_occupancy_ns"], 33,
        "each prescribed hot slice must contribute occupancy exactly once"
    );
    assert_eq!(
        records[0]["slices"], 3,
        "the completion must span both parks"
    );
    assert_eq!(
        records[0]["total_wall_ns"], 800,
        "total wall must include queueing and both parked intervals from original admission"
    );
    assert!(
        response.occupancy_ns >= 33,
        "the response retains all slice usage"
    );
    assert_eq!(
        executor.meters(&module).expect("meters").occupancy_ns(),
        records[0]["occupancy_ns"]
            .as_u64()
            .expect("total occupancy"),
        "canonical reporting must not double-count slices"
    );
    drop(release_reactor);
    executor.shutdown_blocking();
}

#[test]
fn a_parked_dispatch_completes_once_as_a_guest_trap_only_when_it_trapped() {
    for (terminal, latched, trapped) in [
        (Step::Terminal(PollStatus::Failed), false, false),
        (Step::Terminal(PollStatus::Cancelled), false, false),
        (Step::BudgetExit { overage_ns: 1 }, false, false),
        (Step::HardKill, false, false),
        (Step::Trap(TrapCode::Panic), false, true),
        (
            Step::Done {
                status: 200,
                body: vec![],
            },
            true,
            true,
        ),
    ] {
        let events = Events::new("tenant-completion");
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("tenant-completion")
        });
        let module = app(
            &executor,
            events.app(),
            FakeBehaviour::program([
                Step::Park {
                    imports: vec![("clock_deadline_in", 600_000)],
                },
                terminal,
            ]),
        );
        let response = executor
            .submit(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(1),
            )
            .expect("admission");
        let Visit::Dispatch(job) = executor.scheduler.ready().pop(0).expect("initial slice") else {
            panic!("initial dispatch job");
        };
        executor.scheduler.run_dispatch(*job);
        let slot = executor
            .slot(executor.resident_ids()[0])
            .expect("parked instance");
        if latched {
            slot.scopes().latch_trap(TrapCode::CapabilityViolation);
        }
        let future = executor.futures().live_guest_future_ids()[0];
        executor.complete_future(
            future,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
        );
        executor.scheduler.run_queued_wake(&slot);
        let result = response
            .recv_timeout(Duration::from_secs(10))
            .expect("final response");
        let outcomes: Vec<_> = events
            .completed(1)
            .iter()
            .map(|record| record["outcome"] == "guest_trap")
            .collect();
        assert_eq!(
            outcomes,
            [trapped],
            "one completion with the dispatch's final trap classification: {result:?}"
        );
        executor.shutdown_blocking();
    }
}

#[test]
fn unavailable_admission_clock_is_reported_as_missing_total_wall() {
    let executor = executor(ExecutionConfig {
        exec_threads: 1,
        ..crate::fakes::execution_config("completion-no-clock")
    });
    let events = Events::new("completion-no-clock");
    let module = app(&executor, events.app(), FakeBehaviour::done());
    executor
        .lifecycle
        .current(&module)
        .unwrap()
        .accounting()
        .use_clock(|| None);
    executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
            Duration::from_secs(10),
        )
        .expect("completed");
    executor.shutdown_blocking();
    let records = events.completed(1);
    assert_eq!(
        records.len(),
        1,
        "missing time must not erase the dispatch outcome"
    );
    assert_eq!(
        records[0]["total_wall_complete"], false,
        "an unreadable clock is not a measured zero"
    );
    assert!(
        !records[0].contains_key("total_wall_ns"),
        "unavailable total wall must remain absent"
    );
}

#[test]
fn registration_refuses_missing_tenant_identity_before_guest_execution() {
    let executor = executor(crate::fakes::execution_config("completion-no-identity"));
    let result = executor.register_module(
        " ",
        Arc::new(FakeActivator::new(FakeBehaviour::done())),
        manifest("missing-owner"),
    );
    assert!(
        result.is_err(),
        "a dispatch must never inherit default or blank tenant identity"
    );
    assert!(
        executor.resident_ids().is_empty(),
        "missing identity must fail before activation"
    );
    executor.shutdown_blocking();
}

fn recorded_fault(
    fault: FaultPoint,
) -> (
    InvocationReply,
    Vec<serde_json::Map<String, serde_json::Value>>,
) {
    let executor = executor(ExecutionConfig {
        exec_threads: 1,
        ..crate::fakes::execution_config("recorded-fault")
    });
    let events = Events::new("recorded-fault");
    let module = Revision::new(events.app(), "v1");
    executor
        .register_module(
            "acme",
            Arc::new(PanicActivator {
                module: module.clone(),
                fault,
            }),
            manifest(&module.app),
        )
        .expect("register fault fixture");
    let result = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(7),
            Duration::from_secs(10),
        )
        .expect("every handled fault must answer its caller");
    assert!(
        wait_for(
            || !executor.instances.occupied(result.instance),
            Duration::from_secs(10)
        ),
        "fault finalization must release the active owner before shutdown"
    );
    assert!(
        executor.futures().live_guest_future_ids().is_empty(),
        "terminal fault cleanup must release owned futures before shutdown"
    );
    executor.shutdown_blocking();
    (result, events.completed(1))
}

#[test]
fn an_acquisition_error_emits_one_attributed_completion_without_an_instance() {
    let (result, records) = recorded_fault(FaultPoint::AcquireError);
    assert_eq!(
        result.status, 500,
        "activation refusal must fail the dispatch"
    );
    assert_eq!(
        records.len(),
        1,
        "activation refusal must have one completion owner"
    );
    assert_eq!(
        records[0]["outcome"], "acquisition_failed",
        "activation failure must remain distinct from a guest trap"
    );
    assert_eq!(records[0]["acquisition_operation"], "activate_instance");
    assert_eq!(records[0]["error_kind"], "reloaded_template_differs");
    assert_eq!(records[0]["error_classification_complete"], true);
    assert_eq!(
        records[0]["tenant"], "acme",
        "identity must survive failure before slot acquisition"
    );
    assert!(
        !records[0].contains_key("instance"),
        "no acquired instance means absent identity, never instance zero"
    );
}

#[test]
fn an_acquisition_panic_is_contained_and_completes_before_a_slot_exists() {
    let (result, records) = recorded_fault(FaultPoint::AcquirePanic);
    assert_eq!(
        result.status, 500,
        "a caught activation panic must answer the caller"
    );
    assert_eq!(
        records.len(),
        1,
        "activation panic must emit exactly one completion"
    );
    assert_eq!(
        records[0]["outcome"], "host_panic",
        "the owning boundary must report caught unwinding"
    );
    assert_eq!(
        records[0]["occupancy_complete"], true,
        "no slice ran before activation failed"
    );
    assert!(
        !records[0].contains_key("instance"),
        "an activation panic cannot invent an instance identity"
    );
}

#[test]
fn a_wake_panic_preserves_prior_slice_occupancy_and_marks_the_interrupted_slice_incomplete() {
    let (result, records) = recorded_fault(FaultPoint::Wake);
    assert!(
        result.occupancy_ns >= 11,
        "panic response preserves prior slice usage"
    );
    assert_eq!(
        records.len(),
        1,
        "park and caught wake panic must share a completion owner"
    );
    assert_eq!(
        records[0]["slice_occupancy_ns"], 11,
        "the canonical occupancy floor must retain the first slice"
    );
    assert_eq!(
        records[0]["occupancy_complete"], false,
        "the interrupted wake cannot be reported as a complete zero"
    );
    assert_eq!(
        records[0]["slice_wall_complete"], false,
        "the interrupted interval must also mark hot wall incomplete"
    );
    assert_eq!(
        records[0]["outcome"], "host_panic",
        "the terminal reason is the caught wake fault"
    );
}

fn real_completion_engine(
    events: &Events,
    wasm: Vec<u8>,
    slice_wall_ms_cap: u32,
) -> (Arc<ExecutionEngine>, Revision) {
    let engine = Arc::new(
        isoplane_sandbox::wasm_sandbox::WasmSandbox::new(
            isoplane_sandbox::wasm_sandbox::SandboxProfile {
                pooling: false,
                max_memory_bytes: 2 * isoplane_contracts::guest::WASM_PAGE_SIZE as u64,
                ..Default::default()
            },
        )
        .expect("real completion engine"),
    );
    let module = Revision::new(events.app(), "v1");
    let activator = Arc::new(
        engine
            .load_template(&wasm)
            .map(|template| {
                isoplane_sandbox::wasm_sandbox::testing::ActivationImage::new(
                    engine,
                    template,
                    module.clone(),
                )
            })
            .expect("real completion guest"),
    );
    let executor = executor(ExecutionConfig {
        exec_threads: 1,
        slice_wall_ms_cap,
        ..crate::fakes::execution_config("real-completion")
    });
    executor
        .register_module("acme", activator, manifest(&module.app))
        .expect("register real engine");
    (executor, module)
}

fn real_completion_wasm(imports: &str, data: &str, body: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module {imports} {WAT_DISPATCH_ID}
        (memory (export "memory") 2 2) {data}
            (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 4096)
            (func (export "isoplane_handle") (param i32 i32) (result i64) {body})
            (func (export "isoplane_wake") (param i64 i32 i32) (result i64) unreachable))"#
    ))
    .expect("real completion WAT")
}

fn real_completion_outcome(
    body: &str,
    occupancy_ms: u32,
    slice_wall_ms_cap: u32,
) -> serde_json::Map<String, serde_json::Value> {
    let events = Events::new("real-completion");
    let (executor, module) = real_completion_engine(
        &events,
        real_completion_wasm("", "", body),
        slice_wall_ms_cap,
    );
    let record = DispatchRecord {
        occupancy_budget_ms: occupancy_ms,
        ..http(123)
    };
    executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            record,
            Duration::from_secs(10),
        )
        .expect("real engine dispatch must end");
    executor.shutdown_blocking();
    let records = events.completed(1);
    assert_eq!(
        records.len(),
        1,
        "one real guest dispatch must emit exactly one canonical completion"
    );
    assert_eq!(
        records[0]["tenant"], "acme",
        "engine outcomes must carry established ownership"
    );
    assert_eq!(
        records[0]["dispatch_id"], 123,
        "the caller's correlation ID must survive execution"
    );
    records.into_iter().next().expect("the asserted completion")
}

#[test]
fn real_guest_success_has_one_canonical_completion() {
    let event = real_completion_outcome(
        "i64.const 0",
        1000,
        ExecutionConfig::default().slice_wall_ms_cap,
    );
    assert_eq!(
        event["outcome"], "success",
        "a normal empty-stack return must complete successfully"
    );
    assert_eq!(
        event["occupancy_complete"], true,
        "the real slice must have a complete occupancy reading"
    );
}

#[test]
fn real_guest_trap_has_one_canonical_failure() {
    let event = real_completion_outcome(
        "unreachable",
        1000,
        ExecutionConfig::default().slice_wall_ms_cap,
    );
    assert_eq!(
        event["outcome"], "guest_trap",
        "a sandbox trap must be recorded at the terminal boundary"
    );
}

#[test]
fn real_occupancy_hard_kill_is_distinct_from_the_execution_wall_backstop() {
    let event = real_completion_outcome(
        "(loop br 0) unreachable",
        0,
        ExecutionConfig::default().slice_wall_ms_cap,
    );
    assert_eq!(
        event["outcome"], "occupancy_limit",
        "the real occupancy hard guard must preserve its typed reason"
    );
    assert_eq!(
        event["status"], 503,
        "budget exhaustion must fail the dispatch"
    );
}

#[test]
fn a_real_zero_budget_dispatch_has_one_budget_completion() {
    let event = real_completion_outcome(
        "i64.const 0",
        0,
        ExecutionConfig::default().slice_wall_ms_cap,
    );
    assert_eq!(
        event["outcome"], "occupancy_limit",
        "returning at the zero occupancy budget is a clean budget outcome"
    );
    assert_eq!(
        event["status"], 503,
        "clean unwinding must not turn budget exhaustion into success"
    );
}

#[test]
fn real_zero_wall_backstop_reports_execution_wall_limit() {
    let event = real_completion_outcome("(loop br 0) unreachable", 1000, 0);
    assert_eq!(
        event["outcome"], "execution_wall_limit",
        "a wall backstop must never be relabelled occupancy exhaustion"
    );
    assert_eq!(
        event["slice_wall_cap_ns"], 0,
        "the event must carry the configured bound that fired"
    );
}

async fn ended_real_guest_response(transport_failure: bool) {
    let head = postcard::to_allocvec(&isoplane_contracts::guest::invocation::ResponseHead {
        status: 200,
        headers: vec![],
        body: b"open".to_vec(),
        streaming: true,
    })
    .expect("response contract");
    let encoded = isoplane_test_support::wat_bytes(&head);
    let wasm = real_completion_wasm(
            r#"(import "isoplane" "resp_new" (func $response (param i32 i32 i64) (result i32)))
            (import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))"#,
            &format!(r#"(data (i32.const 1024) "{encoded}")"#),
            &format!("(drop (call $response (i32.const 1024) (i32.const {}) (call $dispatch_id (local.get 0)))) (drop (call $timer (i64.const 600000))) i64.const 1", head.len()));
    let events = Events::new("real-response");
    let (executor, module) =
        real_completion_engine(&events, wasm, ExecutionConfig::default().slice_wall_ms_cap);
    let stream = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1);
    let task = {
        let executor = executor.clone();
        let module = module.clone();
        let stream = stream.clone();
        tokio::task::spawn_blocking(move || {
            executor.dispatch_with_stream(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(19),
                Duration::from_secs(10),
                Some(stream),
            )
        })
    };
    let exchange = stream.exchange().await.expect("real response headers");
    assert!(
        events.records().is_empty(),
        "response headers must not complete a streaming dispatch"
    );
    if transport_failure {
        stream.fail("controlled transport failure".into());
    }
    drop(exchange);
    let result = task
        .await
        .expect("dispatch task")
        .expect("request cancelled at host boundary");
    assert_eq!(
        result.status,
        if transport_failure { 502 } else { 499 },
        "the terminal transport producer must determine the response status"
    );
    // The client is answered at once; the dispatch ends when its guest stops.
    let records = events.completed(1);
    executor.shutdown_blocking();
    assert_eq!(
        records.len(),
        1,
        "late response writer cleanup must not duplicate cancellation completion"
    );
    assert_eq!(
        records[0]["outcome"],
        if transport_failure {
            "transport_failure"
        } else {
            "request_cancelled"
        },
        "the terminal transport producer must determine the completion outcome"
    );
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "request cancellation must remove the unused timer wake"
    );
}

#[test]
fn shutdown_completes_accepted_queued_work_without_inventing_an_instance() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        queue_depth_per_worker: 1,
        ..crate::fakes::execution_config("queued-stop")
    });
    let events = Events::new("queued-stop");
    let module = app(&executor, events.app(), FakeBehaviour::done());
    let response = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(301),
        )
        .expect("the first dispatch is accepted");
    assert_eq!(
        executor
            .submit(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(302)
            )
            .expect("the second dispatch is submitted")
            .try_recv()
            .expect("a shed dispatch is answered at admission")
            .trap
            .as_deref(),
        Some("shed"),
        "the second dispatch must exercise rejected admission"
    );
    assert!(
        events.records().is_empty(),
        "admission refusal must not fabricate a completed dispatch"
    );
    executor.shutdown_blocking();
    assert_eq!(
        response
            .recv_timeout(Duration::from_secs(10))
            .expect("queued cancellation answer")
            .status,
        503,
        "accepted queued work must not be abandoned on stop"
    );
    let records = events.completed(1);
    assert_eq!(
        records.len(),
        1,
        "only accepted queued work gets a terminal dispatch record"
    );
    assert_eq!(
        records[0]["dispatch_id"], 301,
        "the accepted owner must survive queue shutdown"
    );
    assert_eq!(
        records[0]["outcome"], "cell_stopped",
        "orderly stop must name the cancellation source"
    );
    assert!(
        !records[0].contains_key("instance"),
        "queued cancellation must not invent instance zero"
    );
}

#[test]
fn rejecting_a_requeued_dispatch_emits_one_completion() {
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("requeue-refused")
    });
    let events = Events::new("requeue-refused");
    let module = app(&executor, events.app(), FakeBehaviour::done());
    let response = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(301),
        )
        .expect("initial admission");
    let Some(crate::execution_engine::scheduling::Visit::Dispatch(job)) =
        executor.scheduler.ready().pop(0)
    else {
        panic!("queued request");
    };
    executor.scheduler.ready().job_done(0);
    executor.scheduler.close();
    executor.scheduler.return_unstarted(job);
    assert_eq!(response.recv().expect("refusal").status, 503);
    let records = events.records();
    assert_eq!(records.len(), 1, "admitted work needs a final outcome");
    assert_eq!(records[0]["outcome"], "cell_stopped");
    assert_eq!(records[0]["dispatch_id"], 301);
    executor.shutdown_blocking();
    assert_eq!(events.records().len(), 1);
}

#[test]
fn shutdown_ends_parked_owners_and_late_futures_cannot_complete_them_again() {
    let events = Events::new("parked-stop");
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("parked-stop")
    });
    let module = app(
        &executor,
        events.app(),
        FakeBehaviour::program([Step::Park {
            imports: vec![("clock_deadline_in", 600_000)],
        }]),
    );
    let response = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(303),
        )
        .expect("accepted");
    let Visit::Dispatch(job) = executor.scheduler.ready().pop(0).expect("queued owner") else {
        panic!("expected dispatch");
    };
    executor.scheduler.run_dispatch(*job);
    let future = executor.futures().live_guest_future_ids()[0];
    assert!(
        events.records().is_empty(),
        "parking retains the completion owner"
    );
    executor.shutdown_blocking();
    assert_eq!(
        response
            .recv_timeout(Duration::from_secs(10))
            .expect("parked cancellation response")
            .status,
        503,
        "shutdown must answer its parked requester"
    );
    executor.complete_future(
        future,
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
    );
    assert_eq!(
        events.completed(1).len(),
        1,
        "a late timer completion cannot duplicate orderly cancellation"
    );
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "shutdown cannot leave owned reactor work running"
    );
}

#[test]
fn a_worker_that_loses_its_cell_still_finalizes_accepted_queued_owners() {
    let events = Events::new("lost-executor");
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("lost-executor")
    });
    let module = app(&executor, events.app(), FakeBehaviour::done());
    let response = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(304),
        )
        .expect("accepted");
    executor.scheduler.close();
    SliceScheduler::exec_loop(Weak::new(), executor.scheduler.ready().clone(), 0);
    assert_eq!(
        response
            .recv_timeout(Duration::from_secs(10))
            .expect("weak owner cancellation response")
            .status,
        503,
        "weak ExecutionEngine loss must not abandon an accepted caller"
    );
    executor.shutdown_blocking();
    assert_eq!(
        events.completed(1).len(),
        1,
        "the weak-executor branch must emit one terminal record"
    );
}

#[test]
fn an_unavailable_engine_endpoint_cannot_report_complete_zero_dispatch_occupancy() {
    let (result, records) = recorded_fault(FaultPoint::EndClock);
    assert_eq!(
        result.occupancy_ns, 0,
        "a failed endpoint can return only the known occupancy floor"
    );
    assert_eq!(
        records.len(),
        1,
        "measurement failure cannot erase terminal completion"
    );
    assert_eq!(
        records[0]["occupancy_complete"], false,
        "the host must consume engine measurement validity rather than certify a complete zero"
    );
    assert_eq!(
        records[0]["occupancy_scope"], "dispatch_slices_and_reactor_polls",
        "occupancy completeness must name its measured scope"
    );
    assert_eq!(
        records[0]["activation_occupancy_included"], false,
        "activation usage remains outside the slice meter"
    );
}

#[test]
fn activation_io_errors_keep_safe_typed_context_without_raw_error_text() {
    let (_, records) = recorded_fault(FaultPoint::AcquireIo);
    assert_eq!(
        records.len(),
        1,
        "the acquisition error must have one canonical record"
    );
    assert_eq!(
        records[0]["error_kind"], "host_io",
        "typed I/O errors must retain their category"
    );
    assert_eq!(
        records[0]["io_kind"], "NotFound",
        "the canonical record must explain the typed acquisition refusal"
    );
    assert_eq!(
        records[0]["error_classification_complete"], true,
        "the I/O kind was established without parsing message text"
    );
    assert!(
        !serde_json::to_string(&records)
            .expect("event JSON")
            .contains("private activation detail"),
        "completion events must not copy arbitrary activation error text"
    );
}

#[test]
fn a_discarded_wake_ends_its_owned_dispatch() {
    let events = Events::new("refused-wake");
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("refused-wake")
    });
    let module = app(
        &executor,
        events.app(),
        FakeBehaviour::program([Step::Park {
            imports: vec![("clock_deadline_in", 600_000)],
        }]),
    );
    let response = executor
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(401),
        )
        .expect("accepted dispatch");
    let Visit::Dispatch(job) = executor.scheduler.ready().pop(0).expect("queued dispatch") else {
        panic!("expected dispatch");
    };
    executor.scheduler.run_dispatch(*job);
    let slot = executor
        .slot(executor.resident_ids()[0])
        .expect("parked slot");
    let measured_occupancy_ns = executor
        .instances
        .first_active(slot.id(), |dispatch| dispatch.usage().occupancy_ns)
        .expect("active owner usage");
    slot.discard();
    executor.scheduler.queue_wake(slot.clone());
    executor.scheduler.run_queued_wake(&slot);
    let result = response
        .recv_timeout(Duration::from_secs(10))
        .expect("refused wake answer");
    assert_eq!(
        result.status, 503,
        "terminal entry refusal must answer the parked requester"
    );
    assert!(
        result.occupancy_ns >= measured_occupancy_ns,
        "entry refusal preserves usage, including any reactor work completed since parking"
    );
    assert!(
        !executor.instances.occupied(slot.id()),
        "terminal refusal must remove its active owner"
    );
    assert_eq!(
        executor.futures().live_futures(),
        0,
        "terminal refusal must release owned timers"
    );
    executor.scheduler.queue_wake(slot.clone());
    executor.scheduler.run_queued_wake(&slot);
    let records = events.completed(1);
    assert_eq!(
        records.len(),
        1,
        "late wakes must not duplicate entry refusal"
    );
    assert_eq!(
        records[0]["outcome"], "entry_refused",
        "entry refusal must name the terminal boundary"
    );
    executor.shutdown_blocking();
}

#[tokio::test]
async fn dropping_a_real_guest_response_emits_one_cancelled_completion() {
    ended_real_guest_response(false).await;
}

#[tokio::test]
async fn a_real_guest_response_transport_failure_emits_one_failed_completion() {
    ended_real_guest_response(true).await;
}

#[test]
fn a_clock_entry_refusal_reports_no_guest_execution() {
    let events = Events::new("start-clock");
    let engine = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("start-clock")
    });
    let module = app(&engine, events.app(), FakeBehaviour::done());
    let response = engine
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(8),
        )
        .expect("accepted");
    let Visit::Dispatch(start) = engine.scheduler.ready().pop(0).expect("start") else {
        panic!("no dispatch");
    };
    let owner = start.owner().clone();
    isoplane_sandbox::wasm_sandbox::testing::with_clock_failure(0, || {
        engine.scheduler.run_dispatch(*start)
    });
    let result = response.try_recv().expect("clock refusal");
    assert_eq!(result.status, 500);
    assert_eq!(
        owner.usage().slices,
        0,
        "even a fake backend must never see the payload"
    );
    assert!(engine.resident_ids().is_empty());
    assert_eq!(engine.futures().live_futures(), 0);
    engine.shutdown_blocking();
    let records = events.completed(1);
    assert_eq!(
        records.len(),
        1,
        "clock refusal must finalize its accepted owner once"
    );
    assert_eq!(
        records[0]["outcome"], "occupancy_clock_unavailable",
        "the typed clock refusal must survive host classification"
    );
    assert_eq!(
        records[0]["occupancy_ns"], 0,
        "refusal before guest entry has no slice occupancy"
    );
    assert_eq!(
        records[0]["occupancy_complete"], true,
        "known absence of a slice is distinct from missing measurement"
    );
    assert_eq!(
        result.occupancy_ns, 0,
        "the caller and event must share known slice usage"
    );
}

#[test]
fn completion_waits_for_the_active_poll_but_not_transferred_operations_or_children() {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    let executor = executor(ExecutionConfig {
        exec_threads: 0,
        ..crate::fakes::execution_config("final-reactor-poll")
    });
    let events = Events::new("final-reactor-poll");
    let module = app(&executor, events.app(), FakeBehaviour::done());
    let owner = executor
        .completion_owner(&module, &http(1))
        .expect("completion owner");
    let meters = executor.meters(&module).expect("tenant meters");
    let attribution = crate::execution_engine::accounting::reactor::Attribution::default();
    let observer: Arc<dyn crate::execution_engine::accounting::reactor::Observer> = owner.clone();
    attribution.set(&observer);
    let task = crate::execution_engine::accounting::reactor::TaskUsage::new(
        meters.clone(),
        attribution.clone(),
    );
    let pool = Arc::new(crate::execution_engine::background::BackgroundWork::new(
        InstanceId::issue().unwrap(),
        None,
        Default::default(),
    ));
    let background: Arc<dyn crate::execution_engine::accounting::reactor::Observer> = pool.clone();
    let mut child = None;
    let mut future = Box::pin(task.measure(async {
        child = Some(Box::pin(isoplane_sandbox::wasm_sandbox::task::inherit(
            std::future::pending(),
        )));
        attribution.set(&background);
        owner.select(TerminalReason::Success, 200);
        owner.finish();
        assert!(
            events.records().is_empty(),
            "the current reactor poll is not accounted yet"
        );
        std::future::pending::<()>().await;
    }));
    crate::execution_engine::accounting::clock::with_readings([100, 150], || {
        assert_eq!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        );
    });
    let records = events.completed(1);
    assert_eq!(records[0]["occupancy_ns"], 50);
    assert_eq!(records[0]["reactor_occupancy_ns"], 50);
    assert_eq!(records[0]["slice_occupancy_ns"], 0);
    assert_eq!(meters.occupancy_ns(), 50);
    assert_eq!(
        executor.metrics().tenant_occupancy_ns["acme"],
        50,
        "tenant aggregates include the final reactor poll"
    );
    crate::execution_engine::accounting::clock::with_readings([200, 230], || {
        assert_eq!(
            future
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        );
    });
    drop(future);
    let mut child = child.expect("operation spawned a transport child");
    crate::execution_engine::accounting::clock::with_readings([300, 320], || {
        assert_eq!(
            child.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        );
    });
    assert_eq!(
        meters.occupancy_ns(),
        100,
        "later polls remain charged to the application"
    );
    assert_eq!(
        executor.metrics().tenant_occupancy_ns["acme"],
        100,
        "polls after dispatch completion remain visible in tenant aggregates"
    );
    assert_eq!(
        owner.usage().occupancy_ns,
        50,
        "later polls no longer charge the request"
    );
    assert_eq!(
        pool.consumed_ns(),
        50,
        "the instance owns the remaining two polls"
    );
    owner.finish();
    assert_eq!(events.records().len(), 1);
    executor.shutdown_blocking();
}

#[test]
fn completion_retains_the_probe_through_the_final_reactor_poll() {
    use super::super::accounting::reactor::Observer;
    let executor = executor(crate::fakes::execution_config("probe-accounting"));
    let module = app(&executor, "probe-accounting", FakeBehaviour::done());
    let key = RouteKeyId::new(module.clone(), "/".into());
    for now in 0..3 {
        executor
            .admission
            .breaker()
            .check_at(&key, now)
            .unwrap()
            .record_at(RouteOutcome::Killed, now);
    }
    let owner = executor.completion_owner(&module, &http(1)).unwrap();
    owner.protect(executor.admission.breaker().check_at(&key, 6000).unwrap());
    owner.started();
    owner.select(TerminalReason::GuestTrap, 500);
    owner.finish();
    assert!(
        executor.admission.breaker().check_at(&key, 6001).is_err(),
        "pending accounting keeps a probe exclusive"
    );
    owner.finished();
    assert!(
        executor.admission.breaker().check_at(&key, 6002).is_ok(),
        "neutral outcome permits another probe"
    );
    executor.shutdown_blocking();
}

#[test]
fn a_grace_kill_reply_cannot_race_a_retry_ahead_of_the_cooldown() {
    use super::super::accounting::reactor::Observer;
    let executor = executor(ExecutionConfig {
        breaker: RouteBreakerConfig {
            kill_threshold: 1,
            ..Default::default()
        },
        ..crate::fakes::execution_config("grace-feedback")
    });
    let module = app(&executor, "grace-feedback", FakeBehaviour::done());
    let key = RouteKeyId::new(module.clone(), "/".into());
    let owner = executor.completion_owner(&module, &http(9)).unwrap();
    owner.protect(
        executor
            .admission
            .breaker()
            .check_at(&key, wall_millis())
            .unwrap(),
    );
    owner.started();
    owner.select(TerminalReason::CancellationGraceExpired, 503);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    owner.answer(
        &tx.into(),
        owner.failure_result(503, "cancellation_grace_expired"),
    );
    owner.finish();
    assert!(
        matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
        "the caller cannot retry until the last poll settles"
    );
    owner.finished();
    assert_eq!(rx.try_recv().unwrap().status, 503);
    assert_eq!(
        executor
            .admission
            .breaker()
            .check_at(&key, wall_millis())
            .err(),
        Some(Refusal::BreakerOpen)
    );
    executor.shutdown_blocking();
}

#[test]
fn a_late_signal_cannot_reclassify_an_owner_waiting_for_the_last_poll() {
    use super::super::accounting::reactor::Observer;
    let engine = executor(crate::fakes::execution_config("settled"));
    let module = app(&engine, "settled", FakeBehaviour::done());
    let owner = engine.completion_owner(&module, &http(7)).unwrap();
    owner.started();
    owner.select(TerminalReason::RequestFailed, 500);
    owner.finish();
    owner.select(TerminalReason::Stopped, 503);
    owner.interval(Some(70));
    owner.finished();
    assert_eq!(owner.outcome(), Some(("request_failed", 500)));
    assert_eq!(owner.usage().occupancy_ns, 70);
    engine.shutdown_blocking();
}

#[test]
fn a_provisional_bodyless_reply_cannot_hide_a_later_guest_failure() {
    let engine = executor(crate::fakes::execution_config("early-head"));
    let module = app(&engine, "early-head", FakeBehaviour::done());
    let owner = engine.completion_owner(&module, &http(1)).unwrap();
    owner.select_result(&owner.result(204, vec![], vec![], Completion::Done, None));
    owner.select_result(&owner.failure_result(500, "guest_trap"));
    owner.finish();
    assert_eq!(owner.outcome(), Some(("guest_trap", 500)));
    engine.shutdown_blocking();
}

#[test]
fn an_abort_returns_only_its_safe_classification_to_the_serving_path() {
    let events = Events::new("private-abort");
    let (engine, module) = real_completion_engine(
        &events,
        real_completion_wasm(
            r#"(import "isoplane" "abort" (func $abort (param i32 i32)))"#,
            r#"(data (i32.const 1024) "abort-private")"#,
            "i32.const 1024 i32.const 13 call $abort unreachable",
        ),
        30_000,
    );
    let reply = engine
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(55),
            Duration::from_secs(10),
        )
        .expect("abort is terminal");
    engine.shutdown_blocking();
    assert_eq!(reply.status, 500);
    assert_eq!(reply.trap.as_deref(), Some("guest_panic"));
    assert_eq!(reply.body.as_ref(), b"guest_panic");
    let records = events.completed(1);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["error_kind"], "guest_panic");
    assert!(!serde_json::to_string(&records)
        .unwrap()
        .contains("abort-private"));
}
