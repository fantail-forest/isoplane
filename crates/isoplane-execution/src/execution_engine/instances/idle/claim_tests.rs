use super::*;
use crate::fakes::{FakeActivator, FakeBehaviour};
use isoplane_contracts::config::LifecycleTier;

use std::time::Duration;

fn pool() -> FixturePool {
    FixturePool::new(Arc::new(FakeActivator::new(FakeBehaviour::default())), 1)
}

fn acquire(pool: &FixturePool) -> Arc<ResidentInstance> {
    pool.acquire(|id| {
        Arc::new(crate::fakes::instance_ctx(
            id,
            isoplane_contracts::config::Limits::default(),
        ))
    })
    .expect("test pool activation must succeed")
    .0
}

fn release(pool: &FixturePool, slot: Arc<ResidentInstance>) {
    pool.stores.offer(slot).expect("release");
}

#[test]
fn an_idle_claim_prevents_acquisition_without_holding_the_pool_lock() {
    let pool = pool();
    let slot = acquire(&pool);
    pool.stores.offer(slot.clone()).expect("release");
    std::thread::scope(|scope| {
        let claim = pool
            .stores
            .claim_idle(slot.id())
            .expect("idle slot must be claimable");
        let (send, receive) = std::sync::mpsc::channel();
        let pool_ref = &pool;
        scope.spawn(move || {
            let other = acquire(pool_ref);
            send.send(other.id())
                .expect("acquisition observer must remain connected");
            pool_ref.stores.offer(other).expect("release");
        });
        let other = receive
            .recv_timeout(Duration::from_secs(10))
            .expect("acquisition must not hang behind an idle reclamation claim");
        assert_ne!(
            other,
            claim.slot().id(),
            "acquisition must not receive the slot currently being reclaimed"
        );
    });
    assert_eq!(
        acquire(&pool).id(),
        slot.id(),
        "returning a claim must make its original slot available again"
    );
}

#[test]
fn claims_reserve_idle_capacity_until_they_are_returned() {
    let pool = pool();
    let first = acquire(&pool);
    let second = acquire(&pool);
    pool.stores.offer(first.clone()).expect("release");
    let claim = pool.stores.claim_idle(first.id()).expect("first idle slot");
    pool.stores.offer(second.clone()).expect("release");
    assert_eq!(
        second.state(),
        LifecycleTier::Discarded,
        "a claim must keep its idle capacity reserved against competing releases"
    );
    drop(claim);
    assert_eq!(
        acquire(&pool).id(),
        first.id(),
        "the original idle entry must survive capacity contention"
    );
}

#[test]
fn a_discarded_claim_leaves_pool_accounting_once() {
    let pool = pool();
    let slot = acquire(&pool);
    release(&pool, slot.clone());
    let claim = pool.stores.claim_idle(slot.id()).expect("idle slot");
    claim.slot().discard();
    drop(claim);
    assert_eq!(
        pool.stores.idle(),
        0,
        "a discarded claim must not return to acquisition"
    );
    assert!(
        pool.stores.claim_idle(slot.id()).is_none(),
        "a discarded entry cannot be claimed again"
    );
}

#[test]
fn an_outstanding_claim_cannot_repopulate_a_drained_pool() {
    let pool = pool();
    let slot = acquire(&pool);
    release(&pool, slot.clone());
    let claim = pool.stores.claim_idle(slot.id()).expect("idle slot");
    let (discarded, suspension) = pool.stores.retire();
    suspension.resume();
    assert_eq!(
        discarded, 0,
        "a claimed entry remains owned by its in-progress reclamation"
    );
    drop(claim);
    assert_eq!(
        slot.state(),
        LifecycleTier::Discarded,
        "a claim from before the drain must be discarded on return"
    );
    assert_eq!(
        pool.stores.idle(),
        0,
        "a drain must not be undone by a returning claim"
    );
}

#[test]
fn only_one_reclaimer_can_claim_an_idle_entry() {
    let pool = pool();
    let slot = acquire(&pool);
    assert!(
        pool.stores.claim_idle(slot.id()).is_none(),
        "an acquired slot is not available to reclamation"
    );
    release(&pool, slot.clone());
    let claim = pool.stores.claim_idle(slot.id()).expect("idle slot");
    assert!(
        pool.stores.claim_idle(slot.id()).is_none(),
        "a claimed entry must be unavailable to another reclaimer"
    );
    drop(claim);
    assert!(
        pool.stores.claim_idle(slot.id()).is_some(),
        "returning an undiscarded claim must allow future reclamation"
    );
}
