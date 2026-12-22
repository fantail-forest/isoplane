use super::*;
use parking_lot::Mutex;
use std::{
    sync::Weak,
    time::{Duration, Instant},
};

use isoplane_contracts::streams::BodyReader;

use crate::{
    execution_engine::{
        completion::TerminalReason,
        fixtures::{app, executor, head},
        instances,
        reclamation::ReclaimProgress,
        shutdown::ShutdownStatus,
        EngineSource, ExecutionConfig, ExecutionEngine, PressureRelief,
    },
    fakes::{execution_config, FakeBehaviour},
};

struct Empty;

#[async_trait::async_trait]
impl BodyReader for Empty {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        panic!("a bodyless invocation cannot read an upload")
    }
}

async fn submit(
    dispatcher: &ExecutionEngine,
    target: InvocationTarget,
    permit: impl Send + Sync + 'static,
    deadline: MatchDeadline,
    cancel: Cancellation,
) -> Result<Accepted, Refusal> {
    let invocation = work(&target, permit);
    InvocationDispatcher::dispatch(dispatcher, target, invocation, deadline, cancel).await
}

fn work(target: &InvocationTarget, permit: impl Send + Sync + 'static) -> Invocation {
    Invocation::http(
        isoplane_contracts::identity::InvocationId::issue().unwrap(),
        head(),
        isoplane_contracts::streams::Upload::new(false, Some(Box::new(Empty))),
        isoplane_contracts::dispatch::WorkPermit::hold(target, Box::new(permit)),
    )
}

fn target(engine: &ExecutionEngine, name: &str) -> InvocationTarget {
    engine
        .local_target(&Revision::new(name, "v1"))
        .unwrap()
        .pin(Arc::new(()))
        .unwrap()
}

fn local_id(target: &InvocationTarget) -> isoplane_contracts::identity::RegistrationId {
    let (id, _) = target
        .identity()
        .local_registration()
        .expect("fixture needs a local registration");
    id
}

fn engine() -> Arc<ExecutionEngine> {
    let engine = executor(ExecutionConfig {
        exec_threads: 0,
        queue_depth_per_worker: 2,
        ..execution_config("receipts")
    });
    app(&engine, "first", FakeBehaviour::done());
    app(&engine, "second", FakeBehaviour::done());
    engine
}

