use super::*;
use crate::execution::NodeCells;
use isoplane_contracts::identity::Revision;
use isoplane_harness::fakes::{FakeActivator, FakeBehaviour};
use isoplane_sandbox::wasm_sandbox::image::InstanceSource;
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
        cfg.pressure_requested(sample(9), false),
        "available memory below the trigger must start reclamation"
    );
    assert!(
        !cfg.pressure_requested(sample(10), false),
        "memory exactly at the trigger must not start reclamation"
    );
    assert!(
        cfg.pressure_requested(sample(19), true),
        "reclamation must persist below the recovery threshold"
    );
    assert!(
        !cfg.pressure_requested(sample(20), true),
        "memory exactly at recovery must stop reclamation"
    );
}

#[test]
fn zero_effective_capacity_requires_reclamation() {
    let cfg = ReclamationConfig::default();
    assert!(
        cfg.pressure_requested(
            MemorySample {
                available: MemoryBytes(0),
                total: MemoryBytes(0)
            },
            false
        ),
        "zero effective capacity must remain under pressure"
    );
}

#[test]
fn large_memory_samples_do_not_overflow_pressure_accounting() {
    let cfg = ReclamationConfig::default();
    assert!(
        !cfg.pressure_requested(
            MemorySample {
                available: MemoryBytes(u64::MAX),
                total: MemoryBytes(u64::MAX)
            },
            false
        ),
        "large healthy hosts must not overflow into memory pressure"
    );
}

#[test]
fn invalid_pressure_thresholds_are_refused_before_startup() {
    for (trigger, recovery) in [(10, 10), (20, 10), (0, 101)] {
        let cfg = ReclamationConfig {
            reclaim_below_percent: trigger,
            recover_above_percent: recovery,
        };
        assert!(
            cfg.validate().is_err(),
            "thresholds must require increasing hysteresis within a percentage"
        );
    }
}

fn node() -> (tempfile::TempDir, Arc<NodeCells>) {
    let mut builder = tempfile::Builder::new();
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory = builder.tempdir().expect("private node directory");
    let mut config = crate::configuration::CommandInputs::from_toml(include_str!(
        "../../tests/fixtures/node.toml"
    ))
    .expect("small test engine");
    config.data_dir = directory.path().to_owned();
    config.host.execution = isoplane_harness::fakes::execution_config("metrics");
    config.host.execution.breaker.kill_threshold = 1;
    let cells = NodeCells::build_with_destinations(
        &config,
        isoplane_local::catalog::DeploymentRecords::open(directory.path()).unwrap(),
        Arc::new(isoplane_sandbox::wasm_sandbox::network::PublicDestinations::default()),
        crate::configuration::ServerConfiguration::validate(config.clone())
            .unwrap()
            .profile(),
    )
    .expect("node accounting");
    (directory, cells)
}

fn register(
    cell: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    behaviour: FakeBehaviour,
) -> Revision {
    register_version(cell, "v1", behaviour)
}

fn register_version(
    cell: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    version: &str,
    behaviour: FakeBehaviour,
) -> Revision {
    let activator = Arc::new(FakeActivator::named(
        Revision::new("app", version),
        behaviour,
    ));
    let module = activator.module().clone();
    cell.register_module(
        "owner",
        activator,
        toml::from_str("name='app'\nguest_memory_bytes=134217728")
            .expect("manifest within the test server memory limit"),
    )
    .expect("registered module");
    module
}

fn dispatch(
    cell: &Arc<isoplane_execution::execution_engine::ExecutionEngine>,
    module: &Revision,
) -> isoplane_execution::execution_engine::testing::InvocationReply {
    let request = isoplane_contracts::guest::HttpRequest {
        method: "GET".into(),
        url: "http://app.example/".into(),
        path: "/".into(),
        query: vec![],
        headers: vec![],
    };
    cell.dispatch_blocking(
        module,
        isoplane_execution::execution_engine::testing::RequestRoute::Handler { route: "/".into() },
        cell.http_record(module, request),
        Duration::from_secs(10),
    )
    .expect("dispatch result")
}

fn monitor(
    cells: &NodeCells,
    samples: impl IntoIterator<Item = Option<MemorySample>>,
) -> MemoryPressureMonitor {
    MemoryPressureMonitor {
        engine: Arc::downgrade(&cells.execution),
        capacity: cells.capacity.clone(),
        policy: ReclamationConfig::default(),
        pressure: Arc::new(MemoryReads(Mutex::new(samples.into_iter().collect()))),
        stop: CancellationToken::new(),
        tasks: TaskTracker::new(),
        reclaiming: Default::default(),
    }
}

#[test]
fn exhausted_memory_refuses_cold_activation_until_recovery_even_if_a_sample_fails() {
    let (_directory, cells) = node();
    let engine = &cells.execution;
    let module = register(engine, FakeBehaviour::done());
    let monitor = monitor(
        &cells,
        [Some(sample(5)), None, Some(sample(12)), Some(sample(15))],
    );
    let stop = CancellationToken::new();
    monitor.reclaim_memory(&stop).unwrap();
    assert!(cells.capacity.paused());
    assert!(monitor.reclaim_memory(&stop).is_err());
    assert!(cells.capacity.paused());
    let refused = dispatch(engine, &module);
    assert_eq!(refused.status, 503);
    assert_eq!(refused.body.as_ref(), b"memory_capacity_unavailable");
    monitor.reclaim_memory(&stop).unwrap();
    assert!(cells.capacity.paused(), "the error cleared hysteresis");
    monitor.reclaim_memory(&stop).unwrap();
    assert!(!cells.capacity.paused());
    assert_eq!(dispatch(engine, &module).status, 200);
    engine.shutdown_blocking();
}

#[test]
fn healthy_or_failed_samples_retain_ownership_and_recovery_stops_after_one_release() {
    let (_directory, cells) = node();
    let engine = &cells.execution;
    let first = register(engine, FakeBehaviour::done());
    let second = register_version(engine, "other", FakeBehaviour::done());
    for module in [&first, &second] {
        assert_eq!(dispatch(engine, module).status, 200);
    }
    assert!(isoplane_test_support::wait_for(
        || engine.reclamation_candidates().len() == 2,
        Duration::from_secs(5)
    ));
    let stop = CancellationToken::new();
    let monitor = monitor(
        &cells,
        [Some(sample(50)), None, Some(sample(5)), Some(sample(15))],
    );
    monitor.reclaim_memory(&stop).unwrap();
    assert_eq!(engine.resident_ids().len(), 2);
    assert!(monitor.reclaim_memory(&stop).is_err());
    assert_eq!(engine.resident_ids().len(), 2);
    monitor.reclaim_memory(&stop).unwrap();
    assert!(!cells.capacity.paused());
    assert!(!*monitor.reclaiming.lock());
    assert_eq!(engine.resident_ids().len(), 1);
    stop.cancel();
    monitor.reclaim_memory(&stop).unwrap();
    engine.shutdown_blocking();
}
