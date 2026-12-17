use super::*;

impl Cell {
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
    /// Work already accepted by the cell owns its module entry until completion.
    pub fn retire_module(&self, module: &Revision) {
        let entry = self.lifecycle.modules.write().remove(module);
        if let Some(entry) = entry {
            self.instances.retire(&entry);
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
        let instances = self.lifecycle.application(&module.app);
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
                self.instances.activation_cache.clone(),
            ),
            activator,
            meters: Arc::new(Meters::for_tenant(self.metrics.tenant_accounting(tenant))),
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
    pub fn meters(&self, module: &Revision) -> Option<Arc<Meters>> {
        self.lifecycle
            .modules
            .read()
            .get(module)
            .map(|m| m.meters.clone())
    }

    pub fn slot(&self, id: InstanceId) -> Option<Arc<Slot>> {
        self.instances
            .residents
            .lock()
            .get(&id)
            .map(|r| r.slot.clone())
    }

    pub fn module_tenant(&self, module: &Revision) -> Option<String> {
        self.lifecycle
            .modules
            .read()
            .get(module)
            .map(|m| m.tenant.clone())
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

impl Cell {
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
        Ok(isoplane_contracts::identity::LocalTarget {
            app: revision.app.clone(),
            version: revision.version.clone(),
            tenant: entry.tenant.clone(),
            tier,
            registration: entry.registration,
        })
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
    pub(super) modules: RwLock<HashMap<Revision, Arc<ModuleEntry>>>,
    applications: Mutex<HashMap<String, Weak<crate::admission::ApplicationInstances>>>,
}
impl DeploymentLifecycle {
    fn application(&self, app: &str) -> Arc<crate::admission::ApplicationInstances> {
        let mut applications = self.applications.lock();
        if applications.len() == applications.capacity() {
            applications.retain(|_, limit| limit.strong_count() > 0);
        }
        if let Some(limit) = applications.get(app).and_then(Weak::upgrade) {
            return limit;
        }
        let limit = Arc::new(crate::admission::ApplicationInstances::new());
        applications.insert(app.to_owned(), Arc::downgrade(&limit));
        limit
    }

    fn install(&self, revision: Revision, entry: Arc<ModuleEntry>) -> Option<Arc<ModuleEntry>> {
        self.modules.write().insert(revision, entry)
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
            let entry = cell.lifecycle.modules.read()[&module].clone();
            cell.instances
                .acquire_handler(&cell, &entry, None)
                .unwrap()
                .0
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
        assert_eq!(cell.scheduler.depth(), 1, "one request is queued");
        let Job::Dispatch(job) = cell.scheduler.pop(0).expect("request job") else {
            panic!("expected request");
        };
        cell.run_dispatch(*job);
        cell.scheduler.job_done(0);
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
        assert!(
            cell.slot(slot.id).is_none(),
            "a retired generation cannot retain a discarded resident"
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
            let entry = cell.lifecycle.modules.read()[&module].clone();
            entry
        };
        let old = register("tenant", "app", "v1");
        let (first, _) = cell
            .instances
            .acquire_handler(&cell, &old, None)
            .expect("first activation");
        let (second, _) = cell
            .instances
            .acquire_handler(&cell, &old, None)
            .expect("second activation");
        let new = register("second-deployer", "app", "v2");
        let failure = cell
            .instances
            .acquire_handler(&cell, &new, None)
            .err()
            .expect("another version's instances count");
        assert!(failure.is::<crate::admission::InstanceLimitReached>());
        let independent = register("other-tenant", "other-app", "v1");
        assert!(cell
            .instances
            .acquire_handler(&cell, &independent, None)
            .is_ok());
        let retained_context = first.ctx.clone();
        cell.instances.forget(&first);
        old.pool.release(first, evict()).expect("evict");
        let (replacement, _) = cell
            .instances
            .acquire_handler(&cell, &new, None)
            .expect("discard frees capacity");
        assert_ne!(replacement.id, retained_context.platform.instance);
        new.pool
            .release(replacement.clone(), warm())
            .expect("release warm");
        let (reused, source) = cell
            .instances
            .acquire_handler(&cell, &new, None)
            .expect("warm reuse needs no reservation");
        assert_eq!(source, AcquireSource::WarmParked);
        assert_eq!(reused.id, replacement.id);
        assert!(cell.instances.acquire_handler(&cell, &new, None).is_err());
        cell.instances.forget(&second);
        old.pool.release(second, evict()).expect("evict");
        assert!(cell.instances.acquire_handler(&cell, &new, None).is_ok());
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
            cell.lifecycle.modules.read()[&module].clone()
        };
        let old = register("v1");
        let new = register("v2");
        let (first, _) = cell
            .instances
            .acquire_handler(&cell, &old, None)
            .expect("first activation");
        assert!(
            cell.instances.acquire_handler(&cell, &new, None).is_err(),
            "an acquired slot is not idle"
        );
        old.pool
            .release(first.clone(), warm())
            .expect("release warm");
        let (second, _) = cell
            .instances
            .acquire_handler(&cell, &new, None)
            .expect("replace idle sibling");
        assert_ne!(first.id, second.id);
        assert_eq!(first.state(), LifecycleTier::Discarded);
        assert!(
            cell.instances.acquire_handler(&cell, &old, None).is_err(),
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
