mod background;
#[cfg(test)]
mod driver;
mod notifications;
use notifications::WakeReservation;
pub(super) use notifications::WakeState;
mod handoff;
mod queue;
mod turns;
mod worker_turns;
mod workers;

pub(super) use handoff::handoff_requested;
#[cfg(feature = "test-util")]
pub use handoff::with_requested_handoff;
use queue::{QueueError, ReadyQueue};

use isoplane_contracts::{
    capacity::ExecutionCapacity,
    dispatch::{Cancellation, Refusal},
};
use parking_lot::Mutex;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use super::{
    accounting::statistics::{Count, ExecutionMetrics},
    completion::InvocationCompletion,
    instances::{InstanceManager, ResidentLookup},
    operations::PendingOperations,
    state::{
        scope::ReadySignal, tasks::TaskScope, InvalidStart, ReserveReturns, UnstartedCause,
        UnstartedInvocation,
    },
    InvalidExecutionConfig,
};

enum Visit<Start = Box<UnstartedInvocation>> {
    Dispatch(Start),
    /// A host future completed for this instance; deliver it.
    Wake(WakeReservation),
}

/// Assign one worker turn to one invocation or wake. Capacity is held
/// through a single guest call, never across a park or a selection wait.
/// Only the admission port accepts new work.
pub(super) struct SliceScheduler {
    ready: Arc<ReadyQueue>,
    metrics: Arc<ExecutionMetrics>,
    capacity: Arc<dyn ExecutionCapacity>,
    instances: Arc<InstanceManager>,
    operations: Arc<PendingOperations>,
    completion: Arc<InvocationCompletion>,
    tasks: TaskScope,
    wall_cap: u32,
    worker_count: usize,
    name: String,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    #[cfg(test)]
    caught_panics: AtomicU64,
}

/// The same plan bounds static configuration and every live queue. A
/// dispatch place represents one waiting start, including reserved returns.
pub(super) struct SchedulerPlan<'a> {
    name: &'a str,
    workers: usize,
    wall_cap: u32,
    dispatch_places: usize,
}

impl<'a> SchedulerPlan<'a> {
    pub(super) fn new(
        name: &'a str,
        workers: usize,
        depth_per_worker: usize,
        wall_cap: u32,
    ) -> Result<Self, InvalidExecutionConfig> {
        if depth_per_worker == 0 {
            return Err(InvalidExecutionConfig::QueueDepth);
        }
        let dispatch_places = depth_per_worker
            .checked_mul(Self::lanes(workers))
            .filter(|&places| places <= tokio::sync::Semaphore::MAX_PERMITS)
            .ok_or(InvalidExecutionConfig::QueueCapacity)?;
        Ok(Self {
            name,
            workers,
            wall_cap,
            dispatch_places,
        })
    }

    // Fixtures can drive a single lane by hand with no worker threads.
    fn lanes(workers: usize) -> usize {
        workers.max(1)
    }
}

/// Wire the scheduler's cancellation, return and wake ports before any
/// worker may take a turn. Binding consumes this queue exactly once.
pub(super) struct SchedulerSetup<'a> {
    plan: SchedulerPlan<'a>,
    ready: Arc<ReadyQueue>,
    metrics: Arc<ExecutionMetrics>,
    capacity: Arc<dyn ExecutionCapacity>,
    operations: Arc<PendingOperations>,
    wake: Arc<dyn ReadySignal>,
}

impl SliceScheduler {
    pub(super) fn configure(
        plan: SchedulerPlan<'_>,
        capacity: Arc<dyn ExecutionCapacity>,
        operations: Arc<PendingOperations>,
        lookup: ResidentLookup,
        metrics: Arc<ExecutionMetrics>,
    ) -> SchedulerSetup<'_> {
        let ready = Arc::new(ReadyQueue::for_host(&plan));
        let wake = notifications::ScheduleNotification::for_host(
            &ready,
            lookup,
            operations.readiness(),
            #[cfg(any(test, feature = "test-util"))]
            metrics.clone(),
        );
        SchedulerSetup {
            metrics,
            plan,
            ready,
            capacity,
            operations,
            wake,
        }
    }
}

