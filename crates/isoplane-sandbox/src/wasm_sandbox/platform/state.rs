use crate::wasm_sandbox::api::ExecutableLease;

mod scopes;
use crate::wasm_sandbox::{
    platform::NativeResources,
    resources::{GuestResourceLimits, ResourceCount, ResourceLimits},
    streams::handles::ReplyHandles,
};
use isoplane_contracts::lifecycle::TemplateReference;
use isoplane_contracts::{
    config::Limits,
    guest::status::TrapCode,
    identity::{DispatchId, HostGrant, InstanceId, Revision},
};
use isoplane_providers::application_secret_source::SettingsError;
use parking_lot::Mutex;
pub use scopes::DispatchScope;
use scopes::Dispatches;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

/// The instance owner, module and resolved resource bounds.
#[derive(Debug, Clone)]
pub struct ApplicationPolicy {
    pub module: Revision,
    pub tenant: String,
    pub limits: Limits,
    pub allowlist: Option<Vec<String>>,
}

/// Capabilities, request handles and trap state stay with one instance across
/// parking and restore. The platform reads the revision's frozen settings.
pub struct InstancePlatform {
    dispatches: Mutex<Dispatches>,
    outside: Arc<DispatchScope>,
    retained: Arc<DispatchScope>,
    handoff: fn() -> bool,
    retire: Option<Box<dyn Fn() + Send + Sync>>,
    #[cfg(feature = "test-util")]
    refusal: Option<Box<dyn Fn() + Send + Sync>>,
    executable: std::sync::Weak<ExecutableLease>,
    instance: InstanceId,
    module: Revision,
    tenant: String,
    limits: Limits,
    allowlist: Option<Vec<String>>,
    grant: HostGrant,
    guest_resources: GuestResourceLimits,
    pub(super) responses: Mutex<ReplyHandles>,
    pub(super) resources: NativeResources,
    clock_ms: AtomicU64,
    trap_latch: Mutex<Option<TrapCode>>,
    #[cfg(feature = "rust-guests")]
    pub(super) spans: super::traces::TraceSpans,
}

impl InstancePlatform {
    pub fn instance(&self) -> InstanceId {
        self.instance
    }
    pub fn revision(&self) -> &Revision {
        &self.module
    }
    pub fn tenant(&self) -> &str {
        &self.tenant
    }
    pub fn limits(&self) -> &Limits {
        &self.limits
    }
    pub fn resource_limits(&self) -> &GuestResourceLimits {
        &self.guest_resources
    }

