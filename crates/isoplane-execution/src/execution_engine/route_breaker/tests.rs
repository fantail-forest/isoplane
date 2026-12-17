use super::*;

fn key(route: &str) -> RouteKeyId {
    RouteKeyId {
        revision: Revision::new("app", "v1"),
        raw_path: route.into(),
    }
}

#[test]
fn full_storage_preserves_live_protection_and_reclaims_expired_entries() {
    let breaker = RouteBreaker::new(RouteBreakerConfig {
        max_entries: NonZeroUsize::new(2).expect("positive"),
        ..Default::default()
    });
    let spin = key("/spin");
    let healthy = key("/healthy");
    let untracked = breaker.check_at(&key("/already-running"), 0).unwrap();
    for now in 0..3 {
        breaker
            .check_at(&spin, now)
            .unwrap()
            .record_at(RouteOutcome::Killed, now);
    }
    breaker
        .check_at(&healthy, 3)
        .unwrap()
        .record_at(RouteOutcome::Killed, 3);
    assert_eq!(
        breaker.check_at(&key("/untracked"), 4).err(),
        Some(Refusal::BreakerCapacity)
    );
    assert!(breaker.check_at(&healthy, 4).is_ok());
    untracked.record_at(RouteOutcome::Killed, 4);
    assert_eq!(breaker.routes.lock().protected.len(), 2);
    assert_eq!(breaker.check_at(&spin, 4).err(), Some(Refusal::BreakerOpen));
    let probe = breaker.check_at(&spin, 6_000).expect("probe");
    breaker
        .check_at(&healthy, 10_004)
        .unwrap()
        .record_at(RouteOutcome::Killed, 10_004);
    assert_eq!(
        breaker.check_at(&key("/untracked"), 10_004).err(),
        Some(Refusal::BreakerCapacity)
    );
    drop(probe);
    assert!(breaker.check_at(&key("/untracked"), 10_004).is_ok());
    assert_eq!(breaker.routes.lock().protected.len(), 1);
    breaker
        .check_at(&healthy, 10_005)
        .unwrap()
        .record_at(RouteOutcome::Completed, 10_005);
    assert!(breaker.check_at(&healthy, 10_005).is_ok());
}

#[test]
fn trips_after_threshold_and_fails_fast() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let k = key("/spin");
    assert!(b.check_at(&k, 0).is_ok(), "a fresh key is closed");
    b.check_at(&k, 0)
        .unwrap()
        .record_at(RouteOutcome::Killed, 0);
    b.check_at(&k, 100)
        .unwrap()
        .record_at(RouteOutcome::Killed, 100);
    assert!(b.check_at(&k, 200).is_ok(), "two kills must not trip it");
    b.check_at(&k, 200)
        .unwrap()
        .record_at(RouteOutcome::Killed, 200);
    assert_eq!(
        b.routes
            .lock()
            .protected
            .get(&k)
            .and_then(|entry| entry.open_until_ms),
        Some(5_200),
        "the third kill opens it for the cooldown"
    );
    assert!(
        b.check_at(&k, 250).is_err(),
        "the third kill must fail subsequent dispatches fast"
    );
}

#[test]
fn other_routes_are_unaffected() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let spin = key("/spin");
    for t in 0..3 {
        b.check_at(&spin, t * 10)
            .unwrap()
            .record_at(RouteOutcome::Killed, t * 10);
    }
    assert!(
        b.check_at(&spin, 100).is_err(),
        "the offending route is open"
    );
    assert!(
        b.check_at(&key("/healthz"), 100).is_ok(),
        "a hang on one route must not fail another"
    );
    assert!(
        b.check_at(
            &RouteKeyId {
                revision: Revision::new("other", "v1"),
                raw_path: "/spin".into()
            },
            100
        )
        .is_ok(),
        "a hang in one module must not fail another"
    );
}

#[test]
fn cools_and_lets_a_single_probe_through() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let k = key("/spin");
    for t in 0..3 {
        b.check_at(&k, t)
            .unwrap()
            .record_at(RouteOutcome::Killed, t);
    }
    assert!(b.check_at(&k, 1_000).is_err(), "open during the cooldown");
    let probe = b.check_at(&k, 6_000).expect("one probe after the cooldown");
    assert!(b.check_at(&k, 6_001).is_err(), "only one probe may pass");
    probe.record_at(RouteOutcome::Completed, 6_001);
    assert!(
        b.check_at(&k, 6_002).is_ok(),
        "a successful probe closes it"
    );
}

