use super::CallEvidence;
use crate::wasm_sandbox::{
    abi::{GuestFailure, GuestTrap, MemoryExports},
    api::Interruption,
    entry::SliceMeter,
    platform::PlatformAbstractionLayer,
    SandboxProfile,
};
use wasmtime::ResourceLimiter;

struct Limits {
    /// The ceiling linear memory may grow to outside initialization: the
    /// memory limit's ceiling, within the engine's capacity and the module's
    /// declared maximum.
    ceiling_bytes: usize,
    /// The memory limit the guest is told, so its runtime sizes itself for
    /// the limit rather than the ceiling above it.
    memory_limit_bytes: usize,
    /// Whether the guest is initializing, which grows only to the limit: the
    /// room past it is for dispatches to finish in, and what initialization
    /// leaves is every instance's starting point. Set from the bindings when
    /// the store is made: an instance bound for initialization never serves
    /// dispatches.
    initializing: bool,
    max_tables: usize,
    max_table_elements: usize,
    oom: bool,
}

impl Limits {
    fn new(cfg: &SandboxProfile) -> Self {
        Self {
            ceiling_bytes: cfg.max_memory_bytes as usize,
            memory_limit_bytes: cfg.max_memory_bytes as usize,
            initializing: false,
            max_tables: cfg.max_tables_per_module as usize,
            max_table_elements: cfg.table_elements,
            oom: false,
        }
    }
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if let Some(maximum) = maximum {
            self.ceiling_bytes = self.ceiling_bytes.min(maximum);
            self.memory_limit_bytes = self.memory_limit_bytes.min(maximum);
        }
        let cap = if self.initializing {
            self.memory_limit_bytes
        } else {
            self.ceiling_bytes
        };
        let ok = desired <= cap;
        if !ok {
            // `memory.grow` returns -1 rather than trapping, so the fault
            // surfaces later; remembered so it classifies as `OutOfMemory`.
            self.oom = true;
        }
        Ok(ok)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= self.max_table_elements)
    }

    fn memories(&self) -> usize {
        1
    }
    fn tables(&self) -> usize {
        self.max_tables
    }
    fn instances(&self) -> usize {
        1
    }
}

pub(in crate::wasm_sandbox) struct StoreState {
    /// Detached when an evicted store retains only its mappings.
    platform: Option<PlatformAbstractionLayer>,
    memory: Option<MemoryExports>,
    /// The coarse clock, frozen for the slice. With no threads, no shared
    /// memory and no fine clock, the guest has no timing primitive to build a
    /// Spectre-class gadget on.
    clock_ms: u64,
    /// Wasm frames on this thread's native stack, from wasmtime's call hook.
    wasm_depth: i32,
    meter: Option<SliceMeter>,
    limits: Limits,
}

impl StoreState {
    pub(in crate::wasm_sandbox) fn with_platform(
        bindings: PlatformAbstractionLayer,
        cfg: &SandboxProfile,
    ) -> Self {
        let memory_limit = bindings
            .memory_limit_bytes()
            .unwrap_or(cfg.max_memory_bytes);
        let mut state = Self::unbound(cfg, memory_limit);
        state.limits.initializing = bindings.is_init_sandbox();
        state.platform = Some(bindings);
        state
    }

    pub(in crate::wasm_sandbox) fn verification(cfg: &SandboxProfile, memory_limit: u64) -> Self {
        let mut state = Self::unbound(cfg, memory_limit);
        state.limits.initializing = true;
        state
    }

    pub(in crate::wasm_sandbox) fn unbound(cfg: &SandboxProfile, memory_limit: u64) -> Self {
        let mut limits = Limits::new(cfg);
        limits.ceiling_bytes = isoplane_contracts::config::memory_ceiling_bytes(memory_limit)
            .min(cfg.max_memory_bytes) as usize;
        limits.memory_limit_bytes = memory_limit.min(cfg.max_memory_bytes) as usize;
        Self {
            platform: None,
            memory: None,
            clock_ms: 0,
            wasm_depth: 0,
            meter: None,
            limits,
        }
    }

    pub(super) fn idle(&self) -> bool {
        self.wasm_depth == 0
    }

    pub(super) fn begin_call(&mut self) -> Result<u64, GuestFailure> {
        if !self.idle() {
            return Err(GuestFailure {
                kind: GuestTrap::Reentrant,
                message: format!(
                    "entry with {} guest frames still on the stack",
                    self.wasm_depth
                ),
            });
        }
        let platform = self.platform.as_mut().ok_or_else(|| GuestFailure {
            kind: GuestTrap::Discarded,
            message: "unbound store".into(),
        })?;
        Ok(platform.begin_slice())
    }

    pub(super) fn begin_slice(&mut self, clock_ms: u64, meter: SliceMeter) {
        self.clock_ms = clock_ms;
        self.meter = Some(meter);
        self.limits.oom = false;
    }

    fn check_deadline(&mut self, now_ns: u64) -> Result<(), Interruption> {
        if let (Some(meter), Some(host)) = (&mut self.meter, &mut self.platform) {
            meter.check(now_ns, || host.enter_grace())?;
        }
        Ok(())
    }

