use super::*;
use isoplane_contracts::guest::invocation::INSTANCE_WORK;
use isoplane_contracts::guest::result::FutureError;
use isoplane_sandbox::wasm_sandbox::{OperationError, OperationValue};

#[tokio::test]
async fn reads_wait_for_space_and_release_it_on_delivery_or_cancellation() {
    let table = PendingOperations::new(8);
    let owner = InstanceId::fixture(1);
    let first = table
        .alloc(owner, 1, "req_body_read", 2)
        .expect("first read");
    let second = table
        .alloc(owner, 2, "req_body_read", 2)
        .expect("second read");
    let space = table
        .reserve_read(first.into(), 100)
        .await
        .expect("oversized read is shortened");
    assert_eq!(space.bytes(), 8);
    let waiting = table.reserve_read(second.into(), 8);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    space.complete(Ok(OperationValue {
        bytes: vec![1; 8],
        delivery: None,
    }));
    assert!(
        futures::poll!(&mut waiting).is_pending(),
        "undelivered bytes still occupy space"
    );
    assert_eq!(
        table.take_ready(owner).expect("first result").result,
        ResultRecord::Ok(vec![1; 8])
    );
    let space = waiting.await.expect("delivery admits the next read");
    drop(space);
    let space = table
        .reserve_read(second.into(), 8)
        .await
        .expect("abandoning a read releases its space");
    space.complete(Ok(OperationValue {
        bytes: vec![2; 8],
        delivery: None,
    }));
    let third = table
        .alloc(owner, 3, "req_body_read", 2)
        .expect("third read");
    let waiting = table.reserve_read(third.into(), 8);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    assert!(table.cancel_owned(owner, second.into()));
    let space = waiting
        .await
        .expect("cancelling a result releases its space");
    let fourth = table
        .alloc(owner, 4, "req_body_read", 2)
        .expect("fourth read");
    let waiting = table.reserve_read(fourth.into(), 8);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    table.release_instance(owner);
    assert!(matches!(waiting.await, Err(OperationError::Cancelled)));
    drop(space);
    let denied = PendingOperations::new(0);
    let id = denied
        .alloc(owner, 1, "req_body_read", 1)
        .expect("read entry");
    assert!(matches!(
        denied.reserve_read(id.into(), 8).await,
        Err(OperationError::BufferLimit)
    ));
}

fn table() -> PendingOperations {
    PendingOperations::new(64 * 1024)
}

async fn held_task() -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (started, running) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        started
            .send(())
            .expect("the test must observe reactor work starting");
        held.await
            .expect("the test must release surviving reactor work");
    });
    running.await.expect("the reactor work must start");
    (task, release)
}

async fn assert_cancelled(task: tokio::task::JoinHandle<()>) {
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(30), task)
        .await
        .expect("cancelled reactor work must not hang")
        .expect_err("released ownership must cancel its reactor work");
    assert!(
        outcome.is_cancelled(),
        "reactor work must be cancelled, not panic"
    );
}

#[tokio::test]
async fn delivering_an_externally_completed_future_releases_its_reactor_work() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let id = table
        .alloc(owner, 1, "clock_deadline_in", 8)
        .expect("future allocation");
    let (task, _release) = held_task().await;
    table.attach_task(id, task.abort_handle());
    assert!(
        matches!(table.complete(id, ResultRecord::Ok(vec![])), WakeTarget::Instance(instance) if instance == owner)
    );
    assert_eq!(
        table
            .take_ready(owner)
            .map(|ready| (ready.operation.number(), ready.result)),
        Some((id, ResultRecord::Ok(vec![])))
    );
    assert_cancelled(task).await;
    assert_eq!(table.live_futures(), 0);
}

#[tokio::test]
async fn a_rearmable_wake_ends_with_its_dispatch_without_abandoning_guest_work() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let id = table
        .alloc_rearmable(owner, 1, "poll_call", 8)
        .expect("future allocation");
    let (task, _release) = held_task().await;
    table.attach_task(id, task.abort_handle());
    assert!(
        !table.end_dispatch(owner, 1),
        "a wake the host can re-arm must not count as abandoned guest work"
    );
    assert_cancelled(task).await;
    assert_eq!(
        table.live_futures(),
        0,
        "dispatch teardown must still release the wake's record"
    );
}

