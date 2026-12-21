use super::*;
use crate::execution_engine::completion::InvocationReply;
use isoplane_contracts::identity::DispatchId;
use isoplane_contracts::identity::Revision;

use crate::execution_engine::instances::fixtures::{FixturePool, ResidentInstance};

use std::time::{Duration, Instant};

/// The queue never looks inside a job, so the payload is minimal.
fn job() -> Box<UnstartedInvocation> {
    let (tx, _rx) = std::sync::mpsc::sync_channel(1);
    job_on(tx, 1, "test")
}

fn job_on(
    responder: std::sync::mpsc::SyncSender<InvocationReply>,
    dispatch_id: u64,
    app: &str,
) -> Box<UnstartedInvocation> {
    let rec = isoplane_contracts::guest::invocation::GuestDispatch {
        dispatch_id: DispatchId::from_number(dispatch_id),
        kind: isoplane_contracts::guest::invocation::DispatchKind::Http(
            isoplane_contracts::guest::HttpRequest {
                method: "GET".into(),
                url: "/".into(),
                path: "/".into(),
                query: vec![],
                headers: vec![],
            },
        ),
        cancel_future: isoplane_contracts::identity::OperationId::NONE,
        occupancy_budget_ms: 30_000,
        pending_futures_limit: 64,
        now_ms: 0,
    };
    let activator = Arc::new(crate::fakes::FakeActivator::named(
        Revision::new(app, "v1"),
        crate::fakes::FakeBehaviour::done(),
    ));
    let entry = crate::execution_engine::lifecycle::Registration::fixture(
        crate::execution_engine::ExecutionEngine::fixture_image(
            "queue-test",
            activator,
            isoplane_contracts::config::AppManifest {
                guest_memory_bytes: None,
                resource_limits: Default::default(),
                validation_limits: Default::default(),
                name: app.into(),
                bindings: Default::default(),
            },
            isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
                "queue-test",
                Revision::new(app, "v1"),
                Default::default(),
                vec![],
            )
            .unwrap()
            .authorize("queue-test", &Revision::new(app, "v1"))
            .unwrap(),
        ),
    );
    let target = entry
        .target(isoplane_contracts::identity::CodeTier::Fast)
        .pin(Arc::new(()))
        .unwrap();
    let receipt = crate::execution_engine::completion::Receipt::fixture(entry, target).unwrap();
    let completion = crate::execution_engine::completion::InvocationOwner::request(
        &rec,
        isoplane_sandbox::wasm_sandbox::RemainingBudget::default(),
        receipt,
    )
    .expect("queue fixture correlation token");
    Box::new(UnstartedInvocation::fixture(
        rec,
        completion,
        responder.into(),
        Default::default(),
    ))
}

/// One slot is enough for any number of wakes; the queue only moves it.
fn a_slot() -> Arc<ResidentInstance> {
    let pool = FixturePool::new(
        Arc::new(crate::fakes::FakeActivator::new(
            crate::fakes::FakeBehaviour::done(),
        )),
        16,
    );
    let (slot, _) = pool
        .acquire(|id| {
            Arc::new(crate::fakes::instance_ctx(
                id,
                isoplane_contracts::config::Limits::default(),
            ))
        })
        .expect("a slot");
    slot
}

