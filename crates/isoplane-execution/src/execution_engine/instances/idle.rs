use anyhow::Context as _;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use isoplane_sandbox::wasm_sandbox::StoreBackend;
use parking_lot::Mutex;

use crate::execution_engine::completion::disposition::{Disposition, DispositionKind};
use crate::execution_engine::instances::resident::{ResidentInstance, TransitionError};
use crate::execution_engine::state::scope::InstanceExecution;
use isoplane_contracts::identity::{InstanceId, Revision};

/// Host operation that failed while acquiring an instance, safe to record in telemetry.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct AcquisitionOperation(pub(crate) &'static str);

/// What the executor needs from a compiled, pre-initialized module. A produced
/// instance is `Send` because a parked instance is woken onto whichever pool
/// thread takes the wake.
pub trait InstanceFactory: Send + Sync + 'static {
    /// Pre-map one captured instance at registration when supported.
    fn map_activation(
        &self,
        _memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<dyn isoplane_sandbox::wasm_sandbox::ReservedMapping>>> {
        Ok(None)
    }
    fn module(&self) -> &Revision;
    /// Brings the template's working set into the page cache, so instances
    /// activated from it fault in memory rather than storage. An activator
    /// with no template files has nothing to warm.
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn activate(
        &self,
        bindings: Box<dyn isoplane_sandbox::wasm_sandbox::PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>>;
}

/// What a dispatch paid for its instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allocation {
    /// A parked handler eligible for reuse.
    Reused,
    /// A cold activation from the template.
    Restored,
    /// An instance already running other dispatches, joined.
    Joined,
}

impl Allocation {
    pub fn label(self) -> &'static str {
        match self {
            Allocation::Reused => "warm",
            Allocation::Restored => "activated",
            Allocation::Joined => "shared",
        }
    }
}

/// Unused first-activation mappings can be surrendered to an application that needs an engine slot.
#[derive(Default)]
pub(crate) struct ReservedMappings {
    next_pool: AtomicU64,
    mappings: Mutex<BTreeMap<u64, Box<dyn isoplane_sandbox::wasm_sandbox::ReservedMapping>>>,
}

impl ReservedMappings {
    pub(crate) fn release_all(&self) -> bool {
        let mappings = std::mem::take(&mut *self.mappings.lock());
        !mappings.is_empty()
    }

    fn release_oldest(&self) -> bool {
        let mapping = self.mappings.lock().pop_first();
        mapping.is_some()
    }
}

/// A per-module pool of Handler instances.
pub struct IdleInstances {
    activator: Arc<dyn InstanceFactory>,
    warm: Mutex<IdleList>,
    max_idle: usize,
    cache: Arc<ReservedMappings>,
    pool_id: u64,
    /// Set once the module is retired; instances released afterwards are
    /// discarded instead of pooled.
    retired: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct IdleList {
    slots: Vec<Arc<ResidentInstance>>,
    claimed: usize,
    generation: Arc<()>,
}

/// Exclusive ownership of one idle pool entry during reclamation.
/// Returning the claim preserves its list and lifecycle state; a discarded
/// entry, or one claimed before a pool drain, is discarded instead.
pub(crate) struct IdleClaim<'a> {
    list: &'a Mutex<IdleList>,
    slot: Arc<ResidentInstance>,
    generation: Arc<()>,
}