    #[cfg(feature = "test-util")]
    pub fn inspect_responses(&self) -> parking_lot::MutexGuard<'_, ReplyHandles> {
        self.responses.lock()
    }

    /// Freeze the complete host policy from one lease. An attempted restore
    /// with resources from another publication must fail before binding.
    pub fn for_lease(
        instance: InstanceId,
        limits: GuestResourceLimits,
        lease: &Arc<ExecutableLease>,
    ) -> Result<Self, SettingsError> {
        let mut platform = Self::activate(
            instance,
            ApplicationPolicy {
                module: lease.image.revision().clone(),
                tenant: lease.owner.clone(),
                limits: lease.policy.effective_limits(),
                allowlist: lease.policy.bindings.fetch_allowlist.clone(),
            },
            limits,
            lease.grant.clone(),
            &lease.reference,
        )?;
        platform.executable = Arc::downgrade(lease);
        Ok(platform)
    }

    pub(in crate::wasm_sandbox) fn belongs_to(&self, lease: &Arc<ExecutableLease>) -> bool {
        std::ptr::eq(self.executable.as_ptr(), Arc::as_ptr(lease))
    }

    /// Verify the application and the grant against one admitted reference
    /// before allocating resources. No storage capability enters the PAL.
    fn activate(
        instance: InstanceId,
        policy: ApplicationPolicy,
        limits: GuestResourceLimits,
        grant: HostGrant,
        reference: &TemplateReference,
    ) -> Result<Self, SettingsError> {
        if policy.module != reference.revision {
            return Err(SettingsError::WrongEpoch);
        }
        grant.verify(&policy.tenant, reference)?;
        Ok(Self::new(instance, policy, limits, grant))
    }

    /// A harness can exercise host imports outside the serving lifecycle.
    #[cfg(feature = "test-util")]
    pub fn isolated(
        instance: InstanceId,
        policy: ApplicationPolicy,
    ) -> Result<Self, SettingsError> {
        let settings = isoplane_contracts::identity::SettingsSnapshot::freeze(
            &policy.tenant,
            policy.module.clone(),
            Default::default(),
            vec![],
        )?;
        let grant = settings.authorize(&policy.tenant, &policy.module)?;
        Ok(Self::new(
            instance,
            policy,
            GuestResourceLimits::default(),
            grant,
        ))
    }

    fn new(
        instance: InstanceId,
        tenancy: ApplicationPolicy,
        limits: GuestResourceLimits,
        grant: HostGrant,
    ) -> Self {
        let outside = Arc::new(DispatchScope::new(DispatchId::NONE));
        Self {
            dispatches: Mutex::new(Dispatches::new(outside.clone())),
            outside,
            retained: Arc::new(DispatchScope::new(DispatchId::BACKGROUND)),
            handoff: || false,
            retire: None,
            #[cfg(feature = "test-util")]
            refusal: None,
            executable: std::sync::Weak::new(),
            instance,
            module: tenancy.module,
            tenant: tenancy.tenant,
            limits: tenancy.limits,
            allowlist: tenancy.allowlist,
            grant,
            guest_resources: limits,
            clock_ms: AtomicU64::new(0),
            trap_latch: Mutex::new(None),
            responses: Mutex::new(ReplyHandles::new(
                limits.response_handles,
                tenancy.limits.instance_memory_max,
            )),
            resources: NativeResources::new(
                instance,
                ResourceLimits {
                    handles: ResourceCount(limits.native_handles),
                },
            ),
            #[cfg(feature = "rust-guests")]
            spans: super::traces::TraceSpans::default(),
        }
    }
    pub(super) fn runtime_config_get(&self, out: &mut [u8]) -> i64 {
        self.grant.runtime_config_get(out)
    }

    pub(super) fn reach(&self) -> crate::wasm_sandbox::network::Reach<'_> {
        crate::wasm_sandbox::network::Reach {
            allowlist: self.allowlist.as_deref(),
            exceptions: self.exceptions(),
        }
    }
    pub(super) fn connection_owner(
        &self,
    ) -> std::io::Result<crate::wasm_sandbox::network::ConnectionOwner> {
        Ok(
            crate::wasm_sandbox::network::ConnectionOwner::new(self.tenant.clone(), self.instance)?
                .with_application_limits(&self.limits)
                .with_exceptions(self.owned_exceptions()),
        )
    }

    fn exceptions(&self) -> &[std::net::SocketAddr] {
        self.grant.allowed_destinations()
    }

    fn owned_exceptions(&self) -> Arc<[std::net::SocketAddr]> {
        self.grant.destinations()
    }

    #[cfg(feature = "test-util")]
    pub fn configure_resources(&mut self, limits: GuestResourceLimits) {
        self.guest_resources = limits;
        self.responses = Mutex::new(ReplyHandles::new(
            limits.response_handles,
            self.limits.instance_memory_max,
        ));
        self.resources = NativeResources::new(
            self.instance,
            ResourceLimits {
                handles: ResourceCount(limits.native_handles),
            },
        );
    }

    /// Advance at a slice boundary only. A backwards host step stays invisible.
    pub fn advance(&self, now_ms: u64) {
        self.clock_ms.fetch_max(now_ms, Ordering::Relaxed);
    }
    pub fn slice_clock_ms(&self) -> u64 {
        self.clock_ms.load(Ordering::Relaxed)
    }
    pub fn take_trap(&self) -> Option<TrapCode> {
        self.trap_latch.lock().take()
    }
    /// The slice executor checks for a terminal fault before releasing
    /// the store guard. A subsequent `take_trap` consumes the fault.
    pub fn has_trap(&self) -> bool {
        self.trap_latch.lock().is_some()
    }
    pub fn latch_trap(&self, code: TrapCode) {
        let mut g = self.trap_latch.lock();
        if g.is_none() {
            *g = Some(code);
        }
    }

    #[cfg(all(feature = "rust-guests", feature = "test-util"))]
    pub fn trace_usage(&self) -> (usize, usize) {
        self.spans.usage()
    }

    #[cfg(feature = "rust-guests")]
    pub fn has_outbound_http(&self) -> bool {
        self.resources.has_bodies()
    }

    pub fn idle_timers(&self) -> Option<crate::wasm_sandbox::resources::IdleTimers> {
        self.resources.idle_timers()
    }

    #[cfg(feature = "test-util")]
    pub fn native_resources(&self) -> &NativeResources {
        &self.resources
    }

    pub fn is_foreign(&self, dispatch: DispatchId, handle: u32) -> bool {
        self.responses.lock().is_foreign(dispatch, handle)
    }

    pub fn finished_stream(&self, dispatch: DispatchId) -> Option<u32> {
        self.responses.lock().finished_stream(dispatch)
    }

    pub fn collect_reply(
        &self,
        handle: Option<u32>,
        attached: bool,
    ) -> crate::wasm_sandbox::ReplyOutput {
        self.responses.lock().collect(handle, attached)
    }
}

#[cfg(test)]
mod grants;
