mod background;
pub(super) mod notifications;
pub(super) mod parallelism;
mod turns;
mod worker_turns;
pub(super) mod workers;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use isoplane_contracts::dispatch::Refusal;
use parking_lot::{Condvar, Mutex};
use worker_turns::{PendingTurns, Selection};

use super::{
    completion::InvocationCompletion,
    instances::resident::ResidentInstance,
    state::{ScheduleResult, UnstartedCause, UnstartedInvocation},
};

#[cfg(test)]
use isoplane_contracts::identity::Revision;

#[cfg(test)]
use super::admission::request::InvocationReply;

type Submission = Result<
    Option<Box<UnstartedInvocation>>,
    (
        isoplane_contracts::dispatch::Refusal,
        Box<UnstartedInvocation>,
    ),
>;

pub(super) enum Visit {
    Dispatch(Box<UnstartedInvocation>),
    /// A host future completed for this instance; deliver it.
    Wake(crate::execution_engine::instances::resident::WakeReservation),
}

/// A queued wake.
pub(super) struct WakeItem {
    pub(super) slot: Arc<ResidentInstance>,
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

    /// The submission is consumed on either decision. A successful slot
    /// loan makes only the displaced invocation eligible for settlement.
    pub(super) fn enqueue(&self, job: ScheduledInvocation) -> Result<(), Refusal> {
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
                    self.ready.metrics.shed.fetch_add(1, Ordering::Relaxed);
                }
                InvocationCompletion::reject_submission(
                    *job,
                    super::completion::AdmissionRejection::Queue(reason),
                );
                Err(reason)
            }
        }
    }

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
        self.ready.metrics.shed.fetch_add(1, Ordering::Relaxed);
        InvocationCompletion::finish_unstarted(job, UnstartedCause::Shed);
    }
}

/// Runnable applications share a bounded dispatch backlog. Wake reservations
/// remain coalesced per instance and never consume dispatch capacity.
pub(super) struct ReadyQueue {
    stopping: isoplane_contracts::dispatch::Cancellation,
    metrics: Arc<super::ExecutionMetrics>,
    state: Mutex<RunnableSet>,
    available: Condvar,
    capacity: usize,
    handoffs: Vec<Arc<AtomicU64>>,
    #[cfg(test)]
    waiter_arrived: Condvar,
}

#[derive(Default)]
struct Application {
    wakes: VecDeque<QueuedWake>,
    dispatches: VecDeque<ScheduledInvocation>,
    running: usize,
    last_was_wake: bool,
    ticket: u64,
}

impl Application {
    fn runnable(&self) -> bool {
        !(self.wakes.is_empty() && self.dispatches.is_empty())
    }

    fn take(&mut self) -> Option<Visit> {
        if !self.last_was_wake || self.dispatches.is_empty() {
            if let Some(wake) = self.wakes.pop_front() {
                self.last_was_wake = true;
                return Some(Visit::Wake(wake.reservation));
            }
        }
        self.last_was_wake = false;
        self.dispatches
            .pop_front()
            .map(|queued| Visit::Dispatch(queued.job))
    }
}

struct Turn {
    app: Arc<str>,
    started_ns: u64,
}

struct RunnableSet {
    grants: PendingTurns,
    apps: HashMap<Arc<str>, Application>,
    ready: BTreeMap<(usize, u64), Arc<str>>,
    next_ticket: u64,
    occupied: usize,
    turns: Vec<Option<Turn>>,
    queued: usize,
    returning: usize,
    closed: bool,
    handoff: Option<usize>,
    #[cfg(test)]
    waiting: usize,
}

