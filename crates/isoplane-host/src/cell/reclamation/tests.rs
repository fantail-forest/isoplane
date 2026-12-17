use super::*;
use crate::cell::pool::cell_tests::{http, manifest, services};
use crate::fakes::{FakeActivator, FakeBehaviour, Step};
use crate::memory_pressure::{
    MemoryBytes, MemoryPressureError, MemoryPressureSource, MemorySample,
};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, TryRecvError};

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

fn test_cell() -> Arc<Cell> {
    Cell::build(
        CellConfig {
            exec_threads: 0,
            ..crate::fakes::cell_config("reclamation")
        },
        services(),
    )
    .expect("the synchronous reclamation test cell must initialize")
}

fn register(cell: &Arc<Cell>, name: &str, behaviour: FakeBehaviour) -> Revision {
    let activator = Arc::new(FakeActivator::named(Revision::new(name, "v1"), behaviour));
    let module = activator.module().clone();
    cell.register_module("acme", activator, manifest(name))
        .expect("reclamation fixture module must register");
    module
}

fn dispatch(cell: &Arc<Cell>, module: &Revision, id: u64) -> Receiver<DispatchResult> {
    let (responder, response) = std::sync::mpsc::sync_channel(1);
    let rec = http(id);
    cell.run_dispatch(DispatchJob {
        stream: None,
        upload: None,
        module: module.clone(),
        target: Target::Handler { route: "/".into() }.into(),
        completion: cell
            .completion_owner(module, &rec)
            .expect("registered completion owner"),
        rec,
        responder: responder.into(),
    });
    response
}

fn completed(cell: &Arc<Cell>, module: &Revision, id: u64) -> DispatchResult {
    dispatch(cell, module, id)
        .try_recv()
        .expect("a synchronous completed dispatch must answer")
}

fn idle(cell: &Arc<Cell>, name: &str, last_used_ms: u64) -> Arc<Slot> {
    let module = register(cell, name, FakeBehaviour::done());
    let result = completed(cell, &module, 1);
    assert_eq!(
        result.status, 200,
        "the idle fixture request must complete successfully"
    );
    let slot = cell
        .slot(result.instance)
        .expect("completed handler resident");
    let mut request = http(2);
    request.now_ms = last_used_ms;
    slot.record_dispatch(&request);
    slot.park().expect("park");
    slot
}

fn active(
    cell: &Arc<Cell>,
    name: &str,
    last_used_ms: u64,
) -> (Arc<Slot>, Receiver<DispatchResult>) {
    let module = register(
        cell,
        name,
        FakeBehaviour::program([Step::Park { imports: vec![] }]),
    );
    let response = dispatch(cell, &module, 1);
    assert!(
        matches!(response.try_recv(), Err(TryRecvError::Empty)),
        "a parked dispatch must retain its caller"
    );
    let slot = cell
        .instances
        .residents
        .lock()
        .values()
        .find(|resident| resident.module == module)
        .expect("parked handler resident")
        .slot
        .clone();
    let mut request = http(2);
    request.now_ms = last_used_ms;
    slot.record_dispatch(&request);
    slot.park().expect("park");
    (slot, response)
}

fn candidate(cell: &Arc<Cell>, id: InstanceId) -> ReclaimCandidate {
    cell.reclamation_candidates()
        .into_iter()
        .find(|candidate| candidate.instance == id)
        .expect("fixture instance must be eligible for reclamation")
}

#[test]
fn idle_handlers_precede_active_handlers_in_least_recently_used_order() {
    let cell = test_cell();
    let (_active_old, _old_response) = active(&cell, "active-old", 1);
    let idle_new = idle(&cell, "idle-new", 40);
    let (_active_new, _new_response) = active(&cell, "active-new", 20);
    let idle_old = idle(&cell, "idle-old", 30);
    assert_eq!(cell.metrics().parked, 4, "each resident counts once");
    let order: Vec<_> = cell
        .reclamation_candidates()
        .into_iter()
        .map(|candidate| (candidate.instance, candidate.kind))
        .collect();
    assert_eq!(
        order,
        [
            (idle_old.id, ReclaimKind::Idle),
            (idle_new.id, ReclaimKind::Idle),
        ],
        "completed handlers must be reclaimed oldest first before any unfinished dispatch"
    );
    cell.shutdown();
}

#[test]
fn activity_in_the_millisecond_a_candidate_was_listed_still_invalidates_it() {
    let cell = test_cell();
    let slot = idle(&cell, "same-millisecond", 10);
    let stale = candidate(&cell, slot.id);
    slot.park().expect("park");
    assert!(
        !cell.reclaim_candidate(stale),
        "activity must invalidate a candidate even when the clock reads the same"
    );
    assert_eq!(slot.state(), LifecycleTier::Parked);
}

#[test]
fn a_candidate_observed_before_recent_activity_cannot_reclaim_the_slot() {
    let cell = test_cell();
    let slot = idle(&cell, "recent", 10);
    let stale = candidate(&cell, slot.id);
    slot.park().expect("park");
    assert!(
        !cell.reclaim_candidate(stale),
        "new activity must invalidate a previously observed LRU candidate"
    );
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "a stale candidate must leave resident memory available"
    );
    assert!(
        cell.reclaim_candidate(candidate(&cell, slot.id)),
        "the current candidate must still be reclaimable"
    );
}

