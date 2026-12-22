//! Store exclusivity. No scheduler operation can borrow the guest's memory.
mod activation;
mod bindings;
mod lease;
pub use activation::StoreRequest;
#[cfg(any(test, feature = "test-util"))]
pub use lease::{ActivationImage, InstanceSource};
pub use lease::{Prefetched, ServingTemplate};
mod context;
pub(super) use context::StoreState;
mod initialization;
pub use initialization::Initializing;
mod population;
mod private;
#[cfg(any(test, feature = "test-util"))]
pub use inspection::StoreBackend;
pub use population::{PopulationSnapshot, StorePopulation};
#[cfg(any(test, feature = "test-util"))]
use private::inspection;
#[cfg(any(test, feature = "test-util"))]
pub use private::reservation::ReservedMapping;
pub(super) use private::{CallEvidence, CallGuard, LiveMapping, MappedMemory};

use super::{
    api::{EntryError, ExecutableLease, RemainingBudget, SliceEntry, SliceReport},
    InstancePlatform,
};
use isoplane_contracts::config::LifecycleTier;
use isoplane_contracts::identity::InstanceId;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

#[cfg(any(test, feature = "test-util"))]
pub use private::PrivateStore;
#[cfg(not(any(test, feature = "test-util")))]
pub(in crate::wasm_sandbox) use private::PrivateStore;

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

use activation::ResidentGuest;

enum Backing {
    Leased {
        _image: Arc<ExecutableLease>,
        _charge: Box<dyn Send>,
    },
    #[cfg(any(test, feature = "test-util"))]
    Fixture,
}

/// Borrow the backing together with the guest. Revocation can precede
/// the return of an outstanding permit, but cannot return memory or its
/// capacity while that permit can still hold a mapping.
struct Backend {
    guest: ResidentGuest,
    // Field order destroys the guest first.
    _backing: Backing,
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
    content: State,
}

/// A resident guest may be entered by any scheduler thread that has
/// reserved it. A private initializer has a distinct state and no such API.
pub struct Serving {
    residence: Mutex<Residence>,
    resources: Arc<InstancePlatform>,
    released: tokio::sync::Notify,
    state_hint: AtomicU8,
    population: std::sync::OnceLock<Arc<StorePopulation>>,
    bytes: AtomicU64,
    parks: AtomicU64,
}

impl Drop for Serving {
    fn drop(&mut self) {
        if !matches!(self.residence.get_mut(), Residence::Discarded) {
            self.resources.revoke();
        }
        if let Some(population) = self.population.get() {
            population.change(
                tier_from_u8(*self.state_hint.get_mut()),
                LifecycleTier::Discarded,
            )
        }
    }
}

impl InstanceStore {
    /// Consume a restored guest and bind its revocation scope once.
    fn bind(
        guest: ResidentGuest,
        bytes: u64,
        resources: Arc<InstancePlatform>,
        backing: Backing,
    ) -> Self {
        let guest = Backend {
            guest,
            _backing: backing,
        };
        Self {
            content: Serving {
                residence: Mutex::new(Residence::Parked(guest)),
                resources,
                released: tokio::sync::Notify::new(),
                population: Default::default(),
                state_hint: AtomicU8::new(tier_as_u8(LifecycleTier::Parked)),
                bytes: AtomicU64::new(bytes),
                parks: AtomicU64::new(0),
            },
        }
    }

    /// Begin counting once the activation is admitted to the resident
    /// population. Probes and private initialization do not count.
    pub fn observe_residence(&self, population: &Arc<StorePopulation>) {
        let _exclusive = self.content.residence.lock();
        self.content.population.get_or_init(|| {
            population.change(LifecycleTier::Discarded, self.state());
            population.clone()
        });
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

    /// Initial linear memory and the high water mark of completed slices.
    pub fn memory_bytes(&self) -> u64 {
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
            self.content.resources.revoke();
        }
    }
}

/// An exclusive backend loan. Discard can revoke the loan, but the
/// last mapping and its capacity belong to the guard until it returns.
pub(super) struct StoreGuard<'store> {
    store: &'store InstanceStore,
    guest: Option<Backend>,
    started_ns: u64,
}

impl StoreGuard<'_> {
    pub(super) fn permits(&self, id: InstanceId) -> bool {
        self.store.content.resources.instance() == id && !self.revoked()
    }

    /// Only discard can change the published tier while we own the
    /// running backend. The acquire load orders entry with that revocation.
    fn revoked(&self) -> bool {
        self.store.state() == LifecycleTier::Discarded
    }

    /// A revoked loan returns no report because the guest never entered.
    /// Consume the loan here so backend selection, poison and restoration
    /// cannot be split across callers.
    pub(super) fn run(
        mut self,
        call: SliceEntry<'_>,
        budget: RemainingBudget,
        execute: impl FnOnce(&mut PrivateStore, SliceEntry<'_>, RemainingBudget, u64) -> SliceReport,
    ) -> Option<SliceReport> {
        if self.revoked() {
            return None;
        }
        let backend = self
            .guest
            .as_mut()
            .expect("only guard drop returns the backend");
        let report = match &mut backend.guest {
            ResidentGuest::Prepared(state) => execute(state, call, budget, self.started_ns),
            #[cfg(feature = "local-debug")]
            ResidentGuest::Debug(debug) => debug.enter(call, budget, self.started_ns),
            #[cfg(any(test, feature = "test-util"))]
            ResidentGuest::Fixture(guest) => guest.enter(call, budget, self.started_ns),
        };
        if !report.completion.instance_survives() || self.store.content.resources.has_trap() {
            self.store.discard();
        } else {
            // The report already sampled memory on the empty stack. Publish it
            // before releasing the loan. Dropping an unused permit has no sample.
            self.store
                .content
                .bytes
                .fetch_max(report.memory_high_water_bytes, Ordering::Release);
        }
        Some(report)
    }
}

impl Drop for StoreGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.store.discard();
            return;
        }
        let mut state = self.store.content.residence.lock();
        if matches!(*state, Residence::Running) {
            if let Some(guest) = self.guest.take() {
                *state = Residence::Parked(guest);
                self.store.publish(LifecycleTier::Parked);
                self.store.content.released.notify_waiters();
            }
        }
    }
}

impl InstanceStore {
    /// Refusal never removes a backend, starts a slice or increments the
    /// park counter. The clock reading is part of the exclusive claim.
    pub(super) fn enter(&self) -> Result<StoreGuard<'_>, EntryError> {
        let mut locked = self.content.residence.lock();
        match &*locked {
            Residence::Discarded => return Err(EntryError::Discarded),
            Residence::Running => return Err(EntryError::Busy),
            Residence::Parked(_) => {}
        }
        let started_ns =
            super::entry::occupancy_nanos().map_err(|_| EntryError::ClockUnavailable)?;
        let Residence::Parked(guest) = std::mem::replace(&mut *locked, Residence::Running) else {
            unreachable!("the parked state was checked while holding this lock")
        };
        self.publish(LifecycleTier::Hot);
        Ok(StoreGuard {
            store: self,
            guest: Some(guest),
            started_ns,
        })
    }

    pub(super) async fn available(&self) {
        loop {
            let released = self.content.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self.state() != LifecycleTier::Hot {
                return;
            }
            released.await;
        }
    }
}

#[cfg(feature = "local-debug")]
mod debug;
#[cfg(feature = "local-debug")]
pub(super) use debug::DebugImage;
#[cfg(all(feature = "local-debug", feature = "test-util"))]
pub use debug::DebugProgram;
