use std::sync::OnceLock;
use std::time::Instant;

#[cfg(any(test, feature = "test-util"))]
thread_local! {
    /// Thread-local so one test's injected fault is not another test's flake.
    static READS_BEFORE_FAILURE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    #[cfg(test)]
    static FAIL_INTERVAL_END: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(test)]
    static TEST_NOW_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-util"))]
fn clock_failure_forced() -> bool {
    READS_BEFORE_FAILURE.with(|reads| match reads.get() {
        None => false,
        Some(0) => true,
        Some(remaining) => {
            reads.set(Some(remaining - 1));
            false
        }
    })
}

/// Fail clock reads after a chosen number of successes on this worker.
/// The previous fault is restored even if the attempted turn unwinds.
#[cfg(any(test, feature = "test-util"))]
pub fn with_clock_failure<T>(after: usize, exercise: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            READS_BEFORE_FAILURE.set(self.0);
        }
    }
    let _restore = Restore(READS_BEFORE_FAILURE.replace(Some(after)));
    exercise()
}

#[cfg(test)]
pub(in crate::wasm_sandbox) fn at<T>(now: u64, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_NOW_NS.set(self.0);
        }
    }
    let _restore = Restore(TEST_NOW_NS.replace(Some(now)));
    run()
}

/// Monotonic nanoseconds from a process-local origin, or `None` on overflow.
/// Differences measure worker occupancy only when taken around active work.
#[inline]
pub fn try_occupancy_nanos() -> Option<u64> {
    #[cfg(any(test, feature = "test-util"))]
    if clock_failure_forced() {
        return None;
    }
    #[cfg(test)]
    if let Some(now) = TEST_NOW_NS.get() {
        return Some(now);
    }
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    u64::try_from(ORIGIN.get_or_init(Instant::now).elapsed().as_nanos()).ok()
}

/// End-point reading for a returned slice; an unavailable or regressing clock is incomplete.
#[inline]
pub(super) fn interval_occupancy_ns(start: u64) -> Option<u64> {
    #[cfg(test)]
    if FAIL_INTERVAL_END.get() {
        return None;
    }
    try_occupancy_nanos().and_then(|end| end.checked_sub(start))
}

#[derive(Debug, thiserror::Error)]
#[error("worker occupancy clock unavailable; guest execution cannot enforce its occupancy budget")]
pub(in crate::wasm_sandbox) struct OccupancyClockUnavailable;

