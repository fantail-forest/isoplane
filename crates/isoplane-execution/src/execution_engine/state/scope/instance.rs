use std::sync::Arc;

use isoplane_contracts::guest::status::TrapCode;

use super::runtime::ResidentOperations;
use super::OperationRuntime;
use crate::execution_engine::accounting::{reactor::Attribution, ApplicationUsage};
use crate::execution_engine::state::DispatchAddress;
use isoplane_contracts::identity::{DispatchId, InstanceId, OperationId, Revision};
use isoplane_sandbox::wasm_sandbox::DispatchScope;

#[cfg(feature = "test-util")]
use isoplane_sandbox::wasm_sandbox::testing::ApplicationPolicy;
#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::GuestResourceLimits;
use isoplane_sandbox::wasm_sandbox::{IdleTimers, InstancePlatform, RequestStreams};

/// A wake can select only a scope that was installed on first entry.
/// Borrow the instance through the exclusive lease until the result has
/// been taken. A stale ticket drops this value without switching scopes.
#[must_use]
pub(in crate::execution_engine) struct ParkedScope<'a> {
    platform: &'a InstancePlatform,
    state: Arc<DispatchScope>,
}

impl ParkedScope<'_> {
    pub(in crate::execution_engine) fn enter(self) {
        self.platform.resume(
            crate::execution_engine::accounting::wall_millis(),
            self.state,
        );
    }
}

/// Execution's active scopes and accounting for one physical instance.
pub struct InstanceExecution {
    background: Arc<crate::execution_engine::background::BackgroundWork>,
    platform: Arc<InstancePlatform>,
    /// Fixtures can exercise placement without starting a reactor.
    operations: Option<ResidentOperations>,
}

impl InstanceExecution {
    pub(in crate::execution_engine) fn streams(&self) -> &RequestStreams {
        self.platform.streams()
    }

    pub(in crate::execution_engine) fn revision(&self) -> &Revision {
        self.platform.revision()
    }

    pub(in crate::execution_engine) fn tenant(&self) -> &str {
        self.platform.tenant()
    }

    pub(in crate::execution_engine) fn memory_limit(&self) -> u64 {
        self.platform.limits().instance_memory_max
    }

    pub(in crate::execution_engine) fn reserve(
        &self,
        backing: impl Send + 'static,
    ) -> isoplane_sandbox::wasm_sandbox::StoreRequest {
        isoplane_sandbox::wasm_sandbox::StoreRequest::new(
            self.instance(),
            self.platform.clone(),
            backing,
        )
    }

    pub fn instance(&self) -> InstanceId {
        self.platform.instance()
    }

