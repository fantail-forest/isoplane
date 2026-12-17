use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use isoplane_contracts::guest::status::TrapCode;
use parking_lot::Mutex;

use super::dispatch::InvocationState;
use super::OperationRuntime;
use crate::execution_engine::accounting::ExecutionAccounting;
use isoplane_contracts::identity::InstanceId;

/// How many dispatches an instance has begun: a later dispatch has a greater
/// generation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OccupancyGeneration(pub(super) u64);

use isoplane_sandbox::wasm_sandbox::{
    platform::{ApplicationPolicy, InstancePlatform},
    resources::{GuestResourceLimits, IdleTimers},
};

/// Execution's active scopes and accounting for one physical instance.
pub struct InstanceExecution {
    pub(crate) background: Arc<crate::execution_engine::background::BackgroundWork>,
    pub(crate) admission:
        Mutex<Option<crate::execution_engine::instances::reservations::InstanceReservation>>,
    pub platform: InstancePlatform,
    pub(crate) requests_per_instance: std::num::NonZeroU16,
    pub meters: Arc<ExecutionAccounting>,
    /// `None` in tests that exercise the slot machinery without an executor.
    pub rt: Option<Arc<OperationRuntime>>,

    /// The dispatches in progress on this instance.
    dispatches: Mutex<HashMap<u64, Arc<InvocationState>>>,
    /// The dispatch the current or most recent slice runs.
    current: Mutex<Arc<InvocationState>>,
    /// Current during initialization and between dispatches.
    no_dispatch: Arc<InvocationState>,
    /// Native work retains the instance allowance between scheduled background slices.
    pub(super) background_io: Arc<InvocationState>,

    dispatch_generation: AtomicU64,
}

impl InstanceExecution {
    pub(crate) fn report_background(&self) {
        let connections = self.rt.as_ref().map_or(0, |rt| {
            rt.services
                .egress
                .instance_connections(self.platform.instance)
        });
        self.background
            .report(&self.platform.tenant, &self.platform.module, connections);
    }

    pub(crate) fn configure_resources(&mut self, limits: GuestResourceLimits) {
        self.platform.configure_resources(limits);
    }

    /// Uses the slice start for native timer readiness and latches cancellation
    /// before guest entry. Socket and DNS readiness can change asynchronously.
    pub(crate) fn begin_guest_slice(&self, now: tokio::time::Instant) {
        self.platform.native_io.lock().begin_slice(now);
        self.current().cancellation().begin_slice();
    }

    /// The current dispatch's cancellation future, exactly once per requested
    /// cancellation, after the slice it was requested in has ended.
    pub(crate) fn take_undelivered_cancellation(&self) -> Option<u64> {
        self.current().take_undelivered_cancellation()
    }

    /// The timers an idle instance is woken for, when its template opted in.
    pub(crate) fn idle_timers(&self) -> Option<IdleTimers> {
        self.platform.native_io.lock().idle_timers()
    }

    pub(crate) fn release_native_resources(&self) {
        self.platform.revoke();
        for dispatch in self.dispatches.lock().values() {
            dispatch.close();
        }
    }

    /// Reclaims every host future the instance held, including work it kept
    /// pending while idle.
    pub(crate) fn release_futures(&self) {
        if let Some(rt) = &self.rt {
            rt.futures.release_instance(self.platform.instance);
        }
    }

    pub fn new(
        instance: InstanceId,
        tenancy: ApplicationPolicy,
        meters: Arc<ExecutionAccounting>,
        rt: Option<Arc<OperationRuntime>>,
    ) -> Self {
        let no_dispatch = InvocationState::new(0);
        let background = Arc::new(crate::execution_engine::background::BackgroundWork::new(
            instance,
            rt.as_deref(),
        ));
        let background_io =
            InvocationState::new(crate::execution_engine::operations::INSTANCE_WORK);
        let observer: Arc<dyn crate::execution_engine::accounting::reactor::Observer> =
            background.clone();
        background_io.reactor_attribution.set(Some(&observer));
        Self {
            background_io,
            background,
            admission: Mutex::new(None),
            platform: InstancePlatform::new(instance, tenancy, GuestResourceLimits::default()),
            requests_per_instance: crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
            meters,
            rt,
            dispatches: Mutex::new(HashMap::new()),
            current: Mutex::new(no_dispatch.clone()),
            no_dispatch,

            dispatch_generation: AtomicU64::new(0),
        }
    }

