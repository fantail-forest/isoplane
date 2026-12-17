use super::*;

pub(super) struct ModuleEntry {
    pub(super) registration: isoplane_contracts::identity::RegistrationId,
    pub(super) configuration:
        Arc<parking_lot::RwLock<isoplane_providers::application_secret_source::GuestSettings>>,
    pub(super) instances: Arc<crate::admission::ApplicationInstances>,
    /// Instances that have had dispatches in progress, which a new dispatch
    /// may join; pruned as they are found to have none. Background work takes
    /// an instance from the idle pool and lists it here under this lock,
    /// finished work returns it under it, and a dispatch searches both under
    /// it, so a dispatch arriving meanwhile finds the instance instead of
    /// activating another.
    pub(super) shared: Mutex<Vec<Weak<Slot>>>,
    pub(super) tenant: String,
    pub(super) debug_occupancy_ms: Option<u32>,
    pub(super) manifest: AppManifest,
    pub(super) activator: Arc<dyn Activator>,
    pub(super) pool: InstancePool,
    pub(super) meters: Arc<Meters>,
    pub(super) endpoint_exceptions: Arc<[std::net::SocketAddr]>,
}

/// The cell's bookkeeping for one resident instance.
pub(super) struct Resident {
    pub(super) slot: Arc<Slot>,
    pub(super) module: Revision,
}

pub(super) struct ActiveDispatch {
    pub(super) dispatch_id: u64,
    pub(super) module: Revision,
    pub(super) route: String,
    /// Set when the host first sees the dispatch's cancellation request: the
    /// dispatch is killed if it is still here then.
    pub(super) grace_deadline: Option<tokio::time::Instant>,
    pub(super) responder: Option<super::dispatch_api::Responder>,
    pub(super) completion: Arc<DispatchCompletion>,
}

/// The dispatches in progress on one instance, and the ones that have joined
/// it and wait for their first slice.
#[derive(Default)]
pub(super) struct ActiveDispatches {
    dispatches: Vec<ActiveDispatch>,
    joining: usize,
    /// Whether one of the dispatches is in the grace after its cancellation.
    /// The instance takes no new dispatches meanwhile, since a kill at the
    /// end of the grace would fail them too.
    held: bool,
}

impl ActiveDispatches {
    pub(super) fn get(&self, dispatch: u64) -> Option<&ActiveDispatch> {
        self.dispatches
            .iter()
            .find(|active| active.dispatch_id == dispatch)
    }

