//! Bounded placement. Pressure affects fresh residency only, and a
//! fallback join never changes the cause of a failed acquisition.
use crate::execution_engine::accounting::statistics::Count;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use isoplane_contracts::{
    capacity::CapacityLease,
    guest::invocation::GuestDispatch,
    identity::{InstanceId, InvocationId},
};
use isoplane_sandbox::wasm_sandbox::SlicePermit;

use super::{
    generation::{Join, JoinPolicy, Placement},
    idle::Allocation,
    resident::ResidentInstance,
    InFlight, InstanceLease, InstanceManager, ProvisionalStore, Release,
};
use crate::execution_engine::{
    completion::InvocationOwner,
    first_activation::RestorePermit,
    lifecycle::Registration,
    state::{PlacementError, PlacementRequest, StartLease, StartedInvocation, UnstartedInvocation},
};

/// Carries one pinned acquisition across waits for publication. The
/// scheduler cannot detach the private store or offer it to another start.
pub(in crate::execution_engine) struct PlacementWait {
    request: Arc<PlacementRequest>,
    restored: Option<ProvisionalStore>,
}

impl PlacementWait {
    pub(in crate::execution_engine) fn new(request: Arc<PlacementRequest>) -> Self {
        Self {
            request,
            restored: None,
        }
    }

    pub(in crate::execution_engine) fn request(&self) -> &Arc<PlacementRequest> {
        &self.request
    }
}

/// A placement grant belongs to one waiting invocation. Only a worker
/// with a CPU lease can turn it into a resident reservation.
pub(in crate::execution_engine) struct PlacementTurn {
    invocation: InvocationId,
    action: PlacementAction,
}

enum PlacementAction {
    Reserve,
    Restore(RestorePermit),
    Publish(ProvisionalStore),
}

pub(in crate::execution_engine) enum Acquisition {
    Reserved(InstanceLease),
    Pending(PlacementWait),
}

pub(in crate::execution_engine) enum Withdrawal {
    Retry,
    Failed(PlacementError),
}

impl From<PlacementError> for Withdrawal {
    fn from(error: PlacementError) -> Self {
        Self::Failed(error)
    }
}

/// Enter carries exactly the record that is now active on this instance.
/// A withdrawn reservation never transfers the responder or the request slot.
pub(in crate::execution_engine) enum StartDecision<'s> {
    Enter {
        permit: SlicePermit<'s>,
        record: GuestDispatch,
        owner: Arc<InvocationOwner>,
    },
    Withdraw {
        job: Box<UnstartedInvocation>,
        release: Release,
        reason: Withdrawal,
    },
}

impl InstanceManager {
    fn check(&self, request: &PlacementRequest) -> Result<(), PlacementError> {
        if self.tasks.stopped() {
            return Err(PlacementError::Stopped);
        }
        request.check().map_err(PlacementError::from)
    }

    /// A first-use permit is obtained before asking for a worker. The
    /// permit itself is the only authority to perform a private restore.
    pub(in crate::execution_engine) async fn begin(
        &self,
        waiting: PlacementWait,
    ) -> Result<PlacementTurn, PlacementError> {
        let PlacementWait { request, restored } = waiting;
        self.check(&request)?;
        if request
            .instance()
            .is_some_and(|id| !self.residents.belongs_to(id, request.entry()))
        {
            return Err(PlacementError::Stale);
        }
        let action = match (request.entry().begin_restore().await?, restored) {
            (None, None) => PlacementAction::Reserve,
            (Some(permit), None) => PlacementAction::Restore(permit),
            (None, Some(store)) => PlacementAction::Publish(store),
            (Some(_), Some(_)) => return Err(PlacementError::Stale),
        };
        self.check(&request)?;
        Ok(PlacementTurn {
            invocation: request.invocation(),
            action,
        })
    }

