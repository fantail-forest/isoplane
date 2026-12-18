mod control;

use std::collections::HashMap;
use std::sync::Arc;

use isoplane_contracts::guest::status::TrapCode;
use parking_lot::Mutex;

use super::dispatch::InvocationState;
use super::OperationRuntime;
use crate::execution_engine::accounting::ApplicationUsage;
use crate::execution_engine::callbacks::{CompletionPort, InstanceCallbacks};
use crate::execution_engine::state::DispatchAddress;
use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::DispatchScope;

#[cfg(feature = "test-util")]
use isoplane_sandbox::wasm_sandbox::testing::ApplicationPolicy;
#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::GuestResourceLimits;
use isoplane_sandbox::wasm_sandbox::{IdleTimers, InstancePlatform};

#[derive(Default)]
struct Dispatches {
    active: HashMap<u64, Arc<InvocationState>>,
    closed: bool,
    /// The first live dispatch or native operation opens this binding.
    /// Failed activations leave no entry in the operation directory.
    callbacks: Option<InstanceCallbacks>,
}

/// A wake can select only a scope that was installed on first entry.
/// Borrow the instance through the exclusive lease until the result has
/// been taken. A stale ticket drops this value without switching scopes.
#[must_use]
pub(in crate::execution_engine) struct ParkedScope<'a> {
    instance: &'a InstanceExecution,
    state: Arc<InvocationState>,
}

impl ParkedScope<'_> {
    pub(in crate::execution_engine) fn enter(self) {
        self.instance.select(
            crate::execution_engine::accounting::wall_millis(),
            self.state,
        );
    }
}

/// Execution's active scopes and accounting for one physical instance.
pub struct InstanceExecution {
    background: Arc<crate::execution_engine::background::BackgroundWork>,
    platform: InstancePlatform,
    requests_per_instance: std::num::NonZeroU16,
    meters: Arc<ApplicationUsage>,
    /// `None` in tests that exercise the slot machinery without an executor.
    runtime: Option<Arc<OperationRuntime>>,

    /// The dispatches in progress on this instance.
    dispatches: Mutex<Dispatches>,
    /// The dispatch the current or most recent slice runs.
    current: Mutex<Arc<InvocationState>>,
    /// Current during initialization and between dispatches.
    no_dispatch: Arc<InvocationState>,
    /// Native work retains the instance allowance between scheduled background slices.
    background_io: Arc<InvocationState>,
}

impl InstanceExecution {
    pub fn instance(&self) -> InstanceId {
        self.platform.instance()
    }

    pub(in crate::execution_engine) fn background(
        &self,
    ) -> &Arc<crate::execution_engine::background::BackgroundWork> {
        &self.background
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn test_platform(&self) -> &InstancePlatform {
        &self.platform
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn test_runtime(&self) -> &Arc<OperationRuntime> {
        self.runtime.as_ref().expect("reactor-backed fixture")
    }

    pub(in crate::execution_engine) fn has_runnable_operation(&self) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|host| host.has_runnable(self.platform.instance()))
    }

    fn has_background_work(&self) -> bool {
        #[cfg(feature = "rust-guests")]
        if self.platform.has_outbound_http() {
            return true;
        }
        self.background.has_work()
            || self
                .runtime
                .as_ref()
                .is_some_and(|host| host.has_retained(self.platform.instance()))
    }

    pub(in crate::execution_engine) fn report_background(&self) {
        let connections = self.runtime.as_ref().map_or(0, |runtime| {
            runtime.instance_connections(self.platform.instance())
        });
        self.background.report(
            self.platform.tenant(),
            self.platform.revision(),
            connections,
        );
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn configure_resources(&mut self, limits: GuestResourceLimits) {
        self.platform.configure_resources(limits);
    }

    /// Uses the slice start for native timer readiness and latches cancellation
    /// before guest entry. Socket and DNS readiness can change asynchronously.
    fn begin_guest_slice(&self, now: tokio::time::Instant) {
        self.platform.begin_slice(now);
        self.current().begin_slice();
    }

    /// Observe retained host operations even if no timer can run.
    pub(in crate::execution_engine) fn retained_timers(&self) -> Option<IdleTimers> {
        let timers = self.platform.idle_timers();
        if timers.is_some() || self.has_background_work() {
            self.report_background();
        }
        timers
    }

    pub(super) fn release_native_resources(&self) {
        // No new operation authority after this transition, including for
        // retained work that has no active dispatch entry.
        let active = {
            let mut dispatches = self.dispatches.lock();
            dispatches.closed = true;
            dispatches.active.values().cloned().collect::<Vec<_>>()
        };
        self.platform.revoke();
        for dispatch in active {
            dispatch.close();
        }
    }

    /// Reclaims every host future the instance held, including work it kept
    /// pending while idle.
    fn release_futures(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.release_instance(self.platform.instance());
        }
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
        let no_dispatch = InvocationState::new(DispatchScope::new(0), None);
        let background = Arc::new(crate::execution_engine::background::BackgroundWork::new(
            instance,
            runtime.as_ref().map(|host| host.background_signals()),
            idle,
        ));
        let background_io = InvocationState::new(
            DispatchScope::new(crate::execution_engine::operations::INSTANCE_WORK),
            None,
        );
        let observer: Arc<dyn crate::execution_engine::accounting::reactor::Observer> =
            background.clone();
        background_io.attribute_to(&observer);
        Self {
            background_io,
            background,
            platform,
            requests_per_instance,
            meters,
            runtime,
            dispatches: Mutex::default(),
            current: Mutex::new(no_dispatch.clone()),
            no_dispatch,
        }
    }

