//! One entry per speculative publication. Reclamation and activation
//! race to consume the same mapping. The generation's final drop revokes
//! the offer even if the deployment was never installed.
use isoplane_contracts::capacity::ExecutionCapacity;
use parking_lot::Mutex;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub(super) struct Prefetches<M>(Mutex<Inventory<M>>);

struct Inventory<M> {
    next: u64,
    entries: BTreeMap<u64, (M, u64)>,
}

impl<M> Default for Prefetches<M> {
    fn default() -> Self {
        Self(Mutex::new(Inventory {
            next: 0,
            entries: BTreeMap::new(),
        }))
    }
}

pub(in crate::execution_engine) struct MappingSlot<M> {
    cache: Arc<Prefetches<M>>,
    sequence: OnceLock<u64>,
}

impl<M> MappingSlot<M> {
    #[cfg(test)]
    pub(in crate::execution_engine) fn isolated() -> Self {
        Arc::new(Prefetches::default()).slot()
    }

    /// Mapping can be slow. Sample the pressure gate before allocating
    /// and again before retaining the result without holding a pool lock.
    pub(in crate::execution_engine) fn prefetch<E>(
        &self,
        capacity: &dyn ExecutionCapacity,
        map: impl FnOnce() -> Result<Option<(M, u64)>, E>,
    ) -> Result<(), E> {
        if capacity.starts_paused() || self.sequence.get().is_some() {
            return Ok(());
        }
        let Some(mapping) = map()? else { return Ok(()) };
        if capacity.starts_paused() {
            return Ok(());
        }
        let mut cache = self.cache.0.lock();
        let id = cache.next;
        if let Some(next) = id.checked_add(1) {
            if self.sequence.set(id).is_ok() {
                cache.next = next;
                cache.entries.insert(id, mapping);
            }
        }
        Ok(())
    }

    pub(in crate::execution_engine) fn take(&self) -> Option<M> {
        let key = self.sequence.get()?;
        self.cache
            .0
            .lock()
            .entries
            .remove(key)
            .map(|(mapping, _)| mapping)
    }
}

impl<M> Drop for MappingSlot<M> {
    fn drop(&mut self) {
        drop(self.take());
    }
}

impl<M> Prefetches<M> {
    pub(super) fn slot(self: &Arc<Self>) -> MappingSlot<M> {
        MappingSlot {
            cache: self.clone(),
            sequence: OnceLock::new(),
        }
    }

    /// Bound this pass by the initial count. Unmapping can be slow, so
    /// release the inventory lock before dropping a claimed mapping.
    pub(super) fn releases(&self) -> impl Iterator<Item = u64> + '_ {
        let count = self.0.lock().entries.len();
        (0..count).map_while(|_| {
            let (_, (mapping, bytes)) = self.0.lock().entries.pop_first()?;
            drop(mapping);
            Some(bytes)
        })
    }
}
