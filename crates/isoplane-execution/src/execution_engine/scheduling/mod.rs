mod background;
mod notifications;
use notifications::WakeReservation;
pub(super) use notifications::{ScheduleNotification, WakeState};
mod handoff;
pub(super) mod parallelism;
mod queue;
mod turns;
mod worker_turns;
pub(super) mod workers;

pub(crate) use handoff::handoff_requested;
#[cfg(feature = "test-util")]
pub use handoff::with_requested_handoff;
pub(super) use queue::ReadyQueue;

use isoplane_contracts::dispatch::Refusal;
use parking_lot::Mutex;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use super::{
    completion::InvocationCompletion,
    state::{AdmissionRejection, UnstartedCause, UnstartedInvocation},
};

pub(super) enum Visit<Start = Box<UnstartedInvocation>> {
    Dispatch(Start),
    /// A host future completed for this instance; deliver it.
    Wake(WakeReservation),
}

/// Assign one worker turn to one invocation or wake. Capacity is held
/// through a single guest call, never across a park or a selection wait.
/// Only the admission port accepts new work.
pub(super) struct SliceScheduler {
    ready: Arc<ReadyQueue>,
    capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
    instances: Arc<super::InstanceManager>,
    operations: Arc<super::PendingOperations>,
    completion: Arc<InvocationCompletion>,
    tasks: super::state::tasks::TaskScope,
    wall_cap: u32,
    worker_count: usize,
    name: String,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    #[cfg(test)]
    caught_panics: AtomicU64,
}

impl SliceScheduler {
    pub(super) fn new(
        cfg: &super::ExecutionConfig,
        ready: Arc<ReadyQueue>,
        instances: Arc<super::InstanceManager>,
        operations: Arc<super::PendingOperations>,
        completion: Arc<InvocationCompletion>,
        capacity: Arc<dyn isoplane_contracts::capacity::ExecutionCapacity>,
        tasks: super::state::tasks::TaskScope,
    ) -> Arc<Self> {
        Arc::new(Self {
            ready,
            instances,
            operations,
            completion,
            capacity,
            tasks,
            wall_cap: cfg.slice_wall_ms_cap,
            worker_count: cfg.exec_threads,
            name: cfg.name.clone(),
            workers: Mutex::new(Vec::new()),
            #[cfg(test)]
            caught_panics: AtomicU64::new(0),
        })
    }

    pub(super) fn close(&self) {
        self.ready.close();
    }

    #[cfg(test)]
    pub(super) fn ready(&self) -> &Arc<ReadyQueue> {
        &self.ready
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
            Err((reason, job)) => {
                #[cfg(any(test, feature = "test-util"))]
                if reason == Refusal::Overloaded {
                    self.ready.note_shed();
                }
                job.reject(AdmissionRejection::Queue(reason));
                Err(reason)
            }
        }
    }
}

impl SliceScheduler {
    /// A reserved start has already passed admission. It has no second
    /// breaker check, charge or refusal channel.
    pub(super) fn return_unstarted(&self, job: Box<UnstartedInvocation>) {
        match self.ready.push_dispatch(ScheduledInvocation::waiting(job)) {
            Ok(None) => (),
            Ok(Some(job)) | Err((Refusal::Overloaded, job)) => self.shed(*job),
            Err((cause, job)) => InvocationCompletion::finish_unstarted(*job, cause.into()),
        }
    }

    fn shed(&self, job: UnstartedInvocation) {
        #[cfg(any(test, feature = "test-util"))]
        self.ready.note_shed();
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