    /// Freezes the coarse clock for one slice of `dispatch`. A slice of a dispatch the instance has not seen
    /// begins it, and dispatch 0 is outside any dispatch. Monotonic per
    /// instance, so a host clock stepping backwards is not visible inside the
    /// sandbox.
    pub fn begin_slice(&self, now_ms: u64, dispatch: u64) {
        self.platform.advance(now_ms);
        let state = match dispatch {
            0 => self.no_dispatch.clone(),
            _ => self.dispatch_state(dispatch),
        };
        *self.current.lock() = state;
    }

    fn dispatch_state(&self, dispatch: u64) -> Arc<InvocationState> {
        let mut dispatches = self.dispatches.lock();
        if let Some(state) = dispatches.get(&dispatch) {
            return state.clone();
        }
        let state = InvocationState::new(dispatch);
        dispatches.insert(dispatch, state.clone());
        self.dispatch_generation.fetch_add(1, Ordering::AcqRel);
        state
    }

    /// Enters a bodyless HTTP request in a harness that selects slices directly.
    #[cfg(feature = "test-util")]
    pub fn begin_bodyless_http_slice(&self, now_ms: u64, dispatch: u64) {
        self.begin_slice(now_ms, dispatch);
        self.current().scope.streams.attach_upload(
            isoplane_sandbox::wasm_sandbox::streams::UploadReader::new(None, false),
        );
    }

    /// Starts a new dispatch and makes it current.
    #[cfg(any(test, feature = "test-util"))]
    pub fn begin_dispatch(&self, now_ms: u64, dispatch: u64) {
        self.start_dispatch(now_ms, dispatch);
    }

    /// Starts the state for a new dispatch and makes it current. A dispatch
    /// with the same id that is still in progress is ended first.
    pub(crate) fn start_dispatch(&self, now_ms: u64, dispatch: u64) -> Arc<InvocationState> {
        self.end_dispatch(dispatch);
        self.begin_slice(now_ms, dispatch);
        self.current()
    }

    /// Ends a dispatch's state, closing what it held open.
    pub(crate) fn end_dispatch(&self, dispatch: u64) {
        let ended = self.dispatches.lock().remove(&dispatch);
        if let Some(state) = &ended {
            let background: Arc<dyn crate::execution_engine::accounting::reactor::Observer> =
                self.background.clone();
            state.reactor_attribution.set(Some(&background));
        }
        self.platform
            .end_dispatch(dispatch, ended.as_ref().map(|state| &state.scope));
        let mut current = self.current.lock();
        if current.id() == dispatch {
            *current = self.no_dispatch.clone();
        }
    }

    /// A dispatch in progress on this instance.
    pub(crate) fn dispatch(&self, dispatch: u64) -> Option<Arc<InvocationState>> {
        self.dispatches.lock().get(&dispatch).cloned()
    }

    /// The dispatch the current slice runs.
    pub(crate) fn current(&self) -> Arc<InvocationState> {
        self.current.lock().clone()
    }

    pub(super) fn reactor_usage_for(
        &self,
        owner: &InvocationState,
    ) -> crate::execution_engine::accounting::reactor::TaskUsage {
        crate::execution_engine::accounting::reactor::TaskUsage::new(
            self.meters.clone(),
            owner.reactor_attribution.clone(),
        )
    }

    pub(crate) fn dispatch_generation(&self) -> OccupancyGeneration {
        OccupancyGeneration(self.dispatch_generation.load(Ordering::Acquire))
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
                .guest_resources
                .native_handles
                .min(u32::MAX as usize) as u32
        } else {
            self.platform.limits.pending_futures_per_dispatch
        }
    }

    pub fn take_trap(&self) -> Option<TrapCode> {
        self.platform.take_trap()
    }
    pub fn has_trap(&self) -> bool {
        self.platform.has_trap()
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn latch_trap(&self, code: TrapCode) {
        self.platform.latch_trap(code)
    }
}
