//! Placement, grace holds and exclusive reservations on live instances.
pub(super) mod idle;
pub(super) mod idle_deadline;
mod placement;
pub(super) mod reservations;
pub(super) mod resident;
#[cfg(any(test, feature = "test-util"))]
pub(super) mod test_capacity;

use super::*;

pub(super) struct InstanceManager {
    pub(super) index: Arc<Mutex<HashMap<InstanceId, Weak<ResidentInstance>>>>,
    pub(super) residents: Mutex<HashMap<InstanceId, Resident>>,
    pub(super) active: ShardedMap<InstanceId, Occupants>,
    pub(super) starts: ShardedMap<InstanceId, VecDeque<(Instant, UnstartedInvocation)>>,
    pub(super) activation_cache: Arc<crate::execution_engine::instances::idle::ReservedMappings>,
    requests_per_instance: std::num::NonZeroU16,
    operations: Arc<PendingOperations>,
    metrics: Arc<ExecutionMetrics>,
}
impl InstanceManager {
    pub(super) fn new(
        cfg: &ExecutionConfig,
        rt: &Arc<OperationRuntime>,
        index: Arc<Mutex<HashMap<InstanceId, Weak<ResidentInstance>>>>,
        metrics: Arc<ExecutionMetrics>,
    ) -> Self {
        Self {
            index,
            residents: Mutex::new(HashMap::new()),
            active: ShardedMap::new(ACTIVE_SHARDS),
            starts: ShardedMap::new(ACTIVE_SHARDS),
            activation_cache: Arc::default(),
            requests_per_instance: cfg.requests_per_instance,
            operations: rt.futures.clone(),
            metrics,
        }
    }
}
/// The dispatches in progress on one instance, and the ones that have joined
/// it and wait for their first slice.
#[derive(Default)]
pub(super) struct Occupants {
    dispatches: Vec<InFlight>,
    joining: usize,
    /// Whether one of the dispatches is in the grace after its cancellation.
    /// The instance takes no new dispatches meanwhile, since a kill at the
    /// end of the grace would fail them too.
    held: bool,
}

impl Occupants {
    pub(super) fn get(&self, dispatch: u64) -> Option<&InFlight> {
        self.dispatches
            .iter()
            .find(|active| active.dispatch_id == dispatch)
    }

    pub(super) fn get_mut(&mut self, dispatch: u64) -> Option<&mut InFlight> {
        self.dispatches
            .iter_mut()
            .find(|active| active.dispatch_id == dispatch)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &InFlight> {
        self.dispatches.iter()
    }

    pub(super) fn into_inner(self) -> Vec<InFlight> {
        self.dispatches
    }

    pub(super) fn only_waiting(&self, count: usize) -> bool {
        self.dispatches.is_empty() && self.joining == count
    }

    fn count(&self) -> usize {
        self.dispatches.len() + self.joining
    }
}

/// Whether a dispatch found an instance already running others to join.
pub(super) enum Join {
    Joined(Arc<ResidentInstance>),
    /// None had room. `held` is whether one would have, but for a dispatch
    /// in its grace.
    Unavailable {
        held: bool,
    },
}

/// Where a Handler dispatch begins.
enum Placement {
    Joined(Arc<ResidentInstance>),
    /// None had room. `idle` is an instance taken from the pool for
    /// acquisition to try first; `held` is as for [`Join::Unavailable`].
    Acquire {
        idle: Option<Arc<ResidentInstance>>,
        held: bool,
    },
}

/// What [`InstanceManager::remove_active`] removed.
pub(super) struct Removal {
    /// Pending joins do not count as started requests.
    pub(super) last_request: bool,
    /// The dispatch, when it was still active.
    pub(super) dispatch: Option<InFlight>,
    /// How many dispatches remain on the instance.
    pub(super) remaining: usize,
}

impl InstanceManager {
    /// Starts tracking a dispatch on its instance; `joined` releases the place
    /// [`InstanceManager::join_shared`] reserved for it.
    pub(super) fn insert_active(&self, instance: InstanceId, dispatch: InFlight, joined: bool) {
        self.active.upsert(instance, |active| {
            active.dispatches.push(dispatch);
            if joined {
                active.joining -= 1;
            }
        });
    }

    /// Releases a joined dispatch's reserved place without it having begun.
    pub(super) fn release_reservation(&self, instance: InstanceId) -> usize {
        self.active
            .with_mut_or_remove(
                &instance,
                |active| {
                    active.joining -= 1;
                    active.count()
                },
                |active| active.count() == 0,
            )
            .unwrap_or(0)
    }