    /// A waiting join may outlive the slice that made it eligible.
    /// A fresh template at its memory limit may run its initial request.
    fn recheck_start(&self, slot: &ResidentInstance, source: Allocation) -> bool {
        if source != Allocation::Restored && !slot.accepts_another_request() {
            slot.retire();
            return false;
        }
        source != Allocation::Joined || self.occupancy.can_start_join(slot.id())
    }

    /// Only the final decision under the placement guard renews the idle window.
    pub(super) fn admit_start(&self, slot: &ResidentInstance, source: Allocation) -> bool {
        if !self.recheck_start(slot, source) {
            return false;
        }
        if !slot.scopes().idle_deadline().admit() {
            slot.retire();
            return false;
        }
        true
    }

    fn authorize_start(
        &self,
        slot: &Arc<ResidentInstance>,
        source: Allocation,
        request: &PlacementRequest,
        permit: &SlicePermit<'_>,
    ) -> Result<CapacityLease, Withdrawal> {
        self.check(request)?;
        if !permit.permits(slot.id())
            || request.instance().is_some_and(|id| id != slot.id())
            || !self.residents.belongs_to(slot.id(), request.entry())
        {
            return Err(PlacementError::Stale.into());
        }
        let unavailable = if request.instance().is_some() {
            Withdrawal::Failed(PlacementError::Stale)
        } else {
            Withdrawal::Retry
        };
        // An obsolete join returns to scheduling even if the host could
        // no longer grant a request slot on the original instance.
        if !self.recheck_start(slot, source) {
            return Err(unavailable);
        }
        let lease = self.reserve_request(slot, request)?;
        let _placement = self.placement(request.entry());
        self.check(request)?;
        if !self.admit_start(slot, source) {
            return Err(unavailable);
        }
        Ok(lease)
    }

