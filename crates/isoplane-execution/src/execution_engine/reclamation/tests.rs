use super::*;
use std::sync::mpsc::{Receiver, TryRecvError};

use isoplane_contracts::{guest::invocation::DispatchKind, identity::Revision};
use isoplane_sandbox::wasm_sandbox::testing::InstanceSource;

use crate::{
    execution_engine::{
        admission::fixtures::RequestRoute,
        completion::InvocationReply,
        fixtures::{http, manifest, services},
        instances::fixtures::{LifecycleTier, ResidentInstance},
        state::RequestBackgroundTurn,
        ExecutionConfig, ExecutionEngine, PressureRelief,
    },
    fakes::{FakeActivator, FakeBehaviour, Step},
};

fn test_executor() -> Arc<ExecutionEngine> {
    ExecutionEngine::build(
        ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("reclamation")
        },
        services(),
    )
    .expect("the synchronous reclamation test executor must initialize")
}

fn register(executor: &Arc<ExecutionEngine>, name: &str, behaviour: FakeBehaviour) -> Revision {
    let activator = Arc::new(FakeActivator::named(Revision::new(name, "v1"), behaviour));
    let module = activator.module().clone();
    executor
        .register_module("acme", activator, manifest(name))
        .expect("reclamation fixture module must register");
    module
}

fn dispatch(
    executor: &Arc<ExecutionEngine>,
    module: &Revision,
    id: u64,
) -> Receiver<InvocationReply> {
    let response = executor
        .submit(
            module,
            RequestRoute::Handler { route: "/".into() },
            http(id),
        )
        .expect("admit the reclamation fixture");
    executor.scheduler.run_queued_dispatch();
    response
}

fn completed(executor: &Arc<ExecutionEngine>, module: &Revision, id: u64) -> InvocationReply {
    dispatch(executor, module, id)
        .try_recv()
        .expect("a synchronous completed dispatch must answer")
}

fn idle(executor: &Arc<ExecutionEngine>, name: &str, last_used_ms: u64) -> Arc<ResidentInstance> {
    let module = register(executor, name, FakeBehaviour::done());
    let result = completed(executor, &module, 1);
    assert_eq!(
        result.status, 200,
        "the idle fixture request must complete successfully"
    );
    let slot = executor
        .slot(result.instance)
        .expect("completed handler resident");
    let mut request = http(2);
    request.now_ms = last_used_ms;
    slot.record_dispatch(&request);
    slot.park().expect("park");
    slot
}

fn active(
    executor: &Arc<ExecutionEngine>,
    name: &str,
    last_used_ms: u64,
) -> (Arc<ResidentInstance>, Receiver<InvocationReply>) {
    let module = register(
        executor,
        name,
        FakeBehaviour::program([Step::Park { imports: vec![] }]),
    );
    let response = dispatch(executor, &module, 1);
    assert!(
        matches!(response.try_recv(), Err(TryRecvError::Empty)),
        "a parked dispatch must retain its caller"
    );
    let slot = executor
        .resident_ids()
        .into_iter()
        .filter_map(|id| executor.slot(id))
        .find(|slot| slot.revision() == &module)
        .expect("parked handler resident");
    let mut request = http(2);
    request.now_ms = last_used_ms;
    slot.record_dispatch(&request);
    slot.park().expect("park");
    (slot, response)
}

fn candidate(executor: &Arc<ExecutionEngine>, id: InstanceId) -> ReclaimSample {
    executor
        .reclamation_candidates()
        .into_iter()
        .find(|candidate| candidate.instance == id)
        .expect("fixture instance must be eligible for reclamation")
}

#[test]
fn idle_handlers_precede_active_handlers_in_least_recently_used_order() {
    let executor = test_executor();
    let (_active_old, _old_response) = active(&executor, "active-old", 1);
    let idle_new = idle(&executor, "idle-new", 40);
    let (_active_new, _new_response) = active(&executor, "active-new", 20);
    let idle_old = idle(&executor, "idle-old", 30);
    assert_eq!(executor.metrics().parked, 4, "each resident counts once");
    let order: Vec<_> = executor
        .reclamation_candidates()
        .into_iter()
        .map(|candidate| (candidate.instance, candidate.kind))
        .collect();
    assert_eq!(
        order,
        [
            (idle_old.id(), ReclaimKind::Idle),
            (idle_new.id(), ReclaimKind::Idle),
        ],
        "completed handlers must be reclaimed oldest first before any unfinished dispatch"
    );
    executor.shutdown_blocking();
}