#[tokio::test]
async fn ending_a_dispatch_cancels_its_pending_reactor_work() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let id = table
        .alloc(owner, 1, "http_fetch", 8)
        .expect("future allocation");
    let (task, _release) = held_task().await;
    table.attach_task(id, task.abort_handle());
    table.end_dispatch(owner, 1);
    assert_cancelled(task).await;
    assert_eq!(
        table.live_futures(),
        0,
        "dispatch teardown must release the future record"
    );
}

#[tokio::test]
async fn work_attached_after_dispatch_teardown_is_cancelled() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let id = table
        .alloc(owner, 1, "http_fetch", 8)
        .expect("future allocation");
    table.end_dispatch(owner, 1);
    let (task, _release) = held_task().await;
    table.attach_task(id, task.abort_handle());
    assert_cancelled(task).await;
}

#[tokio::test]
async fn instance_death_cancels_its_reactor_work() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let id = table
        .alloc(owner, 1, "http_fetch", 8)
        .expect("future allocation");
    let (task, _release) = held_task().await;
    table.attach_task(id, task.abort_handle());
    table.release_instance(owner);
    assert_cancelled(task).await;
}

#[test]
fn ids_are_never_zero_and_never_reused() {
    let t = table();
    let i = InstanceId::fixture(1);
    let a = t.alloc(i, 1, "clock_deadline_in", 64).expect("alloc");
    let b = t.alloc(i, 1, "clock_deadline_in", 64).expect("alloc");
    assert_ne!(a, INVALID_FUTURE, "0 is reserved for a refused allocation");
    assert_ne!(a, b, "ids are never reused");
}

#[test]
fn an_instance_cannot_cancel_another_instances_reactor_future() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let intruder = InstanceId::fixture(2);
    let id = table
        .alloc(owner, 1, "poll_call", 1)
        .expect("the owner must obtain its future");
    table
        .alloc(intruder, 1, "poll_call", 1)
        .expect("the other instance must have its own ownership record");
    assert!(
        !table.cancel_owned(intruder, OperationId::from(id)),
        "a different instance must not cancel the owner's timer"
    );
    assert_eq!(
        table.pending_total(owner),
        1,
        "a refused cancellation must retain the owner's future"
    );
}

#[test]
fn dropping_a_pending_resource_releases_its_future_budget() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let id = table
        .alloc(owner, 1, "poll_call", 1)
        .expect("the timer must allocate its future");
    assert!(
        table.cancel_owned(owner, OperationId::from(id)),
        "the owner must cancel its pending timer"
    );
    assert_eq!(
        table.pending_total(owner),
        0,
        "a dropped timer must leave no pending work"
    );
    assert!(
        table.alloc(owner, 1, "poll_call", 1).is_ok(),
        "a dropped timer must release its pending-future slot"
    );
    assert_eq!(
        table.complete(id, ResultRecord::Ok(Vec::new())),
        WakeTarget::Orphan,
        "a completion racing disposal must not wake the guest"
    );
}

#[test]
fn dropping_a_ready_resource_removes_its_queued_notification() {
    let table = table();
    let owner = InstanceId::fixture(1);
    let id = table
        .alloc(owner, 1, "poll_call", 1)
        .expect("the timer must allocate its future");
    table.complete(id, ResultRecord::Ok(Vec::new()));
    assert!(
        table.cancel_owned(owner, OperationId::from(id)),
        "the owner must release its completed resource"
    );
    assert!(
        table.take_ready(owner).is_none(),
        "a dropped resource must not leave a stale wake notification"
    );
}