/// Refuse execution when a budget check has no trustworthy clock reading.
#[inline]
pub(in crate::wasm_sandbox) fn occupancy_nanos() -> Result<u64, OccupancyClockUnavailable> {
    try_occupancy_nanos().ok_or(OccupancyClockUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm_sandbox::{
        platform::{GuestImport, PlatformServices},
        store::PrivateStore,
        RemainingBudget, SandboxProfile, WasmSandbox,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    struct ClockFault;

    impl ClockFault {
        fn after(reads: usize) -> Self {
            READS_BEFORE_FAILURE.with(|remaining| remaining.set(Some(reads)));
            Self
        }
    }

    impl Drop for ClockFault {
        fn drop(&mut self) {
            READS_BEFORE_FAILURE.with(|remaining| remaining.set(None));
            FAIL_INTERVAL_END.set(false);
            TEST_NOW_NS.set(None);
        }
    }

    struct DenyImports;

    impl PlatformServices for DenyImports {
        fn begin_slice(&mut self) {}
        fn end_slice(&mut self) {}
        fn call_future(
            &mut self,
            call: GuestImport<'_>,
        ) -> Option<isoplane_contracts::identity::OperationId> {
            panic!("clock fixture unexpectedly called {}", call.import);
        }

        fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
            panic!("clock fixture unexpectedly called {}", call.import);
        }

        fn slice_clock_ms(&self) -> u64 {
            0
        }
    }

    fn instance(imports: &str, initialize: &str) -> PrivateStore {
        instance_with_bindings(imports, initialize, Box::new(DenyImports))
    }

    fn instance_with_bindings(
        imports: &str,
        initialize: &str,
        bindings: Box<dyn PlatformServices>,
    ) -> PrivateStore {
        let engine = WasmSandbox::new(SandboxProfile {
            max_instances: 2,
            max_memory_bytes: 65536,
            guard_size_bytes: 65536,
            ..SandboxProfile::default()
        })
        .expect("the clock fixture engine must start");
        let wasm = wat::parse_str(format!(
            r#"(module
              {imports}
              (memory (export "memory") 1 1)
              (func (export "isoplane_alloc") (param i32 i32) (result i32) i32.const 1024)
              (func (export "isoplane_handle") (param i32 i32) (result i64) i64.const 0)
              (func (export "isoplane_wake") (param i64 i32 i32) (result i64) i64.const 0)
              (func (export "isoplane_initialize") (result i64) {initialize} i64.const 0))"#
        ))
        .expect("the clock fixture must assemble");
        let template = engine.load_template(&wasm).expect("the fixture must load");
        engine
            .open_fixture(&template, bindings)
            .expect("the fixture must activate")
    }

    #[test]
    fn synchronous_host_work_counts_as_occupancy_but_time_between_slices_does_not() {
        struct HostWork;
        impl PlatformServices for HostWork {
            fn begin_slice(&mut self) {}
            fn end_slice(&mut self) {}
            fn call_future(
                &mut self,
                _: GuestImport<'_>,
            ) -> Option<isoplane_contracts::identity::OperationId> {
                TEST_NOW_NS.set(Some(TEST_NOW_NS.get().expect("controlled clock") + 1_000));
                Some(1.into())
            }
            fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
                panic!("unexpected synchronous import {}", call.import);
            }
            fn slice_clock_ms(&self) -> u64 {
                0
            }
        }

        let _reset = ClockFault;
        TEST_NOW_NS.set(Some(100));
        let mut guest = instance_with_bindings(
            r#"(import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))"#,
            "i64.const 0 call $timer drop",
            Box::new(HostWork),
        );
        let first = guest.run_initialize(RemainingBudget::default());
        assert!(first.trap.is_none(), "{:?}", first.trap);
        assert_eq!(first.occupancy_ns, 1_000);
        TEST_NOW_NS.set(Some(1_000_000_000));
        let next = guest.run_initialize(RemainingBudget::default().after(first.occupancy_ns));
        assert!(next.trap.is_none(), "{:?}", next.trap);
        assert_eq!(next.occupancy_ns, 1_000);
    }

    #[test]
    fn controlled_occupancy_drives_real_guest_grace_exit_and_kill() {
        use crate::wasm_sandbox::{BudgetEnd, Completion};
        use std::sync::Arc;

        struct Advance {
            engine: Arc<OnceLock<wasmtime::Engine>>,
            elapsed_ns: u64,
            grace_calls: Arc<AtomicU64>,
        }
        impl PlatformServices for Advance {
            fn begin_slice(&mut self) {}
            fn end_slice(&mut self) {}
            fn call_future(
                &mut self,
                _: GuestImport<'_>,
            ) -> Option<isoplane_contracts::identity::OperationId> {
                TEST_NOW_NS.set(Some(100 + self.elapsed_ns));
                self.engine
                    .get()
                    .expect("engine installed before entry")
                    .increment_epoch();
                Some(1.into())
            }
            fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
                panic!("unexpected import {}", call.import)
            }
            fn slice_clock_ms(&self) -> u64 {
                0
            }
            fn enter_grace(&mut self) {
                self.grace_calls.fetch_add(1, Ordering::Relaxed);
            }
        }

        let _reset = ClockFault;
        let budget = RemainingBudget::default();
        for (elapsed_ns, completion, phase, grace_calls) in [
            (
                budget.budget_ns() + 1,
                Completion::BudgetExit,
                BudgetEnd::Exited,
                1,
            ),
            (
                budget.budget_ns() + budget.grace_ns() + 1,
                Completion::BudgetKill,
                BudgetEnd::Killed,
                0,
            ),
        ] {
            TEST_NOW_NS.set(Some(100));
            let engine = Arc::new(OnceLock::new());
            let observed_grace = Arc::new(AtomicU64::new(0));
            let mut guest = instance_with_bindings(
                r#"(import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))"#,
                // The host call moves the occupancy clock past B (or B+G); a
                // short loop then gives the epoch callback a check to land on
                // before the guest returns, as it would mid-computation.
                r#"i64.const 0 call $timer drop
                    (loop $work
                        (i32.store (i32.const 4) (i32.add (i32.load (i32.const 4)) (i32.const 1)))
                        (br_if $work (i32.lt_u (i32.load (i32.const 4)) (i32.const 1000))))
                    i32.const 0 i32.const 1 i32.store"#,
                Box::new(Advance {
                    engine: engine.clone(),
                    elapsed_ns,
                    grace_calls: observed_grace.clone(),
                }),
            );
            engine
                .set(guest.epoch_driver())
                .expect("install engine once");
            let outcome = guest.run_initialize(budget);
            assert_eq!(outcome.completion, completion, "{:?}", outcome.trap);
            assert_eq!(outcome.grace_end, Some(phase));
            assert_eq!(outcome.occupancy_ns, elapsed_ns);
            assert_eq!(observed_grace.load(Ordering::Relaxed), grace_calls);
            if phase == BudgetEnd::Exited {
                assert_eq!(guest.memory()[0], 1, "cooperative cleanup executed");
                assert!(!guest.discarded(), "an exit keeps the instance");
            } else {
                assert!(guest.discarded(), "a kill discards the instance");
            }
        }
    }

    #[test]
    fn an_unreadable_start_clock_refuses_guest_entry() {
        let mut guest = instance("", "i32.const 0 i32.const 1 i32.store");
        let _fault = ClockFault::after(0);
        let outcome = guest.run_initialize(RemainingBudget::default());
        assert_eq!(
            outcome.completion,
            crate::wasm_sandbox::Completion::Trapped,
            "guest entry needs a readable occupancy clock"
        );
        assert_eq!(
            guest.memory()[0],
            0,
            "the refused slice must not execute guest code"
        );
        assert_eq!(
            outcome.occupancy_measurement,
            crate::wasm_sandbox::Metering::NotExecuted,
            "start-clock refusal must distinguish no guest entry from an unmeasured slice"
        );
    }

    #[test]
    fn an_unreadable_epoch_clock_stops_a_guest_without_claiming_budget_exhaustion() {
        let mut guest = instance("", "(loop $spin br $spin)");
        let _fault = ClockFault::after(1);
        let outcome = guest.run_initialize(RemainingBudget {
            slice_wall_ms_cap: 10,
            ..RemainingBudget::default()
        });
        let trap = outcome.trap.expect("the unreadable epoch clock must trap");
        assert_eq!(
            outcome.completion,
            crate::wasm_sandbox::Completion::Trapped,
            "clock failure must end execution as a host fault"
        );
        assert_eq!(
            trap.kind,
            crate::wasm_sandbox::GuestTrap::ClockFailure,
            "a missing clock must preserve its typed host-fault reason"
        );
        assert!(
            guest.discarded(),
            "execution interrupted by a clock failure must be discarded"
        );
    }

    #[test]
    fn an_unreadable_end_clock_marks_the_returned_occupancy_floor_incomplete() {
        let mut guest = instance("", "i32.const 0 i32.const 1 i32.store");
        let _fault = ClockFault;
        FAIL_INTERVAL_END.set(true);
        let outcome = guest.run_initialize(RemainingBudget::default());
        assert_eq!(
            guest.memory()[0],
            1,
            "the end-clock fixture must actually execute guest code"
        );
        assert_eq!(
            outcome.occupancy_measurement,
            crate::wasm_sandbox::Metering::Incomplete,
            "an unavailable end reading must not certify a complete zero occupancy measurement"
        );
    }

    #[test]
    fn a_host_panic_releases_the_engine_watchdog_hot_count() {
        let mut guest = instance(
            r#"(import "isoplane" "clock_deadline_in" (func $timer (param i64) (result i64)))"#,
            "i64.const 0 call $timer drop",
        );
        let watchdog = guest.watchdog();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            guest.run_initialize(RemainingBudget::default())
        }));
        assert!(
            result.is_err(),
            "the real imported host call must exercise unwinding"
        );
        assert_eq!(watchdog.hot_count(), 0, "a caught host panic must not leave the engine watchdog believing guest execution is still hot");
    }
}
