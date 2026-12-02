use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use isoplane_abi::config::Limits;
use isoplane_abi::status::TrapCode;
use parking_lot::Mutex;

use super::dispatch::DispatchState;
use super::CellRuntime;
use crate::meters::Meters;
use crate::response::ResponseTable;
use crate::{InstanceId, ModuleId};

/// How many dispatches an instance has begun: a later dispatch has a greater
/// generation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct DispatchGeneration(pub(super) u64);

/// The instance owner, module and resolved resource bounds.
#[derive(Debug, Clone)]
pub struct Tenancy {
    pub module: ModuleId,
    pub tenant: String,
    pub limits: Limits,
    pub allowlist: Option<Vec<String>>,
}

/// Host-side budgets for each guest instance. Zero denies the corresponding resource.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestResourceLimits {
    /// Simultaneously retained native socket, timer and stream handles.
    pub native_handles: usize,
    /// Maximum incoming guest log payload bytes accepted per dispatch.
    pub log_bytes_per_dispatch: u32,
    /// Maximum guest trace spans retained in one instance.
    #[cfg(feature = "rust-guests")]
    pub trace_spans: usize,
    /// Maximum UTF-8 name bytes retained by the instance's guest trace spans.
    #[cfg(feature = "rust-guests")]
    pub trace_name_bytes: usize,
    /// Maximum responses retained in one instance.
    pub response_handles: usize,
}

impl Default for GuestResourceLimits {
    fn default() -> Self {
        Self {
            native_handles: 1024,
            log_bytes_per_dispatch: 256 * 1024,
            #[cfg(feature = "rust-guests")]
            trace_spans: 1024,
            #[cfg(feature = "rust-guests")]
            trace_name_bytes: 256 * 1024,
            response_handles: 1024,
        }
    }
}

/// The per-instance half of the vtable's state, shared between the slot and
/// the [`CellBindings`] moved into the engine at activation, so the cell can
/// freeze the clock, read the trap latch and collect the response for an
/// instance whose bindings it no longer owns.
pub struct InstanceCtx {
    pub(crate) background: Arc<crate::background::Background>,
    pub(crate) admission: Mutex<Option<crate::admission::InstanceReservation>>,
    pub(crate) snapshot: Mutex<Option<Box<dyn isoplane_hibernate::snapshot::SnapshotReservation>>>,
    pub instance: InstanceId,
    pub module: ModuleId,
    pub tenant: String,
    pub limits: Limits,
    pub(crate) requests_per_instance: std::num::NonZeroU16,
    pub(super) guest_resources: GuestResourceLimits,
    pub allowlist: Option<Vec<String>>,
    /// Exact peers an operator lets this application reach where the node's policy refuses.
    pub endpoint_exceptions: Arc<[std::net::SocketAddr]>,
    pub(crate) configuration: Arc<parking_lot::RwLock<super::RuntimeConfiguration>>,
    pub meters: Arc<Meters>,
    /// `None` in tests that exercise the slot machinery without a cell.
    pub rt: Option<Arc<CellRuntime>>,

    /// The frozen slice clock, written once per slice by the cell.
    pub(super) clock_ms: AtomicU64,
    /// The dispatches in progress on this instance.
    dispatches: Mutex<HashMap<u64, Arc<DispatchState>>>,
    /// The dispatch the current or most recent slice runs.
    current: Mutex<Arc<DispatchState>>,
    /// Current outside any dispatch: during initialization and host-initiated
    /// slices such as the pre-capture GC hint.
    no_dispatch: Arc<DispatchState>,
    /// Native work retains the instance allowance between scheduled background slices.
    pub(super) background_io: Arc<DispatchState>,

    /// A trap the vtable owes the guest but cannot raise from an import call
    /// that returns an `i64`; the cell converts it after the slice returns.
    pub(super) trap_latch: Mutex<Option<TrapCode>>,
    dispatch_generation: AtomicU64,
    pub responses: Mutex<ResponseTable>,
    #[cfg(feature = "rust-guests")]
    pub(super) http: Arc<super::http_scope::HttpScope>,
    #[cfg(feature = "rust-guests")]
    pub(super) spans: Mutex<super::trace_spans::TraceSpans>,
    pub(super) native_io: Mutex<super::native_io::Resources>,
}

impl InstanceCtx {
    pub(crate) fn report_background(&self) {
        let connections = self.rt.as_ref().map_or(0, |rt| {
            rt.services.egress.instance_connections(self.instance)
        });
        self.background
            .report(&self.tenant, &self.module, connections);
    }

