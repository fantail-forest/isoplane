//! Cancellation can arrive while the guest is running. A callback holds
//! only the right to signal that owner, even if a dispatch number is reused.
use super::Occupancy;
use isoplane_contracts::identity::DispatchId;
use std::sync::{Arc, Weak};

use crate::execution_engine::{
    completion::InvocationOwner,
    lifecycle::Registration,
    state::{DispatchAddress, ReadyWork, SettlementLease},
};
use tokio::time::Instant;

/// A single observation under the admission hold. Completion settles this
/// group after the occupancy lock is released.
pub(in crate::execution_engine) struct GraceStatus {
    pub(in crate::execution_engine) registration: Arc<Registration>,
    pub(in crate::execution_engine) expired: Vec<DispatchId>,
    pub(in crate::execution_engine) collateral: Vec<DispatchId>,
}

#[derive(Clone)]
pub(in crate::execution_engine) struct GraceTarget {
    occupancy: Weak<Occupancy>,
    owner: Weak<InvocationOwner>,
    address: DispatchAddress,
}

impl SettlementLease<'_> {
    pub(in crate::execution_engine) fn grace_target(
        &self,
        owner: &Arc<InvocationOwner>,
    ) -> GraceTarget {
        GraceTarget {
            occupancy: Arc::downgrade(&self.0.manager.occupancy),
            owner: Arc::downgrade(owner),
            address: DispatchAddress {
                instance: self.id(),
                dispatch_id: owner.dispatch_id(),
            },
        }
    }

    pub(in crate::execution_engine) fn grace_status(&self) -> Option<GraceStatus> {
        self.0
            .manager
            .occupancy
            .active
            .with(&self.id(), |active| {
                if !active.held {
                    return None;
                }
                let now = Instant::now();
                let mut expired = Vec::new();
                let mut collateral = Vec::new();
                for dispatch in active.iter() {
                    let owner = &dispatch.owner;
                    if owner.grace().is_some_and(|at| at <= now) {
                        expired.push(owner.dispatch_id());
                    } else {
                        collateral.push(owner.dispatch_id());
                    }
                }
                Some(GraceStatus {
                    registration: active.iter().next()?.owner.registration().clone(),
                    expired,
                    collateral,
                })
            })
            .flatten()
    }
}

impl GraceTarget {
    /// The first cancellation on a dispatch holds its instance against
    /// new starts. A second signal cannot extend that deadline.
    pub(in crate::execution_engine) fn hold(&self, deadline: Instant) -> bool {
        let Some(occupancy) = self.occupancy.upgrade() else {
            return false;
        };
        let DispatchAddress {
            instance,
            dispatch_id,
        } = self.address;
        occupancy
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
                    flight
                        .owner
                        .registration()
                        .accounting()
                        .record_instance_hold();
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
        let owner = self.occupancy.upgrade()?.owner(instance, dispatch_id)?;
        (Arc::as_ptr(&owner) == self.owner.as_ptr()).then_some(ReadyWork::Dispatch {
            instance,
            dispatch: dispatch_id,
        })
    }
}