    /// Commit one reserved start to the generation that accepted it. A
    /// refusal must relinquish the store before returning it to the pool.
    pub(in crate::execution_engine) fn start<'s>(
        self: &Arc<Self>,
        start: StartLease,
        permit: SlicePermit<'s>,
    ) -> StartDecision<'s> {
        let (resident, source, job) = start.into_parts();
        let slot = &resident;
        let plan = job
            .owner()
            .placement()
            .map_err(|error| Withdrawal::Failed(error.into()))
            .and_then(|request| self.authorize_start(slot, source, &request, &permit));
        let request = match plan {
            Ok(plan) => plan,
            Err(reason) => {
                drop(permit);
                let release = self.cancel_start(job.owner().registration(), slot, source);
                return StartDecision::Withdraw {
                    job: Box::new(job),
                    release,
                    reason,
                };
            }
        };

        let joined = source == Allocation::Joined;
        if joined {
            self.note_acquired(source, Duration::ZERO);
        }
        let StartedInvocation {
            record,
            owner,
            responder,
        } = job.enter(slot.id(), source.label(), |scope, attribution| {
            slot.scopes().start_request(scope, attribution)
        });
        self.occupancy.insert_active(
            slot.id(),
            InFlight::request(owner.clone(), request, responder),
            joined,
        );

        // A join must never observe an offered instance without its owner.
        // Debug initialization runs inside the exclusive first request.
        let entry = owner.registration();
        if !entry.single_use() {
            self.placement(entry).offer(slot);
        }
        slot.record_dispatch(&record);
        #[cfg(any(test, feature = "test-util"))]
        if owner.is_request() {
            entry.usage().record_dispatch();
        }
        StartDecision::Enter {
            permit,
            record,
            owner,
        }
    }

    /// A named resident can join or be reused. Never activate on a miss.
    fn acquire_exact(
        &self,
        entry: &Arc<Registration>,
        id: InstanceId,
    ) -> Result<InstanceLease, PlacementError> {
        if !self.residents.belongs_to(id, entry) {
            return Err(PlacementError::Stale);
        }
        let mut placement = self.placement(entry);
        if let Join::Joined(slot) = placement.join(JoinPolicy::Named(id)) {
            return Ok(InstanceLease::reserved(slot, Allocation::Joined));
        }
        if let Some(slot) = placement.take_parked(id) {
            return Ok(InstanceLease::reserved(slot, Allocation::Reused));
        }
        Err(PlacementError::Busy)
    }

    /// The scheduler retains the unstarted invocation throughout placement.
    /// First-use waiting has already completed off-worker. Pressure, failed
    /// activation and exhaustion are terminal after the last bounded join.
    pub(in crate::execution_engine) fn acquire(
        &self,
        request: Arc<PlacementRequest>,
        turn: PlacementTurn,
    ) -> Result<Acquisition, PlacementError> {
        self.check(&request)?;
        if request.invocation() != turn.invocation {
            return Err(PlacementError::Stale);
        }
        match turn.action {
            PlacementAction::Reserve => self.reserve_instance(&request).map(Acquisition::Reserved),
            PlacementAction::Restore(permit) => {
                let _span = tracing::info_span!("acquire", placement = "first_restore").entered();
                let started = Instant::now();
                let store = permit.restore(request.entry().id(), || {
                    self.restore_private(request.entry(), request.expires())
                })?;
                self.note_acquired(Allocation::Restored, started.elapsed());
                // The first restore belongs to the deployment even if the
                // original client left while the worker was restoring.
                self.check(&request)?;
                Ok(Acquisition::Pending(PlacementWait {
                    request,
                    restored: Some(store),
                }))
            }
            PlacementAction::Publish(ProvisionalStore(slot)) => {
                self.residents.track(request.entry(), &slot, &self.metrics);
                Ok(Acquisition::Reserved(InstanceLease::reserved(
                    slot,
                    Allocation::Restored,
                )))
            }
        }
    }

    fn reserve_instance(
        &self,
        request: &PlacementRequest,
    ) -> Result<InstanceLease, PlacementError> {
        let entry = request.entry();
        let _acquisition = tracing::info_span!("acquire").entered();
        let started = Instant::now();
        if let Some(id) = request.instance() {
            return self.acquire_exact(entry, id);
        }
        let (idle, held) = match self.placement(entry).select() {
            Placement::Joined(slot) => {
                return Ok(InstanceLease::reserved(slot, Allocation::Joined))
            }
            Placement::Acquire { idle, held } => (idle, held),
        };
        let acquired = self.acquire_resident(entry, idle, request.expires());
        let (slot, allocation) = match acquired {
            Ok(v) => v,
            Err(cause) => {
                self.check(request)?;
                if matches!(
                    cause,
                    PlacementError::Stopped
                        | PlacementError::Expired
                        | PlacementError::Cancelled
                        | PlacementError::HostPanic
                ) {
                    return Err(cause);
                }
                // A failed attempt to create fresh residency leaves the
                // existing generation eligible for one queued join.
                if let Join::Joined(slot) = self.placement(entry).join(JoinPolicy::Queued) {
                    return Ok(InstanceLease::reserved(slot, Allocation::Joined));
                }
                if matches!(cause, PlacementError::Pressure) {
                    self.metrics.count(Count::MemoryRefusal);
                }
                return Err(cause);
            }
        };
        self.note_acquired(allocation, started.elapsed());
        let lease = InstanceLease::reserved(slot, allocation);
        if held && allocation == Allocation::Restored {
            #[cfg(any(test, feature = "test-util"))]
            {
                self.metrics.count(Count::ActivationForHold);
                entry.usage().record_activation_for_hold();
            }
            return Ok(lease.activated_for_hold());
        }
        Ok(lease)
    }

    /// The metrics for how a dispatch got its instance.
    fn note_acquired(&self, src: Allocation, took: Duration) {
        match src {
            Allocation::Reused => {}
            Allocation::Restored => {
                self.metrics.activated(took);
            }
            Allocation::Joined => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.count(Count::Join);
            }
        }
    }
}
