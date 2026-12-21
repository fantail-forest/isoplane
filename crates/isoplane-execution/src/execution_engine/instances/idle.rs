use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::execution_engine::instances::resident::{ResidentInstance, TransitionError};
use isoplane_contracts::identity::InstanceId;

/// What a dispatch paid for its instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::execution_engine) enum Allocation {
    /// A parked handler eligible for reuse.
    Reused,
    /// A cold activation from the template.
    Restored,
    /// An instance already running other dispatches, joined.
    Joined,
}

impl Allocation {
    pub(super) fn label(self) -> &'static str {
        match self {
            Allocation::Reused => "warm",
            Allocation::Restored => "activated",
            Allocation::Joined => "shared",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum IdleReturn {
    Kept,
    Discarded,
}

/// Only unoccupied stores can be returned to this generation.
pub(super) struct IdleInstances {
    warm: Mutex<IdleList>,
    max_idle: usize,
}

/// Draining replaces this object for both returning claims and rollback.
/// An earlier attempt can only reopen its own detached generation.
#[derive(Default)]
struct IdleGeneration {
    suspended: AtomicBool,
}

pub(in crate::execution_engine) struct ReuseSuspension(Arc<IdleGeneration>);

impl ReuseSuspension {
    pub(in crate::execution_engine) fn resume(self) {
        self.0.suspended.store(false, Ordering::Release);
    }
}

#[derive(Default)]
struct IdleList {
    slots: Vec<Arc<ResidentInstance>>,
    claimed: usize,
    generation: Arc<IdleGeneration>,
}

/// Exclusive ownership of one idle pool entry during reclamation.
/// Returning the claim preserves its list and lifecycle state; a discarded
/// entry, or one claimed before a pool drain, is discarded instead.
pub(super) struct IdleClaim<'a> {
    list: &'a Mutex<IdleList>,
    slot: Arc<ResidentInstance>,
    generation: Arc<IdleGeneration>,
}

impl IdleClaim<'_> {
    #[cfg(test)]
    /// The entry reserved from acquisition until this claim is dropped.
    fn slot(&self) -> &Arc<ResidentInstance> {
        &self.slot
    }
}

impl Drop for IdleClaim<'_> {
    fn drop(&mut self) {
        let mut list = self.list.lock();
        list.claimed -= 1;
        if self.slot.state() == isoplane_contracts::config::LifecycleTier::Discarded
            || !Arc::ptr_eq(&self.generation, &list.generation)
        {
            drop(list);
            self.slot.discard();
        } else {
            list.slots.push(self.slot.clone());
        }
    }
}

impl IdleInstances {
    pub(super) fn new(max_idle: usize) -> Self {
        Self {
            warm: Mutex::default(),
            max_idle,
        }
    }

    /// Detach available stores and close reuse in the same critical section
    /// as an offer. Outstanding claims discard their stores when they return.
    pub(super) fn retire(&self) -> (usize, ReuseSuspension) {
        let generation = Arc::new(IdleGeneration {
            suspended: AtomicBool::new(true),
        });
        let slots = {
            let mut list = self.warm.lock();
            list.generation = generation.clone();
            std::mem::take(&mut list.slots)
        };
        for slot in &slots {
            slot.discard();
        }
        (slots.len(), ReuseSuspension(generation))
    }

    /// Warm instances waiting for a dispatch.
    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn idle(&self) -> usize {
        self.warm.lock().slots.len()
    }

