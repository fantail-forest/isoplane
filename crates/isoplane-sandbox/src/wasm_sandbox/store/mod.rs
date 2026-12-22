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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(any(test, feature = "test-util"))]
pub use private::PrivateStore;
#[cfg(not(any(test, feature = "test-util")))]
pub(in crate::wasm_sandbox) use private::PrivateStore;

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

enum BackendState {
    Parked(Backend),
    Running,
    Discarded,
}

/// The backend and its contribution to the host population change under one
/// lock. A running guest owns the backend outright and holds no lock.
struct Residence {
    state: BackendState,
    population: Option<Arc<StorePopulation>>,
    parks: u64,
}

impl Residence {
    fn tier(&self) -> LifecycleTier {
        match self.state {
            BackendState::Parked(_) => LifecycleTier::Parked,
            BackendState::Running => LifecycleTier::Hot,
            BackendState::Discarded => LifecycleTier::Discarded,
        }
    }

    fn replace(&mut self, next: BackendState) -> BackendState {
        let from = self.tier();
        let previous = std::mem::replace(&mut self.state, next);
        if let Some(population) = &self.population {
            population.change(from, self.tier());
        }
        previous
    }
}

/// A published activation lends its backend to one guest call at a time.
pub struct InstanceStore<State = Serving> {
    content: State,
}

/// A resident guest may be entered by any scheduler thread that has
/// reserved it. A private initializer has a distinct state and no such API.
pub struct Serving {
    residence: Mutex<Residence>,
    resources: Arc<InstancePlatform>,
    released: tokio::sync::Notify,
    bytes: AtomicU64,
}

impl Drop for Serving {
    fn drop(&mut self) {
        let retired = self.residence.get_mut().replace(BackendState::Discarded);
        if !matches!(retired, BackendState::Discarded) {
            self.resources.revoke();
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
                residence: Mutex::new(Residence {
                    state: BackendState::Parked(guest),
                    population: None,
                    parks: 0,
                }),
                resources,
                released: tokio::sync::Notify::new(),
                bytes: AtomicU64::new(bytes),
            },
        }
    }

    /// Begin counting once the activation is admitted to the resident
    /// population. Probes and private initialization do not count.
    pub fn observe_residence(&self, population: &Arc<StorePopulation>) {
        let mut residence = self.content.residence.lock();
        if residence.population.is_none() {
            population.change(LifecycleTier::Discarded, residence.tier());
            residence.population = Some(population.clone());
        }
    }

    pub fn state(&self) -> LifecycleTier {
        self.content.residence.lock().tier()
    }

    /// Initial linear memory and the high water mark of completed slices.
    pub fn memory_bytes(&self) -> u64 {
        self.content.bytes.load(Ordering::Acquire)
    }

    /// Take a nonblocking observation for reclamation. A concurrent
    /// transition or a borrowed backend makes the store ineligible.
    pub fn park_boundary(&self) -> Option<u64> {
        let residence = self.content.residence.try_lock()?;
        matches!(residence.state, BackendState::Parked(_)).then_some(residence.parks)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn parks(&self) -> u64 {
        self.content.residence.lock().parks
    }

    /// Record a park only when all guest frames have returned.
    pub fn park(&self) -> Result<(), LifecycleTier> {
        let mut residence = self.content.residence.lock();
        if !matches!(residence.state, BackendState::Parked(_)) {
            return Err(residence.tier());
        }
        residence.parks = residence.parks.wrapping_add(1);
        Ok(())
    }

    /// Permanently revoke the store, including any backend currently on loan.
    pub fn discard(&self) {
        let retired = self
            .content
            .residence
            .lock()
            .replace(BackendState::Discarded);
        if !matches!(retired, BackendState::Discarded) {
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

    /// Only discard can change the residence while the backend is on loan.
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
        let mut residence = self.store.content.residence.lock();
        if matches!(residence.state, BackendState::Running) {
            let guest = self
                .guest
                .take()
                .expect("only guard drop returns the backend");
            residence.replace(BackendState::Parked(guest));
            drop(residence);
            self.store.content.released.notify_waiters();
        }
    }
}

impl InstanceStore {
    /// Refusal never removes a backend, starts a slice or increments the
    /// park counter. The clock reading is part of the exclusive claim.
    pub(super) fn enter(&self) -> Result<StoreGuard<'_>, EntryError> {
        let mut locked = self.content.residence.lock();
        match locked.state {
            BackendState::Discarded => return Err(EntryError::Discarded),
            BackendState::Running => return Err(EntryError::Busy),
            BackendState::Parked(_) => {}
        }
        let started_ns =
            super::entry::occupancy_nanos().map_err(|_| EntryError::ClockUnavailable)?;
        let BackendState::Parked(guest) = locked.replace(BackendState::Running) else {
            unreachable!("the parked state was checked while holding this lock")
        };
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
