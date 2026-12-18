//! A start keeps its backlog permit until a worker can enter or refuse it.
//! A wake holds its own resident reservation through the same wait.
use std::sync::Arc;

use futures::FutureExt;
use isoplane_contracts::{
    capacity::{CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy, WorkClass},
    identity::{InstanceId, Revision},
};
use tokio::sync::OwnedSemaphorePermit;

use super::{SliceScheduler, Visit, WakeReservation};
use crate::execution_engine::{
    completion::{InvocationCompletion, TurnRecovery},
    first_activation::RestorePermit,
    instances::InstanceManager,
    state::{PlacementError, PlacementRequest, UnstartedCause, UnstartedInvocation},
};

pub(super) struct TurnGrant {
    _worker: CapacityLease,
    restore: Option<RestorePermit>,
}

pub(super) type Grant = Result<TurnGrant, PlacementError>;

pub(super) struct WaitingStart {
    job: Box<UnstartedInvocation>,
    _place: OwnedSemaphorePermit,
}

pub(super) type Waiting = Visit<WaitingStart>;

pub(super) enum Selection {
    New(Waiting),
    Resumed(Waiting, Grant),
}

impl Selection {
    pub(super) fn dispatch(job: Box<UnstartedInvocation>, place: OwnedSemaphorePermit) -> Self {
        Self::New(Visit::Dispatch(WaitingStart { job, _place: place }))
    }

    pub(super) fn wake(reservation: WakeReservation) -> Self {
        Self::New(Visit::Wake(reservation))
    }

    fn waiting(&self) -> &Waiting {
        match self {
            Self::New(work) | Self::Resumed(work, _) => work,
        }
    }

    pub(super) fn application(&self) -> &str {
        &self.waiting().revision().app
    }

    pub(super) fn recovery(&self) -> Option<TurnRecovery> {
        match self.waiting() {
            Visit::Dispatch(start) => Some(start.job.recovery()),
            Visit::Wake(_) => None,
        }
    }

    pub(super) fn release(self) -> Visit {
        match self {
            Self::New(work) | Self::Resumed(work, _) => work.release(),
        }
    }

    pub(super) fn stop(self) {
        if let Visit::Dispatch(job) = self.release() {
            InvocationCompletion::stop_unstarted(*job);
        }
    }
}

impl Waiting {
    fn revision(&self) -> &Revision {
        match self {
            Self::Dispatch(start) => start.job.revision(),
            Self::Wake(wake) => wake.slot.revision(),
        }
    }

    pub(super) fn release(self) -> Visit {
        match self {
            Self::Dispatch(start) => Visit::Dispatch(start.job),
            Self::Wake(wake) => Visit::Wake(wake),
        }
    }

    fn request(&self) -> Result<TurnRequest, PlacementError> {
        Ok(match self {
            Self::Dispatch(start) => TurnRequest::Start(start.job.owner().placement()?),
            Self::Wake(wake) => TurnRequest::Wake(wake.slot.id(), wake.slot.revision().clone()),
        })
    }
}

/// Only the placement pin or wake identity crosses to the reactor.
/// The queue keeps ownership of the complete visit until the reply.
enum TurnRequest {
    Start(Arc<PlacementRequest>),
    Wake(InstanceId, Revision),
}