    pub(crate) fn configure_resources(&mut self, limits: GuestResourceLimits) {
        self.guest_resources = limits;
        self.responses = Mutex::new(ResponseTable::new(
            limits.response_handles,
            self.limits.instance_memory_max,
        ));
        self.native_io = Mutex::new(super::native_io::Resources::new(
            super::native_io::ResourceLimits {
                handles: super::native_io::ResourceCount(limits.native_handles),
            },
        ));
    }

    /// Uses the slice start for native timer readiness and latches cancellation
    /// before guest entry. Socket and DNS readiness can change asynchronously.
    pub(crate) fn begin_guest_slice(&self, now: tokio::time::Instant) {
        self.native_io.lock().begin_slice(now);
        self.current().cancellation().begin_slice();
    }

    /// The current dispatch's cancellation future, exactly once per requested
    /// cancellation, after the slice it was requested in has ended.
    pub(crate) fn take_undelivered_cancellation(&self) -> Option<u64> {
        self.current().take_undelivered_cancellation()
    }

    /// When the guest's current slice began, if one has.
    #[cfg(feature = "rust-guests")]
    pub(crate) fn slice_start(&self) -> Option<tokio::time::Instant> {
        self.native_io.lock().slice_start()
    }

    #[cfg(test)]
    pub(crate) fn timers(self: &Arc<Self>) -> usize {
        self.native_io
            .lock()
            .timers(&super::CellBindings::new(self.clone()))
    }

    /// The timers an idle instance is woken for, when its template opted in.
    pub(crate) fn idle_timers(&self) -> Option<super::native_io::IdleTimers> {
        self.native_io.lock().idle_timers()
    }

    pub(crate) fn release_native_resources(&self) {
        #[cfg(feature = "rust-guests")]
        {
            self.http.close();
            self.spans.lock().clear();
        }
        self.native_io.lock().clear();
        self.responses.lock().clear();
        for dispatch in self.dispatches.lock().values() {
            dispatch.close();
        }
    }

    /// Reclaims every host future the instance held, including work it kept
    /// pending while idle.
    pub(crate) fn release_futures(&self) {
        if let Some(rt) = &self.rt {
            rt.futures.release_instance(self.instance);
        }
    }

    #[cfg(feature = "rust-guests")]
    pub(crate) fn has_outbound_http(&self) -> bool {
        self.http.is_active()
    }

