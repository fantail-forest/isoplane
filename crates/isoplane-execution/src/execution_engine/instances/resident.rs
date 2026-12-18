use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use super::InstanceLease;
use crate::execution_engine::state::scope::InstanceExecution;
use isoplane_contracts::identity::{InstanceId, Revision};

/// Lifecycle state shared with the host interface.
pub(in crate::execution_engine) use isoplane_contracts::config::LifecycleTier;

use isoplane_sandbox::wasm_sandbox::{ExecutionControl, InstanceStore};

type DeferredWake = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Execution {
    owned: bool,
    deferred_wake: Option<DeferredWake>,
}

/// Exclusive turn ownership extends through settlement. A sandbox permit
/// borrows this guard, so it must be released before the next turn can run.
pub(in crate::execution_engine) struct Exclusive<'a> {
    slot: &'a Arc<ResidentInstance>,
}

impl InstanceLease<Exclusive<'_>> {
    pub(super) fn resident(&self) -> &Arc<ResidentInstance> {
        self.0.slot
    }

    pub(in crate::execution_engine) fn id(&self) -> InstanceId {
        self.0.slot.id()
    }

    pub(in crate::execution_engine) fn wake_handle(&self) -> WakeHandle {
        self.0.slot.wake_handle()
    }

    pub(in crate::execution_engine) fn wakes(
        &self,
    ) -> &crate::execution_engine::scheduling::WakeState {
        &self.0.slot.wakes
    }

    /// Install the background scope only after idle eligibility, store
    /// ownership and recovery of the accounting owner are established.
    pub(in crate::execution_engine) fn start_background(&self) {
        self.0.slot.scopes.start_background();
    }

    pub(in crate::execution_engine) fn report_background(&self) {
        self.0.slot.scopes.report_background();
    }

    /// Scheduling more work is meaningful only if settlement kept the store.
    pub(in crate::execution_engine) fn can_continue(&self) -> bool {
        self.0.slot.state() != LifecycleTier::Discarded
    }

    pub(in crate::execution_engine) fn background(
        &self,
    ) -> &Arc<crate::execution_engine::background::BackgroundWork> {
        self.0.slot.background()
    }

    pub(in crate::execution_engine) fn store(&self) -> &InstanceStore {
        &self.resident().store
    }
}

impl Drop for Exclusive<'_> {
    fn drop(&mut self) {
        let slot = self.slot;
        let wake = {
            let mut state = slot.execution.lock();
            state.owned = false;
            state.deferred_wake.take()
        };
        slot.execution_available.notify_one();
        if let Some(enqueue) = wake {
            enqueue();
        }
    }
}

/// A live notification can reserve a visit or defer it behind the current
/// turn. Its holder can never obtain the resident or touch guest state.
/// Only a claimed ExecutionLease grants access to the sandbox store.
#[derive(Clone)]
pub(in crate::execution_engine) struct WakeHandle(Arc<ResidentInstance>);

impl WakeHandle {
    pub(in crate::execution_engine) fn id(&self) -> InstanceId {
        self.0.id()
    }

    pub(in crate::execution_engine) fn revision(&self) -> &Revision {
        self.0.revision()
    }

    pub(in crate::execution_engine) fn tenant(&self) -> &str {
        self.0.tenant()
    }

    pub(in crate::execution_engine) fn dispatch_id(&self) -> u64 {
        self.0.scopes.dispatch_id()
    }

    pub(in crate::execution_engine) fn wakes(
        &self,
    ) -> &crate::execution_engine::scheduling::WakeState {
        &self.0.wakes
    }

    pub(in crate::execution_engine) fn observe_queue(&self) {
        self.0.background().observe_queue();
    }

    pub(in crate::execution_engine) async fn available(&self) {
        isoplane_sandbox::wasm_sandbox::WasmSandbox::available(&self.0.store).await
    }

    /// Holds the reserved notification off the worker lanes until the owner releases the slot.
    pub(in crate::execution_engine) fn enqueue_when_idle(
        &self,
        enqueue: impl FnOnce() + Send + 'static,
    ) {
        let mut state = self.0.execution.lock();
        if state.owned {
            state.deferred_wake = Some(Box::new(enqueue));
        } else {
            drop(state);
            enqueue();
        }
    }

