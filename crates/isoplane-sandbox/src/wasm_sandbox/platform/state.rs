use crate::wasm_sandbox::api::ExecutableLease;
use crate::wasm_sandbox::{
    platform::NativeResources,
    resources::{GuestResourceLimits, ResourceCount, ResourceLimits},
    streams::{handles::ReplyHandles, ReplyStream, RequestStreams, UploadReader},
};
use isoplane_contracts::lifecycle::TemplateReference;
use isoplane_contracts::{
    config::Limits,
    guest::status::TrapCode,
    identity::{HostGrant, InstanceId, InvocationId, Revision},
};
use isoplane_providers::application_secret_source::SettingsError;
use parking_lot::Mutex;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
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

/// Only the active caller's platform state is visible at a guest entry.
pub struct DispatchScope {
    pub(super) streams: RequestStreams,
    pub(super) log_bytes: AtomicU32,
    pub(super) log_level_reported: AtomicBool,
    #[cfg(feature = "rust-guests")]
    pub(super) trace_dropped: AtomicU64,
}
impl DispatchScope {
    #[cfg(feature = "test-util")]
    pub fn set_log_usage(&self, used: u32) {
        self.log_bytes.store(used, Ordering::Relaxed);
    }
    /// A turn that carries no caller-owned HTTP exchange.
    pub fn new(dispatch: u64) -> Self {
        Self::bind(RequestStreams::new(dispatch))
    }

    pub fn request(
        dispatch: u64,
        invocation: InvocationId,
        upload: Option<Arc<UploadReader>>,
        reply: Option<Arc<ReplyStream>>,
    ) -> Self {
        Self::bind(RequestStreams::request(dispatch, invocation, upload, reply))
    }

    pub fn dispatch(&self) -> u64 {
        self.streams.dispatch()
    }
    pub fn close_upload(&self) {
        self.streams.close_upload()
    }
    pub fn has_reply(&self) -> bool {
        self.streams.reply().is_some()
    }
    pub fn reply_for(&self, invocation: InvocationId) -> Option<Arc<ReplyStream>> {
        self.streams.reply_for(invocation)
    }
    pub fn take_reply(&self) -> Option<Arc<ReplyStream>> {
        self.streams.take_reply()
    }

    #[cfg(feature = "test-util")]
    pub fn attach_upload(&self, upload: Arc<UploadReader>) {
        self.streams.attach_upload(upload)
    }
    #[cfg(feature = "test-util")]
    pub fn attach_reply(&self, reply: Arc<ReplyStream>) {
        self.streams.attach_reply(reply)
    }

    fn bind(streams: RequestStreams) -> Self {
        Self {
            streams,
            log_bytes: AtomicU32::new(0),
            log_level_reported: AtomicBool::new(false),
            #[cfg(feature = "rust-guests")]
            trace_dropped: AtomicU64::new(0),
        }
    }
    #[cfg(all(feature = "rust-guests", feature = "test-util"))]
    pub fn dropped_spans(&self) -> u64 {
        self.trace_dropped.load(Ordering::Relaxed)
    }
}

/// Capabilities, request handles and trap state stay with one instance across
/// parking and restore. The platform reads the revision's frozen settings.
pub struct InstancePlatform {
    executable: std::sync::Weak<ExecutableLease>,
    pub(super) instance: InstanceId,
    pub(super) module: Revision,
    pub(super) tenant: String,
    pub(super) limits: Limits,
    pub(super) allowlist: Option<Vec<String>>,
    grant: HostGrant,
    pub(super) guest_resources: GuestResourceLimits,
    pub(super) responses: Mutex<ReplyHandles>,
    pub(super) resources: NativeResources,
    clock_ms: AtomicU64,
    trap_latch: Mutex<Option<TrapCode>>,
    #[cfg(feature = "rust-guests")]
    pub(super) spans: Mutex<super::traces::TraceSpans>,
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
        Self {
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
            spans: Mutex::new(super::traces::TraceSpans::default()),
        }
    }
    pub(super) fn runtime_config_get(&self, out: &mut [u8]) -> i64 {
        self.grant.runtime_config_get(out)
    }

    pub(super) fn exceptions(&self) -> &[std::net::SocketAddr] {
        self.grant.allowed_destinations()
    }

    pub(super) fn owned_exceptions(&self) -> Arc<[std::net::SocketAddr]> {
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
    /// Without consuming it: the cell decides whether a call ends the
    /// instance while it still holds the guard, and `take_trap` comes later.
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
        self.spans.lock().usage()
    }

    #[cfg(feature = "rust-guests")]
    pub fn has_outbound_http(&self) -> bool {
        self.resources.has_bodies()
    }

    pub fn begin_slice(&self, now: tokio::time::Instant) {
        self.resources.begin_slice(now);
    }

    pub fn idle_timers(&self) -> Option<crate::wasm_sandbox::resources::IdleTimers> {
        self.resources.idle_timers()
    }

    #[cfg(feature = "test-util")]
    pub fn native_resources(&self) -> &NativeResources {
        &self.resources
    }

    pub fn is_foreign(&self, dispatch: u64, handle: u32) -> bool {
        self.responses.lock().is_foreign(dispatch, handle)
    }

    pub fn finished_stream(&self, dispatch: u64) -> Option<u32> {
        self.responses.lock().finished_stream(dispatch)
    }

    pub fn collect_reply(
        &self,
        handle: Option<u32>,
        attached: bool,
    ) -> crate::wasm_sandbox::ReplyOutput {
        self.responses.lock().collect(handle, attached)
    }

    pub fn end_dispatch(&self, dispatch: u64, scope: Option<&DispatchScope>) {
        if let Some(scope) = scope {
            scope.streams.close_upload();
            #[cfg(feature = "rust-guests")]
            {
                let dropped_spans = scope.trace_dropped.load(Ordering::Relaxed);
                let abandoned_spans = self.spans.lock().end_dispatch(dispatch);
                if abandoned_spans != 0 || dropped_spans != 0 {
                    tracing::debug!(tenant=%self.tenant,instance=%self.instance,dispatch,abandoned_spans,dropped_spans,"guest trace resources released");
                }
            }
        }
        self.responses.lock().end_dispatch(dispatch);
    }

    pub fn revoke(&self) {
        #[cfg(feature = "rust-guests")]
        {
            self.spans.lock().clear();
        }
        self.resources.revoke();
        self.responses.lock().clear();
    }
}

#[cfg(test)]
mod grants;