    /// An instance of `entry` that already has dispatches in progress and room
    /// for another, with a place reserved for it, so the instance is not
    /// released before the dispatch begins. Instances are tried oldest first.
    pub(super) fn join_shared(&self, entry: &Registration, allow_queued: bool) -> Join {
        self.join_listed(&mut entry.shared.lock(), allow_queued)
    }

    /// An instance to join, as [`InstanceManager::join_shared`] finds one, or else an
    /// idle instance taken from the pool in the same step.
    fn place(&self, entry: &Registration) -> Placement {
        let mut shared = entry.shared.lock();
        match self.join_listed(&mut shared, false) {
            Join::Joined(slot) => Placement::Joined(slot),
            Join::Unavailable { held } => Placement::Acquire {
                idle: entry.pool.pop_idle(),
                held,
            },
        }
    }

    fn join_listed(&self, shared: &mut Vec<Weak<ResidentInstance>>, allow_queued: bool) -> Join {
        let mut joined = None;
        let mut held = false;
        shared.retain(|candidate| {
            let Some(slot) = candidate.upgrade() else {
                return false;
            };
            if joined.is_some() {
                return true;
            }
            if slot.state() == LifecycleTier::Discarded || slot.is_retiring() {
                return false;
            }
            // A slice may be running; one already waiting for the thread means
            // the instance is behind, and a new dispatch would wait too.
            let behind =
                self.operations.has_runnable(slot.id) || self.starts.contains_key(&slot.id);
            let reserved = self.active.with_mut(&slot.id, |active| {
                let room = active
                    .dispatches
                    .iter()
                    .filter(|dispatch| {
                        dispatch.dispatch_id != crate::execution_engine::operations::INSTANCE_WORK
                    })
                    .count()
                    + active.joining
                    < usize::from(self.requests_per_instance.get());
                held |= room && active.held;
                let join =
                    room && !active.held && (!behind || allow_queued) && slot.below_memory_limit();
                if join {
                    active.joining += 1;
                }
                join
            });
            match reserved {
                None => false,
                Some(true) => {
                    joined = Some(slot);
                    true
                }
                Some(false) => true,
            }
        });
        match joined {
            Some(slot) => Join::Joined(slot),
            None => Join::Unavailable { held },
        }
    }

    /// Starts a dispatch's grace, once, holding its instance from new
    /// dispatches. Returns whether this call started it.
    pub(super) fn start_grace(
        &self,
        instance: InstanceId,
        dispatch: u64,
        deadline: tokio::time::Instant,
    ) -> bool {
        self.active
            .with_mut(&instance, |active| {
                let started = active.get_mut(dispatch).is_some_and(|dispatch| {
                    match dispatch.grace_deadline {
                        Some(_) => false,
                        None => {
                            dispatch.grace_deadline = Some(deadline);
                            true
                        }
                    }
                });
                if !started {
                    return false;
                }
                #[cfg(any(test, feature = "test-util"))]
                if !active.held {
                    self.metrics.instance_holds.fetch_add(1, Ordering::Relaxed);
                    if let Some(started) = active.get_mut(dispatch) {
                        started.completion.entry.meters.record_instance_hold();
                    }
                }
                active.held = true;
                true
            })
            .unwrap_or(false)
    }

    /// Offers an instance that has begun a dispatch to later dispatches.
    pub(super) fn share(&self, entry: &Registration, slot: &Arc<ResidentInstance>) {
        Self::list_shared(&mut entry.shared.lock(), slot);
    }

    pub(super) fn list_shared(
        shared: &mut Vec<Weak<ResidentInstance>>,
        slot: &Arc<ResidentInstance>,
    ) {
        if !shared
            .iter()
            .any(|candidate| std::ptr::eq(candidate.as_ptr(), Arc::as_ptr(slot)))
        {
            shared.push(Arc::downgrade(slot));
        }
    }

    /// Runs `f` on one of `instance`'s dispatches in progress.
    pub(super) fn with_active<R>(
        &self,
        instance: InstanceId,
        dispatch: u64,
        f: impl FnOnce(&InFlight) -> R,
    ) -> Option<R> {
        self.active
            .with(&instance, |active| active.get(dispatch).map(f))
            .flatten()
    }

    pub(super) fn with_active_mut<R>(
        &self,
        instance: InstanceId,
        dispatch: u64,
        f: impl FnOnce(&mut InFlight) -> R,
    ) -> Option<R> {
        self.active
            .with_mut(&instance, |active| active.get_mut(dispatch).map(f))
            .flatten()
    }

    /// Runs `f` on the earliest of `instance`'s dispatches in progress.
    pub(super) fn first_active<R>(
        &self,
        instance: InstanceId,
        f: impl FnOnce(&InFlight) -> R,
    ) -> Option<R> {
        self.active
            .with(&instance, |active| active.iter().next().map(f))
            .flatten()
    }

