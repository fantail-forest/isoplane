use super::*;

impl ExecutionEngine {
    /// Sets activation configuration for a registered module owned by `tenant`.
    /// The blob remains host-resident and is unavailable during preparation.
    pub fn set_runtime_configuration(
        &self,
        tenant: &str,
        module: &Revision,
        configuration: isoplane_providers::application_secret_source::GuestSettings,
    ) -> Result<(), SettingsBindingError> {
        let modules = self.lifecycle.modules.read();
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
        if let Some(entry) = self.lifecycle.modules.read().get(module) {
            if draining {
                self.instances.retire(entry);
            } else {
                entry.pool.resume();
            }
        }
    }

    /// Removes a deployment from admission and discards its idle instances.
    /// Work already accepted by the executor owns its module entry until completion.
    pub fn retire_module(&self, module: &Revision) {
        let entry = self.lifecycle.withdraw(module);
        if let Some(entry) = entry {
            self.instances.retire(&entry);
        }
    }

    pub fn register_module(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn InstanceFactory>,
        manifest: AppManifest,
    ) -> anyhow::Result<()> {
        self.register_execution(tenant, activator, manifest, None, Arc::new([]))
    }

    /// Registers a module whose instances may also reach `exceptions`, exact
    /// peers the node's destination policy refuses.
    pub fn register_module_with_exceptions(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn InstanceFactory>,
        manifest: AppManifest,
        exceptions: Arc<[std::net::SocketAddr]>,
    ) -> anyhow::Result<()> {
        self.register_execution(tenant, activator, manifest, None, exceptions)
    }