#[test]
fn pending_cap_is_enforced_per_dispatch() {
    let t = table();
    let i = InstanceId::fixture(1);
    let limit = 6;
    for n in 0..limit {
        assert!(
            t.alloc(i, 7, "clock_deadline_in", limit).is_ok(),
            "alloc {n} refused early"
        );
    }
    let err = t
        .alloc(i, 7, "clock_deadline_in", limit)
        .expect_err("the seventh future is over the cap");
    assert_eq!(
        err,
        OperationLimit {
            scope: PendingCapScope::Dispatch,
            limit: 6,
            outstanding: 6
        },
        "the refusal names the cap and the count"
    );
    let continuation = t.alloc_slice_request(i, 7);
    assert_eq!(t.alloc_slice_request(i, 7), continuation);
    t.complete(continuation, ResultRecord::Ok(Vec::new()));
    assert_eq!(t.alloc_slice_request(i, 7), continuation);
    let cancellation = t.alloc_cancellation(i, 7);
    t.complete(cancellation, ResultRecord::Err(FutureError::Cancelled));
    assert_eq!(
        t.alloc(i, 7, "clock_deadline_in", limit),
        Err(err),
        "control completions do not free guest operation capacity"
    );
    assert_eq!(
        t.take_ready(i).expect("continuation").operation.number(),
        continuation
    );
    assert_eq!(
        t.take_ready(i).expect("cancellation").operation.number(),
        cancellation
    );
    assert_eq!(t.finish_retaining(i, 7), limit as usize);
    assert!(!t.has_ready(i));
    assert!(
        t.alloc(i, 8, "clock_deadline_in", limit).is_ok(),
        "another dispatch on the same instance has its own cap"
    );
}

#[test]
fn completing_a_future_frees_cap_headroom() {
    let t = table();
    let i = InstanceId::fixture(1);
    let mut ids = Vec::new();
    for _ in 0..6 {
        ids.push(t.alloc(i, 1, "clock_deadline_in", 6).expect("alloc"));
    }
    assert!(
        t.alloc(i, 1, "clock_deadline_in", 6).is_err(),
        "the cap is reached"
    );
    t.complete(ids[0], ResultRecord::Ok(vec![1]));
    assert!(
        t.alloc(i, 1, "clock_deadline_in", 6).is_ok(),
        "a completion frees a slot under the cap"
    );
}

#[test]
fn completion_routes_to_the_owner_and_is_idempotent() {
    let t = table();
    let a = InstanceId::fixture(1);
    let b = InstanceId::fixture(2);
    let fa = t.alloc(a, 1, "clock_deadline_in", 64).expect("alloc");
    let fb = t.alloc(b, 1, "clock_deadline_in", 64).expect("alloc");
    assert_eq!(
        t.complete(fa, ResultRecord::Ok(vec![1])),
        WakeTarget::Instance(a),
        "a completion names its owner"
    );
    assert_eq!(
        t.complete(fb, ResultRecord::Ok(vec![2])),
        WakeTarget::Instance(b),
        "and the right owner"
    );
    assert_eq!(
        t.complete(fa, ResultRecord::Ok(vec![9])),
        WakeTarget::Duplicate,
        "a second completion is a duplicate"
    );
    assert_eq!(
        t.complete(9_999, ResultRecord::Ok(vec![])),
        WakeTarget::Orphan,
        "an unknown future is an orphan"
    );

    let (id, res) = t
        .take_ready(a)
        .map(|ready| (ready.operation.number(), ready.result))
        .expect("a ready result");
    assert_eq!(id, fa, "the ready result is the completed future");
    assert!(
        matches!(res, ResultRecord::Ok(v) if v == vec![1]),
        "with the first completion's value, not the duplicate's"
    );
    assert!(t.take_ready(a).is_none(), "nothing else is ready");
}

#[test]
fn instance_results_are_delivered_only_to_background_slices() {
    let t = table();
    let owner = InstanceId::fixture(1);
    let left = t.alloc(owner, 1, "clock_deadline_in", 8).expect("alloc");
    let own = t.alloc(owner, 2, "clock_deadline_in", 8).expect("alloc");
    assert_eq!(t.finish_retaining(owner, 1), 1);
    assert_eq!(
        (
            t.pending_of_dispatch(owner, 1, "clock_deadline_in"),
            t.pending_of_dispatch(owner, INSTANCE_WORK, "clock_deadline_in")
        ),
        (vec![], vec![left]),
        "the handed work belongs to the instance and to no dispatch"
    );
    t.complete(left, ResultRecord::Ok(vec![]));
    assert!(
        !t.has_runnable(owner),
        "instance work does not make request work runnable"
    );
    assert!(
        t.take_ready(owner).is_none(),
        "request slices do not consume instance results"
    );
    t.complete(own, ResultRecord::Ok(vec![]));
    assert!(
        t.holds_guest_work(owner),
        "a dispatch's own undelivered result is still its work"
    );
    let first = t.take_ready(owner).expect("a dispatch's own result");
    assert_eq!(
        (first.operation.number(), first.dispatch.number()),
        (own, 2),
        "a dispatch's own result is not held up behind the instance's"
    );
    assert!(
        !t.holds_guest_work(owner),
        "no dispatch waits for the instance's work"
    );
    assert!(t
        .existing(owner)
        .expect("live account")
        .has_result(crate::execution_engine::state::WakeClass::Background));
    let hosted = t
        .take_background_ready(owner)
        .expect("the instance's result");
    assert_eq!(
        (hosted.operation.number(), hosted.dispatch.number()),
        (left, INSTANCE_WORK),
        "instance work keeps its background identity"
    );
}

