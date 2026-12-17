//! Generation-specific registration, probing, reuse and retirement.
mod registration;
mod service;
use super::*;
use isoplane_contracts::identity::{CodeTier, RegistrationId};
use isoplane_contracts::lifecycle::{LifecycleError, RevisionRegistration};

#[cfg(any(test, feature = "test-util"))]
use isoplane_providers::application_secret_source::HostGrant;
use isoplane_providers::artifact_manager::{ArtifactManager, TemplateLease};

/// A verified sandbox image. Only the matching storage provider can supply
/// the captured settings and immutable policy for a serving registration.
pub type ServingImage = TemplateLease<Arc<dyn InstanceSource>>;
pub type ServingArtifacts = dyn ArtifactManager<Arc<dyn InstanceSource>>;

impl ExecutionEngine {
    /// Removes a deployment from admission and discards its idle instances.
    /// Work already accepted by the executor owns its module entry until completion.
    #[cfg(test)]
    pub fn retire_module(&self, module: &Revision) {
        let entry = self.lifecycle.withdraw(module);
        if let Some(entry) = entry {
            self.instances.retire(&entry);
        }
    }

    /// Test drivers may register in-memory programs with empty settings.
    #[cfg(any(test, feature = "test-util"))]
    pub fn register_module(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn InstanceSource>,
        manifest: AppManifest,
    ) -> anyhow::Result<()> {
        let module = activator.module();
        let settings = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            tenant,
            module.clone(),
            Default::default(),
            vec![],
        )?;
        let grant = settings.authorize(tenant, module)?;
        self.register_with_grant(tenant, activator, manifest, grant)
    }

    #[cfg(any(test, feature = "test-util"))]
    /// Install guest bytes and the matching host policy in a single publication.
    pub fn register_with_grant(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn InstanceSource>,
        manifest: AppManifest,
        grant: HostGrant,
    ) -> anyhow::Result<()> {
        self.register_generation(tenant, activator, manifest, grant, false)
            .map(drop)
    }

    /// Registers a local debug guest with no idle pooling, so each
    /// dispatch activates a new guest. The caller must use the local debug wall
    /// backstop for its executor.
    #[cfg(all(feature = "local-debug", any(test, feature = "test-util")))]
    pub fn stage_debug(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<crate::execution_engine::instances::debug::DebugTemplate>,
        manifest: AppManifest,
        grant: HostGrant,
    ) -> anyhow::Result<()> {
        self.register_with_grant(tenant, activator, manifest, grant)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn register_generation(
        self: &Arc<Self>,
        tenant: &str,
        activator: Arc<dyn InstanceSource>,
        manifest: AppManifest,
        grant: HostGrant,
        candidate: bool,
    ) -> anyhow::Result<RevisionRegistration> {
        let image = Self::fixture_image(tenant, activator, manifest, grant);
        self.admit_image(image, candidate).map_err(Into::into)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn fixture_image(
        tenant: &str,
        image: Arc<dyn InstanceSource>,
        policy: AppManifest,
        grant: HostGrant,
    ) -> Arc<ServingImage> {
        use isoplane_contracts::lifecycle::{SettingsDigest, TemplateReference, TemplateScope};
        Arc::new(ServingImage {
            reference: TemplateReference {
                revision: image.module().clone(),
                runtime: isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
                    sdk_version: "fixture".into(),
                },
                manifest_sha256: [0; 32],
                settings: SettingsDigest(grant.epoch().0),
                scope: TemplateScope::Session,
            },
            owner: tenant.to_owned(),
            image,
            grant,
            policy,
            tier: CodeTier::Fast,
        })
    }

    fn admit_image(
        self: &Arc<Self>,
        lease: Arc<ServingImage>,
        candidate: bool,
    ) -> Result<RevisionRegistration, LifecycleError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        let tenant = &lease.owner;
        let module = lease.image.module().clone();
        lease
            .verify(&module, &lease.reference.runtime)
            .map_err(service::read_error)?;
        let debug_occupancy_ms = if lease.image.debugging() {
            #[cfg(feature = "local-debug")]
            {
                if self.cfg.slice_wall_ms_cap != DEBUG_BUDGET_MS
                    || lease.reference.scope
                        != isoplane_contracts::lifecycle::TemplateScope::Session
                {
                    return Err(LifecycleError::Incompatible);
                }
                Some(DEBUG_BUDGET_MS)
            }
            #[cfg(not(feature = "local-debug"))]
            return Err(LifecycleError::Incompatible);
        } else {
            None
        };
        let entry = Registration {
            lease: lease.clone(),
            candidate,
            first: first_activation::FirstActivation::open(candidate),
            work: tokio::sync::watch::Sender::new(()),
            reuse: Mutex::new(None),
            reports: self.reports.clone(),
            closed: std::sync::atomic::AtomicBool::new(false),
            pins: tokio::sync::watch::Sender::new(()),
            authority: isoplane_contracts::identity::RegistrationAuthority::issue()
                .ok_or(LifecycleError::Unavailable)?,
            shared: Mutex::new(Vec::new()),
            debug_occupancy_ms,
            pool: IdleInstances::with_cache(
                lease.image.clone(),
                if debug_occupancy_ms.is_some() {
                    0
                } else {
                    self.cfg.max_idle_per_module
                },
                self.instances.activation_cache.clone(),
            ),
            meters: Arc::new(ApplicationUsage::for_tenant(
                self.metrics.tenant_accounting(tenant),
            )),
        };
        if !candidate && !self.capacity.starts_paused() {
            entry
                .pool
                .map_activation(entry.lease.policy.memory_limit())
                .map_err(|_| LifecycleError::Verification)?;
        }
        let entry = Arc::new(entry);
        let handle = entry.handle(self, candidate);
        if let Some(previous) = self.lifecycle.install(module, entry, &self.shutdown)? {
            self.instances.retire(&previous);
        }
        Ok(handle)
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
    #[cfg(any(test, feature = "test-util"))]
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
        Ok(entry.target(tier))
    }
}

