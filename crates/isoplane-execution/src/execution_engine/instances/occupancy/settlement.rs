//! The settlement phase borrows one worker turn. It can inspect and
//! release its occupants but cannot acquire another store or enter a guest.
#[cfg(any(test, feature = "test-util"))]
use crate::execution_engine::accounting::statistics::Count;
use std::sync::Arc;

use isoplane_contracts::identity::{DispatchId, InstanceId};

use super::super::{resident::LifecycleTier, Closed, Release};
use super::{InstanceLease, InstanceManager, Removal, SettlementScopes, Settling, WithdrawnStart};
use crate::execution_engine::{
    background::BackgroundSettlement,
    lifecycle::Registration,
    state::{ExecutionLease, SettlementLease},
};

impl InstanceManager {
    pub(in crate::execution_engine) fn settlement<'turn>(
        self: &'turn Arc<Self>,
        execution: &'turn ExecutionLease<'_>,
    ) -> SettlementLease<'turn> {
        InstanceLease(Settling {
            manager: self,
            slot: execution.resident(),
        })
    }
}

impl SettlementLease<'_> {
    pub(in crate::execution_engine) fn id(&self) -> InstanceId {
        self.0.slot.id()
    }

    pub(in crate::execution_engine) fn scopes(&self) -> SettlementScopes<'_> {
        self.0.slot.scopes().settlement()
    }

    pub(in crate::execution_engine) fn background(&self) -> BackgroundSettlement<'_> {
        self.0.slot.background().settlement()
    }

    pub(in crate::execution_engine) fn occupied(&self) -> bool {
        self.0.manager.occupied(self.id())
    }

    pub(in crate::execution_engine) fn park(&self) -> bool {
        let slot = self.0.slot;
        match slot.park() {
            Ok(()) => true,
            Err(refused) => {
                self.0
                    .manager
                    .note_refused_transition(slot.tenant(), refused);
                false
            }
        }
    }

    /// Prevent any more guest entries before settling the remaining owners.
    pub(in crate::execution_engine) fn discard_store(&self) {
        self.0.slot.discard();
    }

    /// Remove the last reservations and resident once every owner has ended.
    pub(in crate::execution_engine) fn evict(&self, refuse: impl FnMut(WithdrawnStart)) {
        self.0.manager.occupancy.withdraw_starts(self.id(), refuse);
        self.0.manager.discard(self.0.slot);
    }

    /// Recheck the sandbox's last empty-stack measurement on every return.
    /// Memory cannot shrink. An instance at its ceiling may finish admitted
    /// requests but cannot be reused or take any pending joins.
    pub(in crate::execution_engine) fn observe_memory(&self) {
        let slot = self.0.slot;
        if slot.state() == LifecycleTier::Discarded || slot.below_memory_limit() || !slot.retire() {
            return;
        }
        #[cfg(any(test, feature = "test-util"))]
        self.0.manager.metrics.count(Count::MemoryRetirement);
        tracing::info!(tenant=%slot.tenant(),instance=%slot.id(),
            memory_mib=slot.memory_bytes()>>20,limit_mib=slot.memory_limit()>>20,
            "instance reached its memory limit and will retire after active requests");
    }
}

impl SettlementLease<'_> {
    /// Serialize departure with placement. The caller closes its operation
    /// scope in this interval, then receives the settlement guard back after
    /// the shared list is unlocked. No observer runs under the placement lock.
    pub(in crate::execution_engine) fn release<T>(
        &self,
        entry: &Arc<Registration>,
        dispatch: DispatchId,
        close: impl FnOnce(Removal) -> Closed<T>,
    ) -> (T, Release) {
        let manager = self.0.manager;
        let placement = manager.placement(entry);
        let removal = self.detach(dispatch);
        let occupied = removal.occupied;
        let Closed { settlement, reuse } = close(removal);
        let release = manager.finish_placement(placement, self.0.slot, occupied, reuse);
        (settlement, release)
    }
}