    /// Couples a failed acquisition to the owner's unlock so neither can miss the handoff.
    pub(in crate::execution_engine) fn claim_wake(
        &self,
        enqueue: impl FnOnce() + Send + 'static,
    ) -> Option<InstanceLease<Exclusive<'_>>> {
        let mut state = self.0.execution.lock();
        if state.owned {
            state.deferred_wake = Some(Box::new(enqueue));
            return None;
        }
        state.owned = true;
        Some(InstanceLease(Exclusive { slot: &self.0 }))
    }
}

pub struct ResidentInstance {
    scopes: Arc<InstanceExecution>,
    store: InstanceStore,
    pub(super) idle: Arc<super::IdleDeadline>,
    execution: Mutex<Execution>,
    execution_available: parking_lot::Condvar,
    wakes: crate::execution_engine::scheduling::WakeState,

    last_used_ms: AtomicU64,
    /// Set once the instance's memory has passed its limit: it takes no new
    /// dispatches and is discarded when its last one ends.
    retiring: std::sync::atomic::AtomicBool,
}

impl ResidentInstance {
    #[cfg(test)]
    pub(in crate::execution_engine) fn fixture(
        scopes: Arc<InstanceExecution>,
        store: InstanceStore,
    ) -> Self {
        let idle = scopes.background().test_deadline();
        Self::new(scopes, store, idle)
    }

    pub(super) fn new(
        scopes: Arc<InstanceExecution>,
        store: InstanceStore,
        idle: Arc<super::IdleDeadline>,
    ) -> Self {
        Self {
            scopes,
            store,
            idle,
            execution: Mutex::default(),
            execution_available: parking_lot::Condvar::new(),
            wakes: Default::default(),

            last_used_ms: AtomicU64::new(0),
            retiring: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn id(&self) -> InstanceId {
        self.scopes.instance()
    }

    pub(in crate::execution_engine) fn revision(&self) -> &Revision {
        self.scopes.platform().revision()
    }

    pub(in crate::execution_engine) fn tenant(&self) -> &str {
        self.scopes.platform().tenant()
    }

    pub(super) fn memory_limit(&self) -> u64 {
        self.scopes.platform().limits().instance_memory_max
    }

    pub(in crate::execution_engine) fn scopes(&self) -> &InstanceExecution {
        &self.scopes
    }

    pub(in crate::execution_engine) fn background(
        &self,
    ) -> &Arc<crate::execution_engine::background::BackgroundWork> {
        self.scopes.background()
    }

    /// Integration fixtures may retain a context after the resident leaves.
    #[cfg(any(test, feature = "test-util"))]
    pub fn test_context(&self) -> &Arc<InstanceExecution> {
        &self.scopes
    }

    pub(in crate::execution_engine) fn wake_handle(self: &Arc<Self>) -> WakeHandle {
        WakeHandle(self.clone())
    }

    /// Serializes a dispatch slice with its settlement and pool release, so
    /// a queued wake cannot enter between a guest return and its release.
    pub(in crate::execution_engine) fn lock_execution(
        self: &Arc<Self>,
    ) -> InstanceLease<Exclusive<'_>> {
        let mut state = self.execution.lock();
        self.execution_available
            .wait_while(&mut state, |state| state.owned);
        state.owned = true;
        InstanceLease(Exclusive { slot: self })
    }

    /// Acquires idle lifecycle ownership without waiting for a running dispatch.
    pub(in crate::execution_engine) fn try_lock_execution(
        self: &Arc<Self>,
    ) -> Option<InstanceLease<Exclusive<'_>>> {
        let mut state = self.execution.lock();
        if state.owned {
            return None;
        }
        state.owned = true;
        Some(InstanceLease(Exclusive { slot: self }))
    }

