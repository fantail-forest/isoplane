//! Serialize acceptance, displacement, worker selection and closure.
//! Terminal settlement and releasing stopped work happen after unlocking.
use crate::execution_engine::accounting::statistics::Count;
mod lanes;

use super::{
    handoff::{clear_observation, WorkerSignal},
    worker_turns::{Grant, Selection, Waiting},
    ScheduledInvocation, SchedulerPlan, Visit, WakeReservation,
};
use crate::execution_engine::{
    completion::InvocationCompletion,
    instances::resident::ResidentInstance,
    state::{
        InvalidStart, ReserveReturns, ReturnError, ReturnReservation, ScheduleResult,
        UnstartedInvocation,
    },
    ExecutionMetrics,
};
use isoplane_contracts::dispatch::Cancellation;
use lanes::ApplicationTurns;
use parking_lot::{Condvar, Mutex};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The queue decides only whether a start can wait. The scheduler
/// distinguishes first admission from the return of an accepted owner.
pub(super) enum QueueError {
    Invalid(InvalidStart),
    Closed,
    Full,
}
type Submission = Result<Option<Box<UnstartedInvocation>>, (QueueError, Box<UnstartedInvocation>)>;

/// Runnable applications share a bounded dispatch backlog. Wake reservations
/// remain coalesced per instance and never consume dispatch capacity.
pub(super) struct ReadyQueue {
    stopping: Cancellation,
    metrics: Arc<ExecutionMetrics>,
    state: Mutex<QueueState>,
    available: Condvar,
    places: Arc<Semaphore>,
    handoffs: Vec<Arc<WorkerSignal>>,
    #[cfg(test)]
    waiter_arrived: Condvar,
}

/// One selected worker holds its place in the application's running count
/// until it yields or finishes. Releasing the place also clears handoff state
/// on unwind or when the scheduler can no longer be upgraded.
#[must_use]
pub(super) struct RunningTurn<'a> {
    queue: &'a ReadyQueue,
    worker: usize,
}

impl Drop for RunningTurn<'_> {
    fn drop(&mut self) {
        self.queue.job_done(self.worker);
    }
}

struct QueueState {
    lanes: ApplicationTurns,
    grants: PendingTurns,
    closed: bool,
    handoff: Option<usize>,
    #[cfg(test)]
    waiting: usize,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) struct TurnTicket(u64);

#[derive(Default)]
struct PendingTurns {
    next: u64,
    pending: HashMap<TurnTicket, Waiting>,
    granted: VecDeque<Selection>,
}

impl PendingTurns {
    fn defer(&mut self, work: Waiting) -> Result<TurnTicket, Visit> {
        let ticket = TurnTicket(self.next);
        let Some(next) = self.next.checked_add(1) else {
            return Err(work.release());
        };
        self.next = next;
        self.pending.insert(ticket, work);
        Ok(ticket)
    }

    fn resolve(&mut self, ticket: TurnTicket, grant: Grant) -> Result<(), Grant> {
        let Some(work) = self.pending.remove(&ticket) else {
            return Err(grant);
        };
        self.granted.push_back(Selection::Resumed(work, grant));
        Ok(())
    }

    fn next_ready(&mut self) -> Option<Selection> {
        self.granted.pop_front()
    }

    fn drain_into(self, stopped: &mut Vec<UnstartedInvocation>) {
        let waiting = self.pending.into_values().map(Waiting::release);
        for visit in waiting.chain(self.granted.into_iter().map(Selection::release)) {
            if let Visit::Dispatch(job) = visit {
                stopped.push(*job);
            }
        }
    }
}

struct QueuePlaces {
    queue: Arc<ReadyQueue>,
    places: OwnedSemaphorePermit,
}

impl QueuePlaces {
    fn publish(mut self, jobs: Vec<UnstartedInvocation>) {
        let scheduled = jobs
            .into_iter()
            .map(|job| ScheduledInvocation::waiting(Box::new(job)))
            .collect::<Vec<_>>();
        let mut state = self.queue.state.lock();
        if state.closed || scheduled.len() > self.places.num_permits() {
            drop(state);
            for item in scheduled {
                InvocationCompletion::stop_unstarted(*item.job);
            }
            return;
        }
        for item in scheduled {
            let place = self
                .places
                .split(1)
                .expect("the entire batch fits the reservation checked above");
            state.lanes.return_start(item, place);
        }
        self.queue.update_handoff(&mut state);
        drop(state);
        self.queue.available.notify_all();
    }
}

impl ReadyQueue {
    #[cfg(test)]
    fn new(depth_per_worker: usize, workers: usize) -> Self {
        let plan = SchedulerPlan::new("test", workers, depth_per_worker, 0).unwrap();
        Self::for_host(&plan, Arc::new(ExecutionMetrics::new()))
    }

    pub(super) fn for_host(plan: &SchedulerPlan<'_>, metrics: Arc<ExecutionMetrics>) -> Self {
        let workers = SchedulerPlan::lanes(plan.workers);
        Self {
            stopping: Default::default(),
            metrics,
            places: Arc::new(Semaphore::new(plan.dispatch_places)),
            available: Condvar::new(),
            handoffs: (0..workers).map(|_| Arc::default()).collect(),
            state: Mutex::new(QueueState {
                grants: PendingTurns::default(),
                lanes: ApplicationTurns::new(workers),
                closed: false,
                handoff: None,
                #[cfg(test)]
                waiting: 0,
            }),
            #[cfg(test)]
            waiter_arrived: Condvar::new(),
        }
    }

    pub(super) fn cancellation(&self) -> Cancellation {
        self.stopping.clone()
    }

    pub(super) fn attach_worker(&self, worker: usize) {
        self.handoffs[worker].attach();
    }

