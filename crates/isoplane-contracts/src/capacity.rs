//! A grant belongs to one resource owner. A wait can be abandoned up
//! to the point a lease is returned. Refusal never transfers an obligation.

use crate::identity::{InstanceId, InvocationId, Revision};
use std::sync::Arc;
use tokio::{
    sync::{Mutex, OwnedMutexGuard},
    time::Instant,
};

/// Work being scheduled. A wake selects a specific operation only after
/// the scheduler has claimed the instance, so it has no request ID yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkClass {
    Start(InvocationId),
    Wake(InstanceId),
    Preparation,
    Readiness(crate::identity::RegistrationId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CapacityRequest {
    /// Charged before activation through discard, including draining stores.
    Instance {
        revision: Revision,
        instance: InstanceId,
    },
    /// Includes the page-aligned margin needed to drain admitted work.
    Memory {
        revision: Revision,
        instance: Option<InstanceId>,
        bytes: u64,
    },
    /// A slot survives every park, regardless of response delivery.
    RequestSlot {
        revision: Revision,
        instance: InstanceId,
        invocation: InvocationId,
    },
    /// Released on return from one turn, including an unwound call.
    WorkerTurn { revision: Revision, work: WorkClass },
}

impl CapacityRequest {
    pub fn revision(&self) -> &Revision {
        match self {
            Self::Instance { revision, .. }
            | Self::Memory { revision, .. }
            | Self::RequestSlot { revision, .. }
            | Self::WorkerTurn { revision, .. } => revision,
        }
    }
}

/// An explicit expiry never grants permission to queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReservationPolicy {
    TryNow(Option<Instant>),
    Wait(Option<Instant>),
}

impl ReservationPolicy {
    pub fn deadline(self) -> Option<Instant> {
        match self {
            Self::TryNow(deadline) | Self::Wait(deadline) => deadline,
        }
    }

    /// Closure takes precedence, including exactly at the deadline.
    pub fn check(self, closed: bool) -> Result<(), CapacityError> {
        if closed {
            Err(CapacityError::Stopped)
        } else if self.deadline().is_some_and(|at| Instant::now() >= at) {
            Err(CapacityError::Expired)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CapacityError {
    #[error("resource limit reached")]
    Exhausted,
    #[error("reservation deadline expired")]
    Expired,
    #[error("capacity provider unavailable")]
    Unavailable,
    #[error("capacity provider closed")]
    Stopped,
}

/// A unique, movable charge. The provider supplies a guard whose destructor
/// returns the grant. Releasing this handle never chooses an eviction victim.
#[must_use = "dropping the lease releases capacity"]
pub struct CapacityLease {
    _return: Box<dyn Send + Sync>,
}

impl CapacityLease {
    pub fn hold(guard: impl Send + Sync + 'static) -> Self {
        Self {
            _return: Box::new(guard),
        }
    }
}

#[async_trait::async_trait]
pub trait ExecutionCapacity: Send + Sync + 'static {
    /// Advisory for speculative mapping and refusal classification. A
    /// positive reservation is still required under the provider's lock.
    fn starts_paused(&self) -> bool {
        false
    }

    /// TryNow must complete in its first poll, including refusal. Dropping a
    /// pending Wait must not leave an outstanding charge.
    async fn reserve(
        &self,
        request: CapacityRequest,
        policy: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError>;
}

/// One offline initializer per build authority. No application revision
/// exists at this stage. Clones share both the limit and the wait queue.
#[derive(Clone, Default)]
pub struct InitializationSlot {
    slot: Arc<Mutex<()>>,
}

impl InitializationSlot {
    /// Abandoning a wait leaves the slot available to the next builder.
    pub async fn reserve(&self) -> InitializationReservation {
        InitializationReservation {
            _slot: self.slot.clone().lock_owned().await,
        }
    }

    /// A synchronous builder must never block its own initialization worker.
    pub fn try_reserve(&self) -> Result<InitializationReservation, CapacityError> {
        let slot = self
            .slot
            .clone()
            .try_lock_owned()
            .map_err(|_| CapacityError::Exhausted)?;
        Ok(InitializationReservation { _slot: slot })
    }
}

/// Moves from the builder to the sandbox. The worker holds this through
/// verification or until it has stopped after an error or cancellation.
#[must_use = "dropping the reservation releases initialization capacity"]
pub struct InitializationReservation {
    _slot: OwnedMutexGuard<()>,
}

/// Cumulative limits for one disposable initializer. A wake never renews them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InitializationLimits {
    pub occupancy_ms: u32,
    pub wall_ms: u32,
    pub log_bytes: usize,
}

impl Default for InitializationLimits {
    fn default() -> Self {
        Self {
            occupancy_ms: 30_000,
            wall_ms: 60_000,
            log_bytes: 64 * 1024,
        }
    }
}
