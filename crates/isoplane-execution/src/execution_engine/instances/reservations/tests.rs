use super::*;
use parking_lot::Mutex;

use crate::{
    execution_engine::{
        admission::fixtures::RequestRoute,
        completion::{InvocationCompletion, InvocationOwner},
        instances::resident::LifecycleTier,
        scheduling::{
            workers::worker_tests::{app, http, services},
            Visit,
        },
        state::UnstartedCause,
        EngineSource, ExecutionConfig, ExecutionEngine,
    },
    fakes::{execution_config, FakeBehaviour, Step},
};

#[derive(Default)]
struct Recorder {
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
    let Visit::Dispatch(job) = engine.scheduler.ready().pop(0).unwrap() else {
        panic!("missing accepted owner")
    };
    let owner = job.owner().clone();
    engine.scheduler.run_dispatch(*job);
    engine.scheduler.ready().job_done(0);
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
    let Visit::Dispatch(job) = engine.scheduler.ready().pop(0).unwrap() else {
        panic!("missing second dispatch")
    };
    let execution = slot.lock_execution();
    engine.scheduler.run_dispatch(*job);
    engine.scheduler.ready().job_done(0);
    assert!(engine.instances.has_starts(slot.id()));
    for (id, error) in [
        (3, CapacityError::Stopped),
        (4, CapacityError::Expired),
        (5, CapacityError::Unavailable),
    ] {
        let _answer = engine
            .submit(
                revision,
                RequestRoute::Handler { route: "/".into() },
                http(id),
            )
            .unwrap();
        let Visit::Dispatch(job) = engine.scheduler.ready().pop(0).unwrap() else {
            panic!("missing dispatch {id}")
        };
        *ledger.fresh.lock() = Some(error);
        let attempt = engine.scheduler.reserve_start(*job);
        engine.scheduler.ready().job_done(0);
        assert!(
            ledger.fresh.lock().is_none(),
            "ordinary placement skips the queue"
        );
        match (error, attempt) {
            (CapacityError::Unavailable, Ok(lease)) => {
                assert_eq!(lease.resident().id(), slot.id());
                assert!(lease.joined());
                engine
                    .instances
                    .queue_start(lease, tokio::time::Instant::now());
            }
            (CapacityError::Stopped, Err((job, cause @ PlacementError::Stopped)))
            | (CapacityError::Expired, Err((job, cause @ PlacementError::Expired))) => {
                InvocationCompletion::finish_unstarted(*job, UnstartedCause::Placement(cause));
            }
            _ => panic!("unexpected placement after {error:?}"),
        }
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
    engine
        .instances
        .watch_idle_timers(&slot, owner.registration());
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