    pub(super) fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn note_shed(&self) {
        self.metrics.count(Count::Shed);
    }

    pub(super) fn note_dispatch(&self) {
        self.metrics.count(Count::RequestStart);
    }

    fn update_handoff(&self, state: &mut QueueState) {
        let candidate = state.lanes.handoff();
        if state.handoff == candidate.map(|(worker, _)| worker) {
            return;
        }
        if let Some(previous) = state.handoff.take() {
            self.handoffs[previous].clear();
        }
        if let Some((worker, started_ns)) = candidate {
            if self.handoffs[worker].request(started_ns) {
                state.handoff = Some(worker);
            }
        }
    }

    pub(super) fn job_done(&self, worker: usize) {
        clear_observation();
        let mut state = self.state.lock();
        state.lanes.finish(worker);
        self.update_handoff(&mut state);
    }

    /// A refusal returns the submitted job. A successful enqueue may
    /// displace a different owner for settlement outside the lock.
    pub(super) fn push_dispatch(&self, scheduled: ScheduledInvocation) -> Submission {
        let mut state = self.state.lock();
        if let Err(error) = scheduled
            .job
            .owner()
            .placement()
            .and_then(|request| request.check())
        {
            return Err((QueueError::Invalid(error), scheduled.job));
        }
        if state.closed {
            return Err((QueueError::Closed, scheduled.job));
        }
        let displaced = state
            .lanes
            .admit(scheduled, &self.places)
            .map_err(|refused| (QueueError::Full, refused.job))?;
        self.update_handoff(&mut state);
        drop(state);
        self.available.notify_one();
        Ok(displaced.map(|victim| victim.job))
    }

    /// Holds room for every unstarted join before its instance is evicted.
    pub(super) fn return_port(self: &Arc<Self>) -> ReserveReturns {
        let queue = Arc::downgrade(self);
        Box::new(move |count| {
            let queue = queue.upgrade().ok_or(ReturnError::Closed)?;
            let places = queue.reserve_returns(count)?;
            Ok(ReturnReservation::new(move |jobs| places.publish(jobs)))
        })
    }

    fn reserve_returns(self: &Arc<Self>, count: usize) -> Result<QueuePlaces, ReturnError> {
        let state = self.state.lock();
        if state.closed {
            return Err(ReturnError::Closed);
        }
        let count = u32::try_from(count).map_err(|_| ReturnError::Full)?;
        let places = self
            .places
            .clone()
            .try_acquire_many_owned(count)
            .map_err(|_| ReturnError::Full)?;
        Ok(QueuePlaces {
            queue: self.clone(),
            places,
        })
    }

    /// A wake is never shed, so it is placed regardless of the lane's depth.
    pub(super) fn push_wake(self: &Arc<Self>, slot: &Arc<ResidentInstance>) -> ScheduleResult {
        if self.state.lock().closed {
            return ScheduleResult::Stopped;
        }
        slot.background().observe_queue();
        let Some(reservation) = WakeReservation::reserve(slot) else {
            return ScheduleResult::Coalesced;
        };
        let queue = self.clone();
        slot.enqueue_when_idle(move || queue.push_reserved(reservation));
        ScheduleResult::Queued
    }

    pub(super) fn push_reserved(&self, reservation: WakeReservation) {
        let slot = &reservation.slot;
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        let waiting = tracing::info_span!(
            "wake_queue",
            tenant = %slot.tenant(),
            app = %slot.revision().app,
            version = %slot.revision().version,
            instance = %slot.id(),
            dispatch_id = slot.scopes().dispatch_id(),
        );
        state.lanes.wake(reservation, waiting);
        self.update_handoff(&mut state);
        drop(state);
        self.available.notify_one();
    }

    #[cfg(test)]
    pub(super) fn pop(&self, worker: usize) -> Option<Visit> {
        self.select(worker).map(Selection::release)
    }

    pub(super) fn take_turn(&self, worker: usize) -> Option<(Selection, RunningTurn<'_>)> {
        let work = self.select(worker)?;
        Some((
            work,
            RunningTurn {
                queue: self,
                worker,
            },
        ))
    }

    fn select(&self, worker: usize) -> Option<Selection> {
        clear_observation();
        let mut state = self.state.lock();
        state.lanes.finish(worker);
        loop {
            let granted = state.grants.next_ready();
            if let Some(selected) = state.lanes.select(worker, granted) {
                self.update_handoff(&mut state);
                return Some(selected);
            }
            if state.closed {
                return None;
            }
            #[cfg(test)]
            {
                state.waiting += 1;
                self.waiter_arrived.notify_all();
            }
            self.available.wait(&mut state);
            #[cfg(test)]
            {
                state.waiting -= 1;
            }
        }
    }

    pub(super) fn close(&self) {
        self.state.lock().closed = true;
        self.stopping.cancel();
        self.available.notify_all();
    }

    pub(super) fn drain_stopped(&self) -> Vec<UnstartedInvocation> {
        let mut state = self.state.lock();
        let grants = std::mem::take(&mut state.grants);
        let queued = state.lanes.drain();
        drop(state);
        let mut unstarted: Vec<_> = queued.collect();
        grants.drain_into(&mut unstarted);
        unstarted
    }

    #[cfg(test)]
    pub(super) fn depth(&self) -> usize {
        self.state.lock().lanes.depth()
    }

    pub(super) fn defer(&self, work: Waiting) -> Result<TurnTicket, Visit> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(work.release());
        }
        state.grants.defer(work)
    }

    pub(super) fn resume(&self, ticket: TurnTicket, grant: Grant) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        // Releasing a late capacity grant can wake another waiter.
        let result = state.grants.resolve(ticket, grant);
        drop(state);
        if result.is_ok() {
            self.available.notify_one();
        }
    }
}

#[cfg(test)]
mod tests;