    /// Scripted guests can select a dispatch without going through placement.
    #[cfg(any(test, feature = "test-util"))]
    pub fn begin_slice(&self, now_ms: u64, dispatch: u64) {
        if dispatch == 0 {
            self.select(now_ms, self.no_dispatch.clone());
        } else if let Some(scope) = self.parked(DispatchAddress {
            instance: self.instance(),
            dispatch_id: dispatch,
        }) {
            self.select(now_ms, scope.state);
        } else {
            self.start_scope(now_ms, DispatchScope::new(dispatch));
        }
    }

    pub(in crate::execution_engine) fn parked(
        &self,
        target: DispatchAddress,
    ) -> Option<ParkedScope<'_>> {
        let dispatches = self.dispatches.lock();
        if dispatches.closed || self.instance() != target.instance {
            return None;
        }
        Some(ParkedScope {
            instance: self,
            state: dispatches.active.get(&target.dispatch_id)?.clone(),
        })
    }

    fn select(&self, now_ms: u64, state: Arc<InvocationState>) {
        self.platform.advance(now_ms);
        *self.current.lock() = state;
    }

    fn open_callbacks(
        &self,
        dispatches: &mut Dispatches,
        dispatch: u64,
    ) -> Option<Arc<CompletionPort>> {
        let runtime = self.runtime.as_ref()?;
        dispatches
            .callbacks
            .get_or_insert_with(|| {
                let retained = Arc::downgrade(&self.background);
                runtime.bind(&self.platform, self.requests_per_instance, retained)
            })
            .for_dispatch(dispatch)
    }

    /// Look up the exact live dispatch. Dispatch numbers can recur, and a
    /// retained callback must never grant launch rights after retirement.
    fn callbacks_for(&self, owner: &InvocationState) -> Option<Arc<CompletionPort>> {
        let mut dispatches = self.dispatches.lock();
        if dispatches.closed {
            return None;
        }
        if std::ptr::eq(owner, &*self.background_io) {
            return self.open_callbacks(
                &mut dispatches,
                crate::execution_engine::operations::INSTANCE_WORK,
            );
        }
        let live = dispatches.active.get(&owner.id())?;
        if !std::ptr::eq(owner, &**live) {
            return None;
        }
        live.operations()
    }

    /// Enters a bodyless HTTP request in a harness that selects slices directly.
    #[cfg(feature = "test-util")]
    pub fn begin_bodyless_http_slice(&self, now_ms: u64, dispatch: u64) {
        self.begin_slice(now_ms, dispatch);
        self.current()
            .scope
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
    pub(super) fn start_dispatch(&self, now_ms: u64, dispatch: u64) -> Arc<InvocationState> {
        self.end_dispatch(dispatch);
        self.start_scope(now_ms, DispatchScope::new(dispatch))
    }

    /// Publication and attribution share one dispatch state. Only the
    /// implicit cancellation id is needed in the guest record.
    pub(in crate::execution_engine) fn start_request(
        &self,
        scope: DispatchScope,
        observer: Arc<dyn crate::execution_engine::accounting::reactor::Observer>,
    ) -> u64 {
        let dispatch = self.start_scope(crate::execution_engine::accounting::wall_millis(), scope);
        dispatch.attribute_to(&observer);
        dispatch.arm_cancellation()
    }

    pub(in crate::execution_engine) fn start_background(&self) {
        let dispatch = self.start_scope(
            crate::execution_engine::accounting::wall_millis(),
            DispatchScope::new(crate::execution_engine::operations::INSTANCE_WORK),
        );
        let observer: Arc<dyn crate::execution_engine::accounting::reactor::Observer> =
            self.background.clone();
        dispatch.attribute_to(&observer);
    }

    fn start_scope(&self, now_ms: u64, scope: DispatchScope) -> Arc<InvocationState> {
        let dispatch = scope.dispatch();
        let state = {
            let mut dispatches = self.dispatches.lock();
            if dispatches.closed {
                return self.no_dispatch.clone();
            }
            let port = self.open_callbacks(&mut dispatches, dispatch);
            let state = InvocationState::new(scope, port);
            dispatches.active.insert(dispatch, state.clone());
            state
        };
        self.select(now_ms, state.clone());
        state
    }

    /// Ends a dispatch's state, closing what it held open.
    pub(in crate::execution_engine) fn end_dispatch(&self, dispatch: u64) {
        let ended = self.dispatches.lock().active.remove(&dispatch);
        if let Some(state) = &ended {
            let background: Arc<dyn crate::execution_engine::accounting::reactor::Observer> =
                self.background.clone();
            state.attribute_to(&background);
        }
        self.platform
            .end_dispatch(dispatch, ended.as_ref().map(|state| &state.scope));
        let mut current = self.current.lock();
        if current.id() == dispatch {
            *current = self.no_dispatch.clone();
        }
    }

    /// A dispatch in progress on this instance.
    pub(in crate::execution_engine) fn dispatch(
        &self,
        dispatch: u64,
    ) -> Option<Arc<InvocationState>> {
        self.dispatches.lock().active.get(&dispatch).cloned()
    }

    /// The dispatch the current slice runs.
    pub(in crate::execution_engine) fn current(&self) -> Arc<InvocationState> {
        self.current.lock().clone()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn slice_clock_ms(&self) -> u64 {
        self.platform.slice_clock_ms()
    }
    /// The dispatch the current slice runs; 0 outside any dispatch.
    pub fn dispatch_id(&self) -> u64 {
        self.current().id()
    }
    /// The most host operations `dispatch` may have pending at once: the
    /// application's per-dispatch limit for a request, and for the instance's
    /// own work the native handles it may retain, since that work waits on
    /// those handles rather than fanning out on a request's behalf.
    pub fn pending_futures_limit(&self, dispatch: u64) -> u32 {
        if dispatch == crate::execution_engine::operations::INSTANCE_WORK {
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
