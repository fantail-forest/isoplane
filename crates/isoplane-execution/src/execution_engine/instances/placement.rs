//! Bounded placement. Pressure affects fresh residency only, and a
//! fallback join never changes the cause of a failed acquisition.
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use isoplane_contracts::{
    capacity::CapacityLease,
    guest::invocation::{DispatchKind, DispatchRecord},
    identity::{InstanceId, InvocationId},
};
use isoplane_sandbox::wasm_sandbox::{DispatchScope, SlicePermit, UploadReader};

use super::{
    idle::Allocation,
    reservations,
    resident::{LifecycleTier, ResidentInstance},
    InFlight, InstanceManager, Join, Placement, Release,
};
use crate::execution_engine::{
    completion::InvocationOwner,
    first_activation::{RestorePermit, RestoreResult},
    lifecycle::Registration,
    state::{self, InstanceLease, PlacementError, PlacementRequest, UnstartedInvocation},
};

impl PlacementError {
    pub(in crate::execution_engine) fn from_acquisition(error: anyhow::Error) -> Self {
        if let Some(error) = error.downcast_ref::<isoplane_contracts::capacity::CapacityError>() {
            (*error).into()
        } else if error.is::<reservations::MemoryCapacityUnavailable>() {
            Self::Pressure
        } else if reservations::instance_capacity_exhausted(&error) {
            Self::Busy
        } else if error.is::<state::AcquisitionOperation>() {
            Self::Activation(error)
        } else {
            Self::Acquisition(error)
        }
    }
}

