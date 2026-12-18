use super::*;
use isoplane_contracts::identity::{
    DispatchToken, InvocationId, RegistrationAuthority, RegistrationIdentity, Revision,
};
use isoplane_contracts::observation::{
    ExecutionMeasurement, ExecutionPhase, ExecutionWork, WorkEvent,
};
use isoplane_contracts::outcome::{BudgetEnd, TerminalReason};
use std::time::Duration;

fn registered() -> Arc<RegistrationIdentity> {
    RegistrationAuthority::issue("owner".into(), Revision::new("example", "v1"))
        .unwrap()
        .identity()
        .clone()
}

fn sample(
    target: Arc<RegistrationIdentity>,
    work: ExecutionWork,
    budget: Option<BudgetEnd>,
) -> ExecutionEvent {
    ExecutionEvent::Work(WorkEvent {
        target,
        observed: Instant::now(),
        phase: ExecutionPhase::Terminal(ExecutionMeasurement {
            work,
            instance: None,
            reason: TerminalReason::Success,
            budget,
            occupied_ns: None,
            elapsed_ns: Some(17),
            slices: 1,
        }),
    })
}

#[tokio::test]
async fn an_overflow_and_a_closed_offer_count_once_even_if_final_flush_times_out() {
    let (input, _stalled) = mpsc::sync_channel(1);
    let (_worker, drained) = tokio::sync::watch::channel(Drain::Open);
    let observer = LocalExecutionObserver {
        sources: Default::default(),
        input: RwLock::new(Some(input)),
        dropped: AtomicU64::new(0),
        pending: Arc::new(AtomicU64::new(0)),
        sink: Default::default(),
        drained,
    };
    let event = sample(
        registered(),
        ExecutionWork::Background(DispatchToken::issue().unwrap()),
        None,
    );
    observer.try_record(event.clone()).unwrap();
    assert_eq!(
        observer.try_record(event.clone()),
        Err(ObservationError::Full)
    );
    assert_eq!(observer.snapshot().execution.dropped, 1);
    assert!(matches!(
        observer.flush(Instant::now()).await,
        Err(TelemetryError::Timeout { unsent: 1 })
    ));
    assert_eq!(observer.try_record(event), Err(ObservationError::Closed));
    let snapshot = observer.snapshot().execution;
    assert_eq!((snapshot.dropped, snapshot.succeeded), (2, 0));
}

#[tokio::test]
async fn flush_preserves_incomplete_work_and_deduplicates_within_a_generation() {
    let observer = LocalExecutionObserver::new(Default::default()).unwrap();
    let work = ExecutionWork::Invocation(InvocationId::issue().unwrap());
    let registration = registered();
    let first = sample(registration.clone(), work, Some(BudgetEnd::Exited));
    observer.try_record(first.clone()).unwrap();
    observer.try_record(first).unwrap();
    let another = sample(registered(), work, Some(BudgetEnd::Killed));
    observer.try_record(another).unwrap();
    observer
        .try_record(sample(
            registration,
            ExecutionWork::Background(DispatchToken::issue().unwrap()),
            None,
        ))
        .unwrap();
    for _ in 0..2 {
        observer
            .flush(Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        let summary = observer.snapshot().execution;
        assert_eq!(
            (summary.succeeded, summary.failed, summary.incomplete),
            (1, 0, 3)
        );
        assert_eq!(
            (summary.budget_exits, summary.killed, summary.dropped),
            (1, 1, 0)
        );
    }
}
