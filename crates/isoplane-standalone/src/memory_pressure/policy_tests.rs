use super::*;
use crate::testing::{measured::*, StandaloneFixture};
use isoplane_contracts::config::LifecycleTier;
use isoplane_harness::fakes::FakeBehaviour;
use std::collections::VecDeque;

struct MemoryReads(Mutex<VecDeque<Option<MemorySample>>>);

impl MemoryPressureSource for MemoryReads {
    fn sample(&self) -> Result<MemorySample, MemoryPressureError> {
        self.0
            .lock()
            .pop_front()
            .expect("the sweep must not sample beyond the scripted recovery boundary")
            .ok_or(MemoryPressureError::Unsupported(
                "injected unavailable sample",
            ))
    }
}

fn sample(available: u64) -> MemorySample {
    MemorySample {
        available: MemoryBytes(available),
        total: MemoryBytes(100),
    }
}

#[test]
fn memory_pressure_hysteresis_uses_distinct_trigger_and_recovery_boundaries() {
    let cfg = ReclamationConfig {
        reclaim_below_percent: 10,
        recover_above_percent: 20,
    };
    assert!(
        sample(9).pressure_requested(cfg, false),
        "available memory below the trigger must start reclamation"
    );
    assert!(
        !sample(10).pressure_requested(cfg, false),
        "memory exactly at the trigger must not start reclamation"
    );
    assert!(
        sample(19).pressure_requested(cfg, true),
        "reclamation must persist below the recovery threshold"
    );
    assert!(
        !sample(20).pressure_requested(cfg, true),
        "memory exactly at recovery must stop reclamation"
    );
}

#[test]
fn zero_effective_capacity_requires_reclamation() {
    let cfg = ReclamationConfig::default();
    assert!(
        MemorySample {
            available: MemoryBytes(0),
            total: MemoryBytes(0)
        }
        .pressure_requested(cfg, false),
        "zero effective capacity must remain under pressure"
    );
}

#[test]
fn large_memory_samples_do_not_overflow_pressure_accounting() {
    let cfg = ReclamationConfig::default();
    assert!(
        !MemorySample {
            available: MemoryBytes(u64::MAX),
            total: MemoryBytes(u64::MAX)
        }
        .pressure_requested(cfg, false),
        "large healthy hosts must not overflow into memory pressure"
    );
}

fn monitor(
    fixture: &StandaloneFixture,
    samples: impl IntoIterator<Item = Option<MemorySample>>,
) -> MemoryPressureMonitor {
    let engine = Arc::downgrade(fixture.engine());
    MemoryPressureMonitor {
        engine,
        starts: fixture.capacity(),
        policy: ReclamationConfig::default(),
        pressure: Arc::new(MemoryReads(Mutex::new(samples.into_iter().collect()))),
        interval: Duration::from_secs(1),
        reclaiming: Default::default(),
    }
}

#[test]
fn exhausted_memory_refuses_cold_activation_until_recovery_even_if_a_sample_fails() {
    let (_directory, fixture) = server();
    let engine = fixture.engine();
    let module = register(engine, FakeBehaviour::done());
    let monitor = monitor(
        &fixture,
        [Some(sample(5)), None, Some(sample(12)), Some(sample(15))],
    );
    let stop = StopSignal::new();
    monitor.reclaim_memory(&stop).unwrap();
    assert!(fixture.capacity().start_gauge().paused());
    assert!(monitor.reclaim_memory(&stop).is_err());
    assert!(fixture.capacity().start_gauge().paused());
    let refused = dispatch(engine, &module);
    assert_eq!(refused.status, 503);
    assert_eq!(refused.body.as_ref(), b"memory_capacity_unavailable");
    monitor.reclaim_memory(&stop).unwrap();
    assert!(
        fixture.capacity().start_gauge().paused(),
        "the error cleared hysteresis"
    );
    monitor.reclaim_memory(&stop).unwrap();
    assert!(!fixture.capacity().start_gauge().paused());
    assert_eq!(dispatch(engine, &module).status, 200);
    engine.shutdown_blocking();
}

#[test]
fn healthy_or_failed_samples_retain_ownership_and_recovery_stops_after_one_release() {
    let (_directory, fixture) = server();
    let engine = fixture.engine();
    let first = register(engine, FakeBehaviour::done());
    let second = register_version(engine, "other", FakeBehaviour::done());
    for module in [&first, &second] {
        assert_eq!(dispatch(engine, module).status, 200);
    }
    assert!(isoplane_test_support::wait_for(
        || engine.reclamation_candidates().len() == 2,
        Duration::from_secs(5)
    ));
    let stop = StopSignal::new();
    let monitor = monitor(
        &fixture,
        [Some(sample(50)), None, Some(sample(5)), Some(sample(15))],
    );
    let parked = engine.resident_ids();
    assert_eq!(parked.len(), 2);
    let assert_retained = || {
        assert_eq!(engine.resident_ids().len(), parked.len());
        for &instance in &parked {
            assert_eq!(engine.instance_state(instance), Some(LifecycleTier::Parked));
        }
    };
    monitor.reclaim_memory(&stop).unwrap();
    assert_retained();
    assert!(monitor.reclaim_memory(&stop).is_err());
    assert_retained();
    monitor.reclaim_memory(&stop).unwrap();
    assert!(!fixture.capacity().start_gauge().paused());
    assert!(!*monitor.reclaiming.lock());
    assert_eq!(engine.resident_ids().len(), 1);
    stop.cancel();
    monitor.reclaim_memory(&stop).unwrap();
    engine.shutdown_blocking();
}

#[tokio::test(start_paused = true)]
async fn an_unsupported_host_retains_the_gate_and_ends_sampling_without_retrying() {
    let (_directory, fixture) = server();
    let unsupported = Arc::new(monitor(&fixture, [None]));
    fixture.capacity().pause_starts(true);
    let status = unsupported.run(StopSignal::new()).await;
    assert_eq!(
        status,
        SamplingStatus::Unsupported("injected unavailable sample")
    );
    assert!(fixture.capacity().start_gauge().paused());
    let stop = StopSignal::new();
    stop.cancel();
    let cancelled = Arc::new(monitor(&fixture, []));
    assert_eq!(cancelled.run(stop).await, SamplingStatus::Stopped);
    fixture.engine().shutdown().await;
}