    pub(super) fn disarm(&mut self, memory_bytes: u64, storage_failed: bool) -> CallEvidence {
        let meter = self.meter.take().expect("the active call owns the meter");
        CallEvidence {
            interruption: meter.interruption(),
            entered_grace: meter.grace_at_ns().is_some(),
            growth_refused: self.limits.oom,
            memory_bytes,
            storage_failed,
        }
    }

    pub(super) fn end_call(&mut self, request_grace: bool) -> Option<&'static str> {
        let host = self.platform.as_mut()?;
        let violation = host.violation();
        if request_grace {
            host.enter_grace();
        }
        host.end_slice();
        violation
    }

    pub(in crate::wasm_sandbox) fn clock_ms(&self) -> u64 {
        self.clock_ms
    }

    pub(in crate::wasm_sandbox) fn advance_clock(&mut self, ms: u64) {
        self.clock_ms = self.clock_ms.max(ms);
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn defer_grace(&mut self, deferred: bool) {
        if let Some(meter) = &mut self.meter {
            meter.defer_grace(deferred);
        }
    }

    pub(in crate::wasm_sandbox) fn memory_limit_bytes(&self) -> usize {
        self.limits.memory_limit_bytes
    }

    #[cfg(target_os = "linux")]
    pub(in crate::wasm_sandbox) fn growth_ceiling_bytes(&self) -> usize {
        self.limits.ceiling_bytes
    }

    pub(super) fn platform(&self) -> Option<&PlatformAbstractionLayer> {
        self.platform.as_ref()
    }

    pub(in crate::wasm_sandbox) fn platform_mut(
        &mut self,
    ) -> Option<&mut PlatformAbstractionLayer> {
        self.platform.as_mut()
    }

    pub(in crate::wasm_sandbox) fn bind_memory(&mut self, memory: MemoryExports) {
        self.memory = Some(memory);
    }

    pub(in crate::wasm_sandbox) fn memory_exports(&self) -> Option<&MemoryExports> {
        self.memory.as_ref()
    }

    /// Replacing the platform keeps the instance's exports and cannot
    /// increase either memory ceiling of the retained mapping.
    pub(in crate::wasm_sandbox) fn rebind(
        &mut self,
        mut data: Self,
        footprint: usize,
    ) -> anyhow::Result<()> {
        let retained = &self.limits;
        data.limits.ceiling_bytes = data.limits.ceiling_bytes.min(retained.ceiling_bytes);
        data.limits.memory_limit_bytes = data
            .limits
            .memory_limit_bytes
            .min(retained.memory_limit_bytes);
        anyhow::ensure!(
            footprint <= data.limits.memory_limit_bytes,
            "retained memory exceeds the instance's memory limit"
        );
        data.memory = self.memory.take();
        *self = data;
        Ok(())
    }

    pub(super) fn detach(&mut self) -> Option<PlatformAbstractionLayer> {
        self.platform.take()
    }
}

#[cfg(test)]
mod resource_limit_tests {
    use super::*;

    #[test]
    fn table_growth_obeys_the_same_limit_in_both_allocator_modes() {
        let wasm = wat::parse_str("(module (table 2 funcref) (func (export \"grow\") (result i32) ref.null func i32.const 1 table.grow))").expect("table growth fixture must assemble");
        for pooling in [false, true] {
            for (table_elements, expected) in [(2, -1), (3, 2)] {
                let config = SandboxProfile {
                    pooling,
                    table_elements,
                    max_instances: 2,
                    max_memory_bytes: 65536,
                    ..Default::default()
                };
                let engine = crate::wasm_sandbox::admission::profile::build_engine(&config)
                    .expect("table policy must configure");
                let module =
                    wasmtime::Module::new(&engine, &wasm).expect("table fixture must compile");
                let mut store = wasmtime::Store::new(&engine, Limits::new(&config));
                store.limiter(|limits| limits);
                store.set_epoch_deadline(u64::MAX);
                let instance = wasmtime::Instance::new(&mut store, &module, &[])
                    .expect("initial table must fit");
                let grow = instance
                    .get_typed_func::<(), i32>(&mut store, "grow")
                    .expect("fixture exports growth");
                assert_eq!(
                    grow.call(&mut store, ())
                        .expect("growth refusal returns minus one"),
                    expected,
                    "configured table growth must be enforced with pooling={pooling}"
                );
            }
        }
    }
}

#[cfg(test)]
mod occupancy_tests {
    use super::*;
    use crate::wasm_sandbox::{filesystem::GuestFileSystem, GuestImport, PlatformServices};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    struct GraceCalls(Arc<AtomicUsize>);

