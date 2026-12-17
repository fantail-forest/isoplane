use super::*;

fn key(route: &str) -> BreakerKey {
    BreakerKey {
        module: Revision::new("app", "v1"),
        route: route.into(),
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
    let untracked = breaker.check(&key("/already-running"), 0).unwrap();
    for now in 0..3 {
        breaker
            .check(&spin, now)
            .unwrap()
            .settle(Feedback::Killed, now);
    }
    breaker
        .check(&healthy, 3)
        .unwrap()
        .settle(Feedback::Killed, 3);
    assert_eq!(
        breaker.check(&key("/untracked"), 4).err(),
        Some(BreakerRejection::Capacity)
    );
    assert!(breaker.check(&healthy, 4).is_ok());
    untracked.settle(Feedback::Killed, 4);
    assert_eq!(breaker.entries.lock().len(), 2);
    assert_eq!(breaker.check(&spin, 4).err(), Some(BreakerRejection::Open));
    let probe = breaker.check(&spin, 6_000).expect("probe");
    breaker
        .check(&healthy, 10_004)
        .unwrap()
        .settle(Feedback::Killed, 10_004);
    assert_eq!(
        breaker.check(&key("/untracked"), 10_004).err(),
        Some(BreakerRejection::Capacity)
    );
    drop(probe);
    assert!(breaker.check(&key("/untracked"), 10_004).is_ok());
    assert_eq!(breaker.entries.lock().len(), 1);
    breaker
        .check(&healthy, 10_005)
        .unwrap()
        .settle(Feedback::Completed, 10_005);
    assert!(breaker.check(&healthy, 10_005).is_ok());
}

#[test]
fn trips_after_threshold_and_fails_fast() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let k = key("/spin");
    assert!(b.check(&k, 0).is_ok(), "a fresh key is closed");
    b.check(&k, 0).unwrap().settle(Feedback::Killed, 0);
    b.check(&k, 100).unwrap().settle(Feedback::Killed, 100);
    assert!(b.check(&k, 200).is_ok(), "two kills must not trip it");
    b.check(&k, 200).unwrap().settle(Feedback::Killed, 200);
    assert_eq!(
        b.entries
            .lock()
            .get(&k)
            .and_then(|entry| entry.open_until_ms),
        Some(5_200),
        "the third kill opens it for the cooldown"
    );
    assert!(
        b.check(&k, 250).is_err(),
        "the third kill must fail subsequent dispatches fast"
    );
}

#[test]
fn other_routes_are_unaffected() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let spin = key("/spin");
    for t in 0..3 {
        b.check(&spin, t * 10)
            .unwrap()
            .settle(Feedback::Killed, t * 10);
    }
    assert!(b.check(&spin, 100).is_err(), "the offending route is open");
    assert!(
        b.check(&key("/healthz"), 100).is_ok(),
        "a hang on one route must not fail another"
    );
    assert!(
        b.check(
            &BreakerKey {
                module: Revision::new("other", "v1"),
                route: "/spin".into()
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
        b.check(&k, t).unwrap().settle(Feedback::Killed, t);
    }
    assert!(b.check(&k, 1_000).is_err(), "open during the cooldown");
    let probe = b.check(&k, 6_000).expect("one probe after the cooldown");
    assert!(b.check(&k, 6_001).is_err(), "only one probe may pass");
    probe.settle(Feedback::Completed, 6_001);
    assert!(b.check(&k, 6_002).is_ok(), "a successful probe closes it");
}

#[test]
fn a_failed_probe_reopens_immediately() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let k = key("/spin");
    for t in 0..3 {
        b.check(&k, t).unwrap().settle(Feedback::Killed, t);
    }
    let probe = b.check(&k, 6_000).expect("the probe is admitted");
    probe.settle(Feedback::Killed, 6_050);
    assert!(
        b.check(&k, 6_100).is_err(),
        "a killed probe reopens the breaker on that kill alone"
    );
}

#[test]
fn releasing_an_unsuccessful_probe_allows_another_attempt() {
    let breaker = RouteBreaker::new(RouteBreakerConfig::default());
    let route = key("/spin");
    for now in 0..3 {
        breaker
            .check(&route, now)
            .unwrap()
            .settle(Feedback::Killed, now);
    }
    let probe = breaker.check(&route, 6_000).expect("probe admitted");
    assert!(breaker.check(&route, 6_001).is_err());
    drop(probe);
    let _next = breaker.check(&route, 6_002).expect("next probe admitted");
    assert!(breaker.check(&route, 6_003).is_err());
}

#[test]
fn a_new_version_starts_closed() {
    let b = RouteBreaker::new(RouteBreakerConfig::default());
    let v1 = key("/spin");
    for t in 0..3 {
        b.check(&v1, t).unwrap().settle(Feedback::Killed, t);
    }
    let v2 = BreakerKey {
        module: Revision::new("app", "v2"),
        route: "/spin".into(),
    };
    assert!(
        b.check(&v2, 100).is_ok(),
        "the version is in the key, so a deploy starts closed"
    );
}

#[test]
fn a_late_success_cannot_clear_protection_or_steal_the_probe() {
    let route = key("/slow");
    let breaker = RouteBreaker::new(RouteBreakerConfig::default());
    let before_tracking = breaker.check(&route, 0).unwrap();
    breaker
        .check(&route, 1)
        .unwrap()
        .settle(Feedback::Killed, 2);
    let before_open = breaker.check(&route, 3).unwrap();
    let late_kill = breaker.check(&route, 3).unwrap();
    for at in [4, 5] {
        breaker
            .check(&route, at)
            .unwrap()
            .settle(Feedback::Killed, at);
    }
    before_tracking.settle(Feedback::Completed, 6);
    assert_eq!(
        breaker.check(&route, 4999).err(),
        Some(BreakerRejection::Open)
    );
    let probe = breaker
        .check(&route, 5005)
        .expect("probe at the inclusive cooldown boundary");
    before_open.settle(Feedback::Completed, 5006);
    assert_eq!(
        breaker.check(&route, 5007).err(),
        Some(BreakerRejection::Open)
    );
    late_kill.settle(Feedback::Killed, 5008);
    probe.settle(Feedback::Completed, 5009);
    let _first = breaker.check(&route, 5010).unwrap();
    let _second = breaker
        .check(&route, 5010)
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
        .map(|at| breaker.check(&route, at).unwrap())
        .collect();
    let other = breaker
        .check(&key("/raw//"), 3)
        .expect("space is available until the first kill");
    for (visit, at) in visits.into_iter().zip([4, 5004, 10004]) {
        visit.settle(Feedback::Killed, at);
    }
    other.settle(Feedback::Killed, 10004);
    assert_eq!(
        breaker.check(&route, 10005).err(),
        Some(BreakerRejection::Open)
    );
    assert_eq!(
        breaker.check(&key("/raw//"), 10005).err(),
        Some(BreakerRejection::Capacity)
    );
    let probe = breaker.check(&route, 15004).unwrap();
    probe.settle(Feedback::Neutral, 15005);
    assert!(breaker.check(&route, 15006).is_ok());
}

#[test]
fn kills_outside_the_anchored_window_start_a_new_count() {
    let route = key("/");
    let breaker = RouteBreaker::new(RouteBreakerConfig::default());
    for at in [1, 10001, 10002, 10003] {
        breaker
            .check(&route, at)
            .unwrap()
            .settle(Feedback::Killed, at);
    }
    assert!(breaker.check(&route, 10004).is_ok());
}
