//! One entry per speculative publication. Reclamation and activation
//! race to consume the same mapping. The generation's final drop revokes
//! the offer even if the deployment was never installed.
use isoplane_contracts::capacity::ExecutionCapacity;
use parking_lot::Mutex;
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};

pub(super) struct Prefetches<M> {
    next: u64,
    entries: BTreeMap<u64, (M, u64)>,
}

impl<M> Default for Prefetches<M> {
    fn default() -> Self {
        Self {
            next: 0,
            entries: BTreeMap::new(),
        }
    }
}

pub(in crate::execution_engine) struct MappingSlot<M> {
    cache: Arc<Mutex<Prefetches<M>>>,
    sequence: OnceLock<u64>,
}

impl<M> MappingSlot<M> {
    pub(super) fn new(cache: Arc<Mutex<Prefetches<M>>>) -> Self {
        Self {
            cache,
            sequence: OnceLock::new(),
        }
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn isolated() -> Self {
        Self::new(Arc::default())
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
        let mut cache = self.cache.lock();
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
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
    pub(super) fn oldest(&mut self) -> Option<(M, u64)> {
        self.entries.pop_first().map(|(_, mapping)| mapping)
    }
}
