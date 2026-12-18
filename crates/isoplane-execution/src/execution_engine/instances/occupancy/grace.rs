//! Cancellation can arrive while the guest is running. A callback holds
//! only the right to signal that owner, even if a dispatch number is reused.
#[cfg(any(test, feature = "test-util"))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use crate::execution_engine::{
    completion::InvocationOwner,
    instances::InstanceManager,
    state::{DispatchAddress, ReadyWork, SettlementLease},
};
use tokio::time::Instant;

#[derive(Clone)]
pub(in crate::execution_engine) struct GraceTarget {
    manager: Weak<InstanceManager>,
    owner: Weak<InvocationOwner>,
    address: DispatchAddress,
}

impl SettlementLease<'_> {
    pub(in crate::execution_engine) fn grace_target(
        &self,
        owner: &Arc<InvocationOwner>,
    ) -> GraceTarget {
        GraceTarget {
            manager: Arc::downgrade(self.0.manager),
            owner: Arc::downgrade(owner),
            address: DispatchAddress {
                instance: self.id(),
                dispatch_id: owner.dispatch_id(),
            },
        }
    }

    pub(in crate::execution_engine) fn grace_status(&self, now: Instant) -> Vec<(u64, bool)> {
        self.0
            .manager
            .active
            .with(&self.id(), |active| {
                active
                    .iter()
                    .map(|dispatch| {
                        (
                            dispatch.owner.dispatch_id(),
                            dispatch.owner.grace().is_some_and(|at| at <= now),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl GraceTarget {
    /// The first cancellation on a dispatch holds its instance against
    /// new starts. A second signal cannot extend that deadline.
    pub(in crate::execution_engine) fn hold(&self, deadline: Instant) -> bool {
        let Some(manager) = self.manager.upgrade() else {
            return false;
        };
        let DispatchAddress {
            instance,
            dispatch_id,
        } = self.address;
        manager
            .active
            .with_mut(&instance, |active| {
                let Some(flight) = active.get(dispatch_id) else {
                    return false;
                };
                if Arc::as_ptr(&flight.owner) != self.owner.as_ptr()
                    || !flight.owner.arm_grace(deadline)
                {
                    return false;
                }
                #[cfg(any(test, feature = "test-util"))]
                if !active.held {
                    manager
                        .metrics
                        .instance_holds
                        .fetch_add(1, Ordering::Relaxed);
                    flight.owner.registration().usage().record_instance_hold();
                }
                active.held = true;
                true
            })
            .unwrap_or(false)
    }

    pub(in crate::execution_engine) fn ready(&self) -> Option<ReadyWork> {
        let DispatchAddress {
            instance,
            dispatch_id,
        } = self.address;
        let owner = self.manager.upgrade()?.owner(instance, dispatch_id)?;
        (Arc::as_ptr(&owner) == self.owner.as_ptr()).then_some(ReadyWork::Dispatch {
            instance,
            dispatch: dispatch_id,
        })
    }
}