#[tokio::test]
async fn displacing_a_waiter_accepts_the_newcomer_and_settles_only_the_displaced_owner() {
    let engine = engine();
    let first = submit(
        engine.as_ref(),
        target(&engine, "first"),
        (),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    let (permit, mut released) = oneshot::channel::<()>();
    let destination = target(&engine, "first");
    let work_to_displace = work(&destination, permit);
    let attempt = work_to_displace.id;
    let displaced = InvocationDispatcher::dispatch(
        engine.as_ref(),
        destination,
        work_to_displace,
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    assert!(matches!(
        released.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let (refused, mut returned) = oneshot::channel::<()>();
    assert!(matches!(
        submit(
            engine.as_ref(),
            target(&engine, "first"),
            refused,
            MatchDeadline::None,
            Cancellation::new()
        )
        .await,
        Err(Refusal::Overloaded)
    ));
    assert!(matches!(
        returned.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    let newcomer = submit(
        engine.as_ref(),
        target(&engine, "second"),
        (),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    assert_eq!(displaced.id(), attempt);
    let id = displaced.id();
    assert!(matches!(
        released.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    let outcome = displaced.finish().await;
    assert_eq!(outcome.invocation, id);
    assert_eq!(outcome.reason, TerminalReason::Shed);
    assert_eq!((outcome.instance, outcome.slices), (None, 0));
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    for accepted in [first, newcomer] {
        let id = accepted.id();
        let outcome = accepted.finish().await;
        assert_eq!(outcome.invocation, id);
        assert_eq!(outcome.reason, TerminalReason::Stopped);
    }
}

#[tokio::test]
async fn only_cancellation_after_acceptance_has_a_terminal_result() {
    let engine = engine();
    let cancel = Cancellation::new();
    let expired = MatchDeadline::At(Instant::now());
    assert!(matches!(
        submit(
            engine.as_ref(),
            target(&engine, "first"),
            (),
            expired,
            cancel.clone()
        )
        .await,
        Err(Refusal::Expired)
    ));
    let pending = submit(
        engine.as_ref(),
        target(&engine, "first"),
        (),
        MatchDeadline::None,
        cancel.clone(),
    )
    .await
    .unwrap();
    cancel.cancel();
    assert!(matches!(
        submit(
            engine.as_ref(),
            target(&engine, "first"),
            (),
            expired,
            cancel
        )
        .await,
        Err(Refusal::Cancelled)
    ));
    engine.scheduler.run_queued_dispatch();
    let outcome = pending.finish().await;
    assert_eq!(outcome.reason, TerminalReason::RequestCancelled);
    assert_eq!((outcome.instance, outcome.slices), (None, 0));
    assert!(engine.resident_ids().is_empty());
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn an_old_dispatch_right_cannot_name_a_new_registration_of_the_same_revision() {
    let engine = engine();
    let revision = Revision::new("first", "v1");
    let previous = engine.local_target(&revision).unwrap();
    let old = previous.pin(Arc::new(())).unwrap();
    let entry = Arc::downgrade(&engine.lifecycle.current(&revision).unwrap());
    engine.retire_module(&revision);
    assert!(previous.pin(Arc::new(())).is_none());
    app(
        &engine,
        "first",
        FakeBehaviour::program([crate::fakes::Step::Done {
            status: 409,
            body: vec![],
        }]),
    );
    let new = target(&engine, "first");
    assert_ne!(local_id(&old), local_id(&new));
    for (pin, status) in [(old, 200), (new, 409)] {
        let generation = local_id(&pin);
        let mut accepted = submit(
            engine.as_ref(),
            pin,
            (),
            MatchDeadline::None,
            Cancellation::new(),
        )
        .await
        .expect("a pre-drain pin can run once");
        let owner = engine.scheduler.run_queued_dispatch();
        assert_eq!(owner.registration().id(), generation);
        assert_eq!(
            accepted.reply().await.unwrap().unwrap().head().status,
            status
        );
        assert_eq!(accepted.finish().await.reason, TerminalReason::Success);
    }
    assert!(
        entry.upgrade().is_none(),
        "retirement releases all generation state"
    );
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn a_right_cannot_cross_engines_or_reuse_the_instance_work_id() {
    let a = engine();
    let b = engine();
    let dispatch = |pin| {
        submit(
            b.as_ref(),
            pin,
            (),
            MatchDeadline::None,
            Cancellation::new(),
        )
    };
    assert!(matches!(
        dispatch(target(&a, "first")).await,
        Err(Refusal::StaleTarget)
    ));
    b.admission.next_dispatch.store(u64::MAX, Ordering::Relaxed);
    assert!(matches!(
        dispatch(target(&b, "first")).await,
        Err(Refusal::Unavailable)
    ));
    assert_eq!(b.scheduler.queued_count(), 0);
    assert_eq!(a.shutdown().await, ShutdownStatus::Stopped);
    assert_eq!(b.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn cancelling_a_reserved_start_cannot_be_misreported_as_load_shedding() {
    let engine = engine();
    let cancel = Cancellation::new();
    let (permit, mut released) = oneshot::channel::<()>();
    let accepted = submit(
        engine.as_ref(),
        target(&engine, "first"),
        permit,
        MatchDeadline::None,
        cancel.clone(),
    )
    .await
    .unwrap();
    engine.scheduler.retry_queued_start(|| {
        assert!(matches!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        cancel.cancel();
    });
    assert_eq!(engine.scheduler.queued_count(), 0);
    let outcome = accepted.finish().await;
    assert_eq!(outcome.reason, TerminalReason::RequestCancelled);
    assert_eq!(outcome.slices, 0);
    assert!(matches!(
        released.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

struct Contended {
    first_poll: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    blocked: tokio::sync::Notify,
    turns: Arc<tokio::sync::Semaphore>,
    calls: AtomicU64,
}

#[async_trait::async_trait]
impl isoplane_contracts::capacity::ExecutionCapacity for Contended {
    async fn reserve(
        &self,
        request: isoplane_contracts::capacity::CapacityRequest,
        policy: isoplane_contracts::capacity::ReservationPolicy,
    ) -> Result<
        isoplane_contracts::capacity::CapacityLease,
        isoplane_contracts::capacity::CapacityError,
    > {
        use isoplane_contracts::capacity::*;
        if let CapacityRequest::WorkerTurn {
            revision,
            work: WorkClass::Start(_),
        } = request
        {
            assert_eq!(policy, ReservationPolicy::Wait(None));
            if revision.app == "first" {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let during_poll = self.first_poll.lock().take();
                if let Some(submit) = during_poll {
                    submit();
                }
                self.blocked.notify_one();
                return Ok(CapacityLease::hold(
                    self.turns.clone().acquire_owned().await.unwrap(),
                ));
            }
        }
        Ok(CapacityLease::hold(()))
    }
}

fn contended(depth: usize) -> (Arc<ExecutionEngine>, Arc<Contended>) {
    use crate::execution_engine::fixtures::services;
    let capacity = Arc::new(Contended {
        first_poll: Mutex::default(),
        blocked: tokio::sync::Notify::new(),
        turns: Arc::new(tokio::sync::Semaphore::new(0)),
        calls: AtomicU64::new(0),
    });
    let engine = ExecutionEngine::launch(
        ExecutionConfig {
            exec_threads: 1,
            queue_depth_per_worker: depth,
            ..execution_config("turns")
        },
        services(),
        capacity.clone(),
        crate::execution_engine::accounting::ExecutionReports::default(),
        EngineSource::Isolated,
    )
    .unwrap();
    app(&engine, "first", FakeBehaviour::done());
    app(&engine, "second", FakeBehaviour::done());
    (engine, capacity)
}

async fn blocked_turn(
    engine: &Arc<ExecutionEngine>,
    provider: &Contended,
    cancel: Cancellation,
) -> Accepted {
    let owner = submit(
        engine.as_ref(),
        target(engine, "first"),
        (),
        MatchDeadline::None,
        cancel,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), provider.blocked.notified())
        .await
        .expect("provider never polled");
    owner
}

#[tokio::test]
async fn a_pending_worker_grant_does_not_block_the_only_thread_or_debit_twice() {
    let (engine, provider) = contended(2);
    let mut first = blocked_turn(&engine, &provider, Cancellation::new()).await;
    let mut second = submit(
        engine.as_ref(),
        target(&engine, "second"),
        (),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(5), second.reply())
        .await
        .expect("independent turn hung");
    assert_eq!(completed.unwrap().unwrap().head().status, 200);
    assert_eq!(second.finish().await.reason, TerminalReason::Success);
    provider.turns.add_permits(1);
    let resumed = tokio::time::timeout(Duration::from_secs(5), first.reply())
        .await
        .expect("resumed start hung");
    assert_eq!(resumed.unwrap().unwrap().head().status, 200);
    assert_eq!(first.finish().await.slices, 1);
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
    assert_eq!(provider.turns.available_permits(), 1);
}

#[tokio::test]
async fn cancelled_or_stopped_waiters_never_enter_the_guest() {
    for stop in [false, true] {
        let (engine, provider) = contended(2);
        let cancel = Cancellation::new();
        let accepted = blocked_turn(&engine, &provider, cancel.clone()).await;
        if stop {
            assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
        } else {
            cancel.cancel();
        }
        let outcome = tokio::time::timeout(Duration::from_secs(5), accepted.finish())
            .await
            .expect("a pending grant retained the terminal sender");
        assert_eq!(
            outcome.reason,
            if stop {
                TerminalReason::Stopped
            } else {
                TerminalReason::RequestCancelled
            }
        );
        assert_eq!((outcome.instance, outcome.slices), (None, 0));
        assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    }
}

#[tokio::test]
async fn observations_follow_receipts_and_report_refusals_without_a_terminal() {
    use crate::execution_engine::fixtures::services;
    use isoplane_contracts::observation::{ExecutionEvent, ExecutionPhase, ExecutionWork};
    let (sender, mut events) = tokio::sync::mpsc::channel(8);
    let config = ExecutionConfig {
        exec_threads: 0,
        ..execution_config("observed")
    };
    let capacity = instances::test_capacity::TestCapacity::for_host(&config);
    let engine = ExecutionEngine::assemble(
        config,
        services(),
        capacity,
        accounting::ExecutionReports::new(Arc::new(sender)),
        EngineSource::Isolated,
    )
    .unwrap();
    app(&engine, "first", FakeBehaviour::done());
    let destination = target(&engine, "first");
    let registration = local_id(&destination);
    let refused = work(&destination, ());
    let denied = refused.id;
    assert!(matches!(
        InvocationDispatcher::dispatch(
            engine.as_ref(),
            destination,
            refused,
            MatchDeadline::At(Instant::now()),
            Cancellation::new()
        )
        .await,
        Err(Refusal::Expired)
    ));
    let mut accepted = submit(
        engine.as_ref(),
        target(&engine, "first"),
        (),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    let id = accepted.id();
    engine.scheduler.run_queued_dispatch();
    assert_eq!(accepted.reply().await.unwrap().unwrap().head().status, 200);
    let outcome = accepted.finish().await;
    let mut next = || {
        let ExecutionEvent::Work(event) = events.try_recv().expect("missing report") else {
            panic!("unexpected ingress event")
        };
        assert_eq!(event.target.id(), registration);
        assert_eq!(event.target.revision(), &Revision::new("first", "v1"));
        event.phase
    };
    assert_eq!(
        next(),
        ExecutionPhase::Admission {
            invocation: denied,
            decision: Err(Refusal::Expired)
        }
    );
    assert_eq!(
        next(),
        ExecutionPhase::Admission {
            invocation: id,
            decision: Ok(())
        }
    );
    let ExecutionPhase::Terminal(measurement) = next() else {
        panic!("missing final measurement")
    };
    assert_eq!(measurement.work, ExecutionWork::Invocation(id));
    assert_eq!(
        (
            measurement.instance,
            measurement.occupied_ns,
            measurement.reason
        ),
        (outcome.instance, outcome.occupied_ns, outcome.reason)
    );
    assert_eq!(measurement.slices, 1);
    assert!(events.try_recv().is_err());
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn panicking_observers_cannot_change_admission_or_settlement() {
    use crate::execution_engine::fixtures::services;
    use isoplane_contracts::observation::*;
    struct Broken;
    impl ExecutionObserver for Broken {
        fn try_record(&self, _event: ExecutionEvent) -> Result<(), ObservationError> {
            panic!("injected telemetry failure")
        }
    }
    let config = ExecutionConfig {
        exec_threads: 1,
        ..execution_config("observer-panic")
    };
    let capacity = instances::test_capacity::TestCapacity::for_host(&config);
    let engine = ExecutionEngine::launch(
        config,
        services(),
        capacity,
        accounting::ExecutionReports::new(Arc::new(Broken)),
        EngineSource::Isolated,
    )
    .unwrap();
    app(&engine, "first", FakeBehaviour::done());
    let mut accepted = submit(
        engine.as_ref(),
        target(&engine, "first"),
        (),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    assert_eq!(accepted.reply().await.unwrap().unwrap().head().status, 200);
    assert_eq!(accepted.finish().await.reason, TerminalReason::Success);
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

mod activation {
    use super::*;
    use crate::execution_engine::fixtures::{manifest, services};
    use crate::fakes::FakeActivator;
    use isoplane_contracts::lifecycle::ApplicationLifecycle;
    use isoplane_contracts::lifecycle::{
        LifecycleError as Error, RevisionRegistration, SelectionDecision as Decision,
    };
    use isoplane_providers::application_secret_source::SettingsSnapshot;
    use tokio::time::timeout;

    const LIMIT: Duration = Duration::from_secs(5);

    fn candidate() -> (Arc<ExecutionEngine>, RevisionRegistration) {
        candidate_with(3, || Ok(()))
    }

    fn candidate_with(
        queue_depth_per_worker: usize,
        during_first_restore: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
    ) -> (Arc<ExecutionEngine>, RevisionRegistration) {
        use isoplane_sandbox::wasm_sandbox::testing::{
            InstanceSource, PlatformServices, StoreBackend,
        };
        struct Restoring<F> {
            source: FakeActivator,
            first: Mutex<Option<F>>,
        }
        impl<F: FnOnce() -> anyhow::Result<()> + Send + 'static> InstanceSource for Restoring<F> {
            fn module(&self) -> &Revision {
                self.source.module()
            }
            fn activate(
                &self,
                bindings: Box<dyn PlatformServices>,
            ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
                let store = self.source.activate(bindings)?;
                if let Some(during_restore) = self.first.lock().take() {
                    during_restore()?;
                }
                Ok(store)
            }
        }

        let engine = ExecutionEngine::new(
            ExecutionConfig {
                exec_threads: 1,
                queue_depth_per_worker,
                ..execution_config("rollout")
            },
            services(),
        )
        .unwrap();
        let revision = Revision::new("candidate", "v1");
        let grant = SettingsSnapshot::freeze("acme", revision.clone(), Default::default(), vec![])
            .unwrap()
            .authorize("acme", &revision)
            .unwrap();
        let registration = engine
            .register_generation(
                "acme",
                Arc::new(Restoring {
                    source: FakeActivator::named(revision, FakeBehaviour::done()),
                    first: Mutex::new(Some(during_first_restore)),
                }),
                manifest("candidate"),
                grant,
                true,
            )
            .unwrap();
        (engine, registration)
    }

    async fn invoke(engine: &ExecutionEngine, name: &str, cancel: Cancellation) -> Accepted {
        submit(
            engine,
            target(engine, name),
            (),
            MatchDeadline::None,
            cancel,
        )
        .await
        .unwrap()
    }

    async fn serving(mut accepted: Accepted) {
        assert_eq!(accepted.reply().await.unwrap().unwrap().head().status, 200);
        assert_eq!(accepted.finish().await.reason, TerminalReason::Success);
    }

    #[tokio::test]
    async fn a_failed_private_restore_reaches_the_decision_owner_before_publication() {
        let (engine, mut registration) = candidate_with(1, || anyhow::bail!("restore refused"));
        let accepted = invoke(&engine, "candidate", Cancellation::new()).await;
        assert_eq!(
            timeout(LIMIT, registration.first_use()).await.unwrap(),
            Err(Error::Verification)
        );
        let outcome = timeout(LIMIT, accepted.finish()).await.unwrap();
        assert_eq!(
            (outcome.reason, outcome.slices),
            (TerminalReason::AcquisitionFailed, 0)
        );
        assert_eq!(registration.confirm(Decision::Selected), Err(Error::Stale));
        assert_eq!(registration.confirm(Decision::Rejected), Err(Error::Stale));
        assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    }

    #[tokio::test]
    async fn a_private_restore_waits_for_the_owner_without_blocking_a_worker() {
        let (engine, mut registration) = candidate();
        let id = registration.id();
        let mut duplicate = registration.pin();
        assert_eq!(
            timeout(LIMIT, duplicate.first_use()).await.unwrap(),
            Err(Error::Denied)
        );
        assert_eq!(duplicate.confirm(Decision::Rejected), Err(Error::Denied));
        drop(duplicate);
        assert_eq!(
            engine.check_ready(&id, Instant::now()).await,
            Err(Error::Unavailable)
        );
        engine
            .check_ready(&id, Instant::now() + LIMIT)
            .await
            .unwrap();
        assert!(engine.resident_ids().is_empty());
        use futures::FutureExt;
        assert!(
            registration.first_use().now_or_never().is_none(),
            "probe must not report first use"
        );
        let one = invoke(&engine, "candidate", Cancellation::new()).await;
        timeout(LIMIT, registration.first_use())
            .await
            .unwrap()
            .unwrap();
        let two = invoke(&engine, "candidate", Cancellation::new()).await;
        app(&engine, "independent", FakeBehaviour::done());
        timeout(
            LIMIT,
            serving(invoke(&engine, "independent", Cancellation::new()).await),
        )
        .await
        .expect("selection retained the only worker");
        assert_eq!(
            engine.resident_ids().len(),
            1,
            "private store visible before confirmation"
        );
        registration.confirm(Decision::VisibleUnconfirmed).unwrap();
        registration.confirm(Decision::VisibleUnconfirmed).unwrap();
        assert_eq!(registration.confirm(Decision::Rejected), Err(Error::Stale));
        timeout(LIMIT, serving(one)).await.unwrap();
        timeout(LIMIT, serving(two)).await.unwrap();
        assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    }

    #[tokio::test]
    async fn a_cancelled_readiness_check_keeps_its_restore_in_the_drain() {
        let (entered, restoring) = oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let (engine, registration) = candidate_with(1, move || {
            entered.send(()).unwrap();
            resume.recv_timeout(LIMIT)?;
            Ok(())
        });
        let id = registration.id();
        tokio::select! {
            biased;
            result = engine.check_ready(&id, Instant::now() + LIMIT) => {
                panic!("readiness returned while restore was held: {result:?}");
            }
            started = timeout(LIMIT, restoring) => started.unwrap().unwrap(),
        }
        let Err(Error::TimedOut(report)) = engine.drain(&id, Instant::now()).await else {
            panic!("drain lost the running restore");
        };
        assert_eq!(report.work, 1);
        assert!(!report.decision_pending);
        drop(registration);
        release.send(()).unwrap();
        assert!(engine
            .drain(&id, Instant::now() + LIMIT)
            .await
            .unwrap()
            .is_empty());
        assert!(engine.resident_ids().is_empty());
        assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    }

    #[tokio::test]
    async fn a_new_request_cannot_displace_the_first_restore_waiting_for_selection() {
        let (entered, restoring) = oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let (engine, mut registration) = candidate_with(1, move || {
            entered.send(()).unwrap();
            resume.recv_timeout(LIMIT).unwrap();
            Ok(())
        });
        let mut first = invoke(&engine, "candidate", Cancellation::new()).await;
        timeout(LIMIT, restoring).await.unwrap().unwrap();
        // The worker is restoring a private store. It still needs its
        // original place while the publisher commits the selection.
        let later = submit(
            &engine,
            target(&engine, "candidate"),
            (),
            MatchDeadline::None,
            Cancellation::new(),
        )
        .await;
        release.send(()).unwrap();
        timeout(LIMIT, registration.first_use())
            .await
            .unwrap()
            .unwrap();
        registration.confirm(Decision::Selected).unwrap();
        let reply = timeout(LIMIT, first.reply()).await.unwrap();
        let outcome = timeout(LIMIT, first.finish()).await.unwrap();
        assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
        assert_eq!(
            (outcome.reason, outcome.slices),
            (TerminalReason::Success, 1)
        );
        assert_eq!(reply.unwrap().unwrap().head().status, 200);
        assert!(matches!(later, Err(Refusal::Overloaded)));
    }

    #[tokio::test]
    async fn a_cancelled_first_client_does_not_decide_the_rollout() {
        for during_restore in [true, false] {
            let cancel = Cancellation::new();
            let client = cancel.clone();
            let (engine, mut registration) = candidate_with(1, move || {
                if during_restore {
                    client.cancel();
                }
                Ok(())
            });
            let accepted = invoke(&engine, "candidate", cancel.clone()).await;
            timeout(LIMIT, registration.first_use())
                .await
                .unwrap()
                .unwrap();
            if !during_restore {
                cancel.cancel();
            }
            let outcome = timeout(LIMIT, accepted.finish()).await.unwrap();
            assert_eq!(
                (outcome.reason, outcome.slices),
                (TerminalReason::RequestCancelled, 0)
            );
            registration.confirm(Decision::Selected).unwrap();
            timeout(
                LIMIT,
                serving(invoke(&engine, "candidate", Cancellation::new()).await),
            )
            .await
            .unwrap();
            assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
        }
    }

    #[tokio::test]
    async fn a_drain_fences_issuance_and_waits_for_commit_and_outstanding_rights() {
        let (engine, mut registration) = candidate();
        let id = registration.id();
        let pin = target(&engine, "candidate");
        let accepted = invoke(&engine, "candidate", Cancellation::new()).await;
        timeout(LIMIT, registration.first_use())
            .await
            .unwrap()
            .unwrap();
        let Err(Error::TimedOut(report)) = engine.drain(&id, Instant::now()).await else {
            panic!("outstanding commit")
        };
        assert!(report.decision_pending && report.work == 1 && report.pins >= 1);
        assert!(registration.target().pin(Arc::new(())).is_none());
        assert_eq!(
            engine.check_ready(&id, Instant::now() + LIMIT).await,
            Err(Error::Stale)
        );
        registration.confirm(Decision::Selected).unwrap();
        timeout(LIMIT, serving(accepted)).await.unwrap();
        app(&engine, "candidate", FakeBehaviour::done());
        let Err(Error::TimedOut(report)) = engine.drain(&id, Instant::now()).await else {
            panic!("outstanding pin")
        };
        assert!(!report.decision_pending && report.pins >= 1);
        drop(pin);
        assert!(engine
            .drain(&id, Instant::now() + LIMIT)
            .await
            .unwrap()
            .is_empty());
        assert_ne!(
            local_id(&target(&engine, "candidate")),
            id,
            "stale drain withdrew a replacement"
        );
        assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    }

    #[tokio::test]
    async fn losing_the_decision_owner_prevents_handler_entry() {
        let (engine, registration) = candidate();
        let duplicate = registration.pin();
        let earlier = target(&engine, "candidate");
        drop(registration);
        assert!(duplicate.target().pin(Arc::new(())).is_none());
        let mut accepted = submit(
            engine.as_ref(),
            earlier,
            (),
            MatchDeadline::None,
            Cancellation::new(),
        )
        .await
        .unwrap();
        let _ = timeout(LIMIT, accepted.reply()).await.unwrap();
        let outcome = timeout(LIMIT, accepted.finish()).await.unwrap();
        assert_eq!((outcome.slices, outcome.instance), (0, None));
        assert!(engine.resident_ids().is_empty());
        duplicate.retire();
        assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    }
}

#[tokio::test]
async fn concurrent_stops_join_the_last_poll_even_when_the_initiator_is_dropped() {
    let engine = engine();
    app(
        &engine,
        "polling",
        FakeBehaviour::program([crate::fakes::Step::Park { imports: vec![] }]),
    );
    let issued = target(&engine, "polling");
    let entry = engine
        .lifecycle
        .current(issued.identity().revision())
        .unwrap();
    let accepted = submit(
        engine.as_ref(),
        target(&engine, "polling"),
        (),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    let owner = engine.scheduler.run_queued_dispatch();
    use crate::execution_engine::accounting::reactor::PollAccount;
    assert!(owner.clone().enter().is_ok());
    assert_eq!(entry.work_count(), 1);

    {
        let mut first = Box::pin(engine.shutdown());
        assert!(futures::poll!(&mut first).is_pending());
    }
    assert!(matches!(
        submit(
            engine.as_ref(),
            issued,
            (),
            MatchDeadline::None,
            Cancellation::new()
        )
        .await,
        Err(Refusal::Unavailable)
    ));
    tokio::time::timeout(Duration::from_secs(10), engine.reactor.wait())
        .await
        .expect("dropping the first waiter stranded the join");
    let mut second = Box::pin(engine.shutdown());
    let mut third = Box::pin(engine.shutdown());
    assert!(futures::poll!(&mut second).is_pending());
    assert!(futures::poll!(&mut third).is_pending());
    owner.leave(Some(0));
    let joined = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(second, third)
    })
    .await
    .expect("cleanup was abandoned");
    assert_eq!(joined, (ShutdownStatus::Stopped, ShutdownStatus::Stopped));
    assert_eq!(accepted.finish().await.reason, TerminalReason::Stopped);
    assert_eq!(entry.work_count(), 0);
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn drain_waits_for_a_retained_poll_that_outlives_the_store() {
    use crate::execution_engine::accounting::{
        reactor::{Attribution, TaskUsage},
        ApplicationUsage,
    };
    use isoplane_contracts::lifecycle::{ApplicationLifecycle, LifecycleError};
    let engine = engine();
    let pin = target(&engine, "first");
    let id = local_id(&pin);
    let accepted = submit(&engine, pin, (), MatchDeadline::None, Cancellation::new())
        .await
        .unwrap();
    engine.scheduler.run_queued_dispatch();
    let slot = engine
        .slot(accepted.finish().await.instance.unwrap())
        .unwrap();
    let task = TaskUsage::new(
        Arc::new(ApplicationUsage::new()),
        Attribution::new(slot.background()),
    );
    let mut measured = false;
    task.measure(async {
        // Retire the idle store during this poll. Even a second drain
        // must see the outstanding work until its charge has returned.
        for _ in 0..2 {
            let result = engine.drain(&id, Instant::now()).await;
            assert!(
                matches!(result, Err(LifecycleError::TimedOut(report)) if report.work == 1),
                "{result:?}"
            );
        }
        measured = true;
    })
    .await;
    assert!(measured);
    assert!(engine.drain(&id, Instant::now()).await.unwrap().is_empty());
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn worker_failure_is_shared_with_concurrent_and_late_stop_callers() {
    let engine = engine();
    let worker = std::thread::spawn(|| panic!("failure outside guest execution"));
    engine.scheduler.include_worker(worker);
    let joined = tokio::join!(engine.shutdown(), engine.shutdown());
    assert_eq!(joined, (ShutdownStatus::Failed, ShutdownStatus::Failed));
    assert_eq!(engine.shutdown().await, ShutdownStatus::Failed);
}

#[tokio::test]
async fn a_named_resident_is_never_redirected_after_eviction() {
    let engine = engine();
    let dispatch = |pin| {
        submit(
            engine.as_ref(),
            pin,
            (),
            MatchDeadline::None,
            Cancellation::new(),
        )
    };
    let run = || {
        engine.scheduler.run_queued_dispatch();
    };
    let first = dispatch(target(&engine, "first")).await.unwrap();
    run();
    let instance = first.finish().await.instance.unwrap();
    let named = |app: &str| {
        engine
            .local_target(&Revision::new(app, "v1"))
            .unwrap()
            .pin_instance(instance, Arc::new(()))
            .unwrap()
    };
    let matching = dispatch(named("first")).await.unwrap();
    run();
    let outcome = matching.finish().await;
    assert_eq!(outcome.reason, TerminalReason::Success);
    assert_eq!(outcome.instance, Some(instance));

    let foreign = dispatch(named("second")).await.unwrap();
    run();
    let failed = foreign.finish().await;
    assert_eq!(failed.reason, TerminalReason::InstanceDiscarded);
    assert_eq!((failed.instance, failed.slices), (None, 0));

    let waiting = dispatch(named("first")).await.unwrap();
    assert_eq!(engine.reclaim_step(), ReclaimProgress::Released);
    run();
    let missed = waiting.finish().await;
    assert_eq!(missed.reason, TerminalReason::InstanceDiscarded);
    assert_eq!((missed.instance, missed.slices), (None, 0));
    assert!(
        engine.resident_ids().is_empty(),
        "a missed pin cannot create a replacement"
    );
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn cancelling_during_slot_reservation_cannot_renew_an_idle_window() {
    use crate::execution_engine::fixtures::services;
    use isoplane_contracts::capacity::*;

    struct CancelOnGrant(Mutex<Option<Cancellation>>);
    #[async_trait::async_trait]
    impl ExecutionCapacity for CancelOnGrant {
        async fn reserve(
            &self,
            request: CapacityRequest,
            policy: ReservationPolicy,
        ) -> Result<CapacityLease, CapacityError> {
            policy.check(false)?;
            if matches!(request, CapacityRequest::RequestSlot { .. }) {
                if let Some(signal) = self.0.lock().take() {
                    signal.cancel();
                }
            }
            Ok(CapacityLease::hold(()))
        }
    }
    let cancel = Cancellation::new();
    let provider = Arc::new(CancelOnGrant(Mutex::new(None)));
    let engine = ExecutionEngine::assemble(
        ExecutionConfig {
            exec_threads: 0,
            ..execution_config("cancel-slot")
        },
        services(),
        provider.clone(),
        Default::default(),
        EngineSource::Isolated,
    )
    .unwrap();
    let revision = app(&engine, "first", FakeBehaviour::done());
    let dispatch = |signal| {
        submit(
            engine.as_ref(),
            target(&engine, "first"),
            (),
            MatchDeadline::None,
            signal,
        )
    };
    let run = || {
        engine.scheduler.run_queued_dispatch();
    };
    let warm = dispatch(Cancellation::new()).await.unwrap();
    run();
    let slot = engine.slot(warm.finish().await.instance.unwrap()).unwrap();
    let before = slot.idle_stop_at().unwrap();
    *provider.0.lock() = Some(cancel.clone());
    let accepted = dispatch(cancel).await.unwrap();
    run();
    let refused = accepted.finish().await;
    assert_eq!(refused.reason, TerminalReason::RequestCancelled);
    assert_eq!(refused.slices, 0);
    assert_eq!(slot.idle_stop_at(), Some(before));
    assert_eq!(engine.idle_instances(&revision), Some(1));

    // At the memory limit only the original fresh start was eligible.
    // Withdrawing it must return the mapping instead of offering it idle.
    let full = Revision::new("at-limit", "v1");
    let page = isoplane_contracts::guest::WASM_PAGE_SIZE;
    let mut policy = crate::fakes::manifest(&full.app);
    policy.guest_memory_bytes =
        Some(isoplane_contracts::config::GuestMemoryBytes::new(page as u64).unwrap());
    let mut guest = FakeBehaviour::done();
    guest.memory_bytes = page;
    engine
        .register_module(
            "acme",
            Arc::new(crate::fakes::FakeActivator::named(full.clone(), guest)),
            policy,
        )
        .unwrap();
    let cancel = Cancellation::new();
    *provider.0.lock() = Some(cancel.clone());
    let start = submit(
        &engine,
        target(&engine, &full.app),
        (),
        MatchDeadline::None,
        cancel,
    )
    .await
    .unwrap();
    run();
    let cancelled = start.finish().await;
    assert_eq!(cancelled.reason, TerminalReason::RequestCancelled);
    assert_eq!(cancelled.slices, 0);
    assert_eq!(
        engine.idle_instances(&full),
        Some(0),
        "the cancelled restore has no reusable capacity"
    );
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

/// The observer is a host callback. It may read the final state of a
/// generation. It must never see a partially released store or a returned
/// work permit while it is receiving the final measurement.
#[tokio::test]
async fn terminal_reporting_follows_store_release_and_precedes_return_of_the_permit() {
    use crate::execution_engine::fixtures::services;
    use isoplane_contracts::observation::*;
    struct Terminal {
        host: Mutex<Weak<ExecutionEngine>>,
        permit: Weak<()>,
        observations: Mutex<Vec<(usize, bool)>>,
    }

    impl ExecutionObserver for Terminal {
        fn try_record(&self, event: ExecutionEvent) -> Result<(), ObservationError> {
            if let ExecutionEvent::Work(measurement) = event {
                if let ExecutionPhase::Terminal(_) = measurement.phase {
                    let engine = self.host.lock().upgrade().unwrap();
                    let available = engine
                        .idle_instances(measurement.target.revision())
                        .unwrap();
                    self.observations
                        .lock()
                        .push((available, self.permit.upgrade().is_some()));
                }
            }
            Ok(())
        }
    }
    let permit = Arc::new(());
    let observer = Arc::new(Terminal {
        host: Mutex::default(),
        permit: Arc::downgrade(&permit),
        observations: Mutex::default(),
    });
    let config = ExecutionConfig {
        exec_threads: 0,
        ..execution_config("observed-settlement")
    };
    let capacity = instances::test_capacity::TestCapacity::for_host(&config);
    let engine = ExecutionEngine::assemble(
        config,
        services(),
        capacity,
        accounting::ExecutionReports::new(observer.clone()),
        EngineSource::Isolated,
    )
    .unwrap();
    *observer.host.lock() = Arc::downgrade(&engine);
    app(&engine, "first", FakeBehaviour::done());
    let accepted = submit(
        engine.as_ref(),
        target(&engine, "first"),
        permit,
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    engine.scheduler.run_queued_dispatch();
    assert_eq!(accepted.finish().await.reason, TerminalReason::Success);
    assert_eq!(observer.observations.lock().as_slice(), &[(1, true)]);
    assert!(observer.permit.upgrade().is_none());
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn a_full_start_backlog_cannot_block_a_wake_for_an_already_parked_request() {
    use crate::fakes::Step;
    let (engine, provider) = contended(1);
    app(
        &engine,
        "parked",
        FakeBehaviour::program([
            Step::Park {
                imports: vec![("clock_deadline_in", 600_000)],
            },
            Step::Done {
                status: 202,
                body: vec![],
            },
        ]),
    );
    let mut parked = submit(
        engine.as_ref(),
        target(&engine, "parked"),
        (),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    let timer = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let [id] = engine.futures().live_guest_future_ids()[..] {
                break id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first slice must park");
    // A concurrent admission can arrive while the worker is polling
    // capacity, before the pending reservation moves to the reactor.
    let (send, received) = oneshot::channel();
    let peer = Arc::downgrade(&engine);
    *provider.first_poll.lock() = Some(Box::new(move || {
        let engine = peer.upgrade().unwrap();
        let target = target(&engine, "second");
        let invocation = work(&target, ());
        let decision = engine.admission.submit(
            target.into_local().unwrap(),
            invocation,
            MatchDeadline::None,
            Cancellation::new(),
        );
        let _ = send.send(decision);
    }));
    let cancel = Cancellation::new();
    let first = blocked_turn(&engine, &provider, cancel.clone()).await;
    assert!(
        matches!(received.await.unwrap(), Err(Refusal::Overloaded)),
        "the pending start still owns the only backlog place"
    );
    engine.complete_future(
        timer,
        isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
    );
    let resumed = tokio::time::timeout(Duration::from_secs(5), parked.reply()).await;
    cancel.cancel();
    assert_eq!(
        first.finish().await.reason,
        TerminalReason::RequestCancelled
    );
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
    let reply = resumed
        .expect("a waiting start must not occupy wake capacity")
        .unwrap()
        .unwrap();
    assert_eq!(reply.head().status, 202);
    let outcome = parked.finish().await;
    assert_eq!(
        (outcome.reason, outcome.slices),
        (TerminalReason::Success, 2)
    );
}

#[tokio::test]
async fn a_work_permit_cannot_be_retargeted_even_within_the_same_registration() {
    let engine = engine();
    let original = target(&engine, "first");
    for name in ["first", "second"] {
        let (permit, mut released) = oneshot::channel::<()>();
        let attempt = work(&original, permit);
        let destination = target(&engine, name);
        let decision = InvocationDispatcher::dispatch(
            engine.as_ref(),
            destination,
            attempt,
            MatchDeadline::None,
            Cancellation::new(),
        )
        .await;
        assert!(
            matches!(decision, Err(Refusal::Capacity)),
            "a permit belongs to one lookup"
        );
        assert!(matches!(
            released.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(engine.scheduler.queued_count(), 0);
    }
    let cancelled = Cancellation::new();
    cancelled.cancel();
    assert!(matches!(
        InvocationDispatcher::dispatch(
            engine.as_ref(),
            target(&engine, "second"),
            work(&original, ()),
            MatchDeadline::None,
            cancelled
        )
        .await,
        Err(Refusal::Cancelled)
    ));
    assert!(matches!(
        InvocationDispatcher::dispatch(
            engine.as_ref(),
            target(&engine, "second"),
            work(&original, ()),
            MatchDeadline::At(Instant::now()),
            Cancellation::new()
        )
        .await,
        Err(Refusal::Expired)
    ));
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}

#[tokio::test]
async fn a_placement_grant_only_spends_the_original_permit_on_its_authorized_registration() {
    use isoplane_contracts::identity::{PlacementScope, RoutePin};
    let engine = engine();
    let revision = Revision::new("first", "v1");
    let runner = engine.local_target(&revision).unwrap();
    let pin = |pool, generation, instance| {
        RoutePin::new(
            "acme".into(),
            revision.clone(),
            PlacementScope::new(pool, generation),
            instance,
        )
    };
    let lookup = || pin("west", 4, None).issue(Arc::new(()));
    assert!(matches!(
        submit(
            &engine,
            lookup(),
            (),
            MatchDeadline::None,
            Cancellation::new()
        )
        .await,
        Err(Refusal::Forbidden)
    ));
    let grant = pin("west", 4, None);
    assert_eq!(
        grant.authorize(&pin("east", 4, None)),
        Err(Refusal::Forbidden)
    );
    assert_eq!(
        grant.authorize(&pin("west", 3, None)),
        Err(Refusal::StaleTarget)
    );
    let resident = isoplane_contracts::identity::InstanceId::issue().unwrap();
    assert!(matches!(
        lookup().bind(&pin("west", 4, Some(resident)), &runner),
        Err(TerminalReason::EntryRefused)
    ));
    let other = engine.local_target(&Revision::new("second", "v1")).unwrap();
    assert!(matches!(
        lookup().bind(&grant, &other),
        Err(TerminalReason::EntryRefused)
    ));
    assert_eq!(engine.scheduler.queued_count(), 0);
    let route = lookup();
    let invocation = work(&route, ());
    let id = invocation.id;
    let bound = route.bind(&grant, &runner).unwrap();
    let mut accepted = InvocationDispatcher::dispatch(
        engine.as_ref(),
        bound,
        invocation,
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    engine.scheduler.run_queued_dispatch();
    assert_eq!(accepted.reply().await.unwrap().unwrap().head().status, 200);
    let outcome = accepted.finish().await;
    assert_eq!(outcome.invocation, id);
    assert_eq!(outcome.reason, TerminalReason::Success);
    assert_eq!(engine.shutdown().await, ShutdownStatus::Stopped);
}
