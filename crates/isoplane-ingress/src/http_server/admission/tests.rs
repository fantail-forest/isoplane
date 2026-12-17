use super::*;
use isoplane_contracts::identity::{CodeTier, RegistrationAuthority, Revision};
use std::time::Duration;
use HttpAdmissionError::*;

fn queue(active: usize, waiting: usize) -> RequestAdmission {
    RequestAdmission::new(
        AdmissionLimits {
            max_in_flight: active,
            max_queued: waiting,
        },
        Arc::new(IngressMetrics::new()),
        Cancellation::new(),
    )
}

fn target(tenant: &str, app: &str) -> InvocationTarget {
    RegistrationAuthority::issue()
        .unwrap()
        .publish(
            tenant.to_owned(),
            Revision::new(app, "revision"),
            CodeTier::Fast,
            || Some(Arc::new(())),
        )
        .pin(Arc::new(()))
        .unwrap()
}

async fn submit(
    admission: &RequestAdmission,
    app: &str,
) -> Result<HttpPermits, HttpAdmissionError> {
    admission
        .admit(
            &target("owner", app),
            MatchDeadline::None,
            Cancellation::new(),
        )
        .await
}

#[tokio::test]
async fn a_busy_application_uses_the_pool_and_a_waiting_peer_gets_the_next_release() {
    let admission = queue(2, 2);
    let first = submit(&admission, "a").await.unwrap();
    let _second = submit(&admission, "a").await.unwrap();
    let mut queued = Box::pin(submit(&admission, "a"));
    let mut tail = Box::pin(submit(&admission, "a"));
    assert!(futures::poll!(&mut queued).is_pending());
    assert!(futures::poll!(&mut tail).is_pending());
    let mut peer = Box::pin(submit(&admission, "b"));
    assert!(futures::poll!(&mut peer).is_pending());
    assert!(matches!(tail.await, Err(Overloaded)));
    drop(first);
    let peer = peer.await.unwrap();
    assert!(futures::poll!(&mut queued).is_pending());
    drop(peer);
    assert!(queued.await.is_ok());
}

#[tokio::test]
async fn cancelling_before_or_after_a_grant_returns_its_place() {
    let admission = queue(1, 1);
    let running = submit(&admission, "a").await.unwrap();
    let mut waiting = Box::pin(submit(&admission, "b"));
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(waiting);
    let mut replacement = Box::pin(submit(&admission, "c"));
    assert!(futures::poll!(&mut replacement).is_pending());
    drop(running);
    drop(replacement);
    assert!(submit(&admission, "d").await.is_ok());
}

#[tokio::test]
async fn displacement_breaks_ties_by_running_then_latest_oldest_arrival() {
    for high_running in [false, true] {
        let admission = queue(3, 4);
        let _a = submit(&admission, "a").await.unwrap();
        let _b = submit(&admission, "b").await.unwrap();
        let _extra = submit(&admission, if high_running { "a" } else { "x" })
            .await
            .unwrap();
        let mut a = Box::pin(submit(&admission, "a"));
        let mut b = Box::pin(submit(&admission, "b"));
        let mut b_last = Box::pin(submit(&admission, "b"));
        let mut a_last = Box::pin(submit(&admission, "a"));
        for w in [&mut a, &mut b, &mut b_last, &mut a_last] {
            assert!(futures::poll!(w).is_pending());
        }
        let mut other = Box::pin(submit(&admission, "c"));
        assert!(futures::poll!(&mut other).is_pending());
        let (evicted, kept) = if high_running {
            (&mut a_last, &mut b_last)
        } else {
            (&mut b_last, &mut a_last)
        };
        assert!(matches!(
            futures::poll!(evicted),
            std::task::Poll::Ready(Err(Overloaded))
        ));
        for w in [&mut a, &mut b, kept, &mut other] {
            assert!(futures::poll!(w).is_pending());
        }
    }
}

#[tokio::test]
async fn equal_running_counts_do_not_transfer_a_one_place_lead() {
    let admission = queue(1, 1);
    let running = submit(&admission, "busy").await.unwrap();
    let mut waiting = Box::pin(submit(&admission, "peer"));
    assert!(futures::poll!(&mut waiting).is_pending());
    assert!(matches!(submit(&admission, "new").await, Err(Overloaded)));
    drop(running);
    assert!(waiting.await.is_ok());
}

