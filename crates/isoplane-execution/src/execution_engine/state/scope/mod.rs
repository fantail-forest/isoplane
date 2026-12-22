#[cfg(test)]
mod http;
#[cfg(test)]
mod observability;
#[cfg(test)]
mod resource_tests;
#[cfg(all(test, feature = "rust-guests"))]
mod trace_spans;

pub use crate::execution_engine::instances::fixtures::InstanceExecution;

/// Serving import adapter specialized for execution's invocation scopes.
#[cfg(any(test, feature = "test-util"))]
pub use isoplane_sandbox::wasm_sandbox::testing::ServingPlatform as LivePlatform;

#[cfg(test)]
use isoplane_contracts::guest::{imports, status::TrapCode};
#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::testing::{GuestImport, PlatformServices};
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::fixtures::{guest_module, http};
    use isoplane_contracts::{guest::status::PollStatus, identity::InstanceId};
    use isoplane_sandbox::wasm_sandbox::{
        testing::{PrivateStore, StoreBackend},
        SandboxProfile, WasmSandbox,
    };

    use isoplane_contracts::guest::imports::IMPORTS;

    pub(super) struct Woken(pub(super) parking_lot::Mutex<Vec<InstanceId>>);

    impl crate::execution_engine::state::ReadySignal for Woken {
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
        let egress = isoplane_sandbox::wasm_sandbox::ConnectionSettings::system(
            isoplane_sandbox::wasm_sandbox::ConnectionLimits::uniform(1)
                .expect("connection limits"),
        )
        .expect("egress policy");
        reactor_bindings_with(egress, isoplane_contracts::config::Limits::default())
    }

    /// A reactor-backed context in dispatch 1, under `limits` and reaching
    /// what `egress` allows.
    pub(super) fn reactor_bindings_with(
        egress: isoplane_sandbox::wasm_sandbox::ConnectionSettings,
        limits: isoplane_contracts::config::Limits,
    ) -> (
        Arc<crate::execution_engine::state::scope::InstanceExecution>,
        Arc<Woken>,
    ) {
        let woken = Arc::new(Woken(parking_lot::Mutex::new(Vec::new())));
        let runtime = crate::execution_engine::operations::ServingOperations::for_test(
            Arc::new(
                isoplane_sandbox::wasm_sandbox::OperationServices::with_http(
                    egress,
                    Arc::new(crate::fakes::FakeFetcher::default()),
                ),
            ),
            Arc::new(crate::execution_engine::operations::PendingOperations::new(
                1 << 20,
            )),
            woken.clone(),
        );
        let context = crate::fakes::instance_on(InstanceId::fixture(7), limits, Some(runtime));
        context.begin_dispatch(0, 1);
        (Arc::new(context), woken)
    }

    #[tokio::test]
    async fn a_retired_dispatch_cannot_rebind_to_a_replacement_with_the_same_number() {
        let (owner, woken) = reactor_bindings();
        let first = owner.current();
        let id = first.id();
        assert!(owner.test_platform().test_context(&first).is_some());
        owner.end_dispatch(id);
        owner
            .test_runtime()
            .futures()
            .end_dispatch(owner.instance(), id.number());
        let second = owner.start_dispatch(50, id.number());
        assert!(owner.test_platform().test_context(&second).is_some());
        assert!(
            owner.test_platform().test_context(&first).is_none(),
            "a stale owner must not issue callbacks for its successor"
        );
        assert!(woken.0.lock().is_empty());
    }

    #[tokio::test]
    async fn a_full_dispatch_can_yield_to_itself_or_a_live_peer_without_charging_an_operation() {
        let (execution, woken) = reactor_bindings();
        let mut platform = execution.bindings();
        let owner = execution.instance();
        let table = execution.test_runtime().futures();
        let next = execution.start_dispatch(51, 2);
        let limit = execution
            .test_platform()
            .limits()
            .pending_futures_per_dispatch;
        for _ in 0..limit {
            table.alloc(owner, 2, "blocked", limit).unwrap();
        }
        let mut signal =
            |dispatch| platform.call_future(call("dispatch_ready", &[], [dispatch, 0, 0]));
        let current = signal(2);
        assert!(current.is_some());
        assert_eq!(signal(2), current);
        let peer = signal(1);
        assert!(peer.is_some());
        assert_ne!(current, peer);
        assert_eq!(signal(7), None, "an inactive target gets no wake");
        assert_eq!(*woken.0.lock(), [owner, owner]);
        assert_eq!(table.pending_total(owner), limit as usize);
        for (dispatch, id) in [(2, current), (1, peer)] {
            let result = table.take_ready(owner).unwrap();
            assert_eq!(
                (result.dispatch.number(), Some(result.operation)),
                (dispatch, id)
            );
        }
        assert!(table.take_ready(owner).is_none());
        let again = signal(next.id().number());
        assert!(again.is_some());
        assert_ne!(
            again, current,
            "taking a continuation frees the control slot"
        );
        table.release_instance(owner);
    }

    #[tokio::test]
    async fn revocation_cannot_reopen_background_work_or_the_disposed_operation_account() {
        use isoplane_sandbox::wasm_sandbox::{
            ControlSignal, OperationError, OperationKind, SignalResult,
        };
        let (execution, _) = reactor_bindings();
        let retained = execution.test_platform().test_retained();
        let old = execution.test_platform().test_context(&retained).unwrap();
        assert_eq!(
            old.callbacks().signal(ControlSignal::Background),
            SignalResult::BackgroundRequested
        );
        execution.test_platform().test_revoke();
        assert_eq!(
            old.callbacks().signal(ControlSignal::Background),
            SignalResult::Inactive
        );
        assert_eq!(
            old.callbacks().register(OperationKind::Socket),
            Err(OperationError::Cancelled)
        );
        assert!(
            execution.test_platform().test_context(&retained).is_none(),
            "retirement forbids minting a new operation owner"
        );
        assert!(execution
            .test_platform()
            .test_context(&execution.current())
            .is_none());
        assert!(!execution.background().has_work());
    }

    pub(super) fn ctx() -> Arc<InstanceExecution> {
        Arc::new(crate::fakes::instance_ctx(
            InstanceId::fixture(1),
            isoplane_contracts::config::Limits::default(),
        ))
    }

    pub(super) fn call<'a>(
        import: &'static str,
        payload: &'a [u8],
        scalars: [u64; 3],
    ) -> GuestImport<'a> {
        GuestImport {
            import: imports::lookup(import)
                .expect("declared fixture import")
                .operation,
            payload,
            scalars,
        }
    }

    #[test]
    fn every_out_buffer_import_is_routed_through_call_fill() {
        let mut b = ctx().bindings();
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

    fn linked_guest(c: &InstanceExecution, import: &str, body: &str) -> PrivateStore {
        let engine = WasmSandbox::new(SandboxProfile {
            pooling: false,
            max_memory_bytes: 2 * isoplane_contracts::guest::WASM_PAGE_SIZE as u64,
            ..Default::default()
        })
        .unwrap();
        let template = engine
            .load_template(&guest_module(import, "", body))
            .unwrap();
        engine
            .open_fixture(&template, Box::new(c.bindings()))
            .unwrap()
    }

    #[test]
    fn the_coarse_clock_reads_the_host_selected_slice_time() {
        let c = ctx();
        let mut guest = linked_guest(
            &c,
            r#"(import "isoplane" "clock_now_coarse" (func $clock (result i64)))"#,
            "(i64.store (i32.const 0) (call $clock)) (i64.const 0)",
        );
        let mut read_clock = || {
            let report = guest.dispatch(&http(1), Default::default());
            assert!(
                matches!(report.status, PollStatus::Done { .. }),
                "{report:?}"
            );
            u64::from_le_bytes(guest.memory()[..8].try_into().unwrap())
        };
        c.begin_dispatch(1_000, 1);
        assert_eq!(
            read_clock(),
            1_000,
            "the guest reads the selected slice clock"
        );
        assert_eq!(
            c.bindings().slice_clock_ms(),
            1_000,
            "and so do the bindings"
        );
        c.begin_slice(1_007, 1);
        assert_eq!(
            read_clock(),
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
        let mut b = c.bindings();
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
        let mut b = c.bindings();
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
        let mut b = c.bindings();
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
            InstanceId::fixture(1),
            isoplane_contracts::config::Limits::default(),
        ));
        let z = Arc::new(crate::fakes::instance_ctx(
            InstanceId::fixture(2),
            isoplane_contracts::config::Limits::default(),
        ));
        let mut ba = a.bindings();
        let mut bz = z.bindings();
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
        c.begin_dispatch(1_000, 1);
        let mut guest = linked_guest(
            &c,
            r#"(import "isoplane" "abort" (func $abort (param i32 i32)))"#,
            "(call $abort (i32.const 0) (i32.const 4)) (i64.const 0)",
        );
        guest.memory()[..4].copy_from_slice(b"boom");
        let report = guest.dispatch(&http(1), Default::default());
        assert_eq!(
            report.status,
            PollStatus::Trapped {
                code: TrapCode::Panic
            },
            "a guest abort is a panic trap"
        );
    }

    #[test]
    fn the_two_call_paths_do_not_accept_each_others_imports() {
        let c = ctx();
        let mut b = c.bindings();
        b.call_sync(call("http_fetch", &[], [0; 3]));
        assert_eq!(
            c.take_trap(),
            Some(TrapCode::Protocol),
            "a future import through the sync path is a protocol error"
        );
        assert_eq!(
            b.call_future(call("clock_now_coarse", &[], [0; 3])),
            None,
            "a sync import through the future path allocates nothing"
        );
        assert_eq!(
            c.take_trap(),
            Some(TrapCode::Protocol),
            "and is a protocol error"
        );
    }
}