#[test]
fn a_failed_probe_reopens_immediately() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let k = key("/spin");
    for t in 0..3 {
        b.check_at(&k, t)
            .unwrap()
            .record_at(RouteOutcome::Killed, t);
    }
    let probe = b.check_at(&k, 6_000).expect("the probe is admitted");
    probe.record_at(RouteOutcome::Killed, 6_050);
    assert!(
        b.check_at(&k, 6_100).is_err(),
        "a killed probe reopens the breaker on that kill alone"
    );
}

#[test]
fn releasing_an_unsuccessful_probe_allows_another_attempt() {
    let breaker = RouteBreaker::new(RouteBreakerConfig::default());
    let route = key("/spin");
    for now in 0..3 {
        breaker
            .check_at(&route, now)
            .unwrap()
            .record_at(RouteOutcome::Killed, now);
    }
    let probe = breaker.check_at(&route, 6_000).expect("probe admitted");
    assert!(breaker.check_at(&route, 6_001).is_err());
    drop(probe);
    let _next = breaker
        .check_at(&route, 6_002)
        .expect("next probe admitted");
    assert!(breaker.check_at(&route, 6_003).is_err());
}

#[test]
fn a_new_version_starts_closed() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let v1 = key("/spin");
    for t in 0..3 {
        b.check_at(&v1, t)
            .unwrap()
            .record_at(RouteOutcome::Killed, t);
    }
    let v2 = RouteKeyId {
        revision: Revision::new("app", "v2"),
        raw_path: "/spin".into(),
    };
    assert!(
        b.check_at(&v2, 100).is_ok(),
        "the version is in the key, so a deploy starts closed"
    );
}

#[test]
fn a_late_success_cannot_clear_protection_or_steal_the_probe() {
    let route = key("/slow");
    let breaker = RouteBreaker::new(RouteBreakerConfig::default());
    let before_tracking = breaker.check_at(&route, 0).unwrap();
    breaker
        .check_at(&route, 1)
        .unwrap()
        .record_at(RouteOutcome::Killed, 2);
    let before_open = breaker.check_at(&route, 3).unwrap();
    let late_kill = breaker.check_at(&route, 3).unwrap();
    for at in [4, 5] {
        breaker
            .check_at(&route, at)
            .unwrap()
            .record_at(RouteOutcome::Killed, at);
    }
    before_tracking.record_at(RouteOutcome::Completed, 6);
    assert_eq!(
        breaker.check_at(&route, 4999).err(),
        Some(Refusal::BreakerOpen)
    );
    let probe = breaker
        .check_at(&route, 5005)
        .expect("probe at the inclusive cooldown boundary");
    before_open.record_at(RouteOutcome::Completed, 5006);
    assert_eq!(
        breaker.check_at(&route, 5007).err(),
        Some(Refusal::BreakerOpen)
    );
    late_kill.record_at(RouteOutcome::Killed, 5008);
    probe.record_at(RouteOutcome::Completed, 5009);
    let _first = breaker.check_at(&route, 5010).unwrap();
    let _second = breaker
        .check_at(&route, 5010)
        .expect("success releases the route");
}

#[test]
fn concurrent_untracked_kills_share_the_first_window_without_reserving_capacity() {
    let route = key("/raw/%2F");
    let breaker = RouteBreaker::new(RouteBreakerConfig {
        max_entries: NonZeroUsize::MIN,
        ..Default::default()
    });
    let visits: Vec<_> = (0..3)
        .map(|at| breaker.check_at(&route, at).unwrap())
        .collect();
    let other = breaker
        .check_at(&key("/raw//"), 3)
        .expect("space is available until the first kill");
    for (visit, at) in visits.into_iter().zip([4, 5004, 10004]) {
        visit.record_at(RouteOutcome::Killed, at);
    }
    other.record_at(RouteOutcome::Killed, 10004);
    assert_eq!(
        breaker.check_at(&route, 10005).err(),
        Some(Refusal::BreakerOpen)
    );
    assert_eq!(
        breaker.check_at(&key("/raw//"), 10005).err(),
        Some(Refusal::BreakerCapacity)
    );
    let probe = breaker.check_at(&route, 15004).unwrap();
    probe.record_at(RouteOutcome::Neutral, 15005);
    assert!(breaker.check_at(&route, 15006).is_ok());
}

