use std::collections::HashMap;
use std::hash::Hash;

use parking_lot::Mutex;

/// `InstanceId`s come from a counter, so their low bits already spread
/// evenly; a key type whose low bits do not folds its own hash in here.
pub(in crate::execution_engine) trait ShardKey {
    fn shard_key(&self) -> u64;
}

impl ShardKey for isoplane_contracts::identity::InstanceId {
    fn shard_key(&self) -> u64 {
        self.0
    }
}

#[repr(align(128))]
struct Shard<K, V> {
    map: Mutex<HashMap<K, V>>,
}

/// One mutex per shard, because every use is a single-key operation and
/// nothing holds an invariant across two keys.
pub(in crate::execution_engine) struct ShardedMap<K, V> {
    shards: Box<[Shard<K, V>]>,
    mask: u64,
}

impl<K: ShardKey + Hash + Eq, V> ShardedMap<K, V> {
    /// `shards` is rounded up to a power of two.
    pub(in crate::execution_engine) fn new(shards: usize) -> ShardedMap<K, V> {
        let n = shards.max(1).next_power_of_two();
        ShardedMap {
            shards: (0..n)
                .map(|_| Shard {
                    map: Mutex::new(HashMap::new()),
                })
                .collect(),
            mask: (n - 1) as u64,
        }
    }

    #[inline]
    fn shard(&self, k: &K) -> &Mutex<HashMap<K, V>> {
        &self.shards[(k.shard_key() & self.mask) as usize].map
    }

    pub(in crate::execution_engine) fn contains_key(&self, k: &K) -> bool {
        self.shard(k).lock().contains_key(k)
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn insert(&self, k: K, v: V) -> Option<V> {
        self.shard(&k).lock().insert(k, v)
    }

    pub(in crate::execution_engine) fn get_or_insert_with(
        &self,
        key: K,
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

    pub(in crate::execution_engine) fn remove(&self, k: &K) -> Option<V> {
        self.shard(k).lock().remove(k)
    }

    pub(in crate::execution_engine) fn drain(&self) -> Vec<(K, V)> {
        self.shards
            .iter()
            .flat_map(|shard| shard.map.lock().drain().collect::<Vec<_>>())
            .collect()
    }

    /// `f` runs with the shard locked, so a reference never leaves the lock.
    pub(in crate::execution_engine) fn with<R>(&self, k: &K, f: impl FnOnce(&V) -> R) -> Option<R> {
        self.shard(k).lock().get(k).map(f)
    }

    pub(in crate::execution_engine) fn with_mut<R>(
        &self,
        k: &K,
        f: impl FnOnce(&mut V) -> R,
    ) -> Option<R> {
        self.shard(k).lock().get_mut(k).map(f)
    }

    /// Runs `f` on the value for `k`, inserting `V::default()` first if there
    /// is none, under one lock.
    pub(in crate::execution_engine) fn upsert<R>(&self, k: K, f: impl FnOnce(&mut V) -> R) -> R
    where
        V: Default,
    {
        f(self.shard(&k).lock().entry(k).or_default())
    }

    /// Runs `f` on the value for `k` and removes the entry when `f` leaves it
    /// satisfying `empty`, under one lock.
    pub(in crate::execution_engine) fn with_mut_or_remove<R>(
        &self,
        k: &K,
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

    impl ShardKey for u64 {
        fn shard_key(&self) -> u64 {
            *self
        }
    }
    #[test]
    fn sequential_keys_spread_across_the_shards_and_route_back_to_their_own() {
        let m: ShardedMap<u64, u32> = ShardedMap::new(64);
        for k in 0..64u64 {
            assert_eq!(
                m.insert(k, k as u32),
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
            assert_eq!(
                m.with(&k, |v| *v),
                Some(k as u32),
                "a key must read from its own shard"
            );
            assert_eq!(
                m.with_mut(&k, |v| {
                    *v += 1;
                    *v
                }),
                Some(k as u32 + 1),
                "a key must update in its own shard"
            );
            assert_eq!(
                m.remove(&k),
                Some(k as u32 + 1),
                "a key must remove from its own shard"
            );
            assert!(!m.contains_key(&k), "a removed key must be gone");
        }
    }

    #[test]
    fn a_shard_count_rounds_up_to_a_power_of_two() {
        let m: ShardedMap<u64, u32> = ShardedMap::new(100);
        assert_eq!(
            m.shards.len(),
            128,
            "the mask only works over a power of two"
        );
        assert_eq!(m.mask, 127, "the mask covers every shard");
        let m: ShardedMap<u64, u32> = ShardedMap::new(0);
        assert_eq!(
            m.shards.len(),
            1,
            "zero shards is one shard, not a divide by zero"
        );
    }

    #[test]
    fn no_two_shards_share_a_cacheline() {
        let m: ShardedMap<u64, u32> = ShardedMap::new(8);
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