impl RunnableSet {
    fn queue_for(&mut self, app: &str) -> &mut Application {
        let name = self
            .apps
            .get_key_value(app)
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| Arc::from(app));
        let queue = self.apps.entry(name.clone()).or_default();
        if !queue.runnable() {
            queue.ticket = self.next_ticket;
            self.next_ticket += 1;
            self.ready.insert((queue.running, queue.ticket), name);
        }
        queue
    }

    fn lend_queue_slot(&mut self, newcomer: &str) -> Option<ScheduledInvocation> {
        let (held, running) = self
            .apps
            .get(newcomer)
            .map_or((0, 0), |a| (a.dispatches.len(), a.running));
        let app = self
            .ready
            .values()
            .filter(|name| name.as_ref() != newcomer)
            .max_by_key(|name| (self.apps[*name].dispatches.len(), self.apps[*name].running))?
            .clone();
        let queue = self.apps.get_mut(&app)?;
        if queue.dispatches.len() <= held
            || (queue.dispatches.len() == held + 1 && queue.running <= running)
        {
            return None;
        }
        let displaced = queue.dispatches.pop_back()?;
        if !queue.runnable() {
            self.ready.remove(&(queue.running, queue.ticket));
            if queue.running == 0 {
                self.apps.remove(&app);
            }
        }
        self.queued -= 1;
        Some(displaced)
    }
}

thread_local! {
    static OBSERVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HANDOFF: std::cell::RefCell<Option<Arc<AtomicU64>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-util")]
thread_local! {
    static TEST_HANDOFF: std::cell::RefCell<Option<Box<dyn Fn() -> bool>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn handoff_requested() -> bool {
    #[cfg(feature = "test-util")]
    if TEST_HANDOFF.with_borrow(|probe| probe.as_ref().is_some_and(|probe| probe())) {
        return true;
    }
    if OBSERVED.get() {
        return true;
    }
    let requested = HANDOFF.with_borrow(|signal| {
        let deadline = signal
            .as_ref()
            .map_or(0, |signal| signal.load(Ordering::Relaxed));
        deadline != 0 && crate::execution_engine::mono_ns().is_some_and(|now| now >= deadline)
    });
    OBSERVED.set(requested);
    requested
}

/// Supplies a contention signal during a synchronous guest entry.
#[cfg(feature = "test-util")]
pub fn with_requested_handoff<R>(probe: impl Fn() -> bool + 'static, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<Box<dyn Fn() -> bool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_HANDOFF.set(self.0.take());
        }
    }
    let _restore = Restore(TEST_HANDOFF.replace(Some(Box::new(probe))));
    run()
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
            .completion
            .in_scope(|| tracing::info_span!("dispatch_queue"));
        Self {
            job,
            _waiting: waiting,
        }
    }
}

struct QueuedWake {
    reservation: crate::execution_engine::instances::resident::WakeReservation,
    _waiting: tracing::Span,
}

use super::state::{ReserveReturns, ReturnError};

struct QueuePlaces {
    queue: Arc<ReadyQueue>,
    remaining: usize,
}

impl QueuePlaces {
    pub(super) fn publish(mut self, jobs: super::state::StartBatch) {
        let scheduled = jobs
            .into_iter()
            .map(|start| ScheduledInvocation::waiting(Box::new(start.job)))
            .collect::<Vec<_>>();
        let mut state = self.queue.state.lock();
        if state.closed {
            drop(state);
            for item in scheduled {
                InvocationCompletion::stop_unstarted(*item.job);
            }
            return;
        }
        for item in scheduled {
            let dispatches = &mut state.queue_for(&item.job.revision().app).dispatches;
            let arrival = item.job.completion.arrival_order();
            let index = dispatches
                .iter()
                .position(|other| other.job.completion.arrival_order() > arrival)
                .unwrap_or(dispatches.len());
            dispatches.insert(index, item);
            self.remaining -= 1;
            state.returning -= 1;
            state.queued += 1;
        }
        self.queue.update_handoff(&mut state);
        drop(state);
        self.queue.available.notify_all();
    }
}

impl Drop for QueuePlaces {
    fn drop(&mut self) {
        if self.remaining != 0 {
            self.queue.state.lock().returning -= self.remaining;
        }
    }
}