    /// Registers a local debug guest with no idle pooling, so each
    /// dispatch activates a new guest. The caller must use the local debug wall
    /// backstop for its executor.
    #[cfg(feature = "local-debug")]
    pub fn register_debug_module(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<crate::execution_engine::first_activation::debug::DebugTemplate>,
        manifest: AppManifest,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.cfg.slice_wall_ms_cap
                == crate::execution_engine::first_activation::debug::DEBUG_BUDGET_MS,
            "local debugging requires its explicit executor wall backstop"
        );
        self.register_execution(
            tenant,
            activator,
            manifest,
            Some(crate::execution_engine::first_activation::debug::DEBUG_BUDGET_MS),
            Arc::new([]),
        )
    }

    fn register_execution(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn InstanceFactory>,
        manifest: AppManifest,
        debug_occupancy_ms: Option<u32>,
        endpoint_exceptions: Arc<[std::net::SocketAddr]>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !tenant.trim().is_empty(),
            "module registration requires tenant identity"
        );
        let module = activator.module().clone();
        let instances = self.lifecycle.application(&module.app);
        let entry = Registration {
            closed: std::sync::atomic::AtomicBool::new(false),
            pins: tokio::sync::watch::Sender::new(()),
            authority: isoplane_contracts::identity::RegistrationAuthority::issue()
                .ok_or_else(|| anyhow::anyhow!("registration identifiers exhausted"))?,
            configuration: Default::default(),
            instances,
            shared: Mutex::new(Vec::new()),
            tenant: tenant.to_string(),
            debug_occupancy_ms,
            manifest,
            pool: IdleInstances::with_cache(
                activator.clone(),
                if debug_occupancy_ms.is_some() {
                    0
                } else {
                    self.cfg.max_idle_per_module
                },
                self.instances.activation_cache.clone(),
            ),
            activator,
            meters: Arc::new(ApplicationUsage::for_tenant(
                self.metrics.tenant_accounting(tenant),
            )),
            endpoint_exceptions,
        };
        if !self.activation_paused() {
            entry.pool.map_activation(entry.manifest.memory_limit())?;
        }
        if let Some(previous) = self.lifecycle.install(module, Arc::new(entry)) {
            self.instances.retire(&previous);
        }
        Ok(())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn meters(&self, module: &Revision) -> Option<Arc<ApplicationUsage>> {
        self.lifecycle
            .modules
            .read()
            .get(module)
            .map(|m| m.meters.clone())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn slot(&self, id: InstanceId) -> Option<Arc<ResidentInstance>> {
        self.instances.resident(id)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn instance_state(&self, id: InstanceId) -> Option<LifecycleTier> {
        self.instances
            .residents
            .lock()
            .get(&id)
            .map(|r| r.slot.state())
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn resident_ids(&self) -> Vec<InstanceId> {
        self.instances.residents.lock().keys().copied().collect()
    }
}

impl ExecutionEngine {
    /// Pin the generation observed when the host publishes this revision.
    pub fn local_target(
        &self,
        revision: &Revision,
        tier: isoplane_contracts::identity::CodeTier,
    ) -> Result<isoplane_contracts::identity::LocalTarget, isoplane_contracts::dispatch::Refusal>
    {
        let modules = self.lifecycle.modules.read();
        let entry = modules
            .get(revision)
            .ok_or(isoplane_contracts::dispatch::Refusal::StaleTarget)?;
        if self.shutdown.load(Ordering::Acquire) {
            return Err(isoplane_contracts::dispatch::Refusal::Unavailable);
        }
        let registration = Arc::downgrade(entry);
        Ok(entry
            .authority
            .publish(entry.tenant.clone(), revision.clone(), tier, move || {
                let entry = registration.upgrade()?;
                let pin = entry.pins.subscribe();
                if entry.closed.load(Ordering::Acquire) {
                    return None;
                }
                Some(Arc::new((entry, pin)))
            }))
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

#[derive(Default)]
pub(super) struct DeploymentLifecycle {
    // A weak index can find an already issued right after the published
    // revision changes, without keeping a retired template resident.
    generations: RwLock<HashMap<isoplane_contracts::identity::RegistrationId, Weak<Registration>>>,
    pub(super) modules: RwLock<HashMap<Revision, Arc<Registration>>>,
    applications: Mutex<
        HashMap<
            String,
            Weak<crate::execution_engine::instances::reservations::ApplicationInstances>,
        >,
    >,
}
impl DeploymentLifecycle {
    fn application(
        &self,
        app: &str,
    ) -> Arc<crate::execution_engine::instances::reservations::ApplicationInstances> {
        let mut applications = self.applications.lock();
        if applications.len() == applications.capacity() {
            applications.retain(|_, limit| limit.strong_count() > 0);
        }
        if let Some(limit) = applications.get(app).and_then(Weak::upgrade) {
            return limit;
        }
        let limit =
            Arc::new(crate::execution_engine::instances::reservations::ApplicationInstances::new());
        applications.insert(app.to_owned(), Arc::downgrade(&limit));
        limit
    }

    fn install(&self, revision: Revision, entry: Arc<Registration>) -> Option<Arc<Registration>> {
        let mut modules = self.modules.write();
        let mut generations = self.generations.write();
        if generations.len() == generations.capacity() {
            generations.retain(|_, entry| entry.strong_count() != 0);
        }
        generations.insert(entry.authority.id(), Arc::downgrade(&entry));
        let previous = modules.insert(revision, entry);
        if let Some(previous) = &previous {
            previous.closed.store(true, Ordering::Release);
        }
        previous
    }

    fn withdraw(&self, revision: &Revision) -> Option<Arc<Registration>> {
        let mut modules = self.modules.write();
        let removed = modules.remove(revision)?;
        removed.closed.store(true, Ordering::Release);
        Some(removed)
    }

    pub(super) fn stop_issuance(&self) {
        for entry in self.modules.read().values() {
            entry.closed.store(true, Ordering::Release);
        }
    }

    /// A target issued before drain names an exact generation, independent
    /// of later route or settings changes. Other engines cannot adopt it.
    pub(super) fn resolve(
        &self,
        target: &isoplane_contracts::identity::InvocationTarget,
    ) -> Result<Option<Arc<Registration>>, isoplane_contracts::dispatch::Refusal> {
        use isoplane_contracts::dispatch::Refusal;
        let generation = self
            .generations
            .read()
            .get(&target.registration())
            .and_then(Weak::upgrade);
        let revision = Revision::new(target.app(), target.version());
        match generation {
            Some(entry) if entry.tenant != target.tenant() => Err(Refusal::Forbidden),
            Some(entry) if entry.activator.module() == &revision => Ok(Some(entry)),
            _ if self
                .modules
                .read()
                .get(&revision)
                .is_some_and(|current| current.tenant != target.tenant()) =>
            {
                Err(Refusal::Forbidden)
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::scheduling::workers::worker_tests::{executor, http, manifest};
    use crate::fakes::{FakeActivator, FakeBehaviour};

    #[test]
    fn an_instance_keeps_its_versions_settings_after_retirement() {
        use isoplane_providers::application_secret_source::GuestSettings;
        use isoplane_sandbox::wasm_sandbox::{GuestImport, PlatformServices};
        let executor = executor(crate::fakes::execution_config("settings"));
        let activate = |version: &str, settings: &[u8]| {
            let module = Revision::new("app", version);
            executor
                .register_module(
                    "owner",
                    Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                    manifest("app"),
                )
                .unwrap();
            executor
                .set_runtime_configuration(
                    "owner",
                    &module,
                    GuestSettings::from_json(settings).unwrap(),
                )
                .unwrap();
            let entry = executor.lifecycle.modules.read()[&module].clone();
            executor
                .instances
                .reuse_or_restore(&executor, &entry, None)
                .unwrap()
                .0
        };
        let first = br#"{"key":"first"}"#;
        let second = br#"{"key":"second"}"#;
        let old = activate("v1", first);
        let new = activate("v2", second);
        executor.retire_module(&Revision::new("app", "v1"));
        for (slot, expected) in [(old, first.as_slice()), (new, second.as_slice())] {
            let mut actual = [0; 64];
            let size = crate::execution_engine::state::scope::LivePlatform::new(slot.ctx.clone())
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
        executor.shutdown();
    }

    #[test]
    fn replacing_a_registered_module_discards_its_previous_idle_guests() {
        let executor = ExecutionEngine::build(
            ExecutionConfig {
                exec_threads: 1,
                ..crate::fakes::execution_config("replacement")
            },
            crate::execution_engine::scheduling::workers::worker_tests::services(),
        )
        .expect("executor without workers");
        let register = |tenant: &str, app: &str| {
            executor.register_module(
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
        let response = executor
            .submit(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(1),
            )
            .expect("request");
        assert_eq!(executor.scheduler.depth(), 1, "one request is queued");
        let Visit::Dispatch(job) = executor.scheduler.pop(0).expect("request job") else {
            panic!("expected request");
        };
        executor.run_dispatch(*job);
        executor.scheduler.job_done(0);
        let slot = executor
            .slot(response.try_recv().expect("response").instance)
            .expect("idle guest");
        assert_eq!(slot.state(), LifecycleTier::Parked);
        register("first", "replaced").expect("replacement registration");
        assert_eq!(
            slot.state(),
            LifecycleTier::Discarded,
            "replacement retires the old pool"
        );
        assert!(
            executor.slot(slot.id).is_none(),
            "a retired generation cannot retain a discarded resident"
        );
        register("second", "second").expect("discarded guests release capacity");
        executor.shutdown();
    }

    #[test]
    fn application_admission_counts_versions_and_releases_discarded_instances() {
        let executor = executor(ExecutionConfig {
            instances_per_application: 2,
            ..crate::fakes::execution_config("app-cap")
        });
        let register = |tenant: &str, app: &str, version: &str| {
            let module = Revision::new(app, version);
            let manifest = manifest(app);
            executor
                .register_module(
                    tenant,
                    Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                    manifest,
                )
                .expect("register application");
            let entry = executor.lifecycle.modules.read()[&module].clone();
            entry
        };
        let old = register("tenant", "app", "v1");
        let (first, _) = executor
            .instances
            .reuse_or_restore(&executor, &old, None)
            .expect("first activation");
        let (second, _) = executor
            .instances
            .reuse_or_restore(&executor, &old, None)
            .expect("second activation");
        let new = register("second-deployer", "app", "v2");
        let failure = executor
            .instances
            .reuse_or_restore(&executor, &new, None)
            .err()
            .expect("another version's instances count");
        assert!(
            failure.is::<crate::execution_engine::instances::reservations::InstanceLimitReached>()
        );
        let independent = register("other-tenant", "other-app", "v1");
        assert!(executor
            .instances
            .reuse_or_restore(&executor, &independent, None)
            .is_ok());
        let retained_context = first.ctx.clone();
        executor.instances.forget(&first);
        old.pool.release(first, evict()).expect("evict");
        let (replacement, _) = executor
            .instances
            .reuse_or_restore(&executor, &new, None)
            .expect("discard frees capacity");
        assert_ne!(replacement.id, retained_context.platform.instance);
        new.pool
            .release(replacement.clone(), warm())
            .expect("release warm");
        let (reused, source) = executor
            .instances
            .reuse_or_restore(&executor, &new, None)
            .expect("warm reuse needs no reservation");
        assert_eq!(source, Allocation::Reused);
        assert_eq!(reused.id, replacement.id);
        assert!(executor
            .instances
            .reuse_or_restore(&executor, &new, None)
            .is_err());
        executor.instances.forget(&second);
        old.pool.release(second, evict()).expect("evict");
        assert!(executor
            .instances
            .reuse_or_restore(&executor, &new, None)
            .is_ok());
        executor.shutdown();
    }

    #[test]
    fn a_live_version_can_replace_an_idle_sibling_at_the_application_cap() {
        let executor = executor(ExecutionConfig {
            instances_per_application: 1,
            ..crate::fakes::execution_config("split-cap")
        });
        let register = |version| {
            let module = Revision::new("app", version);
            let limits = manifest("app");
            executor
                .register_module(
                    "tenant",
                    Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                    limits,
                )
                .expect("register live version");
            executor.lifecycle.modules.read()[&module].clone()
        };
        let old = register("v1");
        let new = register("v2");
        let (first, _) = executor
            .instances
            .reuse_or_restore(&executor, &old, None)
            .expect("first activation");
        assert!(
            executor
                .instances
                .reuse_or_restore(&executor, &new, None)
                .is_err(),
            "an acquired slot is not idle"
        );
        old.pool
            .release(first.clone(), warm())
            .expect("release warm");
        let (second, _) = executor
            .instances
            .reuse_or_restore(&executor, &new, None)
            .expect("replace idle sibling");
        assert_ne!(first.id, second.id);
        assert_eq!(first.state(), LifecycleTier::Discarded);
        assert!(
            executor
                .instances
                .reuse_or_restore(&executor, &old, None)
                .is_err(),
            "the cap still applies"
        );
        executor.shutdown();
    }

    #[test]
    fn a_request_at_the_application_instance_cap_receives_service_unavailable() {
        let executor = executor(ExecutionConfig {
            instances_per_application: 0,
            ..crate::fakes::execution_config("app-refusal")
        });
        let module = Revision::new("app", "v1");
        let manifest = manifest("app");
        executor
            .register_module(
                "tenant",
                Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                manifest,
            )
            .expect("register denied application");
        let response = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(1),
                Duration::from_secs(10),
            )
            .expect("bounded admission response");
        assert_eq!(response.status, 503);
        assert_eq!(response.body.as_ref(), b"instance_capacity_unavailable");
        assert!(executor.resident_ids().is_empty());
        executor.shutdown();
    }
}