    pub(in crate::execution_engine) fn background(
        &self,
    ) -> &Arc<crate::execution_engine::background::BackgroundWork> {
        &self.background
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn bindings(&self) -> super::LivePlatform {
        super::LivePlatform::new(self.platform.clone())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn test_platform(&self) -> &Arc<InstancePlatform> {
        &self.platform
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn test_runtime(&self) -> &Arc<OperationRuntime> {
        self.operations
            .as_ref()
            .expect("reactor-backed fixture")
            .host()
    }

    pub(in crate::execution_engine) fn has_runnable_operation(&self) -> bool {
        self.operations
            .as_ref()
            .is_some_and(ResidentOperations::has_runnable)
    }

    fn has_background_work(&self) -> bool {
        #[cfg(feature = "rust-guests")]
        if self.platform.has_outbound_http() {
            return true;
        }
        self.background.has_work()
            || self
                .operations
                .as_ref()
                .is_some_and(ResidentOperations::has_retained)
    }

    pub(in crate::execution_engine) fn report_background(&self) {
        let connections = self
            .operations
            .as_ref()
            .map_or(0, ResidentOperations::connections);
        self.background.report(
            self.platform.tenant(),
            self.platform.revision(),
            connections,
        );
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn configure_resources(&mut self, limits: GuestResourceLimits) {
        Arc::get_mut(&mut self.platform)
            .expect("configure before creating a binding")
            .configure_resources(limits);
    }

    /// Observe retained host operations even if no timer can run.
    pub(in crate::execution_engine) fn retained_timers(&self) -> Option<IdleTimers> {
        let timers = self.platform.idle_timers();
        if timers.is_some() || self.has_background_work() {
            self.report_background();
        }
        timers
    }

    #[cfg(feature = "test-util")]
    pub fn new(
        instance: InstanceId,
        tenancy: ApplicationPolicy,
        meters: Arc<ApplicationUsage>,
        runtime: Option<Arc<OperationRuntime>>,
    ) -> Self {
        let platform = InstancePlatform::isolated(instance, tenancy)
            .expect("test fixtures provide a nonempty owner and revision");
        Self::assemble(
            platform,
            meters,
            runtime,
            crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
            Default::default(),
        )
    }

    pub(in crate::execution_engine) fn on_platform(
        platform: InstancePlatform,
        meters: Arc<ApplicationUsage>,
        runtime: Arc<OperationRuntime>,
        requests_per_instance: std::num::NonZeroU16,
        idle: Arc<crate::execution_engine::instances::IdleDeadline>,
    ) -> Self {
        Self::assemble(platform, meters, Some(runtime), requests_per_instance, idle)
    }

    fn assemble(
        platform: InstancePlatform,
        meters: Arc<ApplicationUsage>,
        runtime: Option<Arc<OperationRuntime>>,
        requests_per_instance: std::num::NonZeroU16,
        idle: Arc<crate::execution_engine::instances::IdleDeadline>,
    ) -> Self {
        let instance = platform.instance();
        let operations = runtime
            .as_ref()
            .map(|host| host.open(&platform, requests_per_instance, meters));
        let background = Arc::new(crate::execution_engine::background::BackgroundWork::new(
            instance,
            operations
                .as_ref()
                .map(ResidentOperations::background_signals),
            idle,
        ));
        let retained = operations.as_ref().and_then(|account| {
            let attribution = Attribution::default();
            attribution.set(background.clone());
            let turn = Arc::downgrade(&background);
            account.retained(turn, attribution)
        });
        let cleanup = runtime.clone();
        let retiring = background.clone();
        let platform = platform.serving(
            retained,
            crate::execution_engine::scheduling::handoff_requested,
            move || {
                retiring.retire();
                if let Some(host) = &cleanup {
                    host.release_instance(instance);
                }
            },
        );
        #[cfg(any(test, feature = "test-util"))]
        let platform = {
            let counts = runtime.clone();
            platform.observe_refusal(move || {
                if let Some(host) = &counts {
                    host.launch_refused();
                }
            })
        };
        Self {
            background,
            platform: Arc::new(platform),
            operations,
        }
    }

    /// Scripted guests can select a dispatch without going through placement.
    #[cfg(any(test, feature = "test-util"))]
    pub fn begin_slice(&self, now_ms: u64, dispatch: u64) {
        if dispatch == 0 {
            self.platform.between_dispatches(now_ms);
        } else if let Some(scope) = self.parked(DispatchAddress {
            instance: self.instance(),
            dispatch_id: DispatchId::from_number(dispatch),
        }) {
            self.platform.resume(now_ms, scope.state);
        } else {
            self.start_dispatch(now_ms, dispatch);
        }
    }

    pub(in crate::execution_engine) fn parked(
        &self,
        target: DispatchAddress,
    ) -> Option<ParkedScope<'_>> {
        if self.instance() != target.instance {
            return None;
        }
        Some(ParkedScope {
            platform: &self.platform,
            state: self.platform.dispatch(target.dispatch_id)?,
        })
    }

    /// Enters a bodyless HTTP request in a harness that selects slices directly.
    #[cfg(feature = "test-util")]
    pub fn begin_bodyless_http_slice(&self, now_ms: u64, dispatch: u64) {
        self.begin_slice(now_ms, dispatch);
        self.current()
            .attach_upload(isoplane_sandbox::wasm_sandbox::UploadReader::new(
                None, false,
            ));
    }

    /// Starts a new dispatch and makes it current.
    #[cfg(any(test, feature = "test-util"))]
    pub fn begin_dispatch(&self, now_ms: u64, dispatch: u64) {
        self.start_dispatch(now_ms, dispatch);
    }

    /// Starts the state for a new dispatch and makes it current. A dispatch
    /// with the same id that is still in progress is ended first.
    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn start_dispatch(&self, now_ms: u64, dispatch: u64) -> Arc<DispatchScope> {
        let dispatch = DispatchId::from_number(dispatch);
        self.end_dispatch(dispatch);
        if dispatch == DispatchId::BACKGROUND {
            return self.platform.start_background(now_ms);
        }
        let scope = DispatchScope::new(dispatch);
        let operations = self
            .operations
            .as_ref()
            .and_then(|account| account.bind(&scope, Attribution::default()))
            .map(|(work, _)| work);
        self.platform.start_dispatch(now_ms, scope, operations)
    }

    /// All scope data is fixed before guest entry. Only the implicit
    /// cancellation id enters the guest record.
    pub(in crate::execution_engine) fn start_request(
        &self,
        scope: DispatchScope,
        attribution: Attribution,
    ) -> OperationId {
        let bound = self
            .operations
            .as_ref()
            .and_then(|account| account.bind(&scope, attribution));
        let cancellation = bound.as_ref().and_then(|(_, port)| port.cancellation_id());
        self.platform.start_dispatch(
            crate::execution_engine::accounting::wall_millis(),
            scope,
            bound.map(|(work, _)| work),
        );
        cancellation.unwrap_or(OperationId::NONE)
    }

    pub(in crate::execution_engine) fn start_background(&self) {
        self.platform
            .start_background(crate::execution_engine::accounting::wall_millis());
    }

    pub(in crate::execution_engine) fn end_dispatch(&self, dispatch: DispatchId) {
        self.platform.end_dispatch(dispatch);
    }

    pub(in crate::execution_engine) fn dispatch(
        &self,
        dispatch: DispatchId,
    ) -> Option<Arc<DispatchScope>> {
        self.platform.dispatch(dispatch)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn current(&self) -> Arc<DispatchScope> {
        self.platform.current()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn slice_clock_ms(&self) -> u64 {
        self.platform.slice_clock_ms()
    }
    /// The dispatch the current slice runs; 0 outside any dispatch.
    pub fn dispatch_id(&self) -> DispatchId {
        self.platform.current().id()
    }
    /// The most host operations `dispatch` may have pending at once: the
    /// application's per-dispatch limit for a request, and for the instance's
    /// own work the native handles it may retain, since that work waits on
    /// those handles rather than fanning out on a request's behalf.
    pub fn pending_futures_limit(&self, dispatch: DispatchId) -> u32 {
        if dispatch == DispatchId::BACKGROUND {
            self.platform
                .resource_limits()
                .native_handles
                .min(u32::MAX as usize) as u32
        } else {
            self.platform.limits().pending_futures_per_dispatch
        }
    }

    pub fn take_trap(&self) -> Option<TrapCode> {
        self.platform.take_trap()
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn latch_trap(&self, code: TrapCode) {
        self.platform.latch_trap(code)
    }
}
