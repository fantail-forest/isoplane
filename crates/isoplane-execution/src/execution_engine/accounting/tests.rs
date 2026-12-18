use super::*;

#[test]
fn finalization_counts_overlapping_polls_once_and_never_reopens() {
    let budget = RemainingBudget::default();
    let mut record = ExecutionRecord::default();
    assert!(record.begin_poll());
    assert!(record.begin_poll());
    assert!(record.freeze(TerminalReason::Success, 200).is_none());
    assert!(!record.begin_poll());
    record.charge_poll(Some(15));
    assert!(!record.end_poll());
    record.charge_poll(Some(25));
    assert!(record.end_poll());
    let final_record = record.freeze(TerminalReason::Stopped, 503).unwrap();
    assert_eq!(
        (final_record.reason, final_record.status),
        (TerminalReason::Success, 200)
    );
    let usage = final_record.usage;
    let donation = usage.unused(budget);
    assert_eq!(usage.occupied_ns(), Some(40));
    assert_eq!(
        donation,
        Some(Duration::from_nanos(budget.budget_ns() - 40))
    );
    assert!(!record.begin_poll());
    assert!(record.freeze(TerminalReason::Success, 200).is_none());
}

#[test]
fn missing_or_overflowing_intervals_cannot_donate_or_certify_usage() {
    let budget = RemainingBudget::default();
    let regressed = clock::with_readings([100, 99], || OccupancyInterval::start().try_elapsed_ns());
    for (last, known_ns) in [(regressed, 11), (Some(u64::MAX), u64::MAX)] {
        let mut record = ExecutionRecord::default();
        record.charge_poll(Some(11));
        record.charge_poll(last);
        let final_record = record.freeze(TerminalReason::Stopped, 503).unwrap();
        assert_eq!(
            (final_record.reason, final_record.status),
            (TerminalReason::Stopped, 503)
        );
        let usage = final_record.usage;
        let donation = usage.unused(budget);
        assert_eq!(usage.occupied_ns(), None);
        assert_eq!(donation, None);
        assert_eq!(usage.occupancy_ns, known_ns);
    }
    let app = ApplicationUsage::new();
    app.record_interval(Some(u64::MAX - 10));
    app.record_interval(Some(20));
    assert_eq!(app.occupancy_ns(), u64::MAX);
}

#[test]
fn exhausted_dispatch_tokens_cannot_alias_an_earlier_owner() {
    let counter = AtomicU64::new(u64::MAX - 1);
    let last = DispatchToken::next(&counter).expect("last available token");
    assert_eq!(
        last.0,
        u64::MAX - 1,
        "the final allocatable token must retain its value"
    );
    assert!(
        DispatchToken::next(&counter).is_err(),
        "token allocation must refuse wrapping into an earlier owner"
    );
    assert_eq!(
        counter.load(Ordering::Relaxed),
        u64::MAX,
        "refusal cannot reset the identity sequence"
    );
}

#[test]
fn cancellation_grace_is_not_extended_by_a_second_signal() {
    let mut record = ExecutionRecord::default();
    let now = tokio::time::Instant::now();
    assert!(record.arm_grace(now));
    assert!(!record.arm_grace(now + Duration::from_secs(1)));
    assert_eq!(record.grace(), Some(now));
    assert!(record
        .freeze(TerminalReason::CancellationGraceExpired, 503)
        .is_some());
    assert!(!record.arm_grace(now));
}