    pub(in crate::execution_engine) fn idle_expired(&self) -> bool {
        self.idle.expired(self.background().now())
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn idle_stop_at(&self) -> Option<tokio::time::Instant> {
        self.idle.stop_at()
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn hold_store(
        &self,
    ) -> isoplane_sandbox::wasm_sandbox::SlicePermit<'_> {
        isoplane_sandbox::wasm_sandbox::WasmSandbox::claim(&self.store)
            .expect("the test must be able to hold the resident store busy")
    }

    pub(super) fn memory_bytes(&self) -> u64 {
        self.store.memory_len() as u64
    }

    pub(super) fn observe(
        &self,
        metrics: &crate::execution_engine::accounting::statistics::ExecutionMetrics,
    ) {
        self.store.observe_residence(metrics.population());
    }

    /// Last store transition, for the instance manager.
    pub fn state(&self) -> LifecycleTier {
        self.store.state()
    }

    /// Most recent request arrival.
    pub fn last_used_ms(&self) -> u64 {
        self.last_used_ms.load(Ordering::Relaxed)
    }

    /// Uses the last empty-stack reading; admitted work may still grow memory.
    pub(in crate::execution_engine) fn below_memory_limit(&self) -> bool {
        self.memory_bytes() < self.memory_limit()
    }

    /// Retires the instance; true if it was not already retiring.
    pub(super) fn retire(&self) -> bool {
        !self.retiring.swap(true, Ordering::Relaxed)
    }

    pub fn is_retiring(&self) -> bool {
        self.retiring.load(Ordering::Relaxed)
    }

    /// Number of empty-stack boundaries; changes even without new request demand.
    pub fn parks(&self) -> u64 {
        self.store.parks()
    }

    /// Records demand from requests without treating other dispatches as demand.
    pub(in crate::execution_engine) fn record_dispatch(
        &self,
        record: &isoplane_contracts::guest::DispatchRecord,
    ) {
        match record.kind {
            isoplane_contracts::guest::DispatchKind::Http(_) => {
                self.last_used_ms
                    .fetch_max(record.now_ms, Ordering::Relaxed);
            }
            isoplane_contracts::guest::DispatchKind::Background => {}
        }
    }

    fn refused(&self, from: LifecycleTier, to: LifecycleTier) -> TransitionError {
        TransitionError {
            instance: self.id(),
            from,
            to,
        }
    }

    /// Record a park once the worker has returned the sandbox permit.
    pub fn park(&self) -> Result<(), TransitionError> {
        self.store
            .park()
            .map_err(|from| self.refused(from, LifecycleTier::Parked))
    }

    pub fn discard(&self) {
        self.idle.cancel();
        self.store.discard()
    }
}

/// A lifecycle transition the slot refused; the slot is unchanged. A call
/// in flight refuses from [`LifecycleTier::Hot`], the tier entering it set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionError {
    /// The instance that refused.
    pub instance: InstanceId,
    /// The tier the instance was in.
    pub from: LifecycleTier,
    /// The tier that was asked for.
    pub to: LifecycleTier,
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { instance, from, to } = self;
        write!(f, "instance {instance} cannot become {to} from {from}")
    }
}