impl ReadyQueue {
    #[cfg(test)]
    fn new(depth_per_worker: usize, workers: usize) -> Self {
        Self::for_host(
            depth_per_worker,
            workers,
            Arc::new(super::ExecutionMetrics::new()),
        )
    }

    pub(super) fn for_host(
        depth_per_worker: usize,
        workers: usize,
        metrics: Arc<super::ExecutionMetrics>,
    ) -> Self {
        let workers = workers.max(1);
        Self {
            stopping: Default::default(),
            metrics,
            capacity: depth_per_worker.max(1).saturating_mul(workers),
            available: Condvar::new(),
            handoffs: (0..workers).map(|_| Arc::default()).collect(),
            state: Mutex::new(RunnableSet {
                grants: PendingTurns::default(),
                apps: HashMap::new(),
                ready: BTreeMap::new(),
                next_ticket: 0,
                occupied: 0,
                turns: (0..workers).map(|_| None).collect(),
                queued: 0,
                returning: 0,
                closed: false,
                handoff: None,
                #[cfg(test)]
                waiting: 0,
            }),
            #[cfg(test)]
            waiter_arrived: Condvar::new(),
        }
    }

    pub(super) fn cancellation(&self) -> isoplane_contracts::dispatch::Cancellation {
        self.stopping.clone()
    }

    fn attach_worker(&self, worker: usize) {
        HANDOFF.with_borrow_mut(|local| *local = Some(self.handoffs[worker].clone()));
    }

    fn update_handoff(&self, state: &mut RunnableSet) {
        let candidate = if state.apps.len() < 2 || state.occupied < state.turns.len() {
            None
        } else {
            state.ready.first_key_value().and_then(|(_, waiting)| {
                state
                    .turns
                    .iter()
                    .enumerate()
                    .filter_map(|(worker, turn)| {
                        let turn = turn.as_ref()?;
                        (turn.app != *waiting
                            && state.apps[&turn.app].running > state.apps[waiting].running)
                            .then_some((turn.started_ns, worker))
                    })
                    .min()
                    .map(|(_, worker)| worker)
            })
        };
        if state.handoff == candidate {
            return;
        }
        if let Some(previous) = state.handoff.take() {
            self.handoffs[previous].store(0, Ordering::Relaxed);
        }
        if let Some(worker) = candidate {
            if let (Some(now), Some(turn)) =
                (crate::execution_engine::mono_ns(), &state.turns[worker])
            {
                // Jitter from the onset of contention as well as the turn start:
                // a late arrival must not make the guest's next poll a precise timestamp.
                let earliest = now.max(turn.started_ns.saturating_add(8_000_000));
                let jitter_ns = rand::random_range(1_000_000..=8_000_000);
                self.handoffs[worker].store(earliest.saturating_add(jitter_ns), Ordering::Relaxed);
                state.handoff = Some(worker);
            }
        }
    }

    pub(super) fn job_done(&self, worker: usize) {
        OBSERVED.set(false);
        let mut state = self.state.lock();
        self.finish_turn(&mut state, worker);
        self.update_handoff(&mut state);
    }

    fn finish_turn(&self, state: &mut RunnableSet, worker: usize) {
        if let Some(turn) = state.turns[worker].take() {
            state.occupied -= 1;
            if let Some(queue) = state.apps.get_mut(&turn.app) {
                if queue.runnable() {
                    state.ready.remove(&(queue.running, queue.ticket));
                    queue.ticket = state.next_ticket;
                    state.next_ticket += 1;
                    state
                        .ready
                        .insert((queue.running - 1, queue.ticket), turn.app.clone());
                }
                queue.running -= 1;
                if !queue.runnable() && queue.running == 0 {
                    state.apps.remove(&turn.app);
                }
            }
        }
    }

