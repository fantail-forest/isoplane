//! The settlement phase borrows one worker turn. It can inspect and
//! release its occupants but cannot acquire another store or enter a guest.
#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::Ordering;
use std::sync::Arc;

use isoplane_contracts::identity::InstanceId;

use super::{
    resident::{LifecycleTier, ResidentInstance},
    InstanceLease, InstanceManager,
};
use crate::execution_engine::{
    background::BackgroundWork,
    state::{scope::InstanceExecution, ExecutionLease, SettlementLease, UnstartedInvocation},
};

pub(in crate::execution_engine) struct Settling<'a> {
    pub(super) manager: &'a Arc<InstanceManager>,
    pub(super) slot: &'a Arc<ResidentInstance>,
}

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

    pub(in crate::execution_engine) fn scopes(&self) -> &InstanceExecution {
        self.0.slot.scopes()
    }

    pub(in crate::execution_engine) fn background(&self) -> &Arc<BackgroundWork> {
        self.0.slot.background()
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
    pub(in crate::execution_engine) fn evict(&self, refuse: impl FnMut(UnstartedInvocation, bool)) {
        self.0.manager.withdraw_starts(self.id(), refuse);
        self.0.manager.discard(self.0.slot);
    }

    /// Recheck the sandbox's last empty-stack measurement on every return.
    /// Memory cannot shrink. An instance at its ceiling may finish admitted
    /// requests but cannot be reused or take any pending joins.
    pub(in crate::execution_engine) fn observe_memory(&self, high_water: u64) {
        let slot = self.0.slot;
        if slot.state() == LifecycleTier::Discarded {
            return;
        }
        let bytes = high_water.max(slot.memory_bytes());
        if bytes < slot.memory_limit() || !slot.retire() {
            return;
        }
        #[cfg(any(test, feature = "test-util"))]
        self.0
            .manager
            .metrics
            .memory_limit_retirements
            .fetch_add(1, Ordering::Relaxed);
        tracing::info!(tenant=%slot.tenant(),instance=%slot.id(),
            memory_mib=bytes>>20,limit_mib=slot.memory_limit()>>20,
            "instance reached its memory limit and will retire after active requests");
    }
}
