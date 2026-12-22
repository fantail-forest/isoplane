use super::*;
use isoplane_contracts::capacity::ExecutionCapacity;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    execution_engine::{
        admission::fixtures::RequestRoute,
        completion::{InvocationCompletion, InvocationOwner},
        fixtures::{app, http, services},
        instances::resident::LifecycleTier,
        state::UnstartedCause,
        EngineSource, ExecutionConfig, ExecutionEngine,
    },
    fakes::{execution_config, FakeBehaviour, Step},
};

#[derive(Default)]
struct Recorder {
    paused: AtomicBool,
    deny: Option<&'static str>,
    fresh: Mutex<Option<CapacityError>>,
    events: Arc<Mutex<Vec<String>>>,
}

struct Grant(&'static str, Arc<Mutex<Vec<String>>>);

impl Drop for Grant {
    fn drop(&mut self) {
        self.1.lock().push(format!("-{}", self.0));
    }
}

#[async_trait::async_trait]
impl ExecutionCapacity for Recorder {
    fn starts_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    async fn reserve(
        &self,
        request: CapacityRequest,
        policy: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        assert!(matches!(policy, ReservationPolicy::TryNow(None)));
        let resource = match request {
            CapacityRequest::Instance { .. } => {
                if let Some(cause) = self.fresh.lock().take() {
                    return Err(cause);
                }
                "instance"
            }
            CapacityRequest::Memory { .. } => "memory",
            CapacityRequest::RequestSlot { .. } => "request",
            CapacityRequest::WorkerTurn { .. } => "worker",
        };
        if self.deny == Some(resource) {
            return Err(CapacityError::Exhausted);
        }
        self.events.lock().push(format!("+{resource}"));
        Ok(CapacityLease::hold(Grant(resource, self.events.clone())))
    }
}

fn exercise(
    provider: Arc<Recorder>,
    behaviour: FakeBehaviour,
) -> (Arc<ExecutionEngine>, Arc<InvocationOwner>) {
    let engine = ExecutionEngine::assemble(
        ExecutionConfig {
            exec_threads: 0,
            ..execution_config("lease-test")
        },
        services(),
        provider,
        Default::default(),
        EngineSource::Isolated,
    )
    .unwrap();
    let module = app(&engine, "lease-test", behaviour);
    let _response = engine
        .submit(
            &module,
            RequestRoute::Handler { route: "/".into() },
            http(1),
        )
        .unwrap();
    let owner = engine.scheduler.run_queued_dispatch();
    (engine, owner)
}

#[test]
fn a_park_keeps_its_request_slot_until_shutdown() {
    let ledger = Arc::new(Recorder::default());
    let (engine, owner) = exercise(
        ledger.clone(),
        FakeBehaviour::program([Step::Park { imports: vec![] }]),
    );
    assert_eq!(*ledger.events.lock(), ["+instance", "+memory", "+request"]);
    assert!(owner.outcome().is_none());
    engine.shutdown_blocking();
    assert_eq!(
        *ledger.events.lock(),
        [
            "+instance",
            "+memory",
            "+request",
            "-request",
            "-memory",
            "-instance"
        ]
    );
    assert_eq!(owner.outcome(), Some(("cell_stopped", 503)));
}

#[test]
fn stopping_an_idle_engine_returns_residency_even_with_a_retained_context() {
    let ledger = Arc::new(Recorder::default());
    let (engine, owner) = exercise(ledger.clone(), FakeBehaviour::done());
    let held = engine.slot(owner.instance().unwrap()).unwrap();
    assert_eq!(
        *ledger.events.lock(),
        ["+instance", "+memory", "+request", "-request"]
    );
    engine.shutdown_blocking();
    assert_eq!(held.state(), LifecycleTier::Discarded);
    assert_eq!(
        *ledger.events.lock(),
        [
            "+instance",
            "+memory",
            "+request",
            "-request",
            "-memory",
            "-instance"
        ]
    );
    assert!(engine.resident_ids().is_empty());
}

#[test]
fn refused_resources_release_only_provisional_grants_and_never_enter() {
    for (resource, reason, remaining) in [
        ("instance", "instance_capacity_unavailable", vec![]),
        (
            "memory",
            "memory_capacity_unavailable",
            vec!["+instance", "-instance"],
        ),
        (
            "request",
            "instance_capacity_unavailable",
            vec!["+instance", "+memory"],
        ),
    ] {
        let ledger = Arc::new(Recorder {
            deny: Some(resource),
            ..Default::default()
        });
        let (engine, owner) = exercise(ledger.clone(), FakeBehaviour::done());
        assert_eq!(owner.usage().slices, 0);
        assert_eq!(owner.outcome(), Some((reason, 503)));
        assert_eq!(*ledger.events.lock(), remaining);
        engine.shutdown_blocking();
    }
}

#[test]
fn an_interrupted_slot_grant_preserves_the_parked_request_and_releases_the_join() {
    use std::time::Duration;

    #[derive(Default)]
    struct Interrupt(AtomicBool);

    #[async_trait::async_trait]
    impl ExecutionCapacity for Interrupt {
        async fn reserve(
            &self,
            request: CapacityRequest,
            policy: ReservationPolicy,
        ) -> Result<CapacityLease, CapacityError> {
            policy.check(false)?;
            if matches!(request, CapacityRequest::RequestSlot { .. })
                && self.0.swap(false, Ordering::AcqRel)
            {
                panic!("interrupted request reservation");
            }
            Ok(CapacityLease::hold(()))
        }
    }

    let provider = Arc::new(Interrupt::default());
    let engine = ExecutionEngine::assemble(
        ExecutionConfig {
            exec_threads: 1,
            requests_per_instance: std::num::NonZeroU16::new(2).unwrap(),
            ..execution_config("request-grant")
        },
        services(),
        provider.clone(),
        Default::default(),
        EngineSource::Isolated,
    )
    .unwrap();
    let module = app(
        &engine,
        "request-grant",
        FakeBehaviour::program([
            Step::Park { imports: vec![] },
            Step::Done {
                status: 201,
                body: vec![],
            },
        ]),
    );
    let route = || RequestRoute::Handler { route: "/".into() };
    let parked = engine.submit(&module, route(), http(1)).unwrap();
    let first = engine.scheduler.run_queued_dispatch();
    let id = first.instance().unwrap();

    provider.0.store(true, Ordering::Release);
    engine.scheduler.start_workers().unwrap();
    let dispatch = |n| {
        engine
            .dispatch_blocking(&module, route(), http(n), Duration::from_secs(10))
            .unwrap()
    };
    let failed = dispatch(2);
    assert_eq!(failed.trap.as_deref(), Some("host_panic"));
    let next = dispatch(3);
    assert_eq!(
        next.instance, id,
        "the second place must be available again"
    );
    assert_eq!(next.status, 201);
    assert!(first.outcome().is_none());
    engine.shutdown_blocking();
    assert_eq!(parked.try_recv().unwrap().status, 503);
}

#[test]
fn a_failed_acquisition_gets_one_final_join_unless_the_attempt_ended() {
    let ledger = Arc::new(Recorder::default());
    let (engine, owner) = exercise(
        ledger.clone(),
        FakeBehaviour::program([Step::Park { imports: vec![] }]),
    );
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    let revision = owner.registration().revision();
    let _answer = engine
        .submit(
            revision,
            RequestRoute::Handler { route: "/".into() },
            http(2),
        )
        .unwrap();
    let execution = slot.lock_execution();
    engine.scheduler.run_queued_dispatch();
    assert!(engine.instances.has_starts(slot.id()));
    for (id, error, paused) in [
        (3, CapacityError::Stopped, false),
        (4, CapacityError::Expired, false),
        // A closed host can still have its pressure gate up. It must
        // not admit another join behind the already queued request.
        (5, CapacityError::Stopped, true),
        (6, CapacityError::Unavailable, false),
    ] {
        let _answer = engine
            .submit(
                revision,
                RequestRoute::Handler { route: "/".into() },
                http(id),
            )
            .unwrap();
        ledger.paused.store(paused, Ordering::Relaxed);
        *ledger.fresh.lock() = Some(error);
        let attempt = engine.scheduler.reserve_queued_start();
        match (error, attempt) {
            (CapacityError::Unavailable, Ok(lease)) => {
                assert_eq!(lease.instance(), slot.id());
                assert!(lease.joined());
                engine
                    .instances
                    .queue_start(lease, tokio::time::Instant::now());
            }
            (CapacityError::Stopped, Err((job, cause @ PlacementError::Stopped)))
            | (CapacityError::Expired, Err((job, cause @ PlacementError::Expired))) => {
                InvocationCompletion::finish_unstarted(*job, UnstartedCause::Placement(cause));
            }
            _ => panic!("unexpected placement after {error:?}, paused={paused}"),
        }
        assert!(
            ledger.fresh.lock().is_none(),
            "ordinary placement skips the queue"
        );
    }
    assert_eq!(*ledger.events.lock(), ["+instance", "+memory", "+request"]);
    drop(execution);
    engine.shutdown_blocking();
}

#[test]
fn a_delayed_timer_installation_cannot_arm_an_occupied_instance() {
    let (engine, owner) = exercise(
        Arc::new(Recorder::default()),
        FakeBehaviour::program([Step::Park { imports: vec![] }]),
    );
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    assert!(slot.idle_stop_at().is_none());
    engine.instances.watch_idle(&slot, owner.registration());
    assert!(
        slot.idle_stop_at().is_none(),
        "a delayed callback must not create a deadline"
    );
    engine.shutdown_blocking();
}

#[test]
fn discard_while_borrowed_keeps_the_residency_charge_until_backend_release() {
    let ledger = Arc::new(Recorder::default());
    let (engine, owner) = exercise(ledger.clone(), FakeBehaviour::done());
    let slot = engine.slot(owner.instance().unwrap()).unwrap();
    let permit = slot.hold_store();
    slot.discard();
    assert_eq!(slot.state(), LifecycleTier::Discarded);
    assert_eq!(
        *ledger.events.lock(),
        ["+instance", "+memory", "+request", "-request"],
        "the revoked backend still owns the mapping"
    );
    drop(permit);
    assert_eq!(
        *ledger.events.lock(),
        [
            "+instance",
            "+memory",
            "+request",
            "-request",
            "-memory",
            "-instance"
        ]
    );
    engine.shutdown_blocking();
    assert_eq!(ledger.events.lock().len(), 6);
}
