//! Store exclusivity. No scheduler operation can borrow the guest's memory.
pub(crate) mod context;
mod population;
mod private;
pub use population::{PopulationSnapshot, StorePopulation};
pub(crate) mod reservation;
pub(crate) mod restore;

use super::{SliceBudget, SliceReport, WasmSandbox};
use isoplane_contracts::config::LifecycleTier;
use isoplane_contracts::guest::invocation::DispatchRecord;
use isoplane_contracts::guest::result::ResultRecord;
use isoplane_contracts::identity::InstanceId;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

pub(crate) use private::LiveState;
pub use private::{Completion, StoreBackend, UnsharedStore};

/// The byte encoding for `state_hint`; private so the order never becomes
/// contract surface.
fn tier_as_u8(t: LifecycleTier) -> u8 {
    match t {
        LifecycleTier::Hot => 0,
        LifecycleTier::Parked => 1,
        LifecycleTier::Discarded => 2,
    }
}

fn tier_from_u8(v: u8) -> LifecycleTier {
    match v {
        0 => LifecycleTier::Hot,
        1 => LifecycleTier::Parked,
        _ => LifecycleTier::Discarded,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryError {
    /// A previous call into this instance has not returned.
    Busy,
    /// Discarded: there is no memory here to call into. A
    /// killed or trapped instance is discarded, because its memory may be
    /// mid-collection or mid-frame and wasmtime would still answer a call on
    /// the killed store.
    NotResident(LifecycleTier),
}

/// The resources captured by this store's platform calls. A trap can be
/// latched in an import even when the guest returns a successful status.
pub trait StoreResources: Send + Sync + 'static {
    fn has_trap(&self) -> bool;
    /// Revoke handles and pending operations. Never enter the guest here.
    fn release(&self);
}

/// Borrow the backing together with the guest. Revocation can precede
/// the return of an outstanding permit, but cannot return memory or its
/// capacity while that permit can still hold a mapping.
struct Backend {
    guest: Box<dyn StoreBackend + Send>,
    // Field order destroys the guest first.
    _backing: Box<dyn Send>,
}

enum Residence {
    Parked(Backend),
    Running,
    Discarded,
}

/// A published activation. Only the sandbox takes its backend out, for exactly
/// one call. The atomic observations are hints for scheduling and diagnostics.
/// Transitions and reservation decisions always use the locked state.
pub struct InstanceStore<State = Serving> {
    pub(crate) content: State,
}

/// A resident guest may be entered by any scheduler thread that has
/// reserved it. A private initializer has a distinct state and no such API.
pub struct Serving {
    residence: Mutex<Residence>,
    resources: Arc<dyn StoreResources>,
    released: tokio::sync::Notify,
    instance: InstanceId,
    state_hint: AtomicU8,
    population: std::sync::OnceLock<Arc<StorePopulation>>,
    bytes: AtomicUsize,
    parks: AtomicU64,
}

impl InstanceStore {
    /// Consume a restored guest and bind its revocation scope once.
    pub fn bind(
        instance: InstanceId,
        guest: Box<dyn StoreBackend + Send>,
        resources: Arc<dyn StoreResources>,
        backing: impl Send + 'static,
    ) -> Self {
        let bytes = AtomicUsize::new(guest.memory_len());
        let guest = Backend {
            guest,
            _backing: Box::new(backing),
        };
        Self {
            content: Serving {
                residence: Mutex::new(Residence::Parked(guest)),
                resources,
                instance,
                released: tokio::sync::Notify::new(),
                population: Default::default(),
                state_hint: AtomicU8::new(tier_as_u8(LifecycleTier::Parked)),
                bytes,
                parks: AtomicU64::new(0),
            },
        }
    }

    // All transitions, including discard and a returned permit, are
    // serialized under the residence lock.
    fn publish(&self, tier: LifecycleTier) {
        if let Some(population) = self.content.population.get() {
            population.change(self.state(), tier);
        }
        self.content
            .state_hint
            .store(tier_as_u8(tier), Ordering::Release);
    }

    /// Observe the last published transition without entering the store.
    pub fn state(&self) -> LifecycleTier {
        tier_from_u8(self.content.state_hint.load(Ordering::Acquire))
    }

    /// Size sampled at the last empty-stack boundary.
    pub fn memory_len(&self) -> usize {
        self.content.bytes.load(Ordering::Acquire)
    }

    /// Number of recorded empty-stack boundaries. A reservation alone does not count.
    pub fn parks(&self) -> u64 {
        self.content.parks.load(Ordering::Relaxed)
    }

    /// Record a park only when all guest frames have returned.
    pub fn park(&self) -> Result<(), LifecycleTier> {
        let locked = self.content.residence.lock();
        match &*locked {
            Residence::Parked(_) => {
                self.content.parks.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Residence::Running => Err(LifecycleTier::Hot),
            Residence::Discarded => Err(LifecycleTier::Discarded),
        }
    }

    /// Permanently revoke the store, including any backend currently on loan.
    pub fn discard(&self) {
        let retired = {
            let mut state = self.content.residence.lock();
            let retired = std::mem::replace(&mut *state, Residence::Discarded);
            if !matches!(retired, Residence::Discarded) {
                self.publish(LifecycleTier::Discarded)
            }
            retired
        };
        if !matches!(retired, Residence::Discarded) {
            self.content.released.notify_waiters();
            drop(retired);
            self.content.resources.release();
        }
    }
}

/// A non-cloneable right to make one call. The runner owns the only access
/// to the backend. A panic poisons the store even during host error handling.
pub struct SlicePermit<'store> {
    store: &'store InstanceStore,
    guest: Option<Backend>,
}

impl Drop for SlicePermit<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() || self.guest.is_none() {
            self.store.discard();
            return;
        }
        let mut state = self.store.content.residence.lock();
        if matches!(*state, Residence::Running) {
            if let Some(guest) = self.guest.take() {
                self.store
                    .content
                    .bytes
                    .store(guest.guest.memory_len(), Ordering::Release);
                *state = Residence::Parked(guest);
                self.store.publish(LifecycleTier::Parked);
                self.store.content.released.notify_waiters();
            }
        }
    }
}

