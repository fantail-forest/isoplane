use super::*;
use isoplane_contracts::capacity::WorkClass;
use std::time::Duration;
use tokio::time::Instant;

const NOW: ReservationPolicy = ReservationPolicy::TryNow(None);
const WAIT: ReservationPolicy = ReservationPolicy::Wait(None);

fn server() -> LocalExecutionCapacity {
    LocalExecutionCapacity::new(CapacityLimits {
        instances: 3,
        instances_per_application: 2,
        memory_per_instance: 1024,
        requests_per_instance: 1,
        workers: 1,
    })
}

fn instance(app: &str, version: &str, id: u64) -> CapacityRequest {
    CapacityRequest::Instance {
        revision: Revision::new(app, version),
        instance: InstanceId::fixture(id),
    }
}

fn worker() -> CapacityRequest {
    CapacityRequest::WorkerTurn {
        revision: Revision::new("a", "1"),
        work: WorkClass::Preparation,
    }
}

#[tokio::test(start_paused = true)]
async fn a_draining_revision_and_a_start_both_charge_the_application() {
    let server = server();
    let retired = server.reserve(instance("a", "old", 1), NOW).await.unwrap();
    let starting = server
        .reserve(instance("a", "current", 2), NOW)
        .await
        .unwrap();
    let next = instance("a", "next", 3);
    assert_eq!(
        server.reserve(next.clone(), NOW).await.err(),
        Some(CapacityError::Exhausted)
    );
    let other = server
        .reserve(instance("b", "current", 4), NOW)
        .await
        .unwrap();
    assert_eq!(
        server.reserve(instance("b", "current", 5), NOW).await.err(),
        Some(CapacityError::Exhausted)
    );
    drop(retired);
    let replacement = server.reserve(next, NOW).await.unwrap();
    assert_eq!(server.0.ledger.lock().process.instances, 3);
    drop((replacement, starting, other));
    assert!(server.0.ledger.lock().apps.is_empty());
}

#[tokio::test(start_paused = true)]
async fn close_wins_over_expiry_and_pause_and_preserves_outstanding_charges() {
    let server = server();
    let resident = server.reserve(instance("a", "1", 1), NOW).await.unwrap();
    server.pause_starts(true);
    let next = instance("a", "2", 2);
    assert_eq!(
        server.reserve(next.clone(), NOW).await.err(),
        Some(CapacityError::Exhausted)
    );
    // Existing work can run under pressure.
    let turn = server.reserve(worker(), NOW).await.unwrap();
    let mut wait = server.reserve(next.clone(), WAIT);
    assert!(futures::poll!(&mut wait).is_pending());
    server.pause_starts(false);
    let second = futures::poll!(&mut wait).map(|lease| lease.unwrap());
    assert!(second.is_ready());
    let expiry = Instant::now() + Duration::from_secs(2);
    let mut waiting = server.reserve(worker(), ReservationPolicy::Wait(Some(expiry)));
    assert!(futures::poll!(&mut waiting).is_pending());
    server.close();
    server.pause_starts(false);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(waiting.await.err(), Some(CapacityError::Stopped));
    assert_eq!(
        server
            .reserve(next, ReservationPolicy::TryNow(Some(expiry)))
            .await
            .err(),
        Some(CapacityError::Stopped)
    );
    assert_eq!(server.0.ledger.lock().process.instances, 2);
    drop((resident, second, turn));
    assert_eq!(server.0.ledger.lock().process.instances, 0);
}

#[tokio::test(start_paused = true)]
async fn cancelled_and_expired_waits_leave_no_charge() {
    let server = server();
    let first = server.reserve(worker(), NOW).await.unwrap();
    let mut cancelled = server.reserve(worker(), WAIT);
    assert!(futures::poll!(&mut cancelled).is_pending());
    drop(cancelled);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut pending = server.reserve(worker(), ReservationPolicy::Wait(Some(deadline)));
    assert!(futures::poll!(&mut pending).is_pending());
    tokio::time::advance(Duration::from_secs(2)).await;
    drop(first);
    assert_eq!(pending.await.err(), Some(CapacityError::Expired));
    assert_eq!(server.0.ledger.lock().workers, 0);
    let turn = server.reserve(worker(), NOW).await.unwrap();
    let mut waiter = server.reserve(worker(), WAIT);
    assert!(futures::poll!(&mut waiter).is_pending());
    drop(turn);
    assert!(matches!(
        futures::poll!(&mut waiter),
        std::task::Poll::Ready(Ok(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn requests_and_initialization_share_memory_but_not_a_request_slot() {
    let server = server();
    let revision = Revision::new("a", "1");
    let resident = server.reserve(instance("a", "1", 1), NOW).await.unwrap();
    let memory = |instance, bytes| CapacityRequest::Memory {
        revision: revision.clone(),
        instance,
        bytes,
    };
    let store = server
        .reserve(memory(Some(InstanceId::fixture(1)), 1024), NOW)
        .await
        .unwrap();
    let init = server.reserve(memory(None, 800), WAIT).await.unwrap();
    assert_eq!(
        server.reserve(memory(None, 225), NOW).await.err(),
        Some(CapacityError::Exhausted)
    );
    assert!(matches!(
        futures::poll!(server.reserve(memory(None, 1025), WAIT)),
        std::task::Poll::Ready(Err(CapacityError::Exhausted))
    ));
    let slot = || CapacityRequest::RequestSlot {
        revision: revision.clone(),
        instance: InstanceId::fixture(1),
        invocation: InvocationId::issue().unwrap(),
    };
    let a = server.reserve(slot(), NOW).await.unwrap();
    assert_eq!(
        server.reserve(slot(), NOW).await.err(),
        Some(CapacityError::Exhausted)
    );
    drop(a);
    let b = server.reserve(slot(), NOW).await.unwrap();
    assert_eq!(server.0.ledger.lock().process.memory, 1824);
    drop((b, init, store, resident));
    let state = server.0.ledger.lock();
    assert_eq!(state.process.memory, 0);
    assert!(state.slots.is_empty() && state.owners.is_empty());
}

#[test]
fn concurrent_grants_cannot_exceed_the_shared_limit() {
    let server = server();
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        let results: Vec<_> = (1..=8)
            .map(|id| {
                let server = &server;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    let lease =
                        futures::executor::block_on(server.reserve(instance("a", "1", id), NOW));
                    barrier.wait();
                    lease.is_ok()
                })
            })
            .collect();
        assert_eq!(
            results
                .into_iter()
                .map(|task| task.join().unwrap())
                .filter(|ok| *ok)
                .count(),
            2
        );
    });
    assert!(server.0.ledger.lock().apps.is_empty());
    let _one = futures::executor::block_on(server.reserve(instance("a", "2", 9), NOW))
        .expect("a released slot must be available to another revision");
    let _two = futures::executor::block_on(server.reserve(instance("a", "2", 10), NOW))
        .expect("all concurrent grants must return their capacity");
    let _other = futures::executor::block_on(server.reserve(instance("b", "1", 11), NOW))
        .expect("released capacity must also return to the process");
}