impl TurnRequest {
    async fn reserve(
        self,
        instances: Arc<InstanceManager>,
        capacity: Arc<dyn ExecutionCapacity>,
    ) -> Grant {
        match self {
            Self::Wake(instance, revision) => {
                let worker = capacity
                    .reserve(
                        CapacityRequest::WorkerTurn {
                            revision,
                            work: WorkClass::Wake(instance),
                        },
                        ReservationPolicy::Wait(None),
                    )
                    .await?;
                Ok(TurnGrant {
                    _worker: worker,
                    restore: None,
                })
            }
            Self::Start(start) => {
                let expires = start.expires();
                let acquire = async {
                    let restore = instances.begin(&start).await?;
                    let worker = capacity
                        .reserve(
                            CapacityRequest::WorkerTurn {
                                revision: start.entry().revision().clone(),
                                work: WorkClass::Start(start.invocation()),
                            },
                            ReservationPolicy::Wait(expires),
                        )
                        .await?;
                    Ok(TurnGrant {
                        _worker: worker,
                        restore,
                    })
                };
                let bounded = async {
                    match expires {
                        Some(at) => tokio::time::timeout_at(at, acquire)
                            .await
                            .unwrap_or(Err(PlacementError::Expired)),
                        None => acquire.await,
                    }
                };
                tokio::select! {
                    biased;
                    () = start.cancelled() => Err(PlacementError::Cancelled),
                    result = bounded => result,
                }
            }
        }
    }
}

impl Visit {
    fn refuse(self, scheduler: &Arc<SliceScheduler>, cause: PlacementError) {
        match self {
            Self::Dispatch(job) => {
                InvocationCompletion::finish_unstarted(*job, UnstartedCause::Placement(cause))
            }
            Self::Wake(wake) => {
                // A wake has no start expiry. A failed authority may have
                // interrupted several owners. No guest is responsible.
                let slot = wake.slot.clone();
                let queue = scheduler.ready.clone();
                if let Some(guard) = slot.claim_wake(move || queue.push_reserved(wake)) {
                    scheduler
                        .completion
                        .refuse_wake(&scheduler.instances.settlement(&guard), cause);
                };
            }
        }
    }
}

impl SliceScheduler {
    pub(super) fn run_turn(
        self: &Arc<Self>,
        selected: Selection,
        recovery: &mut Option<TurnRecovery>,
    ) {
        if self.tasks.stopped() {
            if let Visit::Dispatch(job) = selected.release() {
                InvocationCompletion::finish_unstarted(
                    *job,
                    UnstartedCause::Placement(PlacementError::Stopped),
                );
            }
            return;
        }
        let (work, grant) = match selected {
            Selection::Resumed(work, grant) => (work, grant),
            Selection::New(work) => match self.reserve_turn(work) {
                Some(ready) => ready,
                None => return,
            },
        };
        let visit = work.release();
        let TurnGrant { _worker, restore } = match grant {
            Ok(grant) => grant,
            Err(error) => return visit.refuse(self, error),
        };
        match visit {
            Visit::Dispatch(job) => match restore {
                Some(permit) => self.restore_candidate(*job, permit),
                None => self.run_dispatch(*job),
            },
            Visit::Wake(wake) => self.run_reserved_wake(wake, recovery),
        }
    }

    /// The first poll runs on the worker. Only a blocked reservation
    /// needs a return ticket and an asynchronous wait.
    fn reserve_turn(self: &Arc<Self>, work: Waiting) -> Option<(Waiting, Grant)> {
        let request = match work.request() {
            Ok(request) => request,
            Err(error) => return Some((work, Err(error))),
        };
        let reserve = request.reserve(self.instances.clone(), self.capacity.clone());
        let mut pending = Box::pin(std::panic::AssertUnwindSafe(reserve).catch_unwind());
        let first = {
            let _reactor = self.tasks.reactor().enter();
            pending.as_mut().now_or_never()
        };
        if let Some(result) = first {
            return Some((work, result.unwrap_or(Err(PlacementError::HostPanic))));
        }
        let ticket = match self.ready.defer(work) {
            Ok(ticket) => ticket,
            Err(visit) => {
                visit.refuse(self, PlacementError::Stopped);
                return None;
            }
        };
        let queue = Arc::downgrade(&self.ready);
        self.tasks.spawn(async move {
            let grant = pending.await.unwrap_or(Err(PlacementError::HostPanic));
            if let Some(queue) = queue.upgrade() {
                queue.resume(ticket, grant);
            }
        });
        None
    }
}
