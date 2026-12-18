//! A resident belongs to one registration until removal. Never hold this
//! directory across a queue lookup, an instance claim, I/O or teardown.
use super::{LifecycleTier, Registration, ResidentInstance, WakeHandle};
use crate::execution_engine::{accounting::statistics::ExecutionMetrics, state};
use isoplane_contracts::identity::{InstanceId, RegistrationId};
use isoplane_sandbox::wasm_sandbox::ServingTemplate;
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

#[derive(Clone)]
pub(super) struct Resident {
    pub(super) slot: Arc<ResidentInstance>,
    pub(super) registration: Arc<Registration>,
}

/// A pressure sample must not retain a store or its executable. The queue
/// is consulted after this observation, then both are rechecked at eviction.
pub(super) struct ParkBoundary {
    pub(super) instance: InstanceId,
    pub(super) generation: RegistrationId,
    pub(super) last_used_ms: u64,
    pub(super) parks: u64,
}

#[derive(Default)]
pub(super) struct Residents {
    entries: Mutex<HashMap<InstanceId, Resident>>,
}

impl Residents {
    pub(super) fn lookup(self: &Arc<Self>) -> ResidentLookup {
        ResidentLookup(Arc::downgrade(self))
    }

    pub(super) fn locate(&self, id: InstanceId) -> Option<Arc<ResidentInstance>> {
        self.entries
            .lock()
            .get(&id)
            .map(|resident| resident.slot.clone())
    }

    pub(super) fn pin(&self, id: InstanceId) -> Option<Resident> {
        self.entries.lock().get(&id).cloned()
    }

    pub(super) fn belongs_to(&self, id: InstanceId, entry: &Arc<Registration>) -> bool {
        self.entries
            .lock()
            .get(&id)
            .is_some_and(|resident| Arc::ptr_eq(&resident.registration, entry))
    }

    pub(super) fn registration(&self, id: InstanceId) -> Option<Arc<Registration>> {
        self.entries
            .lock()
            .get(&id)
            .map(|resident| resident.registration.clone())
    }

    pub(super) fn track(
        &self,
        entry: &Arc<Registration>,
        slot: &Arc<ResidentInstance>,
        metrics: &ExecutionMetrics,
    ) {
        self.entries.lock().entry(slot.id()).or_insert_with(|| {
            slot.observe(metrics);
            Resident {
                slot: slot.clone(),
                registration: entry.clone(),
            }
        });
    }

    pub(super) fn forget(&self, slot: &ResidentInstance) {
        // Release the last registration pin after the index is unlocked.
        let removed = self.entries.lock().remove(&slot.id());
        drop(removed);
    }

    pub(super) fn parked(&self) -> Vec<ParkBoundary> {
        self.entries
            .lock()
            .values()
            .filter(|resident| resident.slot.state() == LifecycleTier::Parked)
            .map(|resident| ParkBoundary {
                instance: resident.slot.id(),
                generation: resident.registration.id(),
                last_used_ms: resident.slot.last_used_ms(),
                parks: resident.slot.parks(),
            })
            .collect()
    }

    pub(super) fn in_generation(&self, entry: &Arc<Registration>) -> Vec<Arc<ResidentInstance>> {
        self.entries
            .lock()
            .values()
            .filter(|r| Arc::ptr_eq(&r.registration, entry))
            .map(|r| r.slot.clone())
            .collect()
    }

    /// Include older generations which have left the publication index.
    pub(super) fn siblings(&self, entry: &Arc<Registration>) -> Vec<Resident> {
        self.entries
            .lock()
            .values()
            .filter(|r| {
                !Arc::ptr_eq(&r.registration, entry)
                    && r.registration.revision().app == entry.revision().app
            })
            .cloned()
            .collect()
    }

    pub(super) fn count_application(&self, entry: &Registration) -> usize {
        self.entries
            .lock()
            .values()
            .filter(|r| r.registration.revision().app == entry.revision().app)
            .count()
    }

    pub(super) fn active_images(&self) -> Vec<Arc<ServingTemplate>> {
        let mut images = HashMap::new();
        for resident in self.entries.lock().values() {
            let entry = &resident.registration;
            if !entry.is_closed() {
                images
                    .entry(entry.id())
                    .or_insert_with(|| entry.generation().template_for_warming());
            }
        }
        images.into_values().collect()
    }

    pub(super) fn discard_all(&self) {
        let residents = std::mem::take(&mut *self.entries.lock());
        for resident in residents.into_values() {
            resident.slot.discard();
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn ids(&self) -> Vec<InstanceId> {
        self.entries.lock().keys().copied().collect()
    }
}

/// A late wake cannot keep a live store in the resident set, or
/// reintroduce one after removal. Only placement owns the strong index.
pub(in crate::execution_engine) struct ResidentLookup(Weak<Residents>);

impl ResidentLookup {
    /// A stopped resident, finished dispatch or expired idle period cannot
    /// receive a visit. The operation account checks its own ticket separately.
    pub(in crate::execution_engine) fn locate(
        &self,
        work: &state::ReadyWork,
    ) -> Option<WakeHandle> {
        let slot = self.0.upgrade()?.locate(work.instance())?;
        if !slot.state().is_resident() {
            return None;
        }
        match work {
            state::ReadyWork::Dispatch { dispatch, .. } => {
                slot.scopes().dispatch(*dispatch)?;
            }
            state::ReadyWork::Background(_) if slot.idle_expired() => return None,
            _ => {}
        }
        Some(slot.wake_handle())
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn containing(
        slot: Arc<ResidentInstance>,
        registration: Arc<Registration>,
    ) -> (Self, impl Send) {
        let directory = Arc::new(Residents::default());
        directory
            .entries
            .lock()
            .insert(slot.id(), Resident { slot, registration });
        (directory.lookup(), directory)
    }
}
