use crate::wasm_sandbox::api::{ExecutableLease, RetainedBytes};

mod operations;
mod scopes;
use crate::wasm_sandbox::{
    resources::{GuestResourceLimits, GuestResourceTable, ResourceCount, ResourceLimits},
    streams::RequestStreams,
};
use isoplane_contracts::lifecycle::TemplateReference;
use isoplane_contracts::{
    config::Limits,
    guest::status::TrapCode,
    identity::{DispatchId, HostGrant, InstanceId, Revision},
};
use isoplane_providers::application_secret_source::SettingsError;
use parking_lot::Mutex;
use scopes::Dispatches;
pub use scopes::{DispatchExit, DispatchScope, ParkedDispatch};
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
    pub allowlist: Option<isoplane_contracts::config::HostAllowlist>,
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
    network: crate::wasm_sandbox::ConnectionOwner,
    module: Revision,
    limits: Limits,
    grant: HostGrant,
    guest_resources: GuestResourceLimits,
    streams: RequestStreams,
    #[cfg(feature = "rust-guests")]
    buffers: RetainedBytes,
    resources: GuestResourceTable,
    clock_ms: AtomicU64,
    trap_latch: Mutex<Option<TrapCode>>,
    #[cfg(feature = "rust-guests")]
    spans: super::traces::TraceSpans,
}

impl InstancePlatform {
    pub fn instance(&self) -> InstanceId {
        self.network.instance()
    }
    pub fn revision(&self) -> &Revision {
        &self.module
    }
    pub fn tenant(&self) -> &str {
        self.network.tenant()
    }
    pub fn limits(&self) -> &Limits {
        &self.limits
    }
    pub fn resource_limits(&self) -> &GuestResourceLimits {
        &self.guest_resources
    }

    /// Settlement can use the stream interface without the table or its lock.
    pub fn streams(&self) -> &RequestStreams {
        &self.streams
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
        Self::new(instance, policy, limits, grant)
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
        Self::new(instance, policy, GuestResourceLimits::default(), grant)
    }

    fn new(
        instance: InstanceId,
        tenancy: ApplicationPolicy,
        limits: GuestResourceLimits,
        grant: HostGrant,
    ) -> Result<Self, SettingsError> {
        let network = crate::wasm_sandbox::ConnectionOwner::new(tenancy.tenant, instance)
            .map_err(|_| SettingsError::Malformed)?
            .with_application_limits(&tenancy.limits)
            .with_allowlist(tenancy.allowlist)
            .with_exceptions(grant.destinations());
        let outside = Arc::new(DispatchScope::new(DispatchId::NONE));
        let buffers = RetainedBytes::new(tenancy.limits.instance_memory_max);
        Ok(Self {
            dispatches: Mutex::new(Dispatches::new(outside.clone())),
            outside,
            retained: Arc::new(DispatchScope::new(DispatchId::BACKGROUND)),
            handoff: || false,
            retire: None,
            #[cfg(feature = "test-util")]
            refusal: None,
            executable: std::sync::Weak::new(),
            network,
            module: tenancy.module,
            limits: tenancy.limits,
            grant,
            guest_resources: limits,
            clock_ms: AtomicU64::new(0),
            trap_latch: Mutex::new(None),
            streams: RequestStreams::new(limits.response_handles, buffers.share()),
            #[cfg(feature = "rust-guests")]
            buffers,
            resources: GuestResourceTable::new(
                instance,
                ResourceLimits {
                    handles: ResourceCount(limits.native_handles),
                },
            ),
            #[cfg(feature = "rust-guests")]
            spans: super::traces::TraceSpans::default(),
        })
    }
    pub(super) fn runtime_config_get(&self, out: &mut [u8]) -> i64 {
        self.grant.runtime_config_get(out)
    }

    #[cfg(test)]
    fn connection_owner(&self) -> &crate::wasm_sandbox::ConnectionOwner {
        &self.network
    }

    #[cfg(feature = "test-util")]
    pub fn configure_resources(&mut self, limits: GuestResourceLimits) {
        self.guest_resources = limits;
        let buffers = RetainedBytes::new(self.limits.instance_memory_max);
        self.streams = RequestStreams::new(limits.response_handles, buffers.share());
        #[cfg(feature = "rust-guests")]
        {
            self.buffers = buffers;
        }
        self.resources = GuestResourceTable::new(
            self.instance(),
            ResourceLimits {
                handles: ResourceCount(limits.native_handles),
            },
        );
    }

    /// Advance at a slice boundary only. A backwards host step stays invisible.
    fn advance(&self, now_ms: u64) {
        self.clock_ms.fetch_max(now_ms, Ordering::Relaxed);
    }
    pub(super) fn slice_clock_ms(&self) -> u64 {
        self.clock_ms.load(Ordering::Relaxed)
    }
    pub fn take_trap(&self) -> Option<TrapCode> {
        self.trap_latch.lock().take()
    }
    /// The slice executor checks for a terminal fault before releasing
    /// the store guard. A subsequent `take_trap` consumes the fault.
    pub(in crate::wasm_sandbox) fn has_trap(&self) -> bool {
        self.trap_latch.lock().is_some()
    }
    pub(super) fn latch_trap(&self, code: TrapCode) {
        let mut g = self.trap_latch.lock();
        if g.is_none() {
            *g = Some(code);
        }
    }

    #[cfg(feature = "test-util")]
    pub fn test_clock_ms(&self) -> u64 {
        self.slice_clock_ms()
    }

    #[cfg(feature = "test-util")]
    pub fn test_latch_trap(&self, code: TrapCode) {
        self.latch_trap(code);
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
    pub fn native_resources(&self) -> &GuestResourceTable {
        &self.resources
    }
}

#[cfg(feature = "rust-guests")]
impl InstancePlatform {
    pub(super) fn begin_trace(&self, payload: &[u8]) -> Option<super::traces::SpanId> {
        let dispatch = self.current();
        if let Some(id) = self.spans.begin(
            dispatch.id(),
            payload,
            self.slice_clock_ms(),
            *self.resource_limits(),
        ) {
            return Some(id);
        }
        if dispatch.first_dropped_span() {
            tracing::warn!(tenant = %self.tenant(), instance = %self.instance(),
                dispatch = dispatch.id().number(), span_limit = self.resource_limits().trace_spans,
                name_bytes_limit = self.resource_limits().trace_name_bytes, "guest trace spans truncated");
        }
        None
    }

    pub(super) fn end_trace(&self, id: super::traces::SpanId) {
        self.spans.end(id, self.tenant());
    }
}

#[cfg(test)]
mod grants;
