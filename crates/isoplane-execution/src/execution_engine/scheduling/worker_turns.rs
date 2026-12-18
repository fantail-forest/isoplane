//! A start keeps its backlog permit until a worker can enter or refuse it.
//! A wake holds its own resident reservation through the same wait.
use std::{future::Future, sync::Arc};

use futures::FutureExt;
use isoplane_contracts::{
    capacity::{CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy, WorkClass},
    identity::{InstanceId, Revision},
};
use tokio::sync::OwnedSemaphorePermit;

use super::{SliceScheduler, Visit, WakeReservation};
use crate::execution_engine::{
    completion::{InvocationCompletion, TurnRecovery},
    instances::{Acquisition, InstanceManager, PendingPlacement, PlacementTurn},
    state::{PlacementError, PlacementRequest, UnstartedCause, UnstartedInvocation},
};

pub(super) enum TurnGrant {
    Start(PlacementTurn, CapacityLease),
    Wake(CapacityLease),
}

pub(super) type Grant = Result<TurnGrant, PlacementError>;

pub(super) struct WaitingStart {
    job: Box<UnstartedInvocation>,
    _place: OwnedSemaphorePermit,
    selection: Option<PendingPlacement>,
}

impl WaitingStart {
    /// Relinquish the backlog place and any provisional store before
    /// transferring ownership to a resident or to terminal settlement.
    fn release(self) -> Box<UnstartedInvocation> {
        self.job
    }
}

pub(super) type Waiting = Visit<WaitingStart>;

pub(super) enum Selection {
    New(Waiting),
    Resumed(Waiting, Grant),
}

impl Selection {
    pub(super) fn dispatch(job: Box<UnstartedInvocation>, place: OwnedSemaphorePermit) -> Self {
        Self::New(Visit::Dispatch(WaitingStart {
            job,
            _place: place,
            selection: None,
        }))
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
            Self::Wake(wake) => wake.handle().revision(),
        }
    }

    pub(super) fn release(self) -> Visit {
        match self {
            Self::Dispatch(start) => Visit::Dispatch(start.release()),
            Self::Wake(wake) => Visit::Wake(wake),
        }
    }

    fn request(&self) -> Result<TurnRequest, PlacementError> {
        Ok(match self {
            Self::Dispatch(start) => TurnRequest::Start(start.job.owner().placement()?),
            Self::Wake(wake) => {
                TurnRequest::Wake(wake.handle().id(), wake.handle().revision().clone())
            }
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
                Ok(TurnGrant::Wake(worker))
            }
            Self::Start(start) => {
                let expires = start.expires();
                let acquire = async {
                    let placement = instances.begin(&start).await?;
                    let worker = capacity
                        .reserve(
                            CapacityRequest::WorkerTurn {
                                revision: start.revision().clone(),
                                work: WorkClass::Start(start.invocation()),
                            },
                            ReservationPolicy::Wait(expires),
                        )
                        .await?;
                    Ok(TurnGrant::Start(placement, worker))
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
                wake.visit(&scheduler.ready, |turn| {
                    scheduler
                        .completion
                        .refuse_wake(&scheduler.instances.settlement(turn), cause);
                });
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
            selected.stop();
            return;
        }
        let (work, grant) = match selected {
            Selection::Resumed(work, grant) => (work, grant),
            Selection::New(work) => match self.reserve_turn(work) {
                Some(ready) => ready,
                None => return,
            },
        };
        match (work, grant) {
            (Visit::Dispatch(start), Ok(TurnGrant::Start(turn, worker))) => {
                if let Some(waiting) = self.run_start(start, turn) {
                    // Release CPU during host selection, retaining the same
                    // bounded place. A first restore is never a second submission.
                    drop(worker);
                    let work = Visit::Dispatch(waiting);
                    let next = self.grant(&work);
                    self.defer(work, next);
                }
            }
            (Visit::Wake(wake), Ok(TurnGrant::Wake(_worker))) => {
                self.run_reserved_wake(wake, recovery)
            }
            (work, Err(error)) => work.release().refuse(self, error),
            (unmatched, _) => unmatched.release().refuse(self, PlacementError::Stale),
        }
    }

    fn run_start(
        self: &Arc<Self>,
        mut start: WaitingStart,
        turn: PlacementTurn,
    ) -> Option<WaitingStart> {
        let owner = start.job.owner().clone();
        owner.in_scope(|| {
            match self.place(&start.job, turn, start.selection.take()) {
                Ok(Acquisition::Reserved(lease)) => {
                    self.begin_dispatch(lease.bind(*start.release()))
                }
                Ok(Acquisition::AwaitSelection(pending)) => {
                    start.selection = Some(pending);
                    return Some(start);
                }
                Err(cause) => InvocationCompletion::finish_unstarted(
                    *start.release(),
                    UnstartedCause::Placement(cause),
                ),
            }
            None
        })
    }

    pub(super) fn place(
        &self,
        job: &UnstartedInvocation,
        turn: PlacementTurn,
        pending: Option<PendingPlacement>,
    ) -> Result<Acquisition, PlacementError> {
        let request = job.owner().placement()?;
        self.instances.acquire(&request, turn, pending)
    }

    fn grant(&self, work: &Waiting) -> impl Future<Output = Grant> + Send + 'static {
        let request = work.request();
        let instances = self.instances.clone();
        let capacity = self.capacity.clone();
        std::panic::AssertUnwindSafe(async move { request?.reserve(instances, capacity).await })
            .catch_unwind()
            .map(|result| result.unwrap_or(Err(PlacementError::HostPanic)))
    }

    /// The first poll runs on the worker. Only a blocked reservation
    /// needs a return ticket and an asynchronous wait.
    fn reserve_turn(self: &Arc<Self>, work: Waiting) -> Option<(Waiting, Grant)> {
        let mut pending = Box::pin(self.grant(&work));
        let first = {
            let _reactor = self.tasks.reactor().enter();
            pending.as_mut().now_or_never()
        };
        if let Some(result) = first {
            return Some((work, result));
        }
        self.defer(work, pending);
        None
    }

    fn defer(
        self: &Arc<Self>,
        work: Waiting,
        pending: impl Future<Output = Grant> + Send + 'static,
    ) {
        let ticket = match self.ready.defer(work) {
            Ok(ticket) => ticket,
            Err(visit) => {
                visit.refuse(self, PlacementError::Stopped);
                return;
            }
        };
        let queue = Arc::downgrade(&self.ready);
        self.tasks.spawn(async move {
            let grant = pending.await;
            if let Some(queue) = queue.upgrade() {
                queue.resume(ticket, grant);
            }
        });
    }
}
