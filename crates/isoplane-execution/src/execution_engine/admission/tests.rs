use super::*;
use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
use crate::fakes::{execution_config, FakeBehaviour};
use isoplane_contracts::identity::CodeTier;
use isoplane_contracts::streams::BodyReader;

struct Empty;

#[async_trait::async_trait]
impl BodyReader for Empty {
    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        panic!("a bodyless invocation cannot read an upload")
    }
}

fn work(permit: impl Send + Sync + 'static) -> Invocation {
    let DispatchKind::Http(request) = http(1).kind else {
        panic!("HTTP fixture")
    };
    Invocation::http(
        isoplane_contracts::identity::InvocationId::issue().unwrap(),
        request.into(),
        isoplane_contracts::streams::Upload {
            possible: false,
            reader: Box::new(Empty),
        },
        Box::new(permit),
    )
}

fn target(engine: &ExecutionEngine, name: &str) -> InvocationTarget {
    engine
        .local_target(&Revision::new(name, "v1"), CodeTier::Fast)
        .unwrap()
        .pin(Arc::new(()))
        .unwrap()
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
    let first = InvocationDispatcher::dispatch(
        engine.as_ref(),
        target(&engine, "first"),
        work(()),
        MatchDeadline::None,
        Cancellation::new(),
    )
    .await
    .unwrap();
    let (permit, mut released) = oneshot::channel::<()>();
    let work_to_displace = work(permit);
    let attempt = work_to_displace.id;
    let displaced = InvocationDispatcher::dispatch(
        engine.as_ref(),
        target(&engine, "first"),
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
        InvocationDispatcher::dispatch(
            engine.as_ref(),
            target(&engine, "first"),
            work(refused),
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
    let newcomer = InvocationDispatcher::dispatch(
        engine.as_ref(),
        target(&engine, "second"),
        work(()),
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
    engine.shutdown();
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
        InvocationDispatcher::dispatch(
            engine.as_ref(),
            target(&engine, "first"),
            work(()),
            expired,
            cancel.clone()
        )
        .await,
        Err(Refusal::Expired)
    ));
    let pending = InvocationDispatcher::dispatch(
        engine.as_ref(),
        target(&engine, "first"),
        work(()),
        MatchDeadline::None,
        cancel.clone(),
    )
    .await
    .unwrap();
    cancel.cancel();
    assert!(matches!(
        InvocationDispatcher::dispatch(
            engine.as_ref(),
            target(&engine, "first"),
            work(()),
            expired,
            cancel
        )
        .await,
        Err(Refusal::Cancelled)
    ));
    let Some(Visit::Dispatch(job)) = engine.scheduler.pop(0) else {
        panic!("missing accepted invocation")
    };
    engine.run_dispatch(*job);
    engine.scheduler.job_done(0);
    let outcome = pending.finish().await;
    assert_eq!(outcome.reason, TerminalReason::RequestCancelled);
    assert_eq!((outcome.instance, outcome.slices), (None, 0));
    assert!(engine.resident_ids().is_empty());
    engine.shutdown();
}

#[tokio::test]
async fn an_old_dispatch_right_cannot_name_a_new_registration_of_the_same_revision() {
    let engine = engine();
    let revision = Revision::new("first", "v1");
    let previous = engine.local_target(&revision, CodeTier::Fast).unwrap();
    let old = previous.pin(Arc::new(())).unwrap();
    let entry = Arc::downgrade(&engine.lifecycle.modules.read()[&revision]);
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
    assert_ne!(old.registration(), new.registration());
    for (pin, status) in [(old, 200), (new, 409)] {
        let generation = pin.registration();
        let mut accepted = InvocationDispatcher::dispatch(
            engine.as_ref(),
            pin,
            work(()),
            MatchDeadline::None,
            Cancellation::new(),
        )
        .await
        .expect("a pre-drain pin can run once");
        let Some(Visit::Dispatch(job)) = engine.scheduler.pop(0) else {
            panic!("expected a dispatch")
        };
        assert_eq!(job.completion.entry.authority.id(), generation);
        engine.run_dispatch(*job);
        engine.scheduler.job_done(0);
        assert_eq!(accepted.reply().await.unwrap().unwrap().head.status, status);
        assert_eq!(accepted.finish().await.reason, TerminalReason::Success);
    }
    assert!(
        entry.upgrade().is_none(),
        "retirement releases all generation state"
    );
    engine.shutdown();
}

#[tokio::test]
async fn a_right_cannot_cross_engines_or_reuse_the_instance_work_id() {
    let a = engine();
    let b = engine();
    let dispatch = |pin| {
        InvocationDispatcher::dispatch(
            b.as_ref(),
            pin,
            work(()),
            MatchDeadline::None,
            Cancellation::new(),
        )
    };
    assert!(matches!(
        dispatch(target(&a, "first")).await,
        Err(Refusal::StaleTarget)
    ));
    b.next_dispatch.store(u64::MAX, Ordering::Relaxed);
    assert!(matches!(
        dispatch(target(&b, "first")).await,
        Err(Refusal::Unavailable)
    ));
    assert_eq!(b.scheduler.depth(), 0);
    a.shutdown();
    b.shutdown();
}

#[tokio::test]
async fn cancelling_a_reserved_start_cannot_be_misreported_as_load_shedding() {
    let engine = engine();
    let cancel = Cancellation::new();
    let (permit, mut released) = oneshot::channel::<()>();
    let accepted = InvocationDispatcher::dispatch(
        engine.as_ref(),
        target(&engine, "first"),
        work(permit),
        MatchDeadline::None,
        cancel.clone(),
    )
    .await
    .unwrap();
    let Some(Visit::Dispatch(job)) = engine.scheduler.pop(0) else {
        panic!("missing invocation")
    };
    engine.scheduler.job_done(0);
    assert!(matches!(
        released.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    cancel.cancel();
    engine.scheduler.return_unstarted(job);
    assert_eq!(engine.scheduler.depth(), 0);
    let outcome = accepted.finish().await;
    assert_eq!(outcome.reason, TerminalReason::RequestCancelled);
    assert_eq!(outcome.slices, 0);
    assert!(matches!(
        released.try_recv(),
        Err(oneshot::error::TryRecvError::Closed)
    ));
    engine.shutdown();
}
