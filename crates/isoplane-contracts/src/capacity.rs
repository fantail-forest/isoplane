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
    /// A newly admitted invocation or its next placement attempt.
    Start(InvocationId),
    /// A resident with a queued start, ready result or background turn.
    Wake(InstanceId),
    /// A turn on the disposable application initializer.
    Preparation,
    /// A disposable probe for the named registration.
    Readiness(crate::identity::RegistrationId),
}

/// One charge against a revision and all applicable application and process limits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CapacityRequest {
    /// Charged before activation through discard, including draining stores.
    Instance {
        /// Starting and draining versions share the application limit.
        revision: Revision,
        /// Reserved identity for the pending activation.
        instance: InstanceId,
    },
    /// Includes the page-aligned margin needed to drain admitted work.
    Memory {
        /// Deployment responsible for the memory charge.
        revision: Revision,
        /// Absent for a disposable application initializer.
        instance: Option<InstanceId>,
        /// Full ceiling in bytes, reserved before mapping the store.
        bytes: u64,
    },
    /// A slot survives every park, regardless of response delivery.
    RequestSlot {
        /// Deployment under which the instance was reserved.
        revision: Revision,
        /// Resident that will run this request.
        instance: InstanceId,
        /// The accepted attempt that holds the slot until settlement.
        invocation: InvocationId,
    },
    /// Released on return from one turn, including an unwound call.
    WorkerTurn {
        /// Deployment charged for this turn.
        revision: Revision,
        /// Identifies the beneficiary before a worker enters the store.
        work: WorkClass,
    },
}

impl CapacityRequest {
    /// The deployment charged for this resource.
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
    /// Decide in the first poll even when no deadline was supplied.
    TryNow(Option<Instant>),
    /// Allow queuing until a grant, closure, cancellation or the optional deadline.
    Wait(Option<Instant>),
}

impl ReservationPolicy {
    /// The first instant at which a grant would be too late.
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

/// Reservation failed before the caller acquired a lease.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CapacityError {
    /// The request exceeds a limit or an immediate grant is unavailable.
    #[error("resource limit reached")]
    Exhausted,
    /// The reservation deadline was reached before the grant.
    #[error("reservation deadline expired")]
    Expired,
    /// The provider could not decide the request.
    #[error("capacity provider unavailable")]
    Unavailable,
    /// The provider has closed intake. Existing charges remain in force.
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
    /// Transfer the charged resource guard to the lease. Dropping the lease returns the
    /// charge.
    pub fn hold(guard: impl Send + Sync + 'static) -> Self {
        Self {
            _return: Box::new(guard),
        }
    }
}

/// The host grants capacity. Execution chooses the work, handles pressure and holds each
/// lease for the resource lifetime.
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

    /// Synchronous fixtures must never block their own initialization worker.
    #[cfg(any(test, feature = "test-util"))]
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
    /// Maximum cumulative occupied time across initialization turns.
    pub occupancy_ms: u32,
    /// Elapsed limit including waits for operations and capacity.
    pub wall_ms: u32,
    /// Maximum guest log bytes accepted during this attempt.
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
