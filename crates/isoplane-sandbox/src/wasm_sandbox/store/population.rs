//! A single atomic sample of hot and parked stores. Each engine is
//! bounded by its u32 instance limit, so both counts fit in one word.
//! A scrape has no reference to a store, its backend or its resources.
use super::{tier_from_u8, InstanceStore, LifecycleTier, Serving};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

#[derive(Default, Debug)]
pub struct StorePopulation(AtomicU64);

pub struct PopulationSnapshot {
    pub hot: u64,
    pub parked: u64,
}

impl StorePopulation {
    pub fn snapshot(&self) -> PopulationSnapshot {
        let value = self.0.load(Ordering::Acquire);
        PopulationSnapshot {
            hot: value >> 32,
            parked: value & u64::from(u32::MAX),
        }
    }

    pub(super) fn change(&self, from: LifecycleTier, to: LifecycleTier) {
        fn weight(tier: LifecycleTier) -> u64 {
            match tier {
                LifecycleTier::Hot => 1 << 32,
                LifecycleTier::Parked => 1,
                LifecycleTier::Discarded => 0,
            }
        }
        // The caller owns this store's previous contribution. An atomic
        // delta replaces it without a transient double count or gap.
        self.0
            .fetch_add(weight(to).wrapping_sub(weight(from)), Ordering::Release);
    }
}

impl InstanceStore {
    /// Begin counting once the activation is admitted to the resident
    /// population. Probes and private initialization do not count.
    pub fn observe_residence(&self, population: &Arc<StorePopulation>) {
        let _exclusive = self.content.residence.lock();
        self.content.population.get_or_init(|| {
            population.change(LifecycleTier::Discarded, self.state());
            population.clone()
        });
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        if !matches!(self.residence.get_mut(), super::Residence::Discarded) {
            self.resources.release();
        }
        if let Some(population) = self.population.get() {
            population.change(
                tier_from_u8(*self.state_hint.get_mut()),
                LifecycleTier::Discarded,
            )
        }
    }
}
