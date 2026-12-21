use std::time::Instant;

use crate::wasm_sandbox::abi::MemoryExports;
use wasmtime::ResourceLimiter;

use crate::wasm_sandbox::platform::PlatformAbstractionLayer;
use crate::wasm_sandbox::SandboxProfile;

/// Why the engine terminated a dispatch. Recorded in the store rather than
/// inferred from the error chain, so classification is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kill {
    /// Worker occupancy passed B+G and the epoch callback trapped. An exit
    /// inside grace is the guest returning, and leaves a `grace_at_ns` record
    /// rather than an error.
    OccupancyHard,
    /// The independent elapsed-time backstop for one slice. Bypasses grace.
    Wall,
}

/// The occupancy budget state the epoch callback consults.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Meter {
    pub occupancy0_ns: u64,
    pub wall0: Option<Instant>,
    /// B. Crossing it enters grace.
    pub occupancy_budget_ns: u64,
    /// G. `occupancy_budget_ns + grace_ns` is the only deadline that traps.
    pub grace_ns: u64,
    /// Worker occupancy burned by earlier slices of the same dispatch; B and G are
    /// per dispatch, not per slice.
    pub spent_ns: u64,
    pub slice_wall_cap_ns: u64,
    /// How far to extend the epoch deadline at each check.
    pub check_ticks: u64,
}

impl Meter {
    #[inline]
    fn dispatch_occupancy_ns(&self, now_ns: u64) -> u64 {
        self.spent_ns
            .saturating_add(now_ns.saturating_sub(self.occupancy0_ns))
    }

    #[inline]
    fn hard_ns(&self) -> u64 {
        self.occupancy_budget_ns.saturating_add(self.grace_ns)
    }
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            occupancy0_ns: 0,
            wall0: None,
            occupancy_budget_ns: u64::MAX,
            grace_ns: 0,
            spent_ns: 0,
            slice_wall_cap_ns: u64::MAX,
            check_ticks: 1,
        }
    }
}

pub(crate) struct Limits {
    /// The ceiling linear memory may grow to outside initialization: the
    /// memory limit's ceiling, within the engine's capacity and the module's
    /// declared maximum.
    pub ceiling_bytes: usize,
    /// The memory limit the guest is told, so its runtime sizes itself for
    /// the limit rather than the ceiling above it.
    pub memory_limit_bytes: usize,
    /// Whether the guest is initializing, which grows only to the limit: the
    /// room past it is for dispatches to finish in, and what initialization
    /// leaves is every instance's starting point. Set from the bindings when
    /// the store is made: an instance bound for initialization never serves
    /// dispatches.
    pub initializing: bool,
    pub max_tables: usize,
    pub max_table_elements: usize,
    pub oom: bool,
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

pub(crate) struct StoreState {
    /// Detached when an evicted store retains only its mappings.
    platform: Option<PlatformAbstractionLayer>,
    memory: Option<MemoryExports>,
    /// The coarse clock, frozen for the slice. With no threads, no shared
    /// memory and no fine clock, the guest has no timing primitive to build a
    /// Spectre-class gadget on.
    pub clock_ms: u64,
    /// Wasm frames on this thread's native stack, from wasmtime's call hook.
    pub wasm_depth: i32,
    pub meter: Meter,
    pub kill: Option<Kill>,
    /// `Some(occupancy_ns)` once the dispatch crossed B and the host was told. A
    /// deferral on the unsafe-to-trap bit leaves it `None` so the next tick
    /// tries again.
    pub grace_at_ns: Option<u64>,
    /// The runtime layer's unsafe-to-trap bit. Grace entry defers while it is
    /// set; the hard deadline ignores it.
    #[cfg(feature = "rust-guests")]
    pub unsafe_to_trap: bool,
    pub limits: Limits,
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

    pub(crate) fn unbound(cfg: &SandboxProfile, memory_limit: u64) -> Self {
        let mut limits = Limits::new(cfg);
        limits.ceiling_bytes = isoplane_contracts::config::memory_ceiling_bytes(memory_limit)
            .min(cfg.max_memory_bytes) as usize;
        limits.memory_limit_bytes = memory_limit.min(cfg.max_memory_bytes) as usize;
        Self {
            platform: None,
            memory: None,
            clock_ms: 0,
            wasm_depth: 0,
            meter: Meter::default(),
            kill: None,
            grace_at_ns: None,
            #[cfg(feature = "rust-guests")]
            unsafe_to_trap: false,
            limits,
        }
    }

