mod cancellation;
mod dispatch;
mod http;
#[cfg(feature = "rust-guests")]
mod http_scope;
mod instance;
mod native_io;
mod observability;
#[cfg(feature = "rust-guests")]
mod outbound_http;
mod preparation;
pub(crate) mod request_body;
mod runtime;
mod runtime_configuration;
#[cfg(feature = "rust-guests")]
mod trace_spans;

#[cfg(feature = "rust-guests")]
pub use http_scope::{Fetcher, OutboundBody, OutboundRequest, OutboundResponse, ResponseBody};
pub use instance::{GuestResourceLimits, InstanceCtx, Tenancy};
pub(crate) use native_io::IdleTimers;
pub use observability::GUEST_LOG_TARGET;
pub use preparation::{PreparationIo, PreparationIoConfig};
pub use runtime::{CellRuntime, Services, WakeSink};
pub use runtime_configuration::{RuntimeConfiguration, RuntimeConfigurationError};

use std::sync::atomic::Ordering;
use std::sync::Arc;

use isoplane_contracts::guest::imports::{self, ImportKind};
use isoplane_contracts::guest::result::*;
use isoplane_contracts::guest::status::TrapCode;
use isoplane_sandbox::wasm_sandbox::{GuestImport, PlatformServices};

use crate::futures::INVALID_FUTURE;

/// One per instance, moved into the engine at activation.
pub struct CellBindings {
    ctx: Arc<InstanceCtx>,
    native_owner: u64,
}

impl CellBindings {
    pub fn new(ctx: Arc<InstanceCtx>) -> Self {
        Self {
            ctx,
            native_owner: 0,
        }
    }
    pub fn boxed(ctx: Arc<InstanceCtx>) -> Box<dyn PlatformServices> {
        Box::new(Self::new(ctx))
    }

    pub(super) fn rt(&self) -> Option<&Arc<CellRuntime>> {
        self.ctx.rt.as_ref()
    }

    /// `None` when the dispatch's pending cap or the instance's retained-entry
    /// limit is reached. Neither stops the instance: the caller defers or
    /// refuses the one operation, and the guest is told its cap in its
    /// dispatch record so it can queue before asking.
    pub(super) fn alloc(&self, import: &'static str, rearmable: bool) -> Option<u64> {
        self.alloc_for(self.native_dispatch()?.id(), import, rearmable)
    }

    fn work_cancelled(&self, owner: &dispatch::DispatchState) -> bool {
        owner.cancellation().observed() || self.ctx.current().cancellation().observed()
    }

    fn native_dispatch(&self) -> Option<Arc<dispatch::DispatchState>> {
        match self.native_owner {
            0 => Some(self.ctx.current()),
            crate::futures::INSTANCE_WORK => Some(self.ctx.background_io.clone()),
            owner => self.ctx.dispatch(owner),
        }
    }