#[derive(Default)]
pub(super) struct DeploymentLifecycle {
    images: Option<Arc<ServingArtifacts>>,
    register: Mutex<()>,
    // A weak index can find an already issued right after the published
    // revision changes, without keeping a retired template resident.
    generations: RwLock<HashMap<isoplane_contracts::identity::RegistrationId, Weak<Registration>>>,
    pub(super) modules: RwLock<HashMap<Revision, Arc<Registration>>>,
}
impl DeploymentLifecycle {
    pub(super) fn new(images: Option<Arc<ServingArtifacts>>) -> Self {
        Self {
            images,
            ..Self::default()
        }
    }
    fn install(
        &self,
        revision: Revision,
        entry: Arc<Registration>,
        stopped: &AtomicBool,
    ) -> Result<Option<Arc<Registration>>, LifecycleError> {
        let mut modules = self.modules.write();
        if stopped.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        let mut generations = self.generations.write();
        if generations.len() == generations.capacity() {
            generations.retain(|_, entry| entry.strong_count() != 0);
        }
        generations.insert(entry.authority.id(), Arc::downgrade(&entry));
        let previous = modules.insert(revision, entry);
        if let Some(previous) = &previous {
            previous.close();
        }
        Ok(previous)
    }

    #[cfg(test)]
    fn withdraw(&self, revision: &Revision) -> Option<Arc<Registration>> {
        let mut modules = self.modules.write();
        let removed = modules.remove(revision)?;
        removed.close();
        Some(removed)
    }

    pub(super) async fn settled(&self) {
        let live: Vec<_> = self
            .generations
            .read()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        for entry in live {
            entry.work.closed().await;
        }
    }

    pub(super) fn stop_issuance(&self) {
        for entry in self.modules.read().values() {
            entry.close();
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
            Some(entry) if entry.lease.owner != target.tenant() => Err(Refusal::Forbidden),
            Some(entry) if entry.lease.image.module() == &revision => Ok(Some(entry)),
            _ if self
                .modules
                .read()
                .get(&revision)
                .is_some_and(|current| current.lease.owner != target.tenant()) =>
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
            let grant = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
                "owner",
                module.clone(),
                GuestSettings::from_json(settings).unwrap(),
                vec![],
            )
            .unwrap()
            .authorize("owner", &module)
            .unwrap();
            executor
                .register_with_grant(
                    "owner",
                    Arc::new(FakeActivator::named(module.clone(), FakeBehaviour::done())),
                    manifest("app"),
                    grant,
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
        executor.shutdown_blocking();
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
        executor.shutdown_blocking();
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
        executor.shutdown_blocking();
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
        executor.shutdown_blocking();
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
        executor.shutdown_blocking();
    }
    #[test]
    fn only_the_current_reuse_hold_can_resume_the_predecessor() {
        use isoplane_contracts::identity::RegistrationAuthority;
        use isoplane_contracts::lifecycle::SelectionDecision;
        let engine = executor(crate::fakes::execution_config("reuse"));
        let revision = Revision::new("one", "v1");
        let grant = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            "owner",
            revision.clone(),
            Default::default(),
            vec![],
        )
        .unwrap()
        .authorize("owner", &revision)
        .unwrap();
        let registration = engine
            .register_generation(
                "owner",
                Arc::new(FakeActivator::named(
                    revision.clone(),
                    FakeBehaviour::done(),
                )),
                manifest("one"),
                grant,
                false,
            )
            .unwrap();
        let entry = engine.lifecycle.modules.read()[&revision].clone();
        let release = || {
            let (slot, _) = engine
                .instances
                .reuse_or_restore(&engine, &entry, None)
                .unwrap();
            entry.pool.release(slot.clone(), warm()).unwrap();
            if slot.state() == LifecycleTier::Discarded {
                engine.instances.forget(&slot);
            }
            entry.pool.idle()
        };
        let successor = || RegistrationAuthority::issue().unwrap().id();
        assert_eq!(release(), 1);
        let first = registration.hold_reuse(successor()).unwrap();
        assert_eq!(entry.pool.idle(), 0);
        let second = registration.hold_reuse(successor()).unwrap();
        drop(first);
        assert_eq!(release(), 0, "stale hold released a later hold");
        second.resolve(SelectionDecision::Rejected);
        assert_eq!(release(), 1, "rollback left the predecessor retired");
        let third = registration.hold_reuse(successor()).unwrap();
        registration.retire();
        drop(third);
        assert_eq!(release(), 0, "drain is irreversible");
        engine.shutdown_blocking();
    }
}