#[tokio::test]
async fn release_ranks_before_decrement_even_for_distinct_owners_of_the_same_name() {
    let admission = queue(1, 2);
    let running = submit(&admission, "api").await.unwrap();
    let mut same = Box::pin(submit(&admission, "api"));
    let peer = target("peer", "api");
    let mut waiting = Box::pin(admission.admit(&peer, MatchDeadline::None, Cancellation::new()));
    assert!(futures::poll!(&mut same).is_pending());
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(running);
    assert!(futures::poll!(&mut same).is_pending());
    let lease = waiting.await.unwrap();
    drop(lease);
    assert!(same.await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn expiry_cancels_a_wait_and_also_reclaims_an_unclaimed_grant() {
    for transfer in [false, true] {
        let admission = queue(1, 2);
        let mut running = Some(submit(&admission, "busy").await.unwrap());
        let target = target("owner", "app");
        let window = Duration::from_secs(7);
        let until = MatchDeadline::At((Instant::now() + window).into_std());
        let mut early = Box::pin(admission.admit(&target, until, Cancellation::new()));
        let mut later = Box::pin(submit(&admission, "peer"));
        assert!(futures::poll!(&mut early).is_pending());
        assert!(futures::poll!(&mut later).is_pending());
        if transfer {
            drop(running.take());
        }
        tokio::time::advance(window).await;
        assert!(matches!(early.await, Err(Expired)));
        drop(running);
        assert!(later.await.is_ok());
        let samples = admission.metrics.snapshot();
        assert_eq!(samples.requests_shed, 0);
        assert_eq!(samples.admission_wait.count, 1);
    }
}

#[tokio::test]
async fn a_cancelled_front_is_skipped_without_waiting_for_the_cancelled_task() {
    let admission = queue(1, 2);
    let running = submit(&admission, "busy").await.unwrap();
    let first = target("owner", "first");
    let stop = Cancellation::new();
    let mut leaving = Box::pin(admission.admit(&first, MatchDeadline::None, stop.clone()));
    let mut next = Box::pin(submit(&admission, "next"));
    assert!(futures::poll!(&mut leaving).is_pending());
    assert!(futures::poll!(&mut next).is_pending());
    stop.cancel();
    drop(running);
    assert!(matches!(
        futures::poll!(&mut next),
        std::task::Poll::Ready(Ok(_))
    ));
    assert!(matches!(leaving.await, Err(Cancelled)));
    assert_eq!(admission.metrics.snapshot().requests_shed, 0);
}

#[tokio::test(start_paused = true)]
async fn shutdown_takes_priority_over_cancellation_then_expiry_including_after_grant() {
    let admission = queue(1, 3);
    let target = target("owner", "first");
    let cancel = Cancellation::new();
    let expired = MatchDeadline::At(Instant::now().into_std());
    assert!(matches!(
        admission.admit(&target, expired, cancel.clone()).await,
        Err(Expired)
    ));
    let running = submit(&admission, "busy").await.unwrap();
    let mut granted = Box::pin(admission.admit(&target, MatchDeadline::None, cancel.clone()));
    let mut queued = Box::pin(submit(&admission, "peer"));
    assert!(futures::poll!(&mut granted).is_pending());
    assert!(futures::poll!(&mut queued).is_pending());
    drop(running);
    cancel.cancel();
    assert!(matches!(
        admission.admit(&target, expired, cancel.clone()).await,
        Err(Cancelled)
    ));
    admission.close();
    assert!(matches!(granted.await, Err(Shutdown)));
    assert!(matches!(queued.await, Err(Shutdown)));
    assert!(matches!(
        admission.admit(&target, expired, cancel).await,
        Err(Shutdown)
    ));
    assert_eq!(admission.metrics.snapshot().requests_shed, 0);
}

#[tokio::test]
async fn a_granted_wait_is_sampled_before_delivery_saturation_returns_the_work_place() {
    let admission = queue(1, 1);
    let (work, first) = submit(&admission, "a").await.unwrap().split();
    drop(work);
    let (work, second) = submit(&admission, "b").await.unwrap().split();
    let mut waiting = Box::pin(submit(&admission, "c"));
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(work);
    assert!(matches!(waiting.await, Err(Overloaded)));
    let summary = admission.metrics.snapshot();
    assert_eq!(summary.admission_wait.count, 1);
    assert_eq!(summary.requests_shed, 1);
    drop(first);
    assert!(submit(&admission, "d").await.is_ok());
    drop(second);
}