    pub(super) fn active_dispatch_ids(&self, instance: InstanceId) -> Vec<u64> {
        self.active
            .with(&instance, |active| {
                active.iter().map(|dispatch| dispatch.dispatch_id).collect()
            })
            .unwrap_or_default()
    }

    /// Removes a dispatch from its instance.
    pub(super) fn remove_active(&self, instance: InstanceId, dispatch: u64) -> Removal {
        self.active
            .with_mut_or_remove(
                &instance,
                |active| {
                    let removed = active
                        .dispatches
                        .iter()
                        .position(|candidate| candidate.dispatch_id == dispatch)
                        .map(|index| active.dispatches.remove(index));
                    if removed.is_some()
                        && active.iter().all(|other| other.grace_deadline.is_none())
                    {
                        active.held = false;
                    }
                    Removal {
                        last_request: removed.as_ref().is_some_and(|r| r.completion.is_http)
                            && !active.iter().any(|r| r.completion.is_http),
                        dispatch: removed,
                        remaining: active.count(),
                    }
                },
                |active| active.count() == 0,
            )
            .unwrap_or(Removal {
                last_request: false,
                dispatch: None,
                remaining: 0,
            })
    }

    pub(super) fn forget(&self, slot: &Arc<ResidentInstance>) {
        self.index.lock().remove(&slot.id);
        self.residents.lock().remove(&slot.id);
    }

    pub(super) fn make_ctx(
        &self,
        engine: &ExecutionEngine,
        entry: &Arc<Registration>,
        id: InstanceId,
    ) -> Arc<InstanceExecution> {
        let mut context = InstanceExecution::new(
            id,
            ApplicationPolicy {
                module: entry.lease.image.module().clone(),
                tenant: entry.lease.owner.clone(),
                limits: entry.lease.policy.effective_limits(),
                allowlist: entry.lease.policy.bindings.fetch_allowlist.clone(),
            },
            entry.meters.clone(),
            Some(engine.rt.clone()),
        );
        context.platform.configuration = entry.lease.grant.configuration();
        context.platform.endpoint_exceptions = entry.lease.grant.destinations();
        context.requests_per_instance = engine.cfg.requests_per_instance;
        context.configure_resources(engine.cfg.guest_resources);
        Arc::new(context)
    }

    #[cfg(test)]
    pub(super) fn reuse_or_restore(
        &self,
        engine: &ExecutionEngine,
        entry: &Arc<Registration>,
        idle: Option<Arc<ResidentInstance>>,
    ) -> anyhow::Result<(Arc<ResidentInstance>, Allocation)> {
        self.acquire_resident(engine, entry, idle, None)
    }

    /// A provisional grant is private until restore succeeds. A host fault
    /// or retained context cannot strand the charge after failed activation.
    fn acquire_resident(
        &self,
        engine: &ExecutionEngine,
        entry: &Arc<Registration>,
        idle: Option<Arc<ResidentInstance>>,
        expires: Option<tokio::time::Instant>,
    ) -> anyhow::Result<(Arc<ResidentInstance>, Allocation)> {
        let mut grants = None;
        let (slot, src) = entry.pool.acquire_reserved(
            idle,
            |id| {
                grants = Some(self.reserve_residency(engine, entry, id, expires)?);
                Ok(self.make_ctx(engine, entry, id))
            },
            |slot| self.forget(slot),
            || engine.reclaim_idle_engine_slot(),
        )?;
        if let Some(grants) = grants {
            *slot.ctx.admission.lock() = Some(grants);
        }
        self.track(entry, &slot);
        Ok((slot, src))
    }

    fn track(&self, entry: &Arc<Registration>, slot: &Arc<ResidentInstance>) {
        self.index.lock().insert(slot.id, Arc::downgrade(slot));
        let mut residents = self.residents.lock();
        residents.entry(slot.id).or_insert_with(|| Resident {
            slot: slot.clone(),
            module: entry.lease.image.module().clone(),
            registration: entry.clone(),
        });
    }

    fn discard_idle_sibling(&self, engine: &ExecutionEngine, entry: &Arc<Registration>) -> bool {
        let siblings: Vec<_> = engine
            .lifecycle
            .modules
            .read()
            .values()
            .filter(|other| {
                !Arc::ptr_eq(other, entry)
                    && other.lease.image.module().app == entry.lease.image.module().app
            })
            .cloned()
            .collect();
        for sibling in siblings {
            let mut slots: Vec<_> = self
                .residents
                .lock()
                .values()
                .filter(|resident| Arc::ptr_eq(&resident.registration, &sibling))
                .map(|resident| resident.slot.clone())
                .collect();
            slots.sort_by_key(|slot| slot.last_used_ms());
            for slot in slots {
                let Some(_execution) = slot.try_lock_execution() else {
                    continue;
                };
                if self.active.contains_key(&slot.id) {
                    continue;
                }
                if let Some(idle) = sibling.pool.take_idle(slot.id, |slot| {
                    matches!(slot.state(), LifecycleTier::Parked)
                }) {
                    self.operations.release_instance(slot.id);
                    self.forget(&slot);
                    idle.discard();
                    return true;
                }
            }
        }
        false
    }
}

impl InstanceManager {
    pub(super) fn resident(&self, id: InstanceId) -> Option<Arc<ResidentInstance>> {
        self.residents.lock().get(&id).map(|r| r.slot.clone())
    }