/// A lost wake-up is a thread that never returns, so every join here has
/// a deadline that fails the test rather than hanging it.
pub(super) fn join_before<T>(h: std::thread::JoinHandle<T>, within: Duration, what: &str) -> T {
    let deadline = Instant::now() + within;
    while !h.is_finished() {
        assert!(
            Instant::now() < deadline,
            "{what}: still running after {within:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    h.join().expect("thread panicked")
}

fn await_waiters(q: &ReadyQueue, within: Duration) {
    let deadline = Instant::now() + within;
    let mut state = q.state.lock();
    while state.waiting < q.handoffs.len() {
        let waited = q.waiter_arrived.wait_until(&mut state, deadline);
        assert!(state.waiting == q.handoffs.len() || !waited.timed_out());
    }
}

#[test]
fn a_lane_sheds_the_dispatch_past_its_depth() {
    let q = ReadyQueue::new(4, 1);
    for i in 0..4 {
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
            "job {i} is inside the depth"
        );
    }
    assert!(
        q.push_dispatch(ScheduledInvocation::waiting(job()))
            .is_err(),
        "the fifth dispatch on a lane of depth four must be handed back"
    );
    assert!(
        matches!(q.pop(0), Some(Visit::Dispatch(_))),
        "draining makes room"
    );
    q.job_done(0);
    assert!(
        q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
        "the shed is a depth limit, not a one-way door"
    );
    q.close();
}

#[test]
fn a_wake_is_never_shed() {
    let q = Arc::new(ReadyQueue::new(1, 1));
    assert!(
        q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
        "the one slot"
    );
    assert!(
        q.push_dispatch(ScheduledInvocation::waiting(job()))
            .is_err(),
        "the lane is full"
    );
    let slot = a_slot();
    q.push_wake(&slot.wake_handle());
    assert!(
        matches!(q.pop(0), Some(Visit::Wake(_))),
        "a wake pushed onto a full lane must still be queued, and ahead of the dispatch"
    );
    q.close();
}

#[test]
fn a_newcomer_borrows_a_full_queue_slot_and_receives_the_next_worker() {
    let q = ReadyQueue::new(1, 1);
    assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
    let _running = q.pop(0).unwrap();
    assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
    let newcomer = job_on(std::sync::mpsc::sync_channel(1).0, 1, "new");
    let Ok(Some(displaced)) = q.push_dispatch(ScheduledInvocation::waiting(newcomer)) else {
        panic!("the newcomer must be admitted and the donor identified")
    };
    assert_ne!(displaced.revision().app, "new");
    q.job_done(0);
    let Some(Visit::Dispatch(next)) = q.pop(0) else {
        panic!("missing request");
    };
    assert_eq!(next.revision().app, "new");
}

#[test]
fn a_sole_application_uses_every_worker_and_only_a_waiting_peer_requests_a_handoff() {
    let q = ReadyQueue::new(4, 4);
    for worker in 0..4 {
        assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
        assert!(matches!(q.pop(worker), Some(Visit::Dispatch(_))));
    }
    assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
    assert!(q.state.lock().handoff.is_none());
    let newcomer = job_on(std::sync::mpsc::sync_channel(1).0, 1, "peer");
    assert!(q
        .push_dispatch(ScheduledInvocation::waiting(newcomer))
        .is_ok());
    let worker = q.state.lock().handoff.expect("a contended worker");
    assert_ne!(q.handoffs[worker].deadline(), 0);
    q.job_done(worker);
    assert_eq!(q.handoffs[worker].deadline(), 0);
    let Some(Visit::Dispatch(next)) = q.pop(worker) else {
        panic!("missing peer")
    };
    assert_eq!(next.revision().app, "peer");
    assert!(q.state.lock().handoff.is_none());
}

#[test]
fn a_resumed_wake_yields_to_an_application_with_no_worker() {
    use crate::execution_engine::scheduling::worker_turns::TurnGrant;
    use isoplane_contracts::capacity::CapacityLease;

    let queue = Arc::new(ReadyQueue::new(2, 2));
    let slot = a_slot();
    let submit = |app| {
        let job = job_on(std::sync::mpsc::sync_channel(1).0, 1, app);
        assert!(queue
            .push_dispatch(ScheduledInvocation::waiting(job))
            .is_ok());
    };
    submit(&slot.revision().app);
    let (_active, _first) = queue.take_turn(0).unwrap();

    // A wake for the running application has to await its worker grant.
    assert_eq!(queue.push_wake(&slot.wake_handle()), ScheduleResult::Queued);
    let (Selection::New(work), second) = queue.take_turn(1).unwrap() else {
        panic!("expected a new wake");
    };
    let ticket = queue.defer(work).ok().expect("deferred wake");
    drop(second);
    queue.resume(ticket, Ok(TurnGrant::Wake(CapacityLease::hold(()))));
    submit("idle-peer");
    queue.close();

    let Some(Visit::Dispatch(job)) = queue.pop(1) else {
        panic!("a resumed wake took both workers ahead of the waiting peer");
    };
    assert_eq!(job.revision().app, "idle-peer");
    queue.job_done(1);
    let Some(Visit::Wake(wake)) = queue.pop(1) else {
        panic!("the reserved wake was lost");
    };
    assert_eq!(wake.handle().id(), slot.id());
    queue.job_done(1);
}

#[test]
fn a_signal_preserves_the_ready_record_and_distinguishes_closed_and_stale() {
    use crate::execution_engine::scheduling::notifications::ScheduleNotification;
    let queue = Arc::new(ReadyQueue::new(1, 1));
    let slot = a_slot();
    let (lookup, index) = crate::execution_engine::instances::ResidentLookup::containing(
        slot.clone(),
        job().owner().registration().clone(),
    );
    use crate::execution_engine::state::{BackgroundTurn, ReadyWork};
    let table = Arc::new(crate::execution_engine::PendingOperations::new(1));
    let signal = ScheduleNotification::for_host(
        &queue,
        lookup,
        Arc::new(crate::execution_engine::ExecutionMetrics::new()),
    );
    let id = table.alloc(slot.id(), 1, "timer", 1).unwrap();
    let notice = table.notice(id.into()).unwrap();
    let ready = || ReadyWork::Operation(notice.clone());
    assert_eq!(signal.wake(ready()), ScheduleResult::Stale);
    assert_eq!(queue.depth(), 0);
    table.complete(
        id,
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![1]),
    );
    assert_eq!(signal.wake(ready()), ScheduleResult::Queued);
    assert_eq!(signal.wake(ready()), ScheduleResult::Coalesced);
    assert_eq!(table.take_ready(slot.id()).unwrap().operation.number(), id);
    assert_eq!(signal.wake(ready()), ScheduleResult::Stale);
    assert!(matches!(queue.pop(0), Some(Visit::Wake(_))));
    queue.job_done(0);
    assert_eq!(
        signal.wake(ReadyWork::Background(BackgroundTurn(slot.id()))),
        ScheduleResult::Queued
    );
    assert_eq!(
        signal.wake(ReadyWork::Background(BackgroundTurn(slot.id()))),
        ScheduleResult::Coalesced
    );
    assert_eq!(queue.depth(), 1);
    drop(index);
    assert_eq!(
        signal.wake(ReadyWork::Background(BackgroundTurn(slot.id()))),
        ScheduleResult::Stale
    );
    queue.close();
    assert_eq!(
        signal.wake(ReadyWork::Background(BackgroundTurn(slot.id()))),
        ScheduleResult::Stopped
    );
}