    pub(super) fn get_mut(&mut self, dispatch: u64) -> Option<&mut ActiveDispatch> {
        self.dispatches
            .iter_mut()
            .find(|active| active.dispatch_id == dispatch)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &ActiveDispatch> {
        self.dispatches.iter()
    }

    pub(super) fn into_inner(self) -> Vec<ActiveDispatch> {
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
    Joined(Arc<Slot>),
    /// None had room. `held` is whether one would have, but for a dispatch
    /// in its grace.
    Unavailable {
        held: bool,
    },
}

/// Where a Handler dispatch begins.
pub(super) enum Placement {
    Joined(Arc<Slot>),
    /// None had room. `idle` is an instance taken from the pool for
    /// acquisition to try first; `held` is as for [`Join::Unavailable`].
    Acquire {
        idle: Option<Arc<Slot>>,
        held: bool,
    },
}

/// What [`Cell::remove_active`] removed.
pub(super) struct RemovedDispatch {
    /// The dispatch, when it was still active.
    pub(super) dispatch: Option<ActiveDispatch>,
    /// How many dispatches remain on the instance.
    pub(super) remaining: usize,
}

impl Cell {
    /// Starts tracking a dispatch on its instance; `joined` releases the place
    /// [`Cell::join_shared`] reserved for it.
    pub(super) fn insert_active(
        &self,
        instance: InstanceId,
        dispatch: ActiveDispatch,
        joined: bool,
    ) {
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
    pub(super) fn join_shared(&self, entry: &ModuleEntry, allow_queued: bool) -> Join {
        self.join_listed(&mut entry.shared.lock(), allow_queued)
    }

    /// An instance to join, as [`Cell::join_shared`] finds one, or else an
    /// idle instance taken from the pool in the same step.
    pub(super) fn place(&self, entry: &ModuleEntry) -> Placement {
        let mut shared = entry.shared.lock();
        match self.join_listed(&mut shared, false) {
            Join::Joined(slot) => Placement::Joined(slot),
            Join::Unavailable { held } => Placement::Acquire {
                idle: entry.pool.pop_idle(),
                held,
            },
        }
    }

    fn join_listed(&self, shared: &mut Vec<Weak<Slot>>, allow_queued: bool) -> Join {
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
            let behind = self.has_runnable(&slot) || self.starts.contains_key(&slot.id);
            let reserved = self.active.with_mut(&slot.id, |active| {
                let room = active
                    .dispatches
                    .iter()
                    .filter(|dispatch| dispatch.dispatch_id != crate::futures::INSTANCE_WORK)
                    .count()
                    + active.joining
                    < usize::from(self.cfg.requests_per_instance.get());
                held |= room && active.held;
                let join =
                    room && !active.held && (!behind || allow_queued) && slot.has_memory_for_join();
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
    pub(super) fn share(&self, entry: &ModuleEntry, slot: &Arc<Slot>) {
        Self::list_shared(&mut entry.shared.lock(), slot);
    }

    pub(super) fn list_shared(shared: &mut Vec<Weak<Slot>>, slot: &Arc<Slot>) {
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
        f: impl FnOnce(&ActiveDispatch) -> R,
    ) -> Option<R> {
        self.active
            .with(&instance, |active| active.get(dispatch).map(f))
            .flatten()
    }

    pub(super) fn with_active_mut<R>(
        &self,
        instance: InstanceId,
        dispatch: u64,
        f: impl FnOnce(&mut ActiveDispatch) -> R,
    ) -> Option<R> {
        self.active
            .with_mut(&instance, |active| active.get_mut(dispatch).map(f))
            .flatten()
    }

    /// Runs `f` on the earliest of `instance`'s dispatches in progress.
    pub(super) fn first_active<R>(
        &self,
        instance: InstanceId,
        f: impl FnOnce(&ActiveDispatch) -> R,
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
    pub(super) fn remove_active(&self, instance: InstanceId, dispatch: u64) -> RemovedDispatch {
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
                    RemovedDispatch {
                        dispatch: removed,
                        remaining: active.count(),
                    }
                },
                |active| active.count() == 0,
            )
            .unwrap_or(RemovedDispatch {
                dispatch: None,
                remaining: 0,
            })
    }

    /// Sets activation configuration for a registered module owned by `tenant`.
    /// The blob remains host-resident and is unavailable during preparation.
    pub fn set_runtime_configuration(
        &self,
        tenant: &str,
        module: &Revision,
        configuration: isoplane_providers::application_secret_source::GuestSettings,
    ) -> Result<(), SettingsBindingError> {
        let modules = self.modules.read();
        let entry = modules
            .get(module)
            .ok_or(SettingsBindingError::UnknownModule)?;
        if entry.tenant != tenant {
            return Err(SettingsBindingError::WrongTenant);
        }
        *entry.configuration.write() = configuration;
        Ok(())
    }

    /// Draining versions discard idle and returning guests while admitted work finishes.
    /// Rollback enables ordinary warm reuse for subsequent dispatches.
    pub fn set_draining(&self, module: &Revision, draining: bool) {
        if let Some(entry) = self.modules.read().get(module) {
            if draining {
                entry.pool.retire();
                let discarded: Vec<_> = self
                    .residents
                    .lock()
                    .values()
                    .filter(|r| r.module == *module)
                    .filter_map(|r| {
                        r.slot.retire();
                        (r.slot.state() == LifecycleTier::Discarded).then(|| r.slot.clone())
                    })
                    .collect();
                for slot in discarded {
                    self.forget(&slot);
                }
            } else {
                entry.pool.resume();
            }
        }
    }

    /// Removes a deployment from admission and discards its idle instances.
    /// Work already accepted by the cell owns its module entry until completion.
    pub fn retire_module(&self, module: &Revision) {
        let entry = self.modules.write().remove(module);
        if let Some(entry) = entry {
            entry.pool.retire();
            let residents: Vec<_> = self
                .residents
                .lock()
                .values()
                .filter(|resident| resident.module == *module)
                .map(|resident| resident.slot.clone())
                .collect();
            for slot in residents {
                // Reclamation may have claimed an idle slot when retirement drained its pool.
                let _execution = slot.lock_execution();
                if slot.state() == LifecycleTier::Discarded {
                    self.forget(&slot);
                }
            }
        }
    }

    pub fn register_module(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn Activator>,
        manifest: AppManifest,
    ) -> crate::Result<()> {
        self.register_execution(tenant, activator, manifest, None, Arc::new([]))
    }

    /// Registers a module whose instances may also reach `exceptions`, exact
    /// peers the node's destination policy refuses.
    pub fn register_module_with_exceptions(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn Activator>,
        manifest: AppManifest,
        exceptions: Arc<[std::net::SocketAddr]>,
    ) -> crate::Result<()> {
        self.register_execution(tenant, activator, manifest, None, exceptions)
    }

    /// Registers a local debug guest with no idle pooling, so each
    /// dispatch activates a new guest. The caller must use the local debug wall
    /// backstop for its cell.
    #[cfg(feature = "local-debug")]
    pub fn register_debug_module(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<crate::debug::DebugActivator>,
        manifest: AppManifest,
    ) -> crate::Result<()> {
        anyhow::ensure!(
            self.cfg.slice_wall_ms_cap == crate::debug::DEBUG_BUDGET_MS,
            "local debugging requires its explicit cell wall backstop"
        );
        self.register_execution(
            tenant,
            activator,
            manifest,
            Some(crate::debug::DEBUG_BUDGET_MS),
            Arc::new([]),
        )
    }

    fn register_execution(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn Activator>,
        manifest: AppManifest,
        debug_occupancy_ms: Option<u32>,
        endpoint_exceptions: Arc<[std::net::SocketAddr]>,
    ) -> crate::Result<()> {
        anyhow::ensure!(
            !tenant.trim().is_empty(),
            "module registration requires tenant identity"
        );
        let module = activator.module().clone();
        let instances = {
            let mut applications = self.applications.lock();
            if applications.len() == applications.capacity() {
                applications.retain(|_, instances| instances.strong_count() > 0);
            }
            let key = module.app.clone();
            if let Some(instances) = applications.get(&key).and_then(Weak::upgrade) {
                instances
            } else {
                let instances = Arc::new(crate::admission::ApplicationInstances::new());
                applications.insert(key, Arc::downgrade(&instances));
                instances
            }
        };
        let entry = ModuleEntry {
            registration: isoplane_contracts::identity::RegistrationId::issue()
                .ok_or_else(|| anyhow::anyhow!("registration identifiers exhausted"))?,
            configuration: Default::default(),
            instances,
            shared: Mutex::new(Vec::new()),
            tenant: tenant.to_string(),
            debug_occupancy_ms,
            manifest,
            pool: InstancePool::with_cache(
                activator.clone(),
                if debug_occupancy_ms.is_some() {
                    0
                } else {
                    self.cfg.max_idle_per_module
                },
                self.activation_cache.clone(),
            ),
            activator,
            meters: Arc::new(Meters::for_tenant(self.metrics.tenant_accounting(tenant))),
            endpoint_exceptions,
        };
        if !self.activation_paused() {
            entry.pool.map_activation(entry.manifest.memory_limit())?;
        }
        let replaced = self.modules.write().insert(module, Arc::new(entry));
        if let Some(replaced) = replaced {
            replaced.pool.retire();
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn meters(&self, module: &Revision) -> Option<Arc<Meters>> {
        self.modules.read().get(module).map(|m| m.meters.clone())
    }

    pub(super) fn forget(&self, slot: &Arc<Slot>) {
        self.index.lock().remove(&slot.id);
        self.residents.lock().remove(&slot.id);
    }

    pub(super) fn make_ctx(&self, entry: &Arc<ModuleEntry>, id: InstanceId) -> Arc<InstanceCtx> {
        let mut context = InstanceCtx::new(
            id,
            ApplicationPolicy {
                module: entry.activator.module().clone(),
                tenant: entry.tenant.clone(),
                limits: entry.manifest.effective_limits(),
                allowlist: entry.manifest.bindings.fetch_allowlist.clone(),
            },
            entry.meters.clone(),
            Some(self.rt.clone()),
        );
        context.platform.configuration = entry.configuration.read().clone();
        context.platform.endpoint_exceptions = entry.endpoint_exceptions.clone();
        context.requests_per_instance = self.cfg.requests_per_instance;
        context.configure_resources(self.cfg.guest_resources);
        Arc::new(context)
    }

    /// Reuses an idle instance, trying `idle` first, or activates one.
    pub(super) fn acquire_handler(
        self: &Arc<Self>,
        entry: &Arc<ModuleEntry>,
        idle: Option<Arc<Slot>>,
    ) -> crate::Result<(Arc<Slot>, AcquireSource)> {
        let (slot, src) = entry.pool.acquire_reserved(
            idle,
            |id| {
                self.admit_residency()?;
                let limit = crate::admission::InstanceLimit(self.cfg.instances_per_application);
                let admission = entry.instances.reserve(limit).or_else(|error| {
                    if limit.0 > 0 && self.discard_idle_sibling(entry) {
                        entry.instances.reserve(limit)
                    } else {
                        Err(error)
                    }
                })?;
                let ctx = self.make_ctx(entry, id);
                *ctx.admission.lock() = Some(admission);
                Ok(ctx)
            },
            |slot| self.forget(slot),
            || self.reclaim_idle_engine_slot(),
        )?;
        self.index.lock().insert(slot.id, Arc::downgrade(&slot));
        let mut residents = self.residents.lock();
        residents.entry(slot.id).or_insert_with(|| Resident {
            slot: slot.clone(),
            module: entry.activator.module().clone(),
        });
        drop(residents);
        Ok((slot, src))
    }

    fn discard_idle_sibling(&self, entry: &Arc<ModuleEntry>) -> bool {
        let siblings: Vec<_> = self
            .modules
            .read()
            .values()
            .filter(|other| {
                !Arc::ptr_eq(other, entry) && Arc::ptr_eq(&other.instances, &entry.instances)
            })
            .cloned()
            .collect();
        for sibling in siblings {
            let mut slots: Vec<_> = self
                .residents
                .lock()
                .values()
                .filter(|resident| &resident.module == sibling.activator.module())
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
                    self.rt.futures.release_instance(slot.id);
                    self.forget(&slot);
                    idle.discard();
                    return true;
                }
            }
        }
        false
    }

    pub fn slot(&self, id: InstanceId) -> Option<Arc<Slot>> {
        self.residents.lock().get(&id).map(|r| r.slot.clone())
    }

    pub fn module_tenant(&self, module: &Revision) -> Option<String> {
        self.modules.read().get(module).map(|m| m.tenant.clone())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn instance_state(&self, id: InstanceId) -> Option<LifecycleTier> {
        self.residents.lock().get(&id).map(|r| r.slot.state())
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn resident_ids(&self) -> Vec<InstanceId> {
        self.residents.lock().keys().copied().collect()
    }
}

impl Cell {
    /// Pin the generation observed when the host publishes this revision.
    pub fn local_target(
        &self,
        revision: &Revision,
        tier: isoplane_contracts::identity::CodeTier,
    ) -> Result<isoplane_contracts::identity::LocalTarget, isoplane_contracts::dispatch::Refusal>
    {
        let modules = self.modules.read();
        let entry = modules
            .get(revision)
            .ok_or(isoplane_contracts::dispatch::Refusal::StaleTarget)?;
        Ok(isoplane_contracts::identity::LocalTarget {
            app: revision.app.clone(),
            version: revision.version.clone(),
            tenant: entry.tenant.clone(),
            tier,
            registration: entry.registration,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cell::pool::cell_tests::{cell, http, manifest};
    use crate::fakes::{FakeActivator, FakeBehaviour};

    #[test]
    fn an_instance_keeps_its_versions_settings_after_retirement() {
        use isoplane_providers::application_secret_source::GuestSettings;
        use isoplane_sandbox::wasm_sandbox::{GuestImport, PlatformServices};
        let cell = cell(crate::fakes::cell_config("settings"));
        let activate = |version: &str, settings: &[u8]| {
            let module = Revision::new("app", version);
            cell.register_module(
                "owner",
                Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                manifest("app"),
            )
            .unwrap();
            cell.set_runtime_configuration(
                "owner",
                &module,
                GuestSettings::from_json(settings).unwrap(),
            )
            .unwrap();
            let entry = cell.modules.read()[&module].clone();
            cell.acquire_handler(&entry, None).unwrap().0
        };
        let first = br#"{"key":"first"}"#;
        let second = br#"{"key":"second"}"#;
        let old = activate("v1", first);
        let new = activate("v2", second);
        cell.retire_module(&Revision::new("app", "v1"));
        for (slot, expected) in [(old, first.as_slice()), (new, second.as_slice())] {
            let mut actual = [0; 64];
            let size = crate::bindings::ServingPlatform::new(slot.ctx.clone())
                .call_fill(
                    GuestImport {
                        import: "runtime_config_get",
                        payload: &[],
                        scalars: [0; 3],
                    },
                    &mut actual,
                )
                .unwrap();
            assert_eq!(size, expected.len() as i64);
            assert_eq!(&actual[..expected.len()], expected);
        }
        cell.shutdown();
    }

    #[test]
    fn replacing_a_registered_module_discards_its_previous_idle_guests() {
        let cell = Cell::build(
            CellConfig {
                exec_threads: 1,
                ..crate::fakes::cell_config("replacement")
            },
            crate::cell::pool::cell_tests::services(),
        )
        .expect("cell without workers");
        let register = |tenant: &str, app: &str| {
            cell.register_module(
                tenant,
                Arc::new(FakeActivator::named(
                    Revision::new(app, "v1"),
                    FakeBehaviour::done(),
                )),
                manifest(app),
            )
        };
        let module = Revision::new("replaced", "v1");
        register("first", "replaced").expect("first registration");
        let response = cell
            .submit(&module, Target::Handler { route: "/".into() }, http(1))
            .expect("request");
        assert_eq!(cell.queue.depth(), 1, "one request is queued");
        let Job::Dispatch(job) = cell.queue.pop(0).expect("request job") else {
            panic!("expected request");
        };
        cell.run_dispatch(*job);
        cell.queue.job_done(0);
        let slot = cell
            .slot(response.try_recv().expect("response").instance)
            .expect("idle guest");
        assert_eq!(slot.state(), LifecycleTier::Parked);
        register("first", "replaced").expect("replacement registration");
        assert_eq!(
            slot.state(),
            LifecycleTier::Discarded,
            "replacement retires the old pool"
        );
        register("second", "second").expect("discarded guests release capacity");
        cell.shutdown();
    }

    #[test]
    fn application_admission_counts_versions_and_releases_discarded_instances() {
        let cell = cell(CellConfig {
            instances_per_application: 2,
            ..crate::fakes::cell_config("app-cap")
        });
        let register = |tenant: &str, app: &str, version: &str| {
            let module = Revision::new(app, version);
            let manifest = manifest(app);
            cell.register_module(
                tenant,
                Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                manifest,
            )
            .expect("register application");
            let entry = cell.modules.read()[&module].clone();
            entry
        };
        let old = register("tenant", "app", "v1");
        let (first, _) = cell.acquire_handler(&old, None).expect("first activation");
        let (second, _) = cell.acquire_handler(&old, None).expect("second activation");
        let new = register("second-deployer", "app", "v2");
        let failure = cell
            .acquire_handler(&new, None)
            .err()
            .expect("another version's instances count");
        assert!(failure.is::<crate::admission::InstanceLimitReached>());
        let independent = register("other-tenant", "other-app", "v1");
        assert!(cell.acquire_handler(&independent, None).is_ok());
        let retained_context = first.ctx.clone();
        cell.forget(&first);
        old.pool.release(first, evict()).expect("evict");
        let (replacement, _) = cell
            .acquire_handler(&new, None)
            .expect("discard frees capacity");
        assert_ne!(replacement.id, retained_context.platform.instance);
        new.pool
            .release(replacement.clone(), warm())
            .expect("release warm");
        let (reused, source) = cell
            .acquire_handler(&new, None)
            .expect("warm reuse needs no reservation");
        assert_eq!(source, AcquireSource::WarmParked);
        assert_eq!(reused.id, replacement.id);
        assert!(cell.acquire_handler(&new, None).is_err());
        cell.forget(&second);
        old.pool.release(second, evict()).expect("evict");
        assert!(cell.acquire_handler(&new, None).is_ok());
        cell.shutdown();
    }

    #[test]
    fn a_live_version_can_replace_an_idle_sibling_at_the_application_cap() {
        let cell = cell(CellConfig {
            instances_per_application: 1,
            ..crate::fakes::cell_config("split-cap")
        });
        let register = |version| {
            let module = Revision::new("app", version);
            let limits = manifest("app");
            cell.register_module(
                "tenant",
                Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                limits,
            )
            .expect("register live version");
            cell.modules.read()[&module].clone()
        };
        let old = register("v1");
        let new = register("v2");
        let (first, _) = cell.acquire_handler(&old, None).expect("first activation");
        assert!(
            cell.acquire_handler(&new, None).is_err(),
            "an acquired slot is not idle"
        );
        old.pool
            .release(first.clone(), warm())
            .expect("release warm");
        let (second, _) = cell
            .acquire_handler(&new, None)
            .expect("replace idle sibling");
        assert_ne!(first.id, second.id);
        assert_eq!(first.state(), LifecycleTier::Discarded);
        assert!(
            cell.acquire_handler(&old, None).is_err(),
            "the cap still applies"
        );
        cell.shutdown();
    }

    #[test]
    fn a_request_at_the_application_instance_cap_receives_service_unavailable() {
        let cell = cell(CellConfig {
            instances_per_application: 0,
            ..crate::fakes::cell_config("app-refusal")
        });
        let module = Revision::new("app", "v1");
        let manifest = manifest("app");
        cell.register_module(
            "tenant",
            Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
            manifest,
        )
        .expect("register denied application");
        let response = cell
            .dispatch_blocking(
                &module,
                Target::Handler { route: "/".into() },
                http(1),
                Duration::from_secs(10),
            )
            .expect("bounded admission response");
        assert_eq!(response.status, 503);
        assert_eq!(response.body.as_ref(), b"instance_capacity_unavailable");
        assert!(cell.resident_ids().is_empty());
        cell.shutdown();
    }
}

/// The requested registration cannot accept settings from this caller.
#[derive(Debug, thiserror::Error)]
pub enum SettingsBindingError {
    /// Configuration can only be attached to a registered module.
    #[error("runtime configuration module is not registered")]
    UnknownModule,
    /// The caller's tenant does not own the registered module.
    #[error("runtime configuration tenant does not own the registered module")]
    WrongTenant,
}