#[test]
fn kills_outside_the_anchored_window_start_a_new_count() {
    let route = key("/");
    let breaker = RouteBreaker::new(RouteBreakerConfig::default());
    for at in [1, 10001, 10002, 10003] {
        breaker
            .check_at(&route, at)
            .unwrap()
            .record_at(RouteOutcome::Killed, at);
    }
    assert!(breaker.check_at(&route, 10004).is_ok());
}

#[test]
fn reclaimed_generations_ignore_untracked_kills_after_reuse() {
    let breaker = RouteBreaker::new(RouteBreakerConfig {
        max_entries: NonZeroUsize::MIN,
        kill_threshold: 1,
        ..Default::default()
    });
    let path = key("/reset");
    let late = breaker.check_at(&path, 0).unwrap();
    breaker
        .check_at(&path, 1)
        .unwrap()
        .record_at(RouteOutcome::Killed, 1);
    let still_running = breaker.check_at(&key("/elsewhere"), 10_002).unwrap();
    assert!(breaker.routes.lock().protected.is_empty());
    late.record_at(RouteOutcome::Killed, 10_003);
    assert!(
        breaker.check_at(&path, 10_004).is_ok(),
        "feedback from a removed generation reopened a healthy route"
    );
    still_running.record_at(RouteOutcome::Killed, 10_005);
    assert_eq!(
        breaker.check_at(&key("/elsewhere"), 10_006).err(),
        Some(Refusal::BreakerOpen)
    );
}

#[test]
fn reclaimed_generations_ignore_success_before_a_new_window() {
    let breaker = RouteBreaker::new(RouteBreakerConfig {
        max_entries: NonZeroUsize::MIN,
        kill_threshold: 2,
        ..Default::default()
    });
    let path = key("/reset");
    let late = breaker.check_at(&path, 0).unwrap();
    for at in [1, 2] {
        breaker
            .check_at(&path, at)
            .unwrap()
            .record_at(RouteOutcome::Killed, at);
    }
    drop(breaker.check_at(&key("/elsewhere"), 10_002).unwrap());
    breaker
        .check_at(&path, 10_003)
        .unwrap()
        .record_at(RouteOutcome::Killed, 10_003);
    late.record_at(RouteOutcome::Completed, 10_004);
    breaker
        .check_at(&path, 10_005)
        .unwrap()
        .record_at(RouteOutcome::Killed, 10_005);
    assert_eq!(
        breaker.check_at(&path, 10_006).err(),
        Some(Refusal::BreakerOpen),
        "an old success cleared the current generation's kill count"
    );
}

#[test]
fn unknown_paths_leave_no_history_or_unclaimed_tickets() {
    let breaker = RouteBreaker::new(Default::default());
    let path = key("/never-stored");
    let first = breaker.check(path.clone()).unwrap();
    let second = breaker.check(path.clone()).unwrap();
    assert!(breaker.routes.lock().protected.is_empty());
    drop(first);
    assert_eq!(breaker.routes.lock().pending.len(), 1);
    second.record(RouteOutcome::Completed);
    for n in 0..128 {
        drop(breaker.check(key(&format!("/fresh/{n}"))).unwrap());
    }
    let routes = breaker.routes.lock();
    assert!(routes.pending.is_empty());
    assert!(routes.protected.is_empty());
}

#[test]
fn simultaneous_drops_cannot_leave_an_empty_generation() {
    let breaker = RouteBreaker::new(Default::default());
    let key = key("/concurrent");
    let tickets: Vec<_> = (0..16)
        .map(|_| breaker.check(key.clone()).unwrap())
        .collect();
    let ready = std::sync::Barrier::new(tickets.len());
    std::thread::scope(|threads| {
        for ticket in tickets {
            let ready = &ready;
            threads.spawn(move || {
                ready.wait();
                drop(ticket);
            });
        }
    });
    let routes = breaker.routes.lock();
    assert!(routes.pending.is_empty());
    assert!(routes.protected.is_empty());
}
