mod cancellation;
mod dispatch;
#[cfg(test)]
mod http;
mod instance;
#[cfg(test)]
mod observability;
mod operation_context;
#[cfg(test)]
mod resource_tests;
mod runtime;
#[cfg(all(test, feature = "rust-guests"))]
mod trace_spans;

pub use instance::InstanceExecution;
pub use runtime::{ExecutionServices, OperationRuntime, ReadySignal};

/// Serving import adapter specialized for execution's invocation scopes.
#[cfg(any(test, feature = "test-util"))]
pub type LivePlatform =
    isoplane_sandbox::wasm_sandbox::platform::ServingPlatform<InstanceExecution>;

#[cfg(test)]
use isoplane_contracts::guest::{imports, status::TrapCode};
#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::{GuestImport, PlatformServices};
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
mod tests {
    use super::*;
    use {
        crate::execution_engine::operations::INVALID_FUTURE,
        isoplane_contracts::identity::InstanceId,
    };

    use isoplane_contracts::guest::imports::IMPORTS;

    pub(super) struct Woken(pub(super) parking_lot::Mutex<Vec<InstanceId>>);

    impl crate::execution_engine::state::scope::ReadySignal for Woken {
        fn wake(
            &self,
            ready: crate::execution_engine::state::ReadyWork,
        ) -> crate::execution_engine::state::ScheduleResult {
            self.0.lock().push(ready.instance());
            crate::execution_engine::state::ScheduleResult::Queued
        }
    }

    pub(super) fn reactor_bindings() -> (
        Arc<crate::execution_engine::state::scope::InstanceExecution>,
        Arc<Woken>,
    ) {
        let egress = Arc::new(
            isoplane_sandbox::wasm_sandbox::network::OutboundConnections::system(
                isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(1)
                    .expect("connection limits"),
            )
            .expect("egress policy"),
        );
        reactor_bindings_with(egress, isoplane_contracts::config::Limits::default())
    }

    /// A reactor-backed context in dispatch 1, under `limits` and reaching
    /// what `egress` allows.
    pub(super) fn reactor_bindings_with(
        egress: Arc<isoplane_sandbox::wasm_sandbox::network::OutboundConnections>,
        limits: isoplane_contracts::config::Limits,
    ) -> (
        Arc<crate::execution_engine::state::scope::InstanceExecution>,
        Arc<Woken>,
    ) {
        let woken = Arc::new(Woken(parking_lot::Mutex::new(Vec::new())));
        let mut context = crate::fakes::instance_ctx(
            InstanceId(7),
            isoplane_contracts::config::Limits::default(),
        );
        context.platform.limits = limits;
        context.rt = Some(Arc::new(
            crate::execution_engine::state::scope::OperationRuntime {
                services: Arc::new(crate::execution_engine::ExecutionServices {
                    egress,
                    fetcher: Arc::new(crate::fakes::FakeFetcher::default()),
                }),
                futures: Arc::new(crate::execution_engine::operations::PendingOperations::new(
                    1 << 20,
                )),
                metrics: Arc::new(
                    crate::execution_engine::accounting::statistics::ExecutionMetrics::new(),
                ),
                wake: woken.clone(),
                reactor: tokio::runtime::Handle::current(),
            },
        ));
        context.begin_dispatch(0, 1);
        (Arc::new(context), woken)
    }

    #[tokio::test]
    async fn a_retired_dispatch_cannot_rebind_to_a_replacement_with_the_same_number() {
        use isoplane_sandbox::wasm_sandbox::api::ExecutionControl;
        let (owner, woken) = reactor_bindings();
        let first = owner.current();
        let id = first.id();
        assert!(owner.context_for(&first).is_some());
        owner.end_dispatch(id);
        owner
            .rt
            .as_ref()
            .unwrap()
            .futures
            .end_dispatch(owner.platform.instance, id);
        let second = owner.start_dispatch(50, id);
        assert!(owner.context_for(&second).is_some());
        assert!(
            owner.context_for(&first).is_none(),
            "a stale owner must not issue callbacks for its successor"
        );
        assert!(woken.0.lock().is_empty());
    }

    #[tokio::test]
    async fn a_full_dispatch_can_yield_to_itself_or_a_live_peer_without_charging_an_operation() {
        let (execution, woken) = reactor_bindings();
        let mut platform = LivePlatform::new(execution.clone());
        let owner = execution.platform.instance;
        let table = &execution.rt.as_ref().unwrap().futures;
        let next = execution.start_dispatch(51, 2);
        let limit = execution.pending_futures_limit(2);
        for _ in 0..limit {
            table.alloc(owner, 2, "blocked", limit).unwrap();
        }
        let mut signal =
            |dispatch| platform.call_future(call("dispatch_ready", &[], [dispatch, 0, 0]));
        let current = signal(2);
        assert_ne!(current, 0);
        assert_eq!(signal(2), current);
        let peer = signal(1);
        assert_ne!(peer, 0);
        assert_ne!(current, peer);
        assert_eq!(signal(7), 0, "an inactive target gets no wake");
        assert_eq!(*woken.0.lock(), [owner, owner]);
        assert_eq!(table.pending_total(owner), limit as usize);
        for (dispatch, id) in [(2, current), (1, peer)] {
            let result = table.take_ready(owner).unwrap();
            assert_eq!((result.dispatch, result.future), (dispatch, id));
        }
        assert!(table.take_ready(owner).is_none());
        let again = signal(next.id());
        assert_ne!(again, 0);
        assert_ne!(
            again, current,
            "taking a continuation frees the control slot"
        );
        table.release_instance(owner);
    }

    #[tokio::test]
    async fn revocation_cannot_reopen_background_work_or_the_disposed_operation_account() {
        use isoplane_sandbox::wasm_sandbox::api::{
            ControlSignal, ExecutionControl, OperationError, OperationKind, SignalResult,
        };
        let (execution, _) = reactor_bindings();
        let retained = execution.retained();
        let old = execution.context_for(&retained).unwrap();
        assert_eq!(
            old.operations.signal(ControlSignal::Background),
            SignalResult::BackgroundRequested
        );
        execution.release();
        assert_eq!(
            old.operations.signal(ControlSignal::Background),
            SignalResult::Inactive
        );
        assert_eq!(
            old.operations.register(OperationKind::Task, "late"),
            Err(OperationError::Cancelled)
        );
        assert!(
            execution.context_for(&retained).is_none(),
            "retirement forbids minting a new operation owner"
        );
        assert!(execution.context_for(&execution.current()).is_none());
        assert!(!execution.background.has_work());
    }

    pub(super) fn ctx() -> Arc<InstanceExecution> {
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
        let mut b = LivePlatform::new(ctx());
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
        let mut b = LivePlatform::new(c.clone());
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
        let mut b = LivePlatform::new(c.clone());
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
        let mut b = LivePlatform::new(c.clone());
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
        let mut b = LivePlatform::new(c.clone());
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
        let mut ba = LivePlatform::new(a);
        let mut bz = LivePlatform::new(z);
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
        let mut b = LivePlatform::new(c.clone());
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
        let mut b = LivePlatform::new(c.clone());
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