    fn alloc_for(&self, dispatch: u64, import: &'static str, rearmable: bool) -> Option<u64> {
        let rt = self.rt()?;
        let limit = self.ctx.pending_futures_limit(dispatch);
        rt.futures.set_entry_limit(
            self.ctx.instance,
            crate::futures::retained_entry_limit(
                self.ctx.guest_resources.native_handles,
                self.ctx.limits.pending_futures_per_dispatch,
                self.ctx.requests_per_instance,
            ),
        );
        let allocated = if rearmable {
            rt.futures
                .alloc_rearmable(self.ctx.instance, dispatch, import, limit)
        } else {
            rt.futures.alloc(self.ctx.instance, dispatch, import, limit)
        };
        match allocated {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::debug!(
                    tenant = %self.ctx.tenant, instance = %self.ctx.instance, dispatch, import,
                    limit = e.limit, outstanding = e.outstanding, scope = ?e.scope,
                    "pending-futures cap reached"
                );
                None
            }
        }
    }

    /// An import's future, or [`INVALID_FUTURE`] when the cap refuses it: the
    /// guest sees that one operation fail and nothing else.
    fn alloc_or_refuse(&self, dispatch: u64, import: &'static str) -> u64 {
        if let Some(id) = self.alloc_for(dispatch, import, false) {
            return id;
        }
        #[cfg(any(test, feature = "test-util"))]
        if let Some(rt) = self.rt() {
            rt.metrics
                .pending_cap_rejections
                .fetch_add(1, Ordering::Relaxed);
        }
        tracing::warn!(
            tenant = %self.ctx.tenant, instance = %self.ctx.instance,
            dispatch, import,
            "pending-futures cap refused an operation"
        );
        INVALID_FUTURE
    }

    /// A future owned by `dispatch`, already complete, so its wake gives that
    /// dispatch a slice once the current one ends; 0 if `dispatch` is not in
    /// progress on this instance.
    fn dispatch_ready(&self, dispatch: u64) -> u64 {
        if dispatch == crate::futures::INSTANCE_WORK {
            self.ctx.background.requested.store(true, Ordering::Release);
            if let Some(rt) = self.rt() {
                rt.wake.signal(self.ctx.instance);
            }
            return 0;
        }
        if dispatch == 0 || self.ctx.dispatch(dispatch).is_none() {
            return 0;
        }
        let Some(rt) = self.rt() else {
            return INVALID_FUTURE;
        };
        let id = rt.futures.alloc_slice_request(self.ctx.instance, dispatch);
        self.settle_now(id, ResultRecord::Ok(Vec::new()))
    }

    pub(super) fn settle(rt: &Arc<CellRuntime>, id: u64, res: ResultRecord) {
        rt.settle_future(id, res);
    }

    /// For policy refusals: the guest still learns through the future.
    pub(super) fn settle_now(&self, id: u64, res: ResultRecord) -> u64 {
        if let Some(rt) = self.rt() {
            Self::settle(rt, id, res);
        }
        id
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn decode<T: serde::de::DeserializeOwned>(&self, payload: &[u8]) -> Option<T> {
        match postcard::from_bytes(payload) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!(tenant = %self.ctx.tenant, error = %e, "malformed import payload");
                self.ctx.latch_trap(TrapCode::Protocol);
                None
            }
        }
    }
}

pub(super) fn ok_bytes<T: serde::Serialize>(v: &T) -> ResultRecord {
    match ResultRecord::ok(v) {
        Ok(r) => r,
        Err(e) => ResultRecord::Err(FutureError::Io(format!("encode: {e}"))),
    }
}

pub(super) fn from_typed<T: serde::Serialize>(r: Result<T, FutureError>) -> ResultRecord {
    match r {
        Ok(v) => ok_bytes(&v),
        Err(e) => ResultRecord::Err(e),
    }
}