impl SchedulerSetup<'_> {
    pub(super) fn wake(&self) -> Arc<dyn ReadySignal> {
        self.wake.clone()
    }

    pub(super) fn cancellation(&self) -> Cancellation {
        self.ready.cancellation()
    }

    pub(super) fn returns(&self) -> ReserveReturns {
        self.ready.return_port()
    }

    pub(super) fn bind(
        self,
        instances: Arc<InstanceManager>,
        completion: Arc<InvocationCompletion>,
        tasks: TaskScope,
    ) -> Arc<SliceScheduler> {
        Arc::new(SliceScheduler {
            ready: self.ready,
            metrics: self.metrics,
            instances,
            operations: self.operations,
            completion,
            capacity: self.capacity,
            tasks,
            wall_cap: self.plan.wall_cap,
            worker_count: self.plan.workers,
            name: self.plan.name.into(),
            workers: Mutex::new(Vec::new()),
            #[cfg(test)]
            caught_panics: AtomicU64::new(0),
        })
    }
}

impl SliceScheduler {
    #[cfg(any(test, feature = "test-util"))]
    fn note_shed(&self) {
        self.metrics.count(Count::Shed);
    }

    fn note_dispatch(&self) {
        self.metrics.count(Count::RequestStart);
    }

    pub(super) fn close(&self) {
        self.ready.close();
    }

    /// No worker or maintenance turn may still own a request here.
    pub(super) fn settle_stopped(&self) {
        self.instances
            .close_requests(InvocationCompletion::stop_unstarted, |work| {
                self.completion.stop_active(work)
            });
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn completion(&self) -> &Arc<InvocationCompletion> {
        &self.completion
    }
}

/// Admission receives this interface alone. It cannot requeue accepted
/// work or take a worker turn.
pub(super) trait InvocationQueue: Send + Sync {
    fn enqueue(&self, job: ScheduledInvocation) -> Result<(), Refusal>;
}

impl InvocationQueue for SliceScheduler {
    /// The submission is consumed on either decision. A successful slot
    /// loan makes only the displaced invocation eligible for settlement.
    fn enqueue(&self, job: ScheduledInvocation) -> Result<(), Refusal> {
        match self.ready.push_dispatch(job) {
            Ok(victim) => {
                if let Some(job) = victim {
                    self.shed(*job);
                }
                Ok(())
            }
            Err((error, job)) => {
                let reason = match error {
                    QueueError::Invalid(InvalidStart::Cancelled) => Refusal::Cancelled,
                    QueueError::Invalid(InvalidStart::Expired) => Refusal::Expired,
                    QueueError::Invalid(InvalidStart::Stale) => Refusal::StaleTarget,
                    QueueError::Closed => Refusal::Unavailable,
                    QueueError::Full => {
                        #[cfg(any(test, feature = "test-util"))]
                        self.note_shed();
                        Refusal::Overloaded
                    }
                };
                job.reject(reason);
                Err(reason)
            }
        }
    }
}

impl SliceScheduler {
    /// A reserved start has already passed admission. It has no second
    /// breaker check, charge or refusal channel.
    fn return_unstarted(&self, job: Box<UnstartedInvocation>) {
        match self.ready.push_dispatch(ScheduledInvocation::waiting(job)) {
            Ok(None) => (),
            Ok(Some(job)) | Err((QueueError::Full, job)) => self.shed(*job),
            Err((QueueError::Closed, job)) => InvocationCompletion::stop_unstarted(*job),
            Err((QueueError::Invalid(cause), job)) => {
                InvocationCompletion::finish_unstarted(*job, cause.into())
            }
        }
    }

    fn shed(&self, job: UnstartedInvocation) {
        #[cfg(any(test, feature = "test-util"))]
        self.note_shed();
        InvocationCompletion::finish_unstarted(job, UnstartedCause::Shed);
    }
}

/// One transferable, unstarted owner. The waiting span begins before
/// the queue commit and ends when the job leaves this queue.
pub(super) struct ScheduledInvocation {
    job: Box<UnstartedInvocation>,
    _waiting: tracing::Span,
}

impl ScheduledInvocation {
    pub(super) fn waiting(job: Box<UnstartedInvocation>) -> Self {
        let waiting = job
            .owner()
            .in_scope(|| tracing::info_span!("dispatch_queue"));
        Self {
            job,
            _waiting: waiting,
        }
    }
}