#[test]
fn a_handover_moves_only_what_it_names() {
    let t = table();
    let owner = InstanceId::fixture(1);
    let work = t.alloc(owner, 1, "clock_deadline_in", 8).expect("alloc");
    t.alloc_rearmable(owner, 1, "poll_call", 8).expect("alloc");
    t.alloc_cancellation(owner, 1);
    assert_eq!(
        t.finish_retaining(owner, 1),
        2,
        "all work moves; cancellation stays with the request"
    );
    assert!(
        !t.end_dispatch(owner, 1),
        "nothing is abandoned when it ends"
    );
    t.complete(work, ResultRecord::Ok(vec![]));
    assert!(t.take_background_ready(owner).is_some());
}

#[tokio::test]
async fn an_idle_turn_does_not_reset_live_byte_charges() {
    let table = PendingOperations::new(2);
    let owner = InstanceId::fixture(99);
    let id = table.alloc(owner, 1, "response", 1).unwrap();
    table.complete(id, ResultRecord::Ok(vec![1, 2]));
    let delivery = table.take_ready(owner).unwrap();
    table.end_dispatch(owner, 1);
    table.release_idle(owner);
    let next = table.alloc(owner, 2, "upload", 1).unwrap();
    let space = table.reserve_read(OperationId::from(next), 2);
    tokio::pin!(space);
    assert!(
        futures::poll!(&mut space).is_pending(),
        "the last delivery is still held"
    );
    drop(delivery);
    assert_eq!(space.await.unwrap().bytes(), 2);
    table.release_instance(owner);
}

#[test]
fn retained_work_does_not_keep_an_abandoned_dispatch_alive_when_idle() {
    let t = table();
    let owner = InstanceId::fixture(1);
    let retained = t.alloc(owner, 1, "connect", 2).unwrap();
    t.finish_retaining(owner, 1);
    let abandoned = t.alloc(owner, 2, "late", 2).unwrap();
    let ready = t.alloc(owner, 2, "response", 2).unwrap();
    t.complete(ready, ResultRecord::Ok(vec![3]));
    t.alloc_cancellation(owner, 2);
    t.release_idle(owner);
    assert_eq!(t.live_future_ids(), vec![retained]);
    assert_eq!(
        t.complete(abandoned, ResultRecord::Ok(vec![])),
        WakeTarget::Orphan
    );
    assert!(!t.has_runnable(owner));
    assert_eq!(
        t.complete(retained, ResultRecord::Ok(vec![])),
        WakeTarget::Instance(owner)
    );
    assert_eq!(
        t.take_background_ready(owner).unwrap().operation.number(),
        retained
    );
}

#[test]
fn an_idle_instance_keeps_only_its_own_work() {
    let t = table();
    let owner = InstanceId::fixture(1);
    t.alloc(owner, 1, "clock_deadline_in", 8).expect("alloc");
    t.release_idle(owner);
    assert_eq!(
        t.live_futures(),
        0,
        "a finished dispatch leaves nothing behind"
    );

    let kept = t.alloc(owner, 2, "clock_deadline_in", 8).expect("alloc");
    t.finish_retaining(owner, 2);
    t.release_idle(owner);
    assert_eq!(
        t.live_future_ids(),
        vec![kept],
        "the instance's work waits for a later dispatch"
    );
    t.release_instance(owner);
    assert_eq!(t.live_futures(), 0, "discarding the instance releases it");
}