impl PlatformServices for CellBindings {
    fn restore_prepared_resources(
        &mut self,
        prepared: &isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<(), isoplane_sandbox::wasm_sandbox::api::BindingError> {
        let now = native_io::Context::runtime(self)
            .map_or_else(tokio::time::Instant::now, |runtime| {
                native_io::reactor_now(&runtime)
            });
        self.ctx.native_io.lock().restore_prepared(prepared, now).map_err(|error| {
            tracing::warn!(tenant = %self.ctx.tenant, instance = %self.ctx.instance, %error, "prepared native resources refused");
            isoplane_sandbox::wasm_sandbox::api::BindingError::InvalidRequest("invalid prepared native resources")
        })
    }

    fn memory_limit_bytes(&self) -> Option<u64> {
        Some(self.ctx.limits.instance_memory_max)
    }

    fn native_io(
        &mut self,
        request: isoplane_contracts::guest::native_io::Request,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        let starts_work = match &request {
            isoplane_contracts::guest::native_io::Request::Timer(duration) => duration.0 != 0,
            isoplane_contracts::guest::native_io::Request::Ready(_)
            | isoplane_contracts::guest::native_io::Request::ErrorMessage(_)
            | isoplane_contracts::guest::native_io::Request::ErrorCode(_)
            | isoplane_contracts::guest::native_io::Request::SocketAddress { .. }
            | isoplane_contracts::guest::native_io::Request::NoDelay { .. }
            | isoplane_contracts::guest::native_io::Request::KeepAlive { .. }
            | isoplane_contracts::guest::native_io::Request::BufferSize { .. }
            | isoplane_contracts::guest::native_io::Request::Shutdown { .. }
            | isoplane_contracts::guest::native_io::Request::Poll(_)
            | isoplane_contracts::guest::native_io::Request::Drop { .. } => false,
            isoplane_contracts::guest::native_io::Request::Network
            | isoplane_contracts::guest::native_io::Request::Resolve { .. }
            | isoplane_contracts::guest::native_io::Request::NextAddress(_)
            | isoplane_contracts::guest::native_io::Request::CreateTcp(_)
            | isoplane_contracts::guest::native_io::Request::Connect { .. }
            | isoplane_contracts::guest::native_io::Request::FinishConnect(_)
            | isoplane_contracts::guest::native_io::Request::Read { .. }
            | isoplane_contracts::guest::native_io::Request::TrySend { .. }
            | isoplane_contracts::guest::native_io::Request::Subscribe(_) => true,
        };
        let owner = self.native_dispatch().ok_or_else(|| {
            isoplane_contracts::guest::native_io::Error::Denied(
                "native I/O dispatch has ended".into(),
            )
        })?;
        if starts_work && self.work_cancelled(&owner) {
            return Err(isoplane_contracts::guest::native_io::Error::Denied(
                "dispatch is cancelled".into(),
            ));
        }
        self.ctx.native_io.lock().call(request, self)
    }

    fn call_future(&mut self, call: GuestImport<'_>) -> u64 {
        let def = match imports::lookup(call.import) {
            Some(d) => d,
            None => {
                self.ctx.latch_trap(TrapCode::CapabilityViolation);
                return INVALID_FUTURE;
            }
        };
        match def.kind {
            ImportKind::Future => {}
            ImportKind::Sync => {
                self.ctx.latch_trap(TrapCode::Protocol);
                return INVALID_FUTURE;
            }
        };
        if def.name == "dispatch_ready" {
            return self.dispatch_ready(call.scalars[0]);
        }
        let owner = match def.name {
            "req_body_read" => self.ctx.dispatch(call.scalars[1]),
            "resp_write" => self
                .ctx
                .responses
                .lock()
                .get(call.scalars[0] as u32)
                .and_then(|response| self.ctx.dispatch(response.dispatch)),
            _ => Some(self.ctx.current()),
        };
        let Some(owner) = owner else {
            return INVALID_FUTURE;
        };
        let id = self.alloc_or_refuse(owner.id(), def.name);
        if id == INVALID_FUTURE {
            return INVALID_FUTURE;
        }

        // In the grace window every import answers `Cancelled` through its
        // future, so an over-budget dispatch cannot spend the window issuing
        // work the host will not do.
        if self.work_cancelled(&owner) {
            return self.settle_now(id, ResultRecord::Err(FutureError::Cancelled));
        }

        let Some(rt) = self.rt().cloned() else {
            return id;
        };

        match def.name {
            #[cfg(feature = "rust-guests")]
            native_io::DEADLINE_IMPORT => {
                // The count includes the future allocated above.
                let timers = self.ctx.native_io.lock().timers(self);
                if timers > isoplane_contracts::guest::native_io::MAX_TIMERS {
                    return self.settle_now(
                        id,
                        ResultRecord::Err(FutureError::Denied(format!(
                            "an instance holds at most {} timers",
                            isoplane_contracts::guest::native_io::MAX_TIMERS
                        ))),
                    );
                }
                // SECURITY: side-channel mitigation. Counted from the slice's
                // start, as a native timer is; see `native_io::Timer`.
                let deadline = self
                    .ctx
                    .slice_start()
                    .unwrap_or_else(tokio::time::Instant::now)
                    + std::time::Duration::from_millis(call.scalars[0]);
                let rt2 = rt.clone();
                let task = self.ctx.spawn(&owner, &rt.reactor, async move {
                    tokio::time::sleep_until(deadline).await;
                    CellBindings::settle(&rt2, id, ResultRecord::Ok(Vec::new()));
                });
                rt.futures.attach_task(id, task.abort_handle());
                id
            }

            #[cfg(feature = "rust-guests")]
            "http_fetch" => self.http_fetch(rt, id, call.payload),
            #[cfg(feature = "rust-guests")]
            "http_body_read" => self.http_body_read(rt, id, call.scalars),
            "req_body_read" => self.req_body_read(rt, id, call.scalars, &owner),
            "resp_write" => self.resp_write(rt, id, call.payload, call.scalars, &owner),

            other => {
                tracing::error!(import = other, "future-class import with no route");
                self.settle_now(
                    id,
                    ResultRecord::Err(FutureError::Denied(format!("unrouted import {other}"))),
                )
            }
        }
    }

    fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
        let Some(def) = imports::lookup(call.import) else {
            self.ctx.latch_trap(TrapCode::CapabilityViolation);
            return 0;
        };
        if matches!(def.kind, ImportKind::Future) {
            self.ctx.latch_trap(TrapCode::Protocol);
            return 0;
        }
        let ctx = &self.ctx;

        match def.name {
            "abort" => {
                let msg = String::from_utf8_lossy(call.payload).to_string();
                tracing::warn!(tenant = %ctx.tenant, instance = %ctx.instance, %msg, "guest abort");
                ctx.latch_trap(TrapCode::Panic);
                0
            }
            "log_emit" => self.log_emit(call.payload, call.scalars),
            #[cfg(feature = "rust-guests")]
            "trace_span_begin" => self.trace_span_begin(call.payload),
            #[cfg(feature = "rust-guests")]
            "trace_span_end" => self.trace_span_end(call.scalars),

            "worker_handoff" => i64::from(crate::cell::handoff_requested()),
            "native_io_dispatch" => {
                self.native_owner = call.scalars[0];
                0
            }
            "clock_now_coarse" => ctx.slice_clock_ms() as i64,

            "future_cancel" => {
                if let Some(rt) = &ctx.rt {
                    rt.futures
                        .cancel_owned(ctx.instance, call.scalars[0].into());
                }
                0
            }
            "req_body_can_have_body" => self.req_body_can_have_body(call.scalars[0]),
            "resp_new" => self.resp_new(call.payload, call.scalars[0]),
            "resp_finish" => self.resp_finish(call.scalars),

            other => {
                tracing::error!(import = other, "sync import with no route");
                ctx.latch_trap(TrapCode::CapabilityViolation);
                0
            }
        }
    }

