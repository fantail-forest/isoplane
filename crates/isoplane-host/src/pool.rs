use anyhow::Context as _;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use isoplane_engine::{InstanceOps, ModuleHash};
use parking_lot::Mutex;

use crate::bindings::InstanceCtx;
use crate::disposition::{Disposition, DispositionKind};
use crate::slot::{Slot, TransitionError};
use crate::{InstanceId, ModuleId};

/// Host operation that failed while acquiring an instance, safe to record in telemetry.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct AcquisitionOperation(pub(crate) &'static str);

/// What the cell needs from a compiled, pre-initialized module. A produced
/// instance is `Send` because a parked instance is woken onto whichever pool
/// thread takes the wake.
pub trait Activator: Send + Sync + 'static {
    /// Pre-map one captured instance at registration when supported.
    fn map_activation(
        &self,
        _memory_limit_bytes: isoplane_abi::config::GuestMemoryBytes,
    ) -> anyhow::Result<Option<Box<dyn isoplane_engine::DormantInstance>>> {
        Ok(None)
    }
    fn module(&self) -> &ModuleId;
    fn module_hash(&self) -> ModuleHash;
    fn abi_rev(&self) -> u32;
    /// Maximum encoded local snapshot bytes under the effective memory limit.
    fn snapshot_size_bound(&self, max_memory_bytes: u64) -> anyhow::Result<u64>;
    /// The baseline hibernation diffs against.
    fn template_image(&self) -> Arc<isoplane_engine::MemoryImage>;
    /// Brings the template's working set into the page cache, so instances
    /// activated from it fault in memory rather than storage. An activator
    /// with no template files has nothing to warm.
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn activate(
        &self,
        bindings: Box<dyn isoplane_engine::HostBindings>,
    ) -> anyhow::Result<Box<dyn InstanceOps + Send>>;
}

/// What a dispatch paid for its instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireSource {
    /// A parked handler eligible for reuse.
    WarmParked,
    /// An instance woken from its hibernation delta with retained state.
    HibernationWake,
    /// A cold activation from the template.
    Activated,
    /// An instance already running other dispatches, joined.
    Shared,
}

impl AcquireSource {
    pub fn label(self) -> &'static str {
        match self {
            AcquireSource::WarmParked => "warm",
            AcquireSource::HibernationWake => "hibernation_wake",
            AcquireSource::Activated => "activated",
            AcquireSource::Shared => "shared",
        }
    }
}

/// A per-module pool of Handler instances.
pub struct InstancePool {
    activator: Arc<dyn Activator>,
    warm: Mutex<IdleList>,
    max_idle: usize,
    mapped: Mutex<Option<Box<dyn isoplane_engine::DormantInstance>>>,
    /// Set once the module is retired; instances released afterwards are
    /// discarded instead of pooled.
    retired: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct IdleList {
    slots: Vec<Arc<Slot>>,
    claimed: usize,
    generation: Arc<()>,
}

/// Exclusive ownership of one idle pool entry during reclamation.
/// Returning the claim preserves its list and lifecycle state; a discarded
/// entry, or one claimed before a pool drain, is discarded instead.
pub(crate) struct IdleClaim<'a> {
    list: &'a Mutex<IdleList>,
    slot: Arc<Slot>,
    generation: Arc<()>,
    retry_last: bool,
}

impl IdleClaim<'_> {
    #[cfg(test)]
    /// The entry reserved from acquisition until this claim is dropped.
    pub(crate) fn slot(&self) -> &Arc<Slot> {
        &self.slot
    }
}

impl Drop for IdleClaim<'_> {
    fn drop(&mut self) {
        let mut list = self.list.lock();
        list.claimed -= 1;
        if self.slot.state() == crate::LifecycleTier::Discarded
            || !Arc::ptr_eq(&self.generation, &list.generation)
        {
            drop(list);
            self.slot.discard();
        } else if self.retry_last {
            list.slots.insert(0, self.slot.clone());
        } else {
            list.slots.push(self.slot.clone());
        }
    }
}