#[test]
fn retained_results_and_handover_share_one_instance_limit() {
    let t = PendingOperations::new(8);
    let i = InstanceId::fixture(1);
    t.open(i, 2);
    let small = t.alloc(i, 1, "clock_deadline_in", 64).expect("alloc");
    let big = t.alloc(i, 1, "clock_deadline_in", 64).expect("alloc");
    t.complete(small, ResultRecord::Ok(vec![0u8; 4]));
    t.complete(big, ResultRecord::Ok(vec![0u8; 4096]));
    assert_eq!(t.finish_retaining(i, 1), 2);
    assert!(
        t.alloc(i, 2, "clock_deadline_in", 64).is_err(),
        "handover and completion keep their entry reservations"
    );
    assert_eq!(
        t.take_background_ready(i).expect("small result").result,
        ResultRecord::Ok(vec![0; 4])
    );
    assert_eq!(
        t.take_background_ready(i).expect("rejected result").result,
        ResultRecord::Err(FutureError::BufferLimit)
    );
    let next = t
        .alloc(i, 2, "clock_deadline_in", 64)
        .expect("released entry capacity");
    t.complete(next, ResultRecord::Ok(vec![0; 8]));
    assert!(t.cancel_owned(i, next.into()));
    let last = t
        .alloc(i, 3, "clock_deadline_in", 64)
        .expect("cancelled capacity");
    t.complete(last, ResultRecord::Ok(vec![1; 8]));
    assert_eq!(
        t.take_ready(i).expect("capacity after cancellation").result,
        ResultRecord::Ok(vec![1; 8])
    );
}

#[test]
fn implicit_cancellation_and_delivered_work_do_not_prevent_warm_reuse() {
    let t = table();
    let owner = InstanceId::fixture(1);
    t.alloc_cancellation(owner, 1);
    let id = t
        .alloc(owner, 1, "clock_deadline_in", 64)
        .expect("guest work must allocate");
    t.complete(id, ResultRecord::Ok(vec![1]));
    assert!(
        t.take_ready(owner).is_some(),
        "the guest must receive its completed work"
    );
    assert!(
        !t.end_dispatch(owner, 1),
        "delivered work and implicit cancellation leave no guest operation abandoned"
    );
    assert_eq!(
        t.live_futures(),
        0,
        "dispatch bookkeeping must still be reclaimed"
    );
    assert!(
        !t.end_dispatch(owner, 1),
        "repeated cleanup must not invent abandoned work"
    );
}

#[test]
fn ending_a_dispatch_reclaims_only_its_own_handles() {
    let t = table();
    let owner = InstanceId::fixture(1);
    let doomed = t.alloc(owner, 1, "clock_deadline_in", 64).expect("alloc");
    let other = t.alloc(owner, 2, "queue_send", 64).expect("alloc");
    assert!(
        t.end_dispatch(owner, 1),
        "pending guest work must prevent warm reuse"
    );
    assert_eq!(
        t.pending_total(owner),
        1,
        "another active dispatch must retain its future"
    );
    assert_eq!(
        t.complete(doomed, ResultRecord::Ok(vec![])),
        WakeTarget::Orphan,
        "completed dispatch work must not wake its instance"
    );
    assert_eq!(
        t.complete(other, ResultRecord::Ok(vec![])),
        WakeTarget::Instance(owner),
        "active dispatch work must still wake its owner"
    );
}

#[test]
fn a_completed_but_undelivered_result_does_not_outlive_its_dispatch() {
    let t = table();
    let owner = InstanceId::fixture(1);
    let id = t.alloc(owner, 1, "clock_deadline_in", 64).expect("alloc");
    assert_eq!(
        t.complete(id, ResultRecord::Ok(vec![1])),
        WakeTarget::Instance(owner),
        "the future completes during dispatch"
    );
    assert!(
        t.end_dispatch(owner, 1),
        "undelivered guest results must prevent warm reuse"
    );
    assert_eq!(
        t.take_ready(owner)
            .map(|ready| (ready.operation.number(), ready.result)),
        None,
        "a ready result must not reach the next dispatch"
    );
    assert!(!t.has_ready(owner), "no result may outlive its dispatch");
}

#[test]
fn releasing_an_instance_reclaims_every_handle() {
    let t = table();
    let i = InstanceId::fixture(1);
    let f = t.alloc(i, 1, "clock_deadline_in", 64).expect("alloc");
    t.release_instance(i);
    assert_eq!(t.live_futures(), 0, "the dead instance's futures are gone");
    assert_eq!(
        t.complete(f, ResultRecord::Ok(vec![])),
        WakeTarget::Orphan,
        "a late completion has no owner"
    );
}