#[test]
fn repeated_wakes_coalesce_into_one_queued_notification() {
    let q = Arc::new(ReadyQueue::new(8, 4));
    let slot = a_slot();
    for _ in 0..400 {
        q.push_wake(&slot.wake_handle());
    }
    assert_eq!(q.depth(), 1);
}

#[test]
fn continued_wakes_requeue_behind_a_waiting_dispatch_without_losing_notifications() {
    let slot = a_slot();
    let q = Arc::new(ReadyQueue::new(8, 1));
    assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
    q.push_wake(&slot.wake_handle());
    assert!(matches!(q.pop(0), Some(Visit::Wake(_))));
    q.push_wake(&slot.wake_handle());
    assert!(matches!(q.pop(0), Some(Visit::Dispatch(_))));
    assert!(matches!(q.pop(0), Some(Visit::Wake(_))));
    assert_eq!(q.depth(), 0);
    q.close();
    q.push_wake(&slot.wake_handle());
    assert!(
        WakeReservation::reserve(&slot.wake_handle()).is_some(),
        "closed queues release reservations"
    );
}

#[test]
fn a_wake_is_popped_before_a_dispatch() {
    let slot = a_slot();
    let q = Arc::new(ReadyQueue::new(8, 1));
    assert!(
        q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
        "the dispatch"
    );
    q.push_wake(&slot.wake_handle());
    assert!(
        matches!(q.pop(0), Some(Visit::Wake(_))),
        "the wake queued second must come out first"
    );
    assert!(
        matches!(q.pop(0), Some(Visit::Dispatch(_))),
        "and the dispatch after it"
    );
    q.close();
}

#[test]
fn closing_the_queue_releases_its_workers() {
    let q = Arc::new(ReadyQueue::new(64, 4));
    let hs: Vec<_> = (0..4)
        .map(|w| {
            let q = q.clone();
            std::thread::spawn(move || q.pop(w))
        })
        .collect();
    await_waiters(&q, Duration::from_secs(10));
    q.close();
    for (w, h) in hs.into_iter().enumerate() {
        assert!(
            join_before(
                h,
                Duration::from_secs(10),
                &format!("worker {w} after close")
            )
            .is_none(),
            "a closed queue returns None"
        );
    }
}

#[test]
fn a_dispatch_admitted_before_the_close_is_still_served() {
    let q = ReadyQueue::new(8, 1);
    assert!(
        q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
        "admitted"
    );
    q.close();
    assert!(
        matches!(q.pop(0), Some(Visit::Dispatch(_))),
        "the close must not strand a dispatch the caller was told was admitted"
    );
    assert!(q.pop(0).is_none(), "and then the lane reports closure");
    assert!(
        q.push_dispatch(ScheduledInvocation::waiting(job()))
            .is_err(),
        "a dispatch after the close is handed back as a shed"
    );
}