    impl PlatformServices for GraceCalls {
        fn begin_slice(&mut self) {}
        fn end_slice(&mut self) {}
        fn call_future(
            &mut self,
            _: GuestImport<'_>,
        ) -> Option<isoplane_contracts::identity::OperationId> {
            panic!("budget checks do not call guest imports")
        }
        fn call_sync(&mut self, _: GuestImport<'_>) -> i64 {
            panic!("budget checks do not call guest imports")
        }
        fn slice_clock_ms(&self) -> u64 {
            0
        }
        fn enter_grace(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    // The test intervals give a 10 ms allowance and the real 2 ms grace floor.
    const UNIT: u64 = 100_000;

    fn state() -> (StoreState, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let cfg = SandboxProfile::default();
        let platform = PlatformAbstractionLayer::bind(
            crate::wasm_sandbox::platform::Services::Fixture(Box::new(GraceCalls(calls.clone()))),
            GuestFileSystem::platform(&cfg.platform_files),
            &Default::default(),
        )
        .unwrap();
        let mut state = StoreState::with_platform(platform, &cfg);
        let budget = crate::wasm_sandbox::RemainingBudget {
            occupancy_ms: 10,
            spent_ns: 30 * UNIT,
            ..Default::default()
        };
        state.begin_slice(
            0,
            SliceMeter::new(1_000 * UNIT, std::time::Instant::now(), budget),
        );
        (state, calls)
    }

    #[test]
    fn prior_slices_count_toward_grace_and_grace_is_delivered_once() {
        let (mut state, calls) = state();
        state.check_deadline(1_069 * UNIT).expect("below budget");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        state
            .check_deadline(1_070 * UNIT)
            .expect("budget enters grace");
        state.check_deadline(1_089 * UNIT).expect("still in grace");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            state.meter.as_ref().unwrap().grace_at_ns(),
            Some(100 * UNIT)
        );
        let error = state
            .check_deadline(1_090 * UNIT)
            .expect_err("hard deadline");
        let Interruption::Occupancy { occupancy_ns, .. } = error else {
            panic!("expected the occupancy deadline");
        };
        assert_eq!(occupancy_ns, 120 * UNIT);
        assert!(matches!(
            state.meter.as_ref().unwrap().interruption(),
            Some(Interruption::Occupancy { .. })
        ));
    }

    #[test]
    fn unsafe_runtime_work_defers_grace_but_cannot_defer_the_hard_kill() {
        let (mut state, calls) = state();
        state.defer_grace(true);
        state.check_deadline(1_070 * UNIT).expect("grace defers");
        assert_eq!(state.meter.as_ref().unwrap().grace_at_ns(), None);
        state
            .check_deadline(1_090 * UNIT)
            .expect_err("pinned bit cannot prevent kill");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(matches!(
            state.meter.as_ref().unwrap().interruption(),
            Some(Interruption::Occupancy { .. })
        ));
    }

    #[test]
    fn clearing_the_unsafe_bit_allows_the_next_check_to_deliver_grace() {
        let (mut state, calls) = state();
        state.defer_grace(true);
        state.check_deadline(1_070 * UNIT).expect("grace defers");
        state.defer_grace(false);
        state
            .check_deadline(1_071 * UNIT)
            .expect("grace can now enter");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            state.meter.as_ref().unwrap().grace_at_ns(),
            Some(101 * UNIT)
        );
    }

    #[test]
    fn a_delayed_check_can_skip_grace_without_granting_a_fresh_budget() {
        let (mut state, calls) = state();
        let error = state
            .check_deadline(10_000 * UNIT)
            .expect_err("late check still enforces budget");
        let Interruption::Occupancy { occupancy_ns, .. } = error else {
            panic!("expected the occupancy deadline");
        };
        assert_eq!(occupancy_ns, 9_030 * UNIT);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(matches!(
            state.meter.as_ref().unwrap().interruption(),
            Some(Interruption::Occupancy { .. })
        ));
    }
}

impl StoreState {
    /// Install the same depth counter, limiter and time accounting on
    /// fresh, reserved and preparation stores before instantiation.
    pub(in crate::wasm_sandbox) fn attach(
        self,
        engine: &wasmtime::Engine,
    ) -> wasmtime::Store<Self> {
        use wasmtime::{CallHook, Store, UpdateDeadline};
        let mut store = Store::new(engine, self);
        store.limiter(|d| &mut d.limits);

        // The depth behind `is_parked` comes from wasmtime's own transition hook,
        // so it reflects the engine's view of the native stack rather than this
        // crate's bookkeeping around a call.
        store.call_hook(|mut ctx, hook| {
            let d = ctx.data_mut();
            match hook {
                CallHook::CallingWasm => d.wasm_depth += 1,
                CallHook::ReturningFromWasm => d.wasm_depth -= 1,
                _ => {}
            }
            Ok(())
        });

        // Epochs request a best-effort check; the monotonic meter determines usage.
        store.epoch_deadline_callback(|mut ctx| {
            ctx.data_mut()
                .check_deadline(crate::wasm_sandbox::entry::clock::occupancy_nanos()?)?;
            Ok(UpdateDeadline::Continue(1))
        });

        // With epoch interruption on, a store starts with an expired deadline.
        store.set_epoch_deadline(u64::MAX / 2);

        store
    }
}
