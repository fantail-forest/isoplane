use isoplane_contracts::identity::InstanceId;
use parking_lot::Mutex;
use std::collections::HashMap;

#[repr(align(128))]
struct Shard<V> {
    map: Mutex<HashMap<InstanceId, V>>,
}

/// One mutex per shard, because every use is a single-key operation and
/// nothing holds an invariant across two keys.
pub(in crate::execution_engine) struct InstanceIndex<V> {
    shards: Box<[Shard<V>]>,
    mask: u64,
}

impl<V> InstanceIndex<V> {
    /// `shards` is rounded up to a power of two.
    pub(in crate::execution_engine) fn new(shards: usize) -> Self {
        let n = shards.max(1).next_power_of_two();
        Self {
            shards: (0..n)
                .map(|_| Shard {
                    map: Mutex::new(HashMap::new()),
                })
                .collect(),
            mask: (n - 1) as u64,
        }
    }

    #[inline]
    fn shard(&self, k: &InstanceId) -> &Mutex<HashMap<InstanceId, V>> {
        // Allocation is sequential, so the low bits spread consecutive
        // residents evenly without a second hash.
        &self.shards[(k.sequence() & self.mask) as usize].map
    }

    pub(in crate::execution_engine) fn contains_key(&self, k: &InstanceId) -> bool {
        self.shard(k).lock().contains_key(k)
    }

    #[cfg(test)]
    fn insert(&self, k: InstanceId, v: V) -> Option<V> {
        self.shard(&k).lock().insert(k, v)
    }

    pub(in crate::execution_engine) fn get_or_insert_with(
        &self,
        key: InstanceId,
        init: impl FnOnce() -> V,
    ) -> V
    where
        V: Clone,
    {
        self.shard(&key)
            .lock()
            .entry(key)
            .or_insert_with(init)
            .clone()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::execution_engine) fn values(&self) -> Vec<V>
    where
        V: Clone,
    {
        self.shards
            .iter()
            .flat_map(|shard| shard.map.lock().values().cloned().collect::<Vec<_>>())
            .collect()
    }

    pub(in crate::execution_engine) fn remove(&self, k: &InstanceId) -> Option<V> {
        self.shard(k).lock().remove(k)
    }

    pub(in crate::execution_engine) fn drain(&self) -> Vec<(InstanceId, V)> {
        self.shards
            .iter()
            .flat_map(|shard| shard.map.lock().drain().collect::<Vec<_>>())
            .collect()
    }

    /// `f` runs with the shard locked, so a reference never leaves the lock.
    pub(in crate::execution_engine) fn with<R>(
        &self,
        k: &InstanceId,
        f: impl FnOnce(&V) -> R,
    ) -> Option<R> {
        self.shard(k).lock().get(k).map(f)
    }

    pub(in crate::execution_engine) fn with_mut<R>(
        &self,
        k: &InstanceId,
        f: impl FnOnce(&mut V) -> R,
    ) -> Option<R> {
        self.shard(k).lock().get_mut(k).map(f)
    }

    /// Runs `f` on the value for `k`, inserting `V::default()` first if there
    /// is none, under one lock.
    pub(in crate::execution_engine) fn upsert<R>(
        &self,
        k: InstanceId,
        f: impl FnOnce(&mut V) -> R,
    ) -> R
    where
        V: Default,
    {
        f(self.shard(&k).lock().entry(k).or_default())
    }

    /// Runs `f` on the value for `k` and removes the entry when `f` leaves it
    /// satisfying `empty`, under one lock.
    pub(in crate::execution_engine) fn with_mut_or_remove<R>(
        &self,
        k: &InstanceId,
        f: impl FnOnce(&mut V) -> R,
        empty: impl FnOnce(&V) -> bool,
    ) -> Option<R> {
        let mut shard = self.shard(k).lock();
        let value = shard.get_mut(k)?;
        let result = f(value);
        if empty(value) {
            shard.remove(k);
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequential_keys_spread_across_the_shards_and_route_back_to_their_own() {
        let m: InstanceIndex<u32> = InstanceIndex::new(64);
        for k in 0..64u64 {
            assert_eq!(
                m.insert(InstanceId::fixture(k), k as u32),
                None,
                "a fresh key must not displace another"
            );
        }
        for s in m.shards.iter() {
            assert_eq!(
                s.map.lock().len(),
                1,
                "a counter's low bits are a round-robin"
            );
        }
        for k in 0..64u64 {
            let instance = InstanceId::fixture(k);
            assert_eq!(
                m.with(&instance, |v| *v),
                Some(k as u32),
                "a key must read from its own shard"
            );
            assert_eq!(
                m.with_mut(&instance, |v| {
                    *v += 1;
                    *v
                }),
                Some(k as u32 + 1),
                "a key must update in its own shard"
            );
            assert_eq!(
                m.remove(&instance),
                Some(k as u32 + 1),
                "a key must remove from its own shard"
            );
            assert!(!m.contains_key(&instance), "a removed key must be gone");
        }
    }

    #[test]
    fn a_shard_count_rounds_up_to_a_power_of_two() {
        let m: InstanceIndex<u32> = InstanceIndex::new(100);
        assert_eq!(
            m.shards.len(),
            128,
            "the mask only works over a power of two"
        );
        assert_eq!(m.mask, 127, "the mask covers every shard");
        let m: InstanceIndex<u32> = InstanceIndex::new(0);
        assert_eq!(
            m.shards.len(),
            1,
            "zero shards is one shard, not a divide by zero"
        );
    }

    #[test]
    fn no_two_shards_share_a_cacheline() {
        let m: InstanceIndex<u32> = InstanceIndex::new(8);
        let addr = |i: usize| std::ptr::addr_of!(m.shards[i]) as usize;
        assert_eq!(
            addr(0) % 128,
            0,
            "the shard array does not start on a line boundary"
        );
        for i in 1..8 {
            assert!(
                addr(i) - addr(i - 1) >= 128,
                "shards {} and {} are {} bytes apart, so two threads on two different shards \
                 write one line",
                i - 1,
                i,
                addr(i) - addr(i - 1)
            );
        }
    }
}