impl IdleClaim<'_> {
    #[cfg(test)]
    /// The entry reserved from acquisition until this claim is dropped.
    pub(crate) fn slot(&self) -> &Arc<ResidentInstance> {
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
    #[cfg(test)]
    pub(in crate::execution_engine) fn new(
        activator: Arc<dyn InstanceFactory>,
        max_idle: usize,
    ) -> Self {
        Self::with_cache(activator, max_idle, Arc::default())
    }

    pub(crate) fn with_cache(
        activator: Arc<dyn InstanceFactory>,
        max_idle: usize,
        cache: Arc<ReservedMappings>,
    ) -> Self {
        Self {
            pool_id: cache.next_pool.fetch_add(1, Ordering::Relaxed),
            cache,
            activator,
            warm: Mutex::new(IdleList::default()),
            max_idle,
            retired: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn map_activation(
        &self,
        memory_limit_bytes: isoplane_contracts::config::GuestMemoryBytes,
    ) -> anyhow::Result<()> {
        match self.activator.map_activation(memory_limit_bytes) {
            Ok(Some(mapping)) => {
                self.cache.mappings.lock().insert(self.pool_id, mapping);
            }
            Ok(None) => {}
            Err(error)
                if error.is::<isoplane_sandbox::wasm_sandbox::PoolConcurrencyLimitError>() => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(crate) fn activate(
        &self,
        bindings: Box<dyn isoplane_sandbox::wasm_sandbox::PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
        let mapped = self.cache.mappings.lock().remove(&self.pool_id);
        match mapped {
            Some(mapped) => mapped.activate(bindings),
            None => self.activator.activate(bindings),
        }
    }

    /// Discards the idle instances and every instance released from now on.
    /// Returns how many idle instances were discarded.
    pub fn retire(&self) -> usize {
        // Set before draining takes each list lock, and read under that lock by
        // `release`, so an instance released concurrently is drained or refused.
        self.retired.store(true, Ordering::Release);
        let mapping = self.cache.mappings.lock().remove(&self.pool_id);
        drop(mapping);
        self.drain_idle()
    }

    pub(crate) fn resume(&self) {
        self.retired.store(false, Ordering::Release);
    }

    /// Warm instances waiting for a dispatch.
    #[cfg(any(test, feature = "test-util"))]
    pub fn idle(&self) -> usize {
        self.warm.lock().slots.len()
    }

    /// Removes an idle entry from acquisition until its claim is returned.
    pub(crate) fn claim_idle(&self, id: InstanceId) -> Option<IdleClaim<'_>> {
        let list = &self.warm;
        let mut entries = list.lock();
        let index = entries.slots.iter().position(|slot| slot.id == id)?;
        let slot = entries.slots.swap_remove(index);
        entries.claimed += 1;
        Some(IdleClaim {
            list,
            slot,
            generation: entries.generation.clone(),
        })
    }

    /// Takes the warm instance acquisition would try first.
    pub(crate) fn pop_idle(&self) -> Option<Arc<ResidentInstance>> {
        self.warm.lock().slots.pop()
    }

    /// Takes this warm instance for a dispatch, if it is still idle and
    /// `eligible`; [`IdleInstances::release`] returns it.
    pub(crate) fn take_idle(
        &self,
        id: InstanceId,
        eligible: impl Fn(&ResidentInstance) -> bool,
    ) -> Option<Arc<ResidentInstance>> {
        let mut warm = self.warm.lock();
        let index = warm
            .slots
            .iter()
            .position(|slot| slot.id == id && eligible(slot))?;
        Some(warm.slots.swap_remove(index))
    }

    /// Reuse a warm instance or activate.
    #[cfg(test)]
    pub(crate) fn acquire<F>(
        &self,
        make_ctx: F,
    ) -> anyhow::Result<(Arc<ResidentInstance>, Allocation)>
    where
        F: FnOnce(InstanceId) -> Arc<InstanceExecution>,
    {
        self.acquire_reserved(None, |id| Ok(make_ctx(id)), |_| {}, || false)
    }

    /// Reuses a warm instance, trying `first`, one already taken from the
    /// pool, before the others, or activates one.
    pub(crate) fn acquire_reserved<F, D>(
        &self,
        mut first: Option<Arc<ResidentInstance>>,
        make_ctx: F,
        mut discard: D,
        reclaim_idle: impl FnOnce() -> bool,
    ) -> anyhow::Result<(Arc<ResidentInstance>, Allocation)>
    where
        F: FnOnce(InstanceId) -> anyhow::Result<Arc<InstanceExecution>>,
        D: FnMut(&Arc<ResidentInstance>),
    {
        let candidates = self.warm.lock().slots.len() + usize::from(first.is_some());
        for _ in 0..candidates {
            let candidate = first.take().or_else(|| self.pop_idle());
            let Some(slot) = candidate else { break };
            let execution = slot.lock_execution();
            if slot.state() == isoplane_contracts::config::LifecycleTier::Discarded
                || slot.is_retiring()
                || !slot.below_memory_limit()
                || slot.idle.expired(slot.ctx.background.now())
            {
                slot.discard();
                discard(&slot);
                continue;
            }
            drop(execution);
            return Ok((slot, Allocation::Reused));
        }
        let slot = self.restore(make_ctx, reclaim_idle, true)?;
        Ok((slot, Allocation::Restored))
    }

    pub(super) fn restore(
        &self,
        make_ctx: impl FnOnce(InstanceId) -> anyhow::Result<Arc<InstanceExecution>>,
        reclaim_idle: impl FnOnce() -> bool,
        consume_prefetch: bool,
    ) -> anyhow::Result<Arc<ResidentInstance>> {
        let id =
            InstanceId::issue().ok_or_else(|| anyhow::anyhow!("instance identifiers exhausted"))?;
        let ctx = make_ctx(id)?;
        let activate = || {
            let bindings = crate::execution_engine::state::scope::LivePlatform::boxed(ctx.clone());
            if consume_prefetch {
                self.activate(bindings)
            } else {
                self.activator.activate(bindings)
            }
        };
        let inst = match activate() {
            Err(error)
                if error.is::<isoplane_sandbox::wasm_sandbox::PoolConcurrencyLimitError>()
                    && (self.cache.release_oldest() || reclaim_idle()) =>
            {
                activate()
            }
            result => result,
        }
        .context(AcquisitionOperation("activate_instance"))?;
        if inst.memory_len() as u64 > ctx.platform.limits.instance_memory_max {
            return Err(
                anyhow::anyhow!("restored guest exceeds the application memory limit")
                    .context(AcquisitionOperation("verify_instance")),
            );
        }
        Ok(Arc::new(ResidentInstance::new(id, ctx, inst)))
    }

    /// The only way back into the pool. An instance that cannot park is
    /// discarded, and the refusal is returned so its owner can drop what it
    /// still holds for it.
    pub fn release(
        &self,
        slot: Arc<ResidentInstance>,
        d: Disposition,
    ) -> Result<(), TransitionError> {
        match d.kind() {
            DispositionKind::Warm => {
                if let Err(refused) = slot.park() {
                    slot.discard();
                    return Err(refused);
                }
                let mut w = self.warm.lock();
                if !self.retired.load(Ordering::Acquire)
                    && w.slots.len() + w.claimed < self.max_idle
                {
                    w.slots.push(slot);
                } else {
                    drop(w);
                    slot.discard();
                }
            }
            DispositionKind::Discard => slot.discard(),
        }
        Ok(())
    }

    /// Discards available idle entries and invalidates outstanding idle claims.
    /// Returns the number discarded synchronously; claims discard on return.
    pub fn drain_idle(&self) -> usize {
        let slots = {
            let mut list = self.warm.lock();
            list.generation = Arc::new(());
            std::mem::take(&mut list.slots)
        };
        for slot in &slots {
            slot.discard();
        }
        slots.len()
    }
}

impl Drop for IdleInstances {
    fn drop(&mut self) {
        let mapping = self.cache.mappings.lock().remove(&self.pool_id);
        drop(mapping);
    }
}

#[cfg(test)]
mod claim_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::completion::disposition::{decide, DispatchEnd};
    use crate::fakes::{FakeActivator, FakeBehaviour};

    use isoplane_sandbox::wasm_sandbox::Completion;

    fn ctx_for(id: InstanceId) -> Arc<InstanceExecution> {
        Arc::new(crate::fakes::instance_ctx(
            id,
            isoplane_contracts::config::Limits::default(),
        ))
    }

    fn pool() -> IdleInstances {
        IdleInstances::new(Arc::new(FakeActivator::new(FakeBehaviour::default())), 16)
    }

    #[test]
    fn an_instance_released_after_retirement_is_discarded_not_pooled() {
        let p = pool();
        let (slot, _) = p.acquire(ctx_for).expect("acquire");
        p.retire();
        let DispatchEnd::Disposed(disposition) = decide(Completion::Done, false) else {
            panic!("a completed dispatch must dispose of its instance");
        };
        p.release(slot.clone(), disposition).expect("release");
        assert_eq!(
            p.idle(),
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
        let DispatchEnd::Disposed(warm) = decide(Completion::Done, false) else {
            panic!("a completed dispatch stays warm");
        };
        assert_eq!(
            p.release(slot.clone(), warm),
            Err(
                crate::execution_engine::instances::resident::TransitionError {
                    instance: slot.id,
                    from: crate::execution_engine::instances::resident::LifecycleTier::Discarded,
                    to: crate::execution_engine::instances::resident::LifecycleTier::Parked,
                }
            ),
            "a discarded instance cannot return warm"
        );
        assert_eq!(p.idle(), 0, "it is not offered to the next dispatch");
    }

    #[test]
    fn acquisition_prefers_warm_then_activate() {
        let p = pool();
        let (a, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, Allocation::Restored, "an empty pool activates");
        let warm_id = a.id;
        let DispatchEnd::Disposed(warm) = decide(Completion::Done, false) else {
            panic!("a completed dispatch stays warm");
        };
        p.release(a, warm).expect("release");

        let (got, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, Allocation::Reused, "warm first");
        assert_eq!(got.id, warm_id, "and it is the warm instance");

        let (_, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, Allocation::Restored, "then a cold activation");
    }

    #[test]
    fn a_killed_instance_leaves_the_pool_entirely() {
        let p = pool();
        let (a, _) = p.acquire(ctx_for).expect("acquire");
        let DispatchEnd::Disposed(d) = decide(Completion::BudgetKill, false) else {
            panic!("a kill is terminal")
        };
        p.release(a, d).expect("release");
        assert_eq!(p.idle(), 0, "a killed instance is not pooled");
    }
}