struct StartPermit {
    request: CapacityLease,
    invocation: InvocationId,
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
        record: DispatchRecord,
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
        let entry = &request.entry;
        let revision = entry.revision();
        let target = &request.target;
        if self.tasks.stopped() {
            return Err(PlacementError::Stopped);
        }
        if request.cancel.is_cancelled() {
            return Err(PlacementError::Cancelled);
        }
        if request.deadline.expired() {
            return Err(PlacementError::Expired);
        }
        if entry.id() != target.registration()
            || entry.tenant() != target.tenant()
            || revision.app != target.app()
            || revision.version != target.version()
        {
            return Err(PlacementError::Stale);
        }
        Ok(())
    }

    /// A first-use permit is obtained before asking for a worker. The
    /// permit itself is the only authority to perform a private restore.
    pub(in crate::execution_engine) async fn begin(
        &self,
        request: &PlacementRequest,
    ) -> Result<Option<RestorePermit>, PlacementError> {
        self.check(request)?;
        if let Some(id) = request.target.instance() {
            if self
                .registration(id)
                .is_none_or(|entry| !Arc::ptr_eq(&entry, &request.entry))
            {
                return Err(PlacementError::Stale);
            }
        }
        request.entry.first_activation().begin().await
    }

    pub(in crate::execution_engine) fn restore_candidate(
        &self,
        job: &mut UnstartedInvocation,
        permit: RestorePermit,
    ) -> Result<(), PlacementError> {
        let request = job.completion.placement()?;
        self.check(&request)?;
        let started = Instant::now();
        let gate = request.entry.first_activation();
        let restore = self.restore_private(&request.entry, request.expires());
        match restore {
            Ok(store) => {
                gate.complete(permit, RestoreResult::Restored)?;
                self.note_acquired(Allocation::Restored, started.elapsed());
                // Cancellation after restore began can skip entry, but
                // cannot undo the deployment's first successful restore.
                self.check(&request)?;
                job.provisional = Some(store);
                Ok(())
            }
            Err(error) => {
                if matches!(error, PlacementError::Activation(_)) {
                    gate.complete(permit, RestoreResult::Failed)?;
                }
                Err(error)
            }
        }
    }

    /// Recheck the pin with both the instance guard and sandbox claim held.
    /// The request lease stays local until all checks, including the second
    /// cancellation check after reservation, have succeeded.
    fn authorize_start(
        &self,
        slot: &Arc<ResidentInstance>,
        source: Allocation,
        request: &PlacementRequest,
    ) -> Result<StartPermit, Withdrawal> {
        self.check(request)?;
        if request.target.instance().is_some_and(|id| id != slot.id())
            || self
                .registration(slot.id())
                .is_none_or(|entry| !Arc::ptr_eq(&entry, &request.entry))
        {
            return Err(PlacementError::Stale.into());
        }
        let lease = self.reserve_request(slot, request)?;
        self.check(request)?;
        if !self.admit_start(slot, source) {
            return if request.target.instance().is_some() {
                Err(PlacementError::Stale.into())
            } else {
                Err(Withdrawal::Retry)
            };
        }
        Ok(StartPermit {
            request: lease,
            invocation: request.invocation,
        })
    }

    /// Commit one reserved start to the generation that accepted it. A
    /// refusal must relinquish the store before returning it to the pool.
    pub(in crate::execution_engine) fn start<'s>(
        self: &Arc<Self>,
        start: InstanceLease,
        permit: SlicePermit<'s>,
    ) -> StartDecision<'s> {
        let (resident, source, job) = start.into_parts();
        let slot = &resident;
        let plan = job
            .completion
            .placement()
            .map_err(Withdrawal::Failed)
            .and_then(|request| self.authorize_start(slot, source, &request));
        let StartPermit {
            request,
            invocation,
        } = match plan {
            Ok(plan) => plan,
            Err(reason) => {
                drop(permit);
                let release = self.cancel_start(job.completion.registration(), slot, source);
                return StartDecision::Withdraw {
                    job: Box::new(job),
                    release,
                    reason,
                };
            }
        };

        let UnstartedInvocation {
            mut rec,
            responder,
            stream,
            upload,
            completion: owner,
            ..
        } = job;
        let joined = source == Allocation::Joined;
        if joined {
            self.note_acquired(source, Duration::ZERO);
        }
        owner.acquired(slot.id(), source.label());
        let upload = match &rec.kind {
            DispatchKind::Http(_) => Some(upload.unwrap_or_else(|| UploadReader::new(None, false))),
            DispatchKind::Background => None,
        };
        let scope = DispatchScope::request(rec.dispatch_id, invocation, upload, stream);
        rec.cancel_future = slot.scopes().start_request(scope, owner.clone());
        self.insert_active(
            slot.id(),
            InFlight::request(owner.clone(), request, responder),
            joined,
        );

        // A join must never observe an offered instance without its owner.
        // Debug initialization runs inside the exclusive first request.
        let entry = owner.registration();
        if entry.debug_backstop().is_none() {
            self.share(entry, slot);
        }
        slot.record_dispatch(&rec);
        #[cfg(any(test, feature = "test-util"))]
        if matches!(rec.kind, DispatchKind::Http(_)) {
            entry.usage().record_dispatch();
        }
        StartDecision::Enter {
            permit,
            record: rec,
            owner,
        }
    }

    /// A named resident can join or be reused. Never activate on a miss.
    fn acquire_exact(
        &self,
        entry: &Arc<Registration>,
        id: InstanceId,
    ) -> Result<(Arc<ResidentInstance>, Allocation), PlacementError> {
        if self
            .registration(id)
            .is_none_or(|current| !Arc::ptr_eq(entry, &current))
        {
            return Err(PlacementError::Stale);
        }
        let mut shared = entry.generation().shared.lock();
        if let Join::Joined(slot) = self.join_listed(&mut shared, true, Some(id)) {
            return Ok((slot, Allocation::Joined));
        }
        if let Some(slot) = entry
            .generation()
            .pool
            .take_idle(id, |slot| slot.state() == LifecycleTier::Parked)
        {
            return Ok((slot, Allocation::Reused));
        }
        Err(PlacementError::Busy)
    }

    /// A successful placement transfers the original owner into its lease.
    /// Every miss returns that same owner for settlement by the caller.
    pub(in crate::execution_engine) fn acquire(
        &self,
        mut job: UnstartedInvocation,
    ) -> Result<InstanceLease, (Box<UnstartedInvocation>, PlacementError)> {
        match self.assign(&mut job) {
            Ok((slot, source)) => Ok(InstanceLease::reserved(slot, source, job)),
            Err(error) => Err((Box::new(job), error)),
        }
    }

    fn assign(
        &self,
        job: &mut UnstartedInvocation,
    ) -> Result<(Arc<ResidentInstance>, Allocation), PlacementError> {
        let request = job.completion.placement()?;
        self.check(&request)?;
        let entry = &request.entry;
        // The publication fence has completed off-worker. Only this start
        // can publish the store it restored on its previous turn.
        if let Some(store) = job.provisional.take() {
            self.track(entry, &store.0);
            return Ok((store.0, Allocation::Restored));
        }
        let _acquisition = tracing::info_span!("acquire").entered();
        let started = Instant::now();
        if let Some(id) = request.target.instance() {
            return self.acquire_exact(entry, id);
        }
        let (idle, held) = match self.place(entry) {
            Placement::Joined(slot) => return Ok((slot, Allocation::Joined)),
            Placement::Acquire { idle, held } => (idle, held),
        };
        let acquired = self.acquire_resident(entry, idle, request.expires());
        let (slot, allocation) = match acquired {
            Ok(v) => v,
            Err(error) => {
                self.check(&request)?;
                let cause = PlacementError::from_acquisition(error);
                if matches!(
                    cause,
                    PlacementError::Stopped | PlacementError::Expired | PlacementError::Cancelled
                ) {
                    return Err(cause);
                }
                // A failed attempt to create fresh residency leaves the
                // existing generation eligible for one queued join.
                if let Join::Joined(slot) = self.join_shared(entry, true) {
                    return Ok((slot, Allocation::Joined));
                }
                if matches!(cause, PlacementError::Pressure) {
                    self.metrics.memory_refusals.fetch_add(1, Ordering::Relaxed);
                }
                return Err(cause);
            }
        };
        self.note_acquired(allocation, started.elapsed());
        if held && allocation == Allocation::Restored {
            job.completion.activated_for_hold();
            #[cfg(any(test, feature = "test-util"))]
            {
                self.metrics
                    .activations_for_holds
                    .fetch_add(1, Ordering::Relaxed);
                entry.usage().record_activation_for_hold();
            }
        }
        Ok((slot, allocation))
    }

    /// The metrics for how a dispatch got its instance.
    fn note_acquired(&self, src: Allocation, took: Duration) {
        match src {
            Allocation::Reused => {}
            Allocation::Restored => {
                self.metrics.activation_us.record(took.as_micros() as u64);
                #[cfg(any(test, feature = "test-util"))]
                self.metrics
                    .served_activated
                    .fetch_add(1, Ordering::Relaxed);
            }
            Allocation::Joined => {
                #[cfg(any(test, feature = "test-util"))]
                self.metrics.served_shared.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}