    /// The host writes into a host-side buffer and the engine copies it in, so
    /// no host pointer enters guest memory.
    fn call_fill(
        &mut self,
        call: GuestImport<'_>,
        out: &mut [u8],
    ) -> Result<i64, isoplane_sandbox::wasm_sandbox::api::BindingError> {
        use isoplane_sandbox::wasm_sandbox::api::BindingError;
        match call.import {
            "entropy_fill" => {
                if out.len() > imports::MAX_OUT_BUFFER_BYTES {
                    return Err(BindingError::InvalidRequest(
                        "entropy draw exceeds the output-buffer cap",
                    ));
                }
                crate::entropy::fill(out)
                    .map_err(|error| BindingError::Entropy(std::io::Error::other(error)))?;

                Ok(out.len() as i64)
            }
            "runtime_config_get" => Ok(self.ctx.configuration.read().fill(out)),
            other => {
                tracing::error!(import = other, "fill import with no route");
                self.ctx.latch_trap(TrapCode::Protocol);
                Err(BindingError::Unsupported(other))
            }
        }
    }

    /// Snapshots native timer time and cancellation as the engine enters the guest.
    fn begin_slice(&mut self) {
        self.native_owner = 0;
        let now = match self.rt() {
            Some(runtime) => {
                let _reactor = runtime.reactor.enter();
                tokio::time::Instant::now()
            }
            None => tokio::time::Instant::now(),
        };
        self.ctx.begin_guest_slice(now);
    }