    /// Whether any dispatch in progress is still reading its request body.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn has_active_request_body(&self) -> bool {
        self.dispatches.lock().values().any(|dispatch| {
            dispatch
                .request_body
                .lock()
                .as_ref()
                .is_some_and(|body| body.is_active())
        })
    }

    /// Whether any dispatch in progress has started streaming its response.
    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn has_open_transport(&self) -> bool {
        self.dispatches.lock().values().any(|dispatch| {
            dispatch
                .transport
                .lock()
                .as_ref()
                .is_some_and(|stream| stream.has_started())
        })
    }

    pub fn new(
        instance: InstanceId,
        tenancy: Tenancy,
        meters: Arc<Meters>,
        rt: Option<Arc<CellRuntime>>,
    ) -> Self {
        let no_dispatch = DispatchState::new(0);
        let background = Arc::new(crate::background::Background::new(instance, rt.as_deref()));
        let background_io = DispatchState::new(crate::futures::INSTANCE_WORK);
        let observer: Arc<dyn crate::reactor_accounting::Observer> = background.clone();
        background_io.reactor_attribution.set(Some(&observer));
        Self {
            background_io,
            background,
            admission: Mutex::new(None),
            snapshot: Mutex::new(None),
            instance,
            module: tenancy.module,
            tenant: tenancy.tenant,
            limits: tenancy.limits,
            requests_per_instance: crate::DEFAULT_REQUESTS_PER_INSTANCE,
            guest_resources: GuestResourceLimits::default(),
            allowlist: tenancy.allowlist,
            configuration: Default::default(),
            endpoint_exceptions: Arc::new([]),
            meters,
            rt,
            clock_ms: AtomicU64::new(0),
            dispatches: Mutex::new(HashMap::new()),
            current: Mutex::new(no_dispatch.clone()),
            no_dispatch,

            trap_latch: Mutex::new(None),
            dispatch_generation: AtomicU64::new(0),
            responses: Mutex::new(ResponseTable::new(
                GuestResourceLimits::default().response_handles,
                tenancy.limits.instance_memory_max,
            )),
            #[cfg(feature = "rust-guests")]
            http: super::http_scope::HttpScope::new(),
            #[cfg(feature = "rust-guests")]
            spans: Mutex::new(super::trace_spans::TraceSpans::default()),
            native_io: Mutex::new(super::native_io::Resources::new(
                super::native_io::ResourceLimits::default(),
            )),
        }
    }

    /// Freezes the coarse clock for one slice of `dispatch`. A slice of a dispatch the instance has not seen
    /// begins it, and dispatch 0 is outside any dispatch. Monotonic per
    /// instance, so a host clock stepping backwards is not visible inside the
    /// sandbox.
    pub fn begin_slice(&self, now_ms: u64, dispatch: u64) {
        let prev = self.clock_ms.load(Ordering::Relaxed);
        self.clock_ms.store(now_ms.max(prev), Ordering::Relaxed);
        let state = match dispatch {
            0 => self.no_dispatch.clone(),
            _ => self.dispatch_state(dispatch),
        };
        *self.current.lock() = state;
    }

    fn dispatch_state(&self, dispatch: u64) -> Arc<DispatchState> {
        let mut dispatches = self.dispatches.lock();
        if let Some(state) = dispatches.get(&dispatch) {
            return state.clone();
        }
        let state = DispatchState::new(dispatch);
        dispatches.insert(dispatch, state.clone());
        self.dispatch_generation.fetch_add(1, Ordering::AcqRel);
        state
    }

    /// Enters a bodyless HTTP request in a harness that selects slices directly.
    #[cfg(feature = "test-util")]
    pub fn begin_bodyless_http_slice(&self, now_ms: u64, dispatch: u64) {
        self.begin_slice(now_ms, dispatch);
        *self.current().request_body.lock() =
            Some(super::request_body::RequestBodyScope::new(None, false));
    }

    /// Starts a new dispatch and makes it current.
    #[cfg(any(test, feature = "test-util"))]
    pub fn begin_dispatch(&self, now_ms: u64, dispatch: u64) {
        self.start_dispatch(now_ms, dispatch);
    }

    /// Starts the state for a new dispatch and makes it current. A dispatch
    /// with the same id that is still in progress is ended first.
    pub(crate) fn start_dispatch(&self, now_ms: u64, dispatch: u64) -> Arc<DispatchState> {
        self.end_dispatch(dispatch);
        self.begin_slice(now_ms, dispatch);
        self.current()
    }

    /// Ends a dispatch's state, closing what it held open.
    pub(crate) fn end_dispatch(&self, dispatch: u64) {
        #[cfg(feature = "rust-guests")]
        let mut dropped_spans = 0;
        if let Some(state) = self.dispatches.lock().remove(&dispatch) {
            #[cfg(feature = "rust-guests")]
            {
                dropped_spans = state.trace_dropped.load(Ordering::Relaxed);
            }
            let background: Arc<dyn crate::reactor_accounting::Observer> = self.background.clone();
            state.reactor_attribution.set(Some(&background));
            state.close();
        }
        #[cfg(feature = "rust-guests")]
        {
            let abandoned_spans = self.spans.lock().end_dispatch(dispatch);
            if abandoned_spans != 0 || dropped_spans != 0 {
                tracing::debug!(tenant = %self.tenant, instance = %self.instance, dispatch,
                    abandoned_spans, dropped_spans, "guest trace resources released");
            }
        }
        self.responses.lock().end_dispatch(dispatch);
        let mut current = self.current.lock();
        if current.id() == dispatch {
            *current = self.no_dispatch.clone();
        }
    }

    /// A dispatch in progress on this instance.
    pub(crate) fn dispatch(&self, dispatch: u64) -> Option<Arc<DispatchState>> {
        self.dispatches.lock().get(&dispatch).cloned()
    }

    /// The dispatch the current slice runs.
    pub(crate) fn current(&self) -> Arc<DispatchState> {
        self.current.lock().clone()
    }

    pub(super) fn reactor_usage_for(
        &self,
        owner: &DispatchState,
    ) -> crate::reactor_accounting::TaskUsage {
        crate::reactor_accounting::TaskUsage::new(
            self.meters.clone(),
            owner.reactor_attribution.clone(),
        )
    }

    pub(super) fn spawn(
        &self,
        owner: &DispatchState,
        reactor: &tokio::runtime::Handle,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        reactor.spawn(self.reactor_usage_for(owner).measure(future))
    }

    pub(crate) fn dispatch_generation(&self) -> DispatchGeneration {
        DispatchGeneration(self.dispatch_generation.load(Ordering::Acquire))
    }

    pub fn slice_clock_ms(&self) -> u64 {
        self.clock_ms.load(Ordering::Relaxed)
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
        if dispatch == crate::futures::INSTANCE_WORK {
            self.guest_resources.native_handles.min(u32::MAX as usize) as u32
        } else {
            self.limits.pending_futures_per_dispatch
        }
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
}

#[cfg(feature = "rust-guests")]
impl Drop for InstanceCtx {
    fn drop(&mut self) {
        self.http.close();
    }
}