#[test]
fn memory_recovery_stops_the_sweep_before_an_active_dispatch_is_evicted() {
    let cell = test_cell();
    let (active, _response) = active(&cell, "active", 1);
    let idle = idle(&cell, "idle", 2);
    *cell.reclamation.memory_pressure.write() = Arc::new(MemoryReads(Mutex::new(
        [Some(sample(5)), Some(sample(15))].into(),
    )));
    cell.sweep_handler_pressure();
    assert_eq!(
        idle.state(),
        LifecycleTier::Discarded,
        "pressure must reclaim the completed handler first"
    );
    assert_eq!(
        active.state(),
        LifecycleTier::Parked,
        "recovery must stop reclamation before touching an unfinished dispatch"
    );
    assert!(
        !cell.reclamation.reclaiming.load(Ordering::Relaxed),
        "the recovery sample must clear pressure hysteresis"
    );
    cell.shutdown();
}

#[test]
fn an_unavailable_memory_sample_leaves_resident_memory_owned() {
    let cell = test_cell();
    let slot = idle(&cell, "unmeasured", 1);
    *cell.reclamation.memory_pressure.write() = Arc::new(MemoryReads(Mutex::new([None].into())));
    cell.sweep_handler_pressure();
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "sampling failure must not invent memory pressure"
    );
}

#[test]
fn exhausted_memory_refuses_cold_activation_until_recovery() {
    let cell = test_cell();
    let module = register(&cell, "cold", FakeBehaviour::done());
    *cell.reclamation.memory_pressure.write() = Arc::new(MemoryReads(Mutex::new(
        [Some(sample(5)), Some(sample(15))].into(),
    )));
    cell.sweep_handler_pressure();
    let refused = completed(&cell, &module, 1);
    assert_eq!(refused.status, 503);
    assert_eq!(refused.body.as_ref(), b"memory_capacity_unavailable");
    cell.sweep_handler_pressure();
    assert_eq!(completed(&cell, &module, 2).status, 200);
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

#[test]
fn healthy_memory_does_not_evict_an_old_idle_handler() {
    let cell = test_cell();
    let slot = idle(&cell, "healthy", 1);
    *cell.reclamation.memory_pressure.write() =
        Arc::new(MemoryReads(Mutex::new([Some(sample(50))].into())));
    cell.sweep_handler_pressure();
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "age eligibility alone must not reclaim handlers without memory pressure"
    );
}

#[test]
fn a_node_coordinator_exclusively_owns_handler_pressure_sampling() {
    let cell = test_cell();
    let slot = idle(&cell, "coordinated", 1);
    *cell.reclamation.memory_pressure.write() = Arc::new(MemoryReads(Mutex::new(VecDeque::new())));
    cell.set_node_coordinated_reclamation();
    cell.sweep_handler_pressure();
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "a coordinated cell must leave handler pressure decisions to its node owner"
    );
}

#[test]
fn background_boundaries_invalidate_eviction_without_refreshing_request_recency() {
    let cell = test_cell();
    let slot = idle(&cell, "background-recency", 10);
    let stale = candidate(&cell, slot.id);
    let mut timer = http(2);
    timer.kind = DispatchKind::Background;
    timer.now_ms = 105;
    slot.record_dispatch(&timer);
    slot.park().expect("park");
    assert_eq!(slot.last_used_ms(), 10);
    assert!(!cell.reclaim_candidate(stale));
    assert_eq!(cell.reclamation_candidates()[0].instance, slot.id);
    assert!(cell.reclaim_candidate(candidate(&cell, slot.id)));
    cell.shutdown();
}

#[test]
fn background_work_remains_chargeable_to_the_original_registration() {
    let events = crate::test_events::Events::new("displaced-resident");
    let cell = test_cell();
    let (slot, response) = active(&cell, events.app(), 0);
    let revision = Revision::new(events.app(), "v1");
    let replacement = Arc::new(FakeActivator::named(
        revision.clone(),
        FakeBehaviour::done(),
    ));
    cell.register_module("replacement", replacement, manifest(events.app()))
        .expect("replace the same version");
    let new = completed(&cell, &revision, 2);
    assert_ne!(new.instance, slot.id);
    assert!(cell.reclaim_candidate(candidate(&cell, new.instance)));
    assert_eq!(slot.state(), LifecycleTier::Parked);
    {
        let _execution = slot.lock_execution();
        slot.ctx.background.requested.store(true, Ordering::Release);
        assert!(cell.run_background(&slot));
        assert!(matches!(response.try_recv(), Err(TryRecvError::Empty)));
        cell.end_instance(
            &slot,
            TerminalReason::InstanceDiscarded,
            503,
            "instance_discarded",
        );
    }
    assert_eq!(response.try_recv().unwrap().status, 503);
    let records = events.completed(3);
    let tenants: Vec<_> = records
        .iter()
        .map(|r| r["tenant"].as_str().unwrap())
        .collect();
    assert_eq!(
        tenants,
        ["replacement", "acme", "acme"],
        "the replacement, original background turn and original request retain their own tenant"
    );
    cell.shutdown();
}