#[test]
fn activity_in_the_millisecond_a_candidate_was_listed_still_invalidates_it() {
    let executor = test_executor();
    let slot = idle(&executor, "same-millisecond", 10);
    let stale = candidate(&executor, slot.id());
    slot.park().expect("park");
    assert!(
        !executor.reclaim_candidate(stale),
        "activity must invalidate a candidate even when the clock reads the same"
    );
    assert_eq!(slot.state(), LifecycleTier::Parked);
}

#[test]
fn a_candidate_observed_before_recent_activity_cannot_reclaim_the_slot() {
    let executor = test_executor();
    let slot = idle(&executor, "recent", 10);
    let stale = candidate(&executor, slot.id());
    slot.park().expect("park");
    assert!(
        !executor.reclaim_candidate(stale),
        "new activity must invalidate a previously observed LRU candidate"
    );
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "a stale candidate must leave resident memory available"
    );
    assert!(
        executor.reclaim_candidate(candidate(&executor, slot.id())),
        "the current candidate must still be reclaimable"
    );
}

#[test]
fn a_bounded_step_releases_idle_residency_and_preserves_started_work() {
    let executor = test_executor();
    let (active, _response) = active(&executor, "active", 1);
    let idle = idle(&executor, "idle", 2);
    // The store can already be parked while the worker is still settling
    // its turn. Skip it until the worker completes the handoff.
    let turn = idle.lock_execution();
    assert!(
        executor.reclamation_candidates().is_empty(),
        "an owned turn is not an idle pressure candidate"
    );
    drop(turn);
    assert_eq!(executor.reclaim_step(), ReclaimProgress::Released);
    assert_eq!(executor.reclaim_step(), ReclaimProgress::Exhausted);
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
    executor.shutdown_blocking();
    assert_eq!(executor.reclaim_step(), ReclaimProgress::Stopped);
}

#[test]
fn periodic_maintenance_cannot_request_pressure_eviction() {
    let executor = test_executor();
    let slot = idle(&executor, "coordinated", 1);
    executor.instances.sweep_idle();
    assert_eq!(
        slot.state(),
        LifecycleTier::Parked,
        "a coordinated executor must leave handler pressure decisions to its node owner"
    );
}

#[test]
fn background_boundaries_invalidate_eviction_without_refreshing_request_recency() {
    let executor = test_executor();
    let slot = idle(&executor, "background-recency", 10);
    let stale = candidate(&executor, slot.id());
    let mut timer = http(2);
    timer.kind = DispatchKind::Background;
    timer.now_ms = 105;
    slot.record_dispatch(&timer);
    slot.park().expect("park");
    assert_eq!(slot.last_used_ms(), 10);
    assert!(!executor.reclaim_candidate(stale));
    assert_eq!(executor.reclamation_candidates()[0].instance, slot.id());
    assert!(executor.reclaim_candidate(candidate(&executor, slot.id())));
    executor.shutdown_blocking();
}

#[test]
fn background_work_remains_chargeable_to_the_original_registration() {
    let events = crate::test_events::Events::new("displaced-resident");
    let executor = test_executor();
    let (slot, response) = active(&executor, events.app(), 0);
    let revision = Revision::new(events.app(), "v1");
    let replacement = Arc::new(FakeActivator::named(
        revision.clone(),
        FakeBehaviour::done(),
    ));
    executor
        .register_module("replacement", replacement, manifest(events.app()))
        .expect("replace the same version");
    let new = completed(&executor, &revision, 2);
    assert_ne!(new.instance, slot.id());
    assert!(executor.reclaim_candidate(candidate(&executor, new.instance)));
    assert_eq!(slot.state(), LifecycleTier::Parked);
    assert!(slot.background().request_turn());
    executor.scheduler.run_queued_wake(&slot);
    {
        let execution = slot.lock_execution();
        assert!(matches!(response.try_recv(), Err(TryRecvError::Empty)));
        executor
            .scheduler
            .completion()
            .discard_instance(&executor.instances.settlement(&execution));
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
    executor.shutdown_blocking();
}

#[test]
fn a_pressure_ticket_is_valid_only_for_the_generation_that_offered_it() {
    let executor = test_executor();
    let slot = idle(&executor, "generation", 8);
    let other = idle(&executor, "another", 9);
    let valid = candidate(&executor, slot.id());
    let wrong = ReclaimSample {
        generation: candidate(&executor, other.id()).generation,
        ..valid
    };
    assert!(!executor.reclaim_candidate(wrong));
    assert_eq!(slot.state(), LifecycleTier::Parked);
    assert!(executor.reclaim_candidate(valid));
    assert_eq!(slot.state(), LifecycleTier::Discarded);
    assert_eq!(other.state(), LifecycleTier::Parked);
    executor.shutdown_blocking();
}

mod offers;
