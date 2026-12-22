use super::*;
use std::time::Duration;

use crate::execution_engine::{admission::fixtures::RequestRoute, ExecutionConfig};

fn warm() -> (
    Arc<crate::execution_engine::ExecutionEngine>,
    Arc<Registration>,
    Arc<ResidentInstance>,
) {
    use crate::execution_engine::fixtures::{app, executor, http};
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
    // A response and an idle store can both precede final accounting.
    // The setup request must release its generation before we claim the store.
    let entry = executor.lifecycle.current(&module).unwrap();
    assert!(wait_for(
        || executor.idle_instances(&module) == Some(1) && entry.remaining().is_empty(),
        Duration::from_secs(10)
    ));
    let slot = executor.slot(result.instance).expect("warm instance");
    (executor, entry, slot)
}

fn assert_poll_refused(slot: &ResidentInstance) {
    use crate::execution_engine::accounting::{
        reactor::{Attribution, TaskUsage},
        ApplicationUsage,
    };
    use std::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };
    let task = TaskUsage::new(
        Arc::new(ApplicationUsage::new()),
        Attribution::new(slot.background()),
    );
    let mut ran = false;
    {
        let mut work = pin!(task.measure(async { ran = true }));
        assert!(work
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready());
    }
    assert!(!ran, "retained reactor work ran after cutoff");
}

#[test]
fn drain_closes_retained_work_even_while_reclamation_holds_an_idle_store() {
    use isoplane_contracts::lifecycle::ApplicationLifecycle;
    let (engine, entry, slot) = warm();
    let claim = engine
        .instances
        .placement(&entry)
        .claim_idle(slot.id())
        .unwrap();

    let drained = futures::executor::block_on(engine.drain(&entry.id(), std::time::Instant::now()));
    assert!(drained.unwrap().is_empty());
    assert_poll_refused(&slot);
    drop(claim);
    engine.shutdown_blocking();
}

#[test]
fn retained_non_timer_work_arms_the_idle_stop() {
    use isoplane_test_support::wait_for;
    let (executor, entry, slot) = warm();
    executor
        .futures()
        .alloc(
            slot.id(),
            crate::execution_engine::operations::INSTANCE_WORK,
            "http_fetch",
            8,
        )
        .expect("retained operation");
    {
        use isoplane_sandbox::wasm_sandbox::{ControlSignal, SignalResult};
        let _turn = slot.lock_execution();
        let retained = slot
            .scopes()
            .test_platform()
            .test_context(&slot.scopes().test_platform().test_retained())
            .unwrap();
        assert!(slot.scopes().idle_deadline().admit());
        slot.scopes().idle_deadline().arm(Duration::ZERO);

        // Keep the turn while the expiry worker waits. A retained task
        // with available credit must already be unable to run.
        assert_poll_refused(&slot);

        slot.background().charge(Duration::from_secs(30));
        assert_eq!(
            retained.callbacks().signal(ControlSignal::Background),
            SignalResult::Inactive,
            "a throttled callback cannot request a turn at the idle deadline"
        );
    }
    executor.instances.watch_idle(&slot, &entry);
    assert!(wait_for(
        || executor.slot(slot.id()).is_none(),
        Duration::from_secs(10)
    ));
    assert_eq!(executor.futures().live_futures(), 0);
    executor.shutdown_blocking();
}

#[tokio::test(start_paused = true)]
async fn request_completion_starts_a_fresh_idle_window() {
    use isoplane_contracts::identity::InstanceId;
    use tokio::time::Instant;

    let resident = crate::fakes::instance_ctx(InstanceId::fixture(1), Default::default());
    let idle = resident.idle_deadline();
    let work = resident.background();
    let limit = Duration::from_secs(300);
    idle.arm(limit);
    tokio::time::advance(Duration::from_secs(200)).await;
    assert!(idle.admit());
    assert!(idle.stop_at().is_none());
    idle.arm(limit);
    let next = Instant::now() + limit;
    work.charge(Duration::from_millis(10));
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(
        idle.stop_at(),
        Some(next),
        "background work cannot renew the idle window"
    );
    tokio::time::advance(limit - Duration::from_secs(1)).await;
    assert_eq!(Instant::now(), next);
    assert!(
        !idle.admit(),
        "an unprocessed timeout cannot extend the window"
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    assert!(!idle.admit());
}

#[test]
fn an_idle_instance_with_no_work_is_evicted_without_another_request() {
    use crate::execution_engine::fixtures::{app, executor, http};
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
    use crate::execution_engine::fixtures::{app, executor, http};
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
        slot.scopes()
            .idle_deadline()
            .window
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
    assert_eq!(held.id(), first.instance);
    {
        let _execution = held.lock_execution();
        assert!(held.scopes().idle_deadline().admit());
        held.scopes().idle_deadline().arm(Duration::ZERO);
        assert!(
            !executor.instances.admit_start(&held, source),
            "expiry is rechecked after acquisition"
        );
        assert!(held.is_retiring());
        executor.instances.discard(&held);
    }
    assert_ne!(request(3).instance, first.instance);
    executor.shutdown_blocking();
}