impl InstancePool {
    pub fn new(activator: Arc<dyn Activator>, max_idle: usize) -> Self {
        Self {
            activator,
            warm: Mutex::new(IdleList::default()),
            max_idle,
            mapped: Mutex::new(None),
            retired: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn map_activation(
        &self,
        memory_limit_bytes: isoplane_abi::config::GuestMemoryBytes,
    ) -> anyhow::Result<()> {
        *self.mapped.lock() = self.activator.map_activation(memory_limit_bytes)?;
        Ok(())
    }

    pub(crate) fn activate(
        &self,
        bindings: Box<dyn isoplane_engine::HostBindings>,
    ) -> anyhow::Result<Box<dyn InstanceOps + Send>> {
        let mapped = self.mapped.lock().take();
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
        self.mapped.lock().take();
        self.drain_idle()
    }

    pub(crate) fn resume(&self) {
        self.retired.store(false, Ordering::Release);
    }

    /// Warm instances waiting for a dispatch.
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
            retry_last: false,
        })
    }

    /// Takes the warm instance acquisition would try first.
    pub(crate) fn pop_idle(&self) -> Option<Arc<Slot>> {
        self.warm.lock().slots.pop()
    }

    /// Takes this warm instance for a dispatch, if it is still idle and
    /// `eligible`; [`InstancePool::release`] returns it.
    pub(crate) fn take_idle(
        &self,
        id: InstanceId,
        eligible: impl Fn(&Slot) -> bool,
    ) -> Option<Arc<Slot>> {
        let mut warm = self.warm.lock();
        let index = warm
            .slots
            .iter()
            .position(|slot| slot.id == id && eligible(slot))?;
        Some(warm.slots.swap_remove(index))
    }

    /// Reuse a warm instance or activate.
    #[cfg(test)]
    pub(crate) fn acquire<F>(&self, make_ctx: F) -> anyhow::Result<(Arc<Slot>, AcquireSource)>
    where
        F: FnOnce(InstanceId) -> Arc<InstanceCtx>,
    {
        self.acquire_with_cleanup(make_ctx, |_| {})
    }

    /// Calls `discard` synchronously for failed candidates so their owner can
    /// remove registry entries before replacement activation, including when it fails.
    #[cfg(test)]
    fn acquire_with_cleanup<F, D>(
        &self,
        make_ctx: F,
        mut discard: D,
    ) -> anyhow::Result<(Arc<Slot>, AcquireSource)>
    where
        F: FnOnce(InstanceId) -> Arc<InstanceCtx>,
        D: FnMut(&Arc<Slot>),
    {
        self.acquire_reserved(
            None,
            |id| Ok(make_ctx(id)),
            &mut discard,
            |_| anyhow::bail!("this pool acquisition has no snapshot restoration provider"),
        )
    }

    /// Reuses a warm instance, trying `first`, one already taken from the
    /// pool, before the others, or activates one.
    pub(crate) fn acquire_reserved<F, D, R>(
        &self,
        mut first: Option<Arc<Slot>>,
        make_ctx: F,
        mut discard: D,
        mut restore: R,
    ) -> anyhow::Result<(Arc<Slot>, AcquireSource)>
    where
        F: FnOnce(InstanceId) -> anyhow::Result<Arc<InstanceCtx>>,
        D: FnMut(&Arc<Slot>),
        R: FnMut(&Arc<Slot>) -> anyhow::Result<()>,
    {
        let candidates = self.warm.lock().slots.len() + usize::from(first.is_some());
        let mut restore_error = None;
        let mut unavailable = Vec::new();
        for _ in 0..candidates {
            let candidate = first.take().or_else(|| self.pop_idle());
            let Some(slot) = candidate else { break };
            let source = {
                let _execution = slot.lock_execution();
                match slot.state() {
                    crate::LifecycleTier::Discarded => {
                        discard(&slot);
                        continue;
                    }
                    crate::LifecycleTier::Hibernated => {
                        if let Err(error) = restore(&slot) {
                            if let Some(fallback) =
                                error.downcast_ref::<isoplane_hibernate::WakeFallback>()
                            {
                                tracing::warn!(instance = %slot.id, tenant = %slot.ctx.tenant,
                                    reason = fallback.reason(), "snapshot unusable; discarding instance before replacement");
                                slot.discard();
                                discard(&slot);
                                continue;
                            }
                            let mut warm = self.warm.lock();
                            if self.retired.load(Ordering::Acquire) {
                                drop(warm);
                                slot.discard();
                                discard(&slot);
                            } else {
                                warm.claimed += 1;
                                unavailable.push(IdleClaim {
                                    list: &self.warm,
                                    slot: slot.clone(),
                                    generation: warm.generation.clone(),
                                    retry_last: true,
                                });
                            }
                            tracing::warn!(instance = %slot.id, tenant = %slot.ctx.tenant,
                                %error, "snapshot temporarily unavailable; trying other capacity");
                            restore_error =
                                Some(error.context(AcquisitionOperation("restore_snapshot")));
                            continue;
                        }
                        AcquireSource::HibernationWake
                    }
                    crate::LifecycleTier::Parked => AcquireSource::WarmParked,
                    crate::LifecycleTier::Hot => AcquireSource::WarmParked,
                }
            };
            return Ok((slot, source));
        }
        let id = InstanceId::alloc();
        let ctx = match make_ctx(id) {
            Ok(ctx) => ctx,
            Err(error) => return Err(restore_error.unwrap_or(error)),
        };
        let bindings = crate::bindings::CellBindings::boxed(ctx.clone());
        let inst = self
            .activate(bindings)
            .context(AcquisitionOperation("activate_instance"))?;
        Ok((Arc::new(Slot::new(id, ctx, inst)), AcquireSource::Activated))
    }

    /// The only way back into the pool. An instance that cannot park is
    /// discarded, and the refusal is returned so its owner can drop what it
    /// still holds for it.
    pub fn release(&self, slot: Arc<Slot>, d: Disposition) -> Result<(), TransitionError> {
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

#[cfg(test)]
mod claim_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disposition::{decide, DispatchEnd};
    use crate::fakes::{FakeActivator, FakeBehaviour};

    use isoplane_engine::Completion;

    fn ctx_for(id: InstanceId) -> Arc<InstanceCtx> {
        Arc::new(crate::fakes::instance_ctx(
            id,
            isoplane_abi::config::Limits::default(),
        ))
    }

    fn pool() -> InstancePool {
        InstancePool::new(Arc::new(FakeActivator::new(FakeBehaviour::default())), 16)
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
            crate::slot::LifecycleTier::Discarded,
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
            Err(crate::slot::TransitionError {
                instance: slot.id,
                from: crate::slot::LifecycleTier::Discarded,
                to: crate::slot::LifecycleTier::Parked,
            }),
            "a discarded instance cannot return warm"
        );
        assert_eq!(p.idle(), 0, "it is not offered to the next dispatch");
    }

    #[test]
    fn acquisition_prefers_warm_then_activate() {
        let p = pool();
        let (a, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, AcquireSource::Activated, "an empty pool activates");
        let warm_id = a.id;
        let DispatchEnd::Disposed(warm) = decide(Completion::Done, false) else {
            panic!("a completed dispatch stays warm");
        };
        p.release(a, warm).expect("release");

        let (got, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, AcquireSource::WarmParked, "warm first");
        assert_eq!(got.id, warm_id, "and it is the warm instance");

        let (_, src) = p.acquire(ctx_for).expect("acquire");
        assert_eq!(src, AcquireSource::Activated, "then a cold activation");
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