/// The execution owner selects an entry and supplies the remaining budget.
/// A wake retains the dispatch to which the completed operation belongs.
pub enum SliceEntry<'work> {
    Start(&'work DispatchRecord),
    /// Instance work uses the guest's reserved background dispatch.
    Background {
        operation: u64,
        result: &'work ResultRecord,
    },
    Resume {
        dispatch: u64,
        operation: u64,
        result: &'work ResultRecord,
    },
}

impl SlicePermit<'_> {
    /// Only matching live reservations may take a result. The caller must
    /// also check its operation scope and generation.
    pub fn permits(&self, instance: InstanceId) -> bool {
        self.store.content.instance == instance && self.store.state() == LifecycleTier::Hot
    }
}

impl WasmSandbox {
    /// Reserve before pulling a ready operation. Abandonment before entry
    /// returns the unchanged store unless another owner has discarded it.
    pub fn claim(store: &InstanceStore) -> Result<SlicePermit<'_>, EntryError> {
        let mut locked = store.content.residence.lock();
        match &*locked {
            Residence::Running => return Err(EntryError::Busy),
            Residence::Discarded => return Err(EntryError::NotResident(LifecycleTier::Discarded)),
            Residence::Parked(_) => {}
        }
        let Residence::Parked(guest) = std::mem::replace(&mut *locked, Residence::Running) else {
            unreachable!("the parked state was checked while holding this lock")
        };
        store.publish(LifecycleTier::Hot);
        Ok(SlicePermit {
            store,
            guest: Some(guest),
        })
    }

    /// Wait outside the worker pool when another call owns this backend.
    /// A discard also releases the waiter so pending starts can be settled.
    pub async fn available(store: &InstanceStore) {
        loop {
            let released = store.content.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if store.state() != LifecycleTier::Hot {
                return;
            }
            released.await;
        }
    }

    /// Consume a store reservation. Decide whether the store can be reused
    /// before unlocking it, including when a platform import latched a trap.
    pub fn run(
        mut permit: SlicePermit<'_>,
        call: SliceEntry<'_>,
        budget: SliceBudget,
    ) -> SliceReport {
        // A worker may have reserved the store before a concurrent shutdown.
        // Linearize entry after reservation and before calling the backend.
        if !matches!(*permit.store.content.residence.lock(), Residence::Running) {
            return super::entry::SliceExecutor::refuse(
                super::TrapKind::Discarded,
                "store revoked before guest entry".into(),
            );
        }
        let mut backend = permit
            .guest
            .take()
            .expect("only claim constructs a permit, always with one backend");
        let guest = &mut backend.guest;
        let report = match call {
            SliceEntry::Start(record) => guest.dispatch(record, budget),
            SliceEntry::Background { operation, result } => guest.wake(
                isoplane_contracts::guest::invocation::INSTANCE_WORK,
                operation,
                result,
                budget,
            ),
            SliceEntry::Resume {
                dispatch,
                operation,
                result,
            } => guest.wake(dispatch, operation, result, budget),
        };
        if report.completion.instance_survives() && !permit.store.content.resources.has_trap() {
            permit.guest = Some(backend);
        }
        report
    }
}

#[cfg(feature = "local-debug")]
pub(crate) mod debug;
#[cfg(all(feature = "local-debug", feature = "test-util"))]
pub use debug::DebugProgram;