    /// Called mid-slice from the epoch callback, so it only requests: the
    /// guest sees the cancellation from its next slice (see `cancellation`).
    fn enter_grace(&mut self) {
        if self.ctx.dispatch_id() == crate::futures::INSTANCE_WORK {
            return;
        }
        if self.ctx.current().request_cancellation() {
            tracing::debug!(
                tenant = %self.ctx.tenant, instance = %self.ctx.instance,
                dispatch = self.ctx.dispatch_id(),
                "dispatch entered its grace window: cancellation requested"
            );
        }
    }

    /// Completing the cancellation future is what wakes a parked guest to
    /// unwind. Done between slices, so the future's readiness is never a
    /// mid-slice signal either.
    fn end_slice(&mut self) {
        if let Some(cancel) = self.ctx.take_undelivered_cancellation() {
            self.settle_now(cancel, ResultRecord::Err(FutureError::Cancelled));
        }
    }

    fn slice_clock_ms(&self) -> u64 {
        self.ctx.slice_clock_ms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::InstanceId;

    use isoplane_contracts::guest::imports::IMPORTS;

    pub(super) struct Woken(pub(super) parking_lot::Mutex<Vec<InstanceId>>);

    impl crate::bindings::WakeSink for Woken {
        fn signal(&self, owner: InstanceId) {
            self.0.lock().push(owner);
        }
    }

    pub(super) fn reactor_bindings() -> (Arc<crate::bindings::InstanceCtx>, Arc<Woken>) {
        let egress = Arc::new(
            crate::egress::HostEgressPolicy::system(
                crate::egress::ConnectionLimits::uniform(1).expect("connection limits"),
            )
            .expect("egress policy"),
        );
        reactor_bindings_with(egress, isoplane_contracts::config::Limits::default())
    }

    /// A reactor-backed context in dispatch 1, under `limits` and reaching
    /// what `egress` allows.
    pub(super) fn reactor_bindings_with(
        egress: Arc<crate::egress::HostEgressPolicy>,
        limits: isoplane_contracts::config::Limits,
    ) -> (Arc<crate::bindings::InstanceCtx>, Arc<Woken>) {
        let woken = Arc::new(Woken(parking_lot::Mutex::new(Vec::new())));
        let mut context = crate::fakes::instance_ctx(
            InstanceId(7),
            isoplane_contracts::config::Limits::default(),
        );
        context.limits = limits;
        context.rt = Some(Arc::new(crate::bindings::CellRuntime {
            services: Arc::new(crate::cell::Services {
                egress,
                fetcher: Arc::new(crate::fakes::FakeFetcher::default()),
            }),
            futures: Arc::new(crate::futures::FutureTable::new(1 << 20)),
            metrics: Arc::new(crate::metrics::Metrics::new()),
            wake: woken.clone(),
            reactor: tokio::runtime::Handle::current(),
        }));
        context.begin_dispatch(0, 1);
        (Arc::new(context), woken)
    }

    pub(super) fn ctx() -> Arc<InstanceCtx> {
        Arc::new(crate::fakes::instance_ctx(
            InstanceId(1),
            isoplane_contracts::config::Limits::default(),
        ))
    }

    pub(super) fn call<'a>(
        import: &'static str,
        payload: &'a [u8],
        scalars: [u64; 3],
    ) -> GuestImport<'a> {
        GuestImport {
            import,
            payload,
            scalars,
        }
    }

    #[test]
    fn every_out_buffer_import_is_routed_through_call_fill() {
        let mut b = CellBindings::new(ctx());
        let mut out = [0u8; 64];
        for def in IMPORTS
            .iter()
            .filter(|d| matches!(d.buf, imports::BufSpec::Out(_)))
        {
            let result = b.call_fill(call(def.name, &[], [0; 3]), &mut out);
            assert!(
                result.is_ok(),
                "{} has an out buffer but call_fill refuses it",
                def.name
            );
        }
    }

    #[test]
    fn the_coarse_clock_reads_the_host_selected_slice_time() {
        let c = ctx();
        c.begin_dispatch(1_000, 1);
        let mut b = CellBindings::new(c.clone());
        assert_eq!(
            b.call_sync(call("clock_now_coarse", &[], [0; 3])),
            1_000,
            "the guest reads the selected slice clock"
        );
        assert_eq!(b.slice_clock_ms(), 1_000, "and so do the bindings");

        c.begin_slice(1_007, 1);
        assert_eq!(
            b.call_sync(call("clock_now_coarse", &[], [0; 3])),
            1_007,
            "the clock advances at the slice boundary and only there"
        );
    }

    #[test]
    fn the_coarse_clock_never_goes_backwards() {
        let c = ctx();
        c.begin_slice(5_000, 1);
        c.begin_slice(4_000, 2);
        assert_eq!(
            c.slice_clock_ms(),
            5_000,
            "a host clock stepping backwards is not visible in the sandbox"
        );
    }

    #[test]
    fn entropy_is_drawn_per_call_and_never_cached() {
        let c = ctx();
        let mut b = CellBindings::new(c.clone());
        let mut seen = std::collections::HashSet::new();
        let mut buf = [0u8; 32];
        for _ in 0..64 {
            let n = b
                .call_fill(call("entropy_fill", &[], [0; 3]), &mut buf)
                .expect("host entropy");
            assert_eq!(n, 32, "the whole buffer is filled");
            assert!(buf.iter().any(|x| *x != 0), "entropy returned zeros");
            assert!(
                seen.insert(buf.to_vec()),
                "entropy repeated: it was cached somewhere"
            );
        }
    }

    #[test]
    fn an_out_buffer_larger_than_the_cap_is_refused() {
        let c = ctx();
        let mut b = CellBindings::new(c.clone());
        let mut big = vec![0u8; imports::MAX_OUT_BUFFER_BYTES + 1];
        assert!(
            b.call_fill(call("entropy_fill", &[], [0; 3]), &mut big)
                .is_err(),
            "a fill past the out-buffer cap is refused"
        );
        assert!(big.iter().all(|x| *x == 0), "and nothing was written");
    }

    #[test]
    fn entropy_through_a_path_with_no_out_buffer_is_denied() {
        let c = ctx();
        let mut b = CellBindings::new(c.clone());
        assert_eq!(
            b.call_sync(call("entropy_fill", &[], [32, 0, 0])),
            0,
            "the sync path has nowhere to put the bytes"
        );
        assert_eq!(
            c.take_trap(),
            Some(TrapCode::CapabilityViolation),
            "and refuses the import as unrouted"
        );
    }

    #[test]
    fn independent_contexts_receive_distinct_live_entropy_draws() {
        let a = Arc::new(crate::fakes::instance_ctx(
            InstanceId(1),
            isoplane_contracts::config::Limits::default(),
        ));
        let z = Arc::new(crate::fakes::instance_ctx(
            InstanceId(2),
            isoplane_contracts::config::Limits::default(),
        ));
        let mut ba = CellBindings::new(a);
        let mut bz = CellBindings::new(z);
        let (mut x, mut y) = ([0u8; 32], [0u8; 32]);
        ba.call_fill(call("entropy_fill", &[], [0; 3]), &mut x)
            .expect("first draw");
        bz.call_fill(call("entropy_fill", &[], [0; 3]), &mut y)
            .expect("second draw");
        assert_ne!(x, y, "independent host draws returned the same bytes");
    }

    #[test]
    fn abort_latches_a_panic_trap() {
        let c = ctx();
        let mut b = CellBindings::new(c.clone());
        b.call_sync(call("abort", b"boom", [0; 3]));
        assert_eq!(
            c.take_trap(),
            Some(TrapCode::Panic),
            "a guest abort is a panic trap"
        );
    }

    #[test]
    fn the_two_call_paths_do_not_accept_each_others_imports() {
        let c = ctx();
        let mut b = CellBindings::new(c.clone());
        b.call_sync(call("http_fetch", &[], [0; 3]));
        assert_eq!(
            c.take_trap(),
            Some(TrapCode::Protocol),
            "a future import through the sync path is a protocol error"
        );
        assert_eq!(
            b.call_future(call("clock_now_coarse", &[], [0; 3])),
            INVALID_FUTURE,
            "a sync import through the future path allocates nothing"
        );
        assert_eq!(
            c.take_trap(),
            Some(TrapCode::Protocol),
            "and is a protocol error"
        );
    }
}