    pub(crate) fn check_occupancy(&mut self, now_ns: u64) -> Result<(), BudgetExceeded> {
        let occupancy_ns = self.meter.dispatch_occupancy_ns(now_ns);
        if occupancy_ns >= self.meter.hard_ns() {
            self.kill.get_or_insert(Kill::OccupancyHard);
            return Err(BudgetExceeded {
                occupancy_ns,
                budget_ns: self.meter.occupancy_budget_ns,
                grace_ns: self.meter.grace_ns,
            });
        }
        let grace_is_due =
            occupancy_ns >= self.meter.occupancy_budget_ns && self.grace_at_ns.is_none();
        #[cfg(feature = "rust-guests")]
        let grace_is_due = grace_is_due && !self.unsafe_to_trap;
        if grace_is_due {
            if let Some(bindings) = self.platform.as_mut() {
                bindings.enter_grace();
                self.grace_at_ns = Some(occupancy_ns);
            }
        }
        Ok(())
    }

    pub(crate) fn begin_slice(&mut self, clock_ms: u64, meter: Meter) {
        self.clock_ms = clock_ms;
        self.meter = meter;
        self.kill = None;
        self.grace_at_ns = None;
        // The bit describes the runtime layer's current critical section; a
        // slice that ended inside one ended by trapping.
        #[cfg(feature = "rust-guests")]
        {
            self.unsafe_to_trap = false;
        }
        self.limits.oom = false;
    }

    pub(in crate::wasm_sandbox) fn platform(&self) -> Option<&PlatformAbstractionLayer> {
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

/// The kill, raised when an epoch callback observes B+G or more. The message
/// names both numbers so a tenant can tell "my code is slow" from "my code
/// cannot be interrupted".
#[derive(Debug, thiserror::Error)]
#[error(
    "occupancy budget exceeded: {occupancy_ns} ns of worker occupancy against a {budget_ns} ns budget \
     (+{grace_ns} ns grace); the dispatch was still executing when the hard deadline was checked and was \
     terminated without unwinding"
)]
pub(crate) struct BudgetExceeded {
    pub occupancy_ns: u64,
    pub budget_ns: u64,
    pub grace_ns: u64,
}

#[derive(Debug, thiserror::Error)]
#[error("wall-clock backstop tripped after {wall_ns} ns")]
pub(crate) struct WallCapExceeded {
    pub wall_ns: u64,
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
        state.meter = Meter {
            occupancy0_ns: 1_000,
            occupancy_budget_ns: 100,
            grace_ns: 20,
            spent_ns: 30,
            ..Meter::default()
        };
        (state, calls)
    }

    #[test]
    fn prior_slices_count_toward_grace_and_grace_is_delivered_once() {
        let (mut state, calls) = state();
        state.check_occupancy(1_069).expect("below budget");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        state.check_occupancy(1_070).expect("budget enters grace");
        state.check_occupancy(1_089).expect("still in grace");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(state.grace_at_ns, Some(100));
        let error = state.check_occupancy(1_090).expect_err("hard deadline");
        assert_eq!(error.occupancy_ns, 120);
        assert_eq!(state.kill, Some(Kill::OccupancyHard));
    }

    #[test]
    fn unsafe_runtime_work_defers_grace_but_cannot_defer_the_hard_kill() {
        let (mut state, calls) = state();
        state.unsafe_to_trap = true;
        state.check_occupancy(1_070).expect("grace defers");
        assert_eq!(state.grace_at_ns, None);
        state
            .check_occupancy(1_090)
            .expect_err("pinned bit cannot prevent kill");
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(state.kill, Some(Kill::OccupancyHard));
    }

    #[test]
    fn clearing_the_unsafe_bit_allows_the_next_check_to_deliver_grace() {
        let (mut state, calls) = state();
        state.unsafe_to_trap = true;
        state.check_occupancy(1_070).expect("grace defers");
        state.unsafe_to_trap = false;
        state.check_occupancy(1_071).expect("grace can now enter");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(state.grace_at_ns, Some(101));
    }

    #[test]
    fn a_delayed_check_can_skip_grace_without_granting_a_fresh_budget() {
        let (mut state, calls) = state();
        let error = state
            .check_occupancy(10_000)
            .expect_err("late check still enforces budget");
        assert_eq!(error.occupancy_ns, 9_030);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(state.kill, Some(Kill::OccupancyHard));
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
            let m = ctx.data().meter;
            ctx.data_mut()
                .check_occupancy(crate::wasm_sandbox::entry::clock::occupancy_nanos()?)?;

            if let Some(w) = m.wall0 {
                let wall = w.elapsed().as_nanos() as u64;
                if wall >= m.slice_wall_cap_ns {
                    ctx.data_mut().kill.get_or_insert(Kill::Wall);
                    return Err(WallCapExceeded { wall_ns: wall }.into());
                }
            }
            Ok(UpdateDeadline::Continue(m.check_ticks))
        });

        // With epoch interruption on, a store starts with an expired deadline.
        store.set_epoch_deadline(u64::MAX / 2);

        store
    }
}