    /// A refusal returns the submitted job. A successful enqueue may
    /// displace a different owner for settlement outside the lock.
    fn push_dispatch(&self, scheduled: ScheduledInvocation) -> Submission {
        let mut state = self.state.lock();
        if let Some(cause) = scheduled.job.completion.pre_entry_refusal() {
            return Err((cause, scheduled.job));
        }
        if state.closed {
            return Err((Refusal::Unavailable, scheduled.job));
        }
        let displaced = if state.queued + state.returning >= self.capacity {
            let Some(displaced) = state.lend_queue_slot(&scheduled.job.revision().app) else {
                return Err((Refusal::Overloaded, scheduled.job));
            };
            Some(displaced)
        } else {
            None
        };
        state
            .queue_for(&scheduled.job.revision().app)
            .dispatches
            .push_back(scheduled);
        state.queued += 1;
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
            Ok(super::state::ReturnReservation::new(move |jobs| {
                places.publish(jobs)
            }))
        })
    }

    fn reserve_returns(self: &Arc<Self>, count: usize) -> Result<QueuePlaces, ReturnError> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(ReturnError::Closed);
        }
        if self.capacity.saturating_sub(state.queued + state.returning) < count {
            return Err(ReturnError::Full);
        }
        state.returning += count;
        Ok(QueuePlaces {
            queue: self.clone(),
            remaining: count,
        })
    }

    /// A wake is never shed, so it is placed regardless of the lane's depth.
    fn push_wake(self: &Arc<Self>, item: WakeItem) -> ScheduleResult {
        if self.state.lock().closed {
            return ScheduleResult::Stopped;
        }
        let ctx = &item.slot.ctx;
        if ctx.background.ready() {
            ctx.background.queued();
        }
        let Some(reservation) = item.slot.reserve_wake() else {
            return ScheduleResult::Coalesced;
        };
        let queue = self.clone();
        item.slot
            .enqueue_when_idle(move || queue.push_reserved(reservation));
        ScheduleResult::Queued
    }

    fn push_reserved(
        &self,
        reservation: crate::execution_engine::instances::resident::WakeReservation,
    ) {
        let slot = &reservation.slot;
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        let waiting = tracing::info_span!(
            "wake_queue",
            tenant = %slot.ctx.platform.tenant(),
            app = %slot.ctx.platform.revision().app,
            version = %slot.ctx.platform.revision().version,
            instance = %slot.id,
            dispatch_id = slot.ctx.dispatch_id(),
        );
        state
            .queue_for(&slot.ctx.platform.revision().app)
            .wakes
            .push_back(QueuedWake {
                reservation,
                _waiting: waiting,
            });
        self.update_handoff(&mut state);
        drop(state);
        self.available.notify_one();
    }

    #[cfg(test)]
    pub(super) fn pop(&self, worker: usize) -> Option<Visit> {
        self.take_turn(worker).map(|selected| selected.visit)
    }

    fn take_turn(&self, worker: usize) -> Option<Selection> {
        OBSERVED.set(false);
        let mut state = self.state.lock();
        self.finish_turn(&mut state, worker);
        loop {
            if let Some(selected) = state.select(worker) {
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

    fn close(&self) {
        self.state.lock().closed = true;
        self.stopping.cancel();
        self.available.notify_all();
    }

    fn drain_stopped(&self) -> Vec<UnstartedInvocation> {
        let mut state = self.state.lock();
        state.ready.clear();
        state.queued = 0;
        let grants = std::mem::take(&mut state.grants);
        let apps = std::mem::take(&mut state.apps);
        drop(state);
        let mut unstarted: Vec<_> = apps
            .into_values()
            .flat_map(|queue| queue.dispatches)
            .map(|queued| *queued.job)
            .collect();
        grants.drain_into(&mut unstarted);
        unstarted
    }

    #[cfg(test)]
    pub(super) fn depth(&self) -> usize {
        self.state
            .lock()
            .apps
            .values()
            .map(|a| a.wakes.len() + a.dispatches.len())
            .sum()
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    use crate::execution_engine::instances::idle::FixturePool;

    use std::time::{Duration, Instant};

    /// The queue never looks inside a job, so the payload is minimal.
    fn job() -> Box<UnstartedInvocation> {
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        job_on(tx, 1, "test")
    }

    fn job_on(
        responder: std::sync::mpsc::SyncSender<InvocationReply>,
        dispatch_id: u64,
        app: &str,
    ) -> Box<UnstartedInvocation> {
        let rec = isoplane_contracts::guest::invocation::DispatchRecord {
            dispatch_id,
            kind: isoplane_contracts::guest::invocation::DispatchKind::Http(
                isoplane_contracts::guest::HttpRequest {
                    method: "GET".into(),
                    url: "/".into(),
                    path: "/".into(),
                    query: vec![],
                    headers: vec![],
                },
            ),
            cancel_future: 0,
            occupancy_budget_ms: 30_000,
            pending_futures_limit: 64,
            now_ms: 0,
        };
        let activator = Arc::new(crate::fakes::FakeActivator::named(
            Revision::new(app, "v1"),
            crate::fakes::FakeBehaviour::done(),
        ));
        let entry = crate::execution_engine::lifecycle::Registration::fixture(
            super::super::ExecutionEngine::fixture_image(
                "queue-test",
                activator,
                isoplane_contracts::config::AppManifest {
                    guest_memory_bytes: None,
                    resource_limits: Default::default(),
                    validation_limits: Default::default(),
                    name: app.into(),
                    bindings: Default::default(),
                },
                isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
                    "queue-test",
                    Revision::new(app, "v1"),
                    Default::default(),
                    vec![],
                )
                .unwrap()
                .authorize("queue-test", &Revision::new(app, "v1"))
                .unwrap(),
            ),
        );
        let target = entry
            .target(isoplane_contracts::identity::CodeTier::Fast)
            .pin(Arc::new(()))
            .unwrap();
        let receipt = super::super::completion::Receipt::fixture(target).unwrap();
        let completion = crate::execution_engine::completion::InvocationOwner::new(
            entry,
            &rec,
            isoplane_sandbox::wasm_sandbox::RemainingBudget::default(),
            Some(receipt),
            Arc::new(crate::execution_engine::mono_ns),
        )
        .expect("queue fixture correlation token");
        Box::new(UnstartedInvocation {
            provisional: None,
            stream: None,
            upload: None,

            rec,
            responder: responder.into(),
            completion,
        })
    }

    /// One slot is enough for any number of wakes; the queue only moves it.
    fn a_slot() -> Arc<ResidentInstance> {
        let pool = FixturePool::new(
            Arc::new(crate::fakes::FakeActivator::new(
                crate::fakes::FakeBehaviour::done(),
            )),
            16,
        );
        let (slot, _) = pool
            .acquire(|id| {
                Arc::new(crate::fakes::instance_ctx(
                    id,
                    isoplane_contracts::config::Limits::default(),
                ))
            })
            .expect("a slot");
        slot
    }

    fn wake_of(slot: &Arc<ResidentInstance>) -> WakeItem {
        WakeItem { slot: slot.clone() }
    }

    /// A lost wake-up is a thread that never returns, so every join here has
    /// a deadline that fails the test rather than hanging it.
    pub(super) fn join_before<T>(h: std::thread::JoinHandle<T>, within: Duration, what: &str) -> T {
        let deadline = Instant::now() + within;
        while !h.is_finished() {
            assert!(
                Instant::now() < deadline,
                "{what}: still running after {within:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        h.join().expect("thread panicked")
    }

    fn await_waiters(q: &ReadyQueue, within: Duration) {
        let deadline = Instant::now() + within;
        let mut state = q.state.lock();
        while state.waiting < state.turns.len() {
            let waited = q.waiter_arrived.wait_until(&mut state, deadline);
            assert!(state.waiting == state.turns.len() || !waited.timed_out());
        }
    }

    #[test]
    fn a_lane_sheds_the_dispatch_past_its_depth() {
        let q = ReadyQueue::new(4, 1);
        for i in 0..4 {
            assert!(
                q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
                "job {i} is inside the depth"
            );
        }
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job()))
                .is_err(),
            "the fifth dispatch on a lane of depth four must be handed back"
        );
        assert!(
            matches!(q.pop(0), Some(Visit::Dispatch(_))),
            "draining makes room"
        );
        q.job_done(0);
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
            "the shed is a depth limit, not a one-way door"
        );
        q.close();
    }

    #[test]
    fn a_wake_is_never_shed() {
        let q = Arc::new(ReadyQueue::new(1, 1));
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
            "the one slot"
        );
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job()))
                .is_err(),
            "the lane is full"
        );
        let slot = a_slot();
        q.push_wake(wake_of(&slot));
        assert!(
            matches!(q.pop(0), Some(Visit::Wake(_))),
            "a wake pushed onto a full lane must still be queued, and ahead of the dispatch"
        );
        q.close();
    }

    #[test]
    fn a_newcomer_borrows_a_full_queue_slot_and_receives_the_next_worker() {
        let q = ReadyQueue::new(1, 1);
        assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
        let _running = q.pop(0).unwrap();
        assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
        let newcomer = job_on(std::sync::mpsc::sync_channel(1).0, 1, "new");
        let Ok(Some(displaced)) = q.push_dispatch(ScheduledInvocation::waiting(newcomer)) else {
            panic!("the newcomer must be admitted and the donor identified")
        };
        assert_ne!(displaced.revision().app, "new");
        q.job_done(0);
        let Some(Visit::Dispatch(next)) = q.pop(0) else {
            panic!("missing request");
        };
        assert_eq!(next.revision().app, "new");
    }

    #[test]
    fn a_sole_application_uses_every_worker_and_only_a_waiting_peer_requests_a_handoff() {
        let q = ReadyQueue::new(4, 4);
        for worker in 0..4 {
            assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
            assert!(matches!(q.pop(worker), Some(Visit::Dispatch(_))));
        }
        assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
        assert!(q.state.lock().handoff.is_none());
        let newcomer = job_on(std::sync::mpsc::sync_channel(1).0, 1, "peer");
        assert!(q
            .push_dispatch(ScheduledInvocation::waiting(newcomer))
            .is_ok());
        let worker = q.state.lock().handoff.expect("a contended worker");
        assert_ne!(q.handoffs[worker].load(Ordering::Relaxed), 0);
        q.job_done(worker);
        assert_eq!(q.handoffs[worker].load(Ordering::Relaxed), 0);
        let Some(Visit::Dispatch(next)) = q.pop(worker) else {
            panic!("missing peer")
        };
        assert_eq!(next.revision().app, "peer");
        assert!(q.state.lock().handoff.is_none());
    }

    #[test]
    fn a_signal_preserves_the_ready_record_and_distinguishes_closed_and_stale() {
        use super::super::ScheduleNotification;
        let queue = Arc::new(ReadyQueue::new(1, 1));
        let slot = a_slot();
        let index = super::super::instances::Residents::containing(
            slot.clone(),
            job().completion.registration().clone(),
        );
        use crate::execution_engine::state::{BackgroundTurn, ReadyWork};
        let table = Arc::new(super::super::PendingOperations::new(1));
        let signal = ScheduleNotification::for_host(
            &queue,
            &index,
            table.readiness(),
            Arc::new(super::super::ExecutionMetrics::new()),
        );
        let id = table.alloc(slot.id, 1, "timer", 1).unwrap();
        let ready = || ReadyWork::Operation {
            instance: slot.id,
            id: id.into(),
            ticket: None,
        };
        assert_eq!(signal.wake(ready()), ScheduleResult::Stale);
        assert_eq!(queue.depth(), 0);
        table.complete(
            id,
            isoplane_contracts::guest::result::ResultRecord::Ok(vec![1]),
        );
        assert_eq!(signal.wake(ready()), ScheduleResult::Queued);
        assert_eq!(signal.wake(ready()), ScheduleResult::Coalesced);
        assert_eq!(table.take_ready(slot.id).unwrap().future, id);
        assert_eq!(signal.wake(ready()), ScheduleResult::Stale);
        assert!(matches!(queue.pop(0), Some(Visit::Wake(_))));
        queue.job_done(0);
        assert_eq!(
            signal.wake(ReadyWork::Background(BackgroundTurn(slot.id))),
            ScheduleResult::Queued
        );
        assert_eq!(
            signal.wake(ReadyWork::Background(BackgroundTurn(slot.id))),
            ScheduleResult::Coalesced
        );
        assert_eq!(queue.depth(), 1);
        drop(index);
        assert_eq!(
            signal.wake(ReadyWork::Background(BackgroundTurn(slot.id))),
            ScheduleResult::Stale
        );
        queue.close();
        assert_eq!(
            signal.wake(ReadyWork::Background(BackgroundTurn(slot.id))),
            ScheduleResult::Stopped
        );
    }

    #[test]
    fn repeated_wakes_coalesce_into_one_queued_notification() {
        let q = Arc::new(ReadyQueue::new(8, 4));
        let slot = a_slot();
        for _ in 0..400 {
            q.push_wake(wake_of(&slot));
        }
        assert_eq!(q.depth(), 1);
    }

    #[test]
    fn continued_wakes_requeue_behind_a_waiting_dispatch_without_losing_notifications() {
        let slot = a_slot();
        let q = Arc::new(ReadyQueue::new(8, 1));
        assert!(q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok());
        q.push_wake(wake_of(&slot));
        assert!(matches!(q.pop(0), Some(Visit::Wake(_))));
        q.push_wake(wake_of(&slot));
        assert!(matches!(q.pop(0), Some(Visit::Dispatch(_))));
        assert!(matches!(q.pop(0), Some(Visit::Wake(_))));
        assert_eq!(q.depth(), 0);
        q.close();
        q.push_wake(wake_of(&slot));
        assert!(
            slot.reserve_wake().is_some(),
            "closed queues release reservations"
        );
    }

    #[test]
    fn a_wake_is_popped_before_a_dispatch() {
        let slot = a_slot();
        let q = Arc::new(ReadyQueue::new(8, 1));
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
            "the dispatch"
        );
        q.push_wake(wake_of(&slot));
        assert!(
            matches!(q.pop(0), Some(Visit::Wake(_))),
            "the wake queued second must come out first"
        );
        assert!(
            matches!(q.pop(0), Some(Visit::Dispatch(_))),
            "and the dispatch after it"
        );
        q.close();
    }

    #[test]
    fn closing_the_queue_releases_its_workers() {
        let q = Arc::new(ReadyQueue::new(64, 4));
        let hs: Vec<_> = (0..4)
            .map(|w| {
                let q = q.clone();
                std::thread::spawn(move || q.pop(w))
            })
            .collect();
        await_waiters(&q, Duration::from_secs(10));
        q.close();
        for (w, h) in hs.into_iter().enumerate() {
            assert!(
                join_before(
                    h,
                    Duration::from_secs(10),
                    &format!("worker {w} after close")
                )
                .is_none(),
                "a closed queue returns None"
            );
        }
    }

    #[test]
    fn a_dispatch_admitted_before_the_close_is_still_served() {
        let q = ReadyQueue::new(8, 1);
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job())).is_ok(),
            "admitted"
        );
        q.close();
        assert!(
            matches!(q.pop(0), Some(Visit::Dispatch(_))),
            "the close must not strand a dispatch the caller was told was admitted"
        );
        assert!(q.pop(0).is_none(), "and then the lane reports closure");
        assert!(
            q.push_dispatch(ScheduledInvocation::waiting(job()))
                .is_err(),
            "a dispatch after the close is handed back as a shed"
        );
    }
}