impl std::error::Error for TransitionError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::instances::idle::FixturePool;
    use crate::fakes::{FakeActivator, FakeBehaviour};
    use isoplane_sandbox::wasm_sandbox::{EntryError, WasmSandbox};

    fn ctx_for(id: InstanceId) -> Arc<InstanceExecution> {
        Arc::new(crate::fakes::instance_ctx(
            id,
            isoplane_contracts::config::Limits::default(),
        ))
    }

    fn pool() -> FixturePool {
        FixturePool::new(Arc::new(FakeActivator::new(FakeBehaviour::default())), 16)
    }

    fn pollable(slot: &ResidentInstance) -> isoplane_contracts::guest::native_io::ResourceHandle {
        use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;
        let mut bindings =
            crate::execution_engine::state::scope::LivePlatform::new(slot.test_context().clone());
        match bindings
            .native_io(isoplane_contracts::guest::native_io::Request::Timer(
                isoplane_contracts::guest::native_io::DurationNanos(0),
            ))
            .expect("the slot must allocate an instance-owned pollable")
        {
            isoplane_contracts::guest::native_io::Response::Handle(handle) => handle,
            response => panic!("pollable allocation returned an unexpected result: {response:?}"),
        }
    }

    fn assert_pollable_released(
        slot: &ResidentInstance,
        handle: isoplane_contracts::guest::native_io::ResourceHandle,
    ) {
        use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;
        let mut bindings =
            crate::execution_engine::state::scope::LivePlatform::new(slot.test_context().clone());
        assert!(
            matches!(bindings.native_io(isoplane_contracts::guest::native_io::Request::Ready(handle)),
            Err(isoplane_contracts::guest::native_io::Error::InvalidHandle(received)) if received == handle),
            "a released slot must not retain a previous native pollable handle"
        );
    }

    #[test]
    fn discarding_a_slot_releases_native_resources_even_while_its_context_is_retained() {
        let pool = pool();
        let (slot, _) = pool.acquire(ctx_for).expect("the slot must activate");
        let handle = pollable(&slot);
        slot.discard();
        assert_pollable_released(&slot, handle);
    }

    /// A slot in `tier`. A Hot one is returned Parked: only the guard its
    /// caller takes by entering it keeps it Hot.
    fn slot_in(pool: &FixturePool, tier: LifecycleTier) -> Arc<ResidentInstance> {
        let (slot, _) = pool.acquire(ctx_for).expect("acquire");
        match tier {
            LifecycleTier::Parked | LifecycleTier::Hot => {}
            LifecycleTier::Discarded => slot.discard(),
        }
        slot
    }

    #[test]
    fn parking_is_refused_while_a_call_holds_the_instance() {
        let pool = pool();
        let slot = slot_in(&pool, LifecycleTier::Parked);
        let guard = WasmSandbox::claim(&slot.store).expect("enter");
        assert_eq!(
            slot.park(),
            Err(TransitionError {
                instance: slot.id(),
                from: LifecycleTier::Hot,
                to: LifecycleTier::Parked,
            }),
            "the call still owns the instance"
        );
        assert_eq!(
            slot.state(),
            LifecycleTier::Hot,
            "a refused park must not publish Parked under the call"
        );
        assert_eq!(slot.parks(), 0, "a refused park is not a boundary");
        assert_eq!(
            WasmSandbox::claim(&slot.store).err(),
            Some(EntryError::Busy),
            "the instance is still the call's alone"
        );
        drop(guard);
        assert_eq!(
            slot.state(),
            LifecycleTier::Parked,
            "the returning call parks the instance"
        );
        assert_eq!(slot.park(), Ok(()), "and an empty stack can be recorded");
        assert_eq!(slot.parks(), 1);
    }

    #[test]
    fn a_refused_transition_names_the_instance_and_both_tiers() {
        let pool = pool();
        let discarded = slot_in(&pool, LifecycleTier::Discarded);
        assert_eq!(
            discarded.park(),
            Err(TransitionError {
                instance: discarded.id(),
                from: LifecycleTier::Discarded,
                to: LifecycleTier::Parked,
            }),
            "a discarded instance cannot be parked"
        );
        assert_eq!(discarded.parks(), 0, "a refused park is not a boundary");
        assert!(
            matches!(
                WasmSandbox::claim(&discarded.store).err(),
                Some(EntryError::Discarded)
            ),
            "a discarded slot cannot be entered"
        );
    }

    #[test]
    fn an_instance_discarded_during_a_call_stays_discarded_when_the_call_returns() {
        let pool = pool();
        let slot = slot_in(&pool, LifecycleTier::Parked);
        let guard = WasmSandbox::claim(&slot.store).expect("enter");
        slot.discard();
        let refused = |to| {
            Err(TransitionError {
                instance: slot.id(),
                from: LifecycleTier::Discarded,
                to,
            })
        };
        assert_eq!(
            slot.park(),
            refused(LifecycleTier::Parked),
            "a park refused under the call names the tier the instance is in"
        );
        drop(guard);
        assert_eq!(
            slot.state(),
            LifecycleTier::Discarded,
            "a returning call must not revive a discarded instance"
        );
        assert!(
            matches!(
                WasmSandbox::claim(&slot.store).err(),
                Some(EntryError::Discarded)
            ),
            "and it leaves nothing to call into"
        );
    }

    #[test]
    fn a_second_call_into_a_busy_instance_is_impossible() {
        let p = pool();
        let (slot, _) = p.acquire(ctx_for).expect("acquire");
        let guard = WasmSandbox::claim(&slot.store).expect("first entry");
        assert_eq!(
            WasmSandbox::claim(&slot.store).err(),
            Some(EntryError::Busy),
            "the first entry holds the instance"
        );
        assert_eq!(slot.state(), LifecycleTier::Hot, "an entered slot is Hot");
        drop(guard);
        assert!(
            WasmSandbox::claim(&slot.store).is_ok(),
            "the instance is available again once the slice returns"
        );
    }

    #[test]
    fn revocation_after_reservation_prevents_entry() {
        use isoplane_sandbox::wasm_sandbox::{
            GuestTrap, Metering, RemainingBudget, SliceEntry, WasmSandbox,
        };
        let guest = Arc::new(FakeActivator::new(FakeBehaviour::done()));
        let pool = FixturePool::new(guest.clone(), 1);
        let (resident, _) = pool.acquire(ctx_for).unwrap();
        let permit = WasmSandbox::claim(&resident.store).unwrap();
        resident.discard();
        let report = WasmSandbox::run(
            permit,
            SliceEntry::Resume {
                dispatch: 1,
                operation: 1,
                result: &isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
            },
            RemainingBudget::default(),
        );
        assert!(
            guest.wakes().is_empty(),
            "revocation must precede the guest call"
        );
        assert_eq!(report.occupancy_measurement, Metering::NotExecuted);
        assert_eq!(report.trap.unwrap().kind, GuestTrap::Discarded);
    }

    #[test]
    fn a_latched_import_trap_revokes_a_successful_return_before_reentry() {
        use isoplane_sandbox::wasm_sandbox::{RemainingBudget, SliceEntry, WasmSandbox};
        let pool = FixturePool::new(Arc::new(FakeActivator::new(FakeBehaviour::done())), 1);
        let (resident, _) = pool.acquire(ctx_for).unwrap();
        let permit = WasmSandbox::claim(&resident.store).unwrap();
        resident
            .scopes()
            .latch_trap(isoplane_contracts::guest::status::TrapCode::Protocol);
        let report = WasmSandbox::run(
            permit,
            SliceEntry::Resume {
                dispatch: 1,
                operation: 1,
                result: &isoplane_contracts::guest::result::ResultRecord::Ok(vec![]),
            },
            RemainingBudget::default(),
        );
        assert!(
            report.completion.instance_survives(),
            "the guest's own status permits reuse"
        );
        assert_eq!(
            WasmSandbox::claim(&resident.store).err(),
            Some(EntryError::Discarded)
        );
    }

    #[test]
    fn resident_gauges_follow_exclusive_entry_and_irrevocable_discard() {
        let population = Arc::new(isoplane_sandbox::wasm_sandbox::StorePopulation::default());
        let counts = || {
            let view = population.snapshot();
            (view.hot, view.parked)
        };
        let pool = pool();
        let slot = slot_in(&pool, LifecycleTier::Parked);
        assert_eq!(counts(), (0, 0));
        slot.store.observe_residence(&population);
        slot.store.observe_residence(&population);
        assert_eq!(counts(), (0, 1));
        let first = WasmSandbox::claim(&slot.store).unwrap();
        assert_eq!(counts(), (1, 0));
        assert!(matches!(
            WasmSandbox::claim(&slot.store),
            Err(EntryError::Busy)
        ));
        drop(first);
        assert_eq!(counts(), (0, 1));
        let second = WasmSandbox::claim(&slot.store).unwrap();
        slot.discard();
        assert_eq!(counts(), (0, 0));
        drop(second);
        slot.discard();
        assert_eq!(counts(), (0, 0));
        let spare = slot_in(&pool, LifecycleTier::Parked);
        spare.store.observe_residence(&population);
        assert_eq!(counts(), (0, 1));
        drop(spare);
        assert_eq!(counts(), (0, 0));
    }
}
