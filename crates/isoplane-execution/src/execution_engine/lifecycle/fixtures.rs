//! In-memory registrations only for the execution test harness.
use super::*;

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
        self.lifecycle
            .admit_image(image, candidate)
            .map_err(Into::into)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn fixture_image(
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

    #[cfg(any(test, feature = "test-util"))]
    pub fn meters(&self, module: &Revision) -> Option<Arc<ApplicationUsage>> {
        self.lifecycle.current(module).map(|m| m.meters.clone())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn slot(&self, id: InstanceId) -> Option<Arc<ResidentInstance>> {
        self.instances.resident(id)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn instance_state(&self, id: InstanceId) -> Option<LifecycleTier> {
        self.instances.resident(id).map(|slot| slot.state())
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn resident_ids(&self) -> Vec<InstanceId> {
        self.instances.ids()
    }
}

impl ExecutionEngine {
    /// Pin the generation observed when the host publishes this revision.
    #[cfg(any(test, feature = "test-util"))]
    pub fn local_target(
        &self,
        revision: &Revision,
        tier: isoplane_contracts::identity::CodeTier,
    ) -> Result<
        isoplane_contracts::identity::RegistrationTarget,
        isoplane_contracts::dispatch::Refusal,
    > {
        let entry = self
            .lifecycle
            .current(revision)
            .ok_or(isoplane_contracts::dispatch::Refusal::StaleTarget)?;
        if self.shutdown.load(Ordering::Acquire) {
            return Err(isoplane_contracts::dispatch::Refusal::Unavailable);
        }
        Ok(entry.target(tier))
    }
}

#[cfg(test)]
impl Registration {
    pub(in crate::execution_engine) fn fixture(lease: Arc<ServingImage>) -> Arc<Self> {
        Arc::new(Self {
            first: first_activation::FirstActivation::open(false),
            work: tokio::sync::watch::Sender::new(()),
            reports: Default::default(),
            closed: AtomicBool::new(false),
            pins: tokio::sync::watch::Sender::new(()),
            authority: isoplane_contracts::identity::RegistrationAuthority::issue().unwrap(),
            debug_occupancy_ms: None,
            candidate: false,
            placement: instances::GenerationPool::fixture(&lease),
            lease,
            meters: Arc::new(ApplicationUsage::new()),
        })
    }
}

impl ExecutionEngine {
    pub(in crate::execution_engine) fn completion_owner(
        &self,
        module: &Revision,
        record: &DispatchRecord,
    ) -> anyhow::Result<Arc<InvocationOwner>> {
        use isoplane_contracts::{
            dispatch::{Cancellation, MatchDeadline},
            identity::InvocationId,
        };
        let entry = self
            .lifecycle
            .current(module)
            .ok_or_else(|| anyhow::anyhow!("module `{module}` is not registered"))?;
        let pin = entry
            .target(entry.lease.tier)
            .pin(Arc::new(()))
            .ok_or_else(|| anyhow::anyhow!("the registered test deployment closed"))?;
        let invocation = InvocationId::issue()
            .ok_or_else(|| anyhow::anyhow!("test invocation identifiers exhausted"))?;
        let completion = self.admission.completion_for(entry, record, invocation)?;
        completion.observe(
            invocation,
            Cancellation::new(),
            MatchDeadline::None,
            tokio::sync::oneshot::channel().0,
            pin.into_local(),
        );
        Ok(completion)
    }
}