    pub(super) fn registration(&self, id: InstanceId) -> Option<Arc<Registration>> {
        self.residents
            .lock()
            .get(&id)
            .map(|r| r.registration.clone())
    }
    /// Withdraw this generation from placement. Active work keeps its
    /// reservations and drains. A subsequent registration of the same
    /// revision has a different idle set and cannot inherit its work.
    pub(super) fn retire(&self, entry: &Arc<Registration>) {
        entry.pool.retire();
        let residents: Vec<_> = self
            .residents
            .lock()
            .values()
            .filter(|r| Arc::ptr_eq(&r.registration, entry))
            .map(|r| r.slot.clone())
            .collect();
        for slot in residents {
            slot.retire();
            if slot.state() == LifecycleTier::Discarded {
                self.forget(&slot);
            }
        }
    }
}

impl InstanceManager {
    /// Recheck the sandbox's last empty-stack measurement on every return.
    /// Memory cannot shrink. An instance at its ceiling may finish admitted
    /// requests but cannot be reused or take any pending joins.
    pub(super) fn observe_memory(&self, slot: &ResidentInstance, entry: &Registration) {
        if slot.below_memory_limit() || !slot.retire() {
            return;
        }
        #[cfg(any(test, feature = "test-util"))]
        self.metrics
            .memory_limit_retirements
            .fetch_add(1, Ordering::Relaxed);
        tracing::info!(tenant=%entry.lease.owner,instance=%slot.id,
            memory_mib=slot.store.memory_len()>>20,limit_mib=slot.ctx.platform.limits.instance_memory_max>>20,
            "instance reached its memory limit and will retire after active requests");
    }

    /// Reservations can outlive the turn that made them eligible. A new
    /// template at its memory limit is permitted exactly one initial start.
    pub(super) fn admit_start(&self, slot: &ResidentInstance, source: Allocation) -> bool {
        if source != Allocation::Restored && (!slot.below_memory_limit() || slot.is_retiring()) {
            slot.retire();
            return false;
        }
        if source == Allocation::Joined
            && self
                .active
                .with(&slot.id, |active| active.held)
                .unwrap_or(true)
        {
            return false;
        }
        if !slot.idle.admit(slot.ctx.background.now()) {
            slot.retire();
            return false;
        }
        true
    }
}

impl InstanceManager {
    /// Workers have joined. Discard idle, claimed and privately restored
    /// stores too, even if diagnostics or an operation retains a reference.
    pub(super) fn stop(&self) {
        self.index.lock().clear();
        let residents = std::mem::take(&mut *self.residents.lock());
        for resident in residents.into_values() {
            resident.slot.discard();
        }
    }
}

#[cfg(feature = "local-debug")]
pub(super) mod debug;

/// A functioning store, still private until selection. Dropping a probe,
/// cancelled start, or superseded generation releases all residency leases.
pub(super) struct ProvisionalStore(Option<Arc<ResidentInstance>>);

impl Drop for ProvisionalStore {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            slot.discard();
        }
    }
}

impl InstanceManager {
    pub(super) fn restore_private(
        &self,
        engine: &ExecutionEngine,
        entry: &Arc<Registration>,
        expires: Option<tokio::time::Instant>,
    ) -> Result<ProvisionalStore, PlacementError> {
        let slot = entry
            .pool
            .restore(
                |id| {
                    let grants = self.reserve_residency(engine, entry, id, expires)?;
                    let ctx = self.make_ctx(engine, entry, id);
                    *ctx.admission.lock() = Some(grants);
                    Ok(ctx)
                },
                || engine.reclaim_idle_engine_slot(),
                false,
            )
            .map_err(PlacementError::from_acquisition)?;
        Ok(ProvisionalStore(Some(slot)))
    }

    pub(super) fn publish(
        &self,
        entry: &Arc<Registration>,
        mut restored: ProvisionalStore,
    ) -> InstanceLease {
        let slot = restored.0.take().expect("one private activation");
        self.track(entry, &slot);
        InstanceLease {
            slot,
            allocation: Allocation::Restored,
        }
    }
}