    /// Removes an idle entry from acquisition until its claim is returned.
    pub(super) fn claim_idle(&self, id: InstanceId) -> Option<IdleClaim<'_>> {
        let list = &self.warm;
        let mut entries = list.lock();
        let index = entries.slots.iter().position(|slot| slot.id() == id)?;
        let slot = entries.slots.swap_remove(index);
        entries.claimed += 1;
        Some(IdleClaim {
            list,
            slot,
            generation: entries.generation.clone(),
        })
    }

    /// Takes the warm instance acquisition would try first.
    pub(super) fn pop_idle(&self) -> Option<Arc<ResidentInstance>> {
        self.warm.lock().slots.pop()
    }

    /// Takes this warm instance for a dispatch, if it is still idle and
    /// `eligible`; [`IdleInstances::offer`] returns it.
    pub(super) fn take_idle(
        &self,
        id: InstanceId,
        eligible: impl Fn(&ResidentInstance) -> bool,
    ) -> Option<Arc<ResidentInstance>> {
        let mut warm = self.warm.lock();
        let index = warm
            .slots
            .iter()
            .position(|slot| slot.id() == id && eligible(slot))?;
        Some(warm.slots.swap_remove(index))
    }

    /// Check only the original backlog. Concurrent releases cannot
    /// indefinitely postpone a fresh placement.
    pub(super) fn reusable(
        &self,
        mut first: Option<Arc<ResidentInstance>>,
        mut discard: impl FnMut(&Arc<ResidentInstance>),
    ) -> Option<Arc<ResidentInstance>> {
        let candidates = self.warm.lock().slots.len() + usize::from(first.is_some());
        for _ in 0..candidates {
            let candidate = first.take().or_else(|| self.pop_idle());
            let Some(slot) = candidate else { break };
            let execution = slot.lock_execution();
            if !slot.accepts_another_request() {
                slot.discard();
                discard(&slot);
                continue;
            }
            drop(execution);
            return Some(slot);
        }
        None
    }

    /// Accept an unoccupied store. A reclamation claim still owns its
    /// place in the list. A refused transition also consumes the offer.
    pub(super) fn offer(&self, slot: Arc<ResidentInstance>) -> Result<IdleReturn, TransitionError> {
        if let Err(refused) = slot.park() {
            slot.discard();
            return Err(refused);
        }
        if !slot.accepts_another_request() {
            slot.discard();
            return Ok(IdleReturn::Discarded);
        }
        let mut list = self.warm.lock();
        if list.generation.suspended.load(Ordering::Acquire)
            || list.slots.len() + list.claimed >= self.max_idle
        {
            drop(list);
            slot.discard();
            return Ok(IdleReturn::Discarded);
        }
        list.slots.push(slot);
        Ok(IdleReturn::Kept)
    }
}

#[cfg(test)]
mod fixtures;
#[cfg(test)]
pub(in crate::execution_engine) use fixtures::FixturePool;

#[cfg(test)]
mod claim_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::state::scope::InstanceExecution;
    use crate::fakes::{FakeActivator, FakeBehaviour};

    use isoplane_sandbox::wasm_sandbox::Completion;

    fn ctx_for(id: InstanceId) -> Arc<InstanceExecution> {
        Arc::new(crate::fakes::instance_ctx(
            id,
            isoplane_contracts::config::Limits::default(),
        ))
    }

    fn pool() -> FixturePool {
        FixturePool::new(Arc::new(FakeActivator::new(FakeBehaviour::default())), 16)
    }

    #[test]
    fn an_instance_released_after_retirement_is_discarded_not_pooled() {
        let p = pool();
        let (slot, _) = p.acquire(ctx_for).expect("acquire");
        drop(p.stores.retire());
        assert_eq!(p.stores.offer(slot.clone()), Ok(IdleReturn::Discarded));
        assert_eq!(
            p.stores.idle(),
            0,
            "a retired module must not pool a released instance"
        );
        assert_eq!(
            slot.state(),
            crate::execution_engine::instances::resident::LifecycleTier::Discarded,
            "the released instance must be discarded"
        );
    }

    #[test]
    fn an_instance_that_cannot_park_is_refused_and_leaves_the_pool() {
        let p = pool();
        let (slot, _) = p.acquire(ctx_for).expect("acquire");
        slot.discard();
        assert_eq!(
            p.stores.offer(slot.clone()),
            Err(
                crate::execution_engine::instances::resident::TransitionError {
                    instance: slot.id(),
                    from: crate::execution_engine::instances::resident::LifecycleTier::Discarded,
                    to: crate::execution_engine::instances::resident::LifecycleTier::Parked,
                }
            ),
            "a discarded instance cannot return warm"
        );
        assert_eq!(p.stores.idle(), 0, "it is not offered to the next dispatch");
    }

    #[test]
    fn acquisition_prefers_warm_then_activate() {
        let p = pool();
        let (a, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, Allocation::Restored, "an empty pool activates");
        let warm_id = a.id();
        assert_eq!(p.stores.offer(a), Ok(IdleReturn::Kept));

        let (got, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, Allocation::Reused, "warm first");
        assert_eq!(got.id(), warm_id, "and it is the warm instance");

        let (_, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, Allocation::Restored, "then a cold activation");
    }

    #[test]
    fn a_killed_instance_leaves_the_pool_entirely() {
        use crate::execution_engine::{
            admission::fixtures::RequestRoute,
            fixtures::{app, executor, http},
            ExecutionConfig,
        };

        let engine = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("killed-store")
        });
        let module = app(
            &engine,
            "killed-store",
            FakeBehaviour::program([crate::fakes::Step::HardKill]),
        );
        let response = engine
            .submit(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(1),
            )
            .expect("admission");
        engine.scheduler.run_queued_dispatch();
        let reply = response.try_recv().expect("terminal result");
        assert_eq!(reply.completion, Completion::BudgetKill);
        assert_eq!(engine.idle_instances(&module), Some(0));
        assert!(engine.slot(reply.instance).is_none());
        engine.shutdown_blocking();
    }
}
