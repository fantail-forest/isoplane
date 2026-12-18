use super::*;
use std::time::Duration;

use crate::execution_engine::{admission::request::RequestRoute, ExecutionConfig};

#[test]
fn retained_non_timer_work_arms_the_idle_stop() {
    use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
    use crate::fakes::FakeBehaviour;
    use isoplane_test_support::wait_for;
    let executor = executor(crate::fakes::execution_config("background-idle-stop"));
    let module = app(&executor, "background-idle-stop", FakeBehaviour::done());
    let result = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
            Duration::from_secs(10),
        )
        .expect("request completes");
    assert!(wait_for(
        || executor.idle_instances(&module) == Some(1),
        Duration::from_secs(10)
    ));
    let slot = executor.slot(result.instance).expect("warm instance");
    executor
        .futures()
        .alloc(
            slot.id,
            crate::execution_engine::operations::INSTANCE_WORK,
            "http_fetch",
            8,
        )
        .expect("retained operation");
    slot.idle.begin(slot.ctx.background.now());
    let entry = executor.lifecycle.current(&module).unwrap();
    executor.instances.watch_idle_timers(&slot, &entry);
    assert!(wait_for(
        || executor.slot(slot.id).is_none(),
        Duration::from_secs(10)
    ));
    assert_eq!(executor.futures().live_futures(), 0);
    executor.shutdown_blocking();
}

#[test]
fn the_idle_stop_applies_to_timers_and_non_timer_resources() {
    let now = tokio::time::Instant::now();
    let stop_at = now + Duration::from_secs(300);
    for deadline in [None, Some(stop_at), Some(stop_at + Duration::from_secs(1))] {
        assert_eq!(
            IdleStep::after(
                IdleTimers {
                    earliest_deadline: deadline
                },
                stop_at
            ),
            IdleStep::Stop { at: stop_at }
        );
    }
    let due = now + Duration::from_secs(1);
    assert_eq!(
        IdleStep::after(
            IdleTimers {
                earliest_deadline: Some(due)
            },
            stop_at
        ),
        IdleStep::Wake { at: due, stop_at }
    );
}

#[tokio::test(start_paused = true)]
async fn request_completion_starts_a_fresh_idle_window() {
    use tokio::time::Instant;
    let idle = IdleDeadline::default();
    let limit = Duration::from_secs(300);
    idle.begin(Instant::now() + limit);
    tokio::time::advance(Duration::from_secs(200)).await;
    assert!(idle.admit(Instant::now()));
    assert!(idle.stop_at().is_none());
    idle.begin(Instant::now() + limit);
    let next = Instant::now() + limit;
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(idle.stop_at(), Some(next));
    assert!(
        !idle.admit(next),
        "an unprocessed timeout cannot extend the window"
    );
    assert!(!idle.admit(next + Duration::from_secs(1)));
}

#[test]
fn an_idle_instance_with_no_work_is_evicted_without_another_request() {
    use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
    use crate::fakes::FakeBehaviour;
    let executor = executor(ExecutionConfig {
        background_idle_limit_ms: 30,
        ..crate::fakes::execution_config("no-timers")
    });
    let module = app(&executor, "no-timers", FakeBehaviour::done());
    let response = executor
        .dispatch_blocking(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(response.status, 200);
    assert!(
        isoplane_test_support::wait_for(
            || executor.slot(response.instance).is_none(),
            Duration::from_secs(5)
        ),
        "unoccupied stores expire even without pending work"
    );
    assert_eq!(executor.idle_instances(&module), Some(0));
    executor.shutdown_blocking();
}

#[test]
fn expiry_while_reserved_prevents_entry_and_cannot_claim_a_reused_instance() {
    use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
    use crate::fakes::FakeBehaviour;
    let executor = executor(crate::fakes::execution_config("late-idle"));
    let module = app(&executor, "late-idle", FakeBehaviour::done());
    let request = |id| {
        executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(id),
                Duration::from_secs(10),
            )
            .unwrap()
    };
    let first = request(1);
    let slot = executor.slot(first.instance).unwrap();
    let entry = executor.lifecycle.current(&module).unwrap();
    let watch = || {
        let _execution = slot.lock_execution();
        slot.idle
            .0
            .lock()
            .as_ref()
            .unwrap()
            .watch
            .as_ref()
            .unwrap()
            .generation
            .clone()
    };
    let old = watch();
    let second = request(2);
    assert_eq!(first.instance, second.instance);
    assert!(!Arc::ptr_eq(&old, &watch()));
    executor.instances.expire_idle(&entry, &slot, &old);
    assert_eq!(executor.idle_instances(&module), Some(1));
    let (held, source) = executor.instances.reuse_or_restore(&entry, None).unwrap();
    assert_eq!(held.id, first.instance);
    {
        let _execution = held.lock_execution();
        held.idle.begin(held.ctx.background.now());
        assert!(
            !executor.instances.admit_start(&held, source),
            "expiry is rechecked after acquisition"
        );
        assert!(held.is_retiring());
        executor.instances.forget(&held);
        held.discard();
    }
    assert_ne!(request(3).instance, first.instance);
    executor.shutdown_blocking();
}
