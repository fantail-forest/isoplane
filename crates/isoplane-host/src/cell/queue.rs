use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use isoplane_abi::dispatch::DispatchRecord;
use parking_lot::{Condvar, Mutex};

#[cfg(test)]
use super::DispatchResult;
use super::Target;
use crate::slot::Slot;
use crate::ModuleId;

pub(super) enum Job {
    Dispatch(Box<DispatchJob>),
    /// A host future completed for this instance; deliver it.
    Wake(crate::slot::WakeReservation),
}

/// A queued wake.
pub(super) struct WakeItem {
    pub(super) slot: Arc<Slot>,
}

pub(crate) struct HttpDispatch {
    pub(crate) dispatch_permit: Box<dyn Send + Sync>,
    pub(crate) response: Arc<crate::response_transport::ResponseTransport>,
    pub(crate) upload: Option<Arc<crate::bindings::request_body::RequestBodyScope>>,
}

/// Where a dispatch goes.
pub(super) enum Delivery {
    /// Any instance of the module.
    Handler { route: String },
}

impl Delivery {
    pub(super) fn route(&self) -> String {
        match self {
            Delivery::Handler { route } => route.clone(),
        }
    }
}

impl From<Target> for Delivery {
    fn from(target: Target) -> Self {
        match target {
            Target::Handler { route } => Delivery::Handler { route },
        }
    }
}

pub(super) struct DispatchJob {
    pub(super) module: ModuleId,
    pub(super) target: Delivery,
    pub(super) rec: DispatchRecord,
    pub(super) responder: super::dispatch_api::Responder,
    pub(super) stream: Option<Arc<crate::response_transport::ResponseTransport>>,
    pub(super) upload: Option<Arc<crate::bindings::request_body::RequestBodyScope>>,
    pub(super) completion: Arc<super::DispatchCompletion>,
}

/// Two lanes per worker, alternating when both contain work. Only new
/// dispatches are shed; repeated wake notifications coalesce per instance.
pub(super) struct WorkQueue {
    lanes: Box<[Lane]>,
    /// The dispatch depth of one lane.
    cap: usize,
}

/// `load` sits on its own cache line so that sampling two lanes' loads never
/// pulls in a line a third lane's push is writing.
#[repr(align(128))]
struct Lane {
    inner: Mutex<QueueInner>,
    cv: Condvar,
    /// Everything queued in this lane, of either kind, plus the job its
    /// worker has taken and not yet finished. Read without the lock by the
    /// placer, so a stale read costs a worse choice rather than a wrong one.
    load: AtomicUsize,
    /// Signalled each time a worker starts waiting on `cv`.
    #[cfg(test)]
    waiter_arrived: Condvar,
}

#[derive(Default)]
struct QueueInner {
    wakes: std::collections::VecDeque<QueuedWake>,
    dispatches: std::collections::VecDeque<QueuedDispatch>,
    closed: bool,
    last_was_wake: bool,
    /// Workers waiting on the lane's `cv`.
    #[cfg(test)]
    waiting: usize,
}

struct QueuedDispatch {
    job: Box<DispatchJob>,
    _waiting: tracing::Span,
}

struct QueuedWake {
    reservation: crate::slot::WakeReservation,
    _waiting: tracing::Span,
}

/// A per-thread xorshift. It runs on every dispatch, so it needs to be cheap
/// and unbiased rather than good.
fn lane_rand(n: usize) -> usize {
    use std::cell::Cell as StdCell;
    thread_local! {
        static STATE: StdCell<u64> = const { StdCell::new(0) };
    }
    STATE.with(|s| {
        let mut x = s.get();
        if x == 0 {
            // The cell's address differs per thread, so no two workers walk
            // the same sequence.
            x = s as *const _ as u64 | 1;
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        (x % n as u64) as usize
    })
}

impl WorkQueue {
    pub(super) fn new(depth_per_lane: usize, workers: usize) -> Self {
        Self {
            lanes: (0..workers.max(1))
                .map(|_| Lane {
                    inner: Mutex::new(QueueInner::default()),
                    cv: Condvar::new(),
                    load: AtomicUsize::new(0),
                    #[cfg(test)]
                    waiter_arrived: Condvar::new(),
                })
                .collect(),
            cap: depth_per_lane.max(1),
        }
    }

    /// Power of two choices: the less loaded of two lanes drawn at random.
    #[inline]
    fn pick(&self) -> usize {
        let n = self.lanes.len();
        if n <= 1 {
            return 0;
        }
        let a = lane_rand(n);
        let b = lane_rand(n);
        if self.lanes[a].load.load(Ordering::Relaxed) <= self.lanes[b].load.load(Ordering::Relaxed)
        {
            a
        } else {
            b
        }
    }

    /// Releases the load a push added, once the job has run rather than when
    /// it was taken, so a worker inside a long dispatch still reads as busy.
    #[inline]
    pub(super) fn job_done(&self, worker: usize) {
        let lane = &self.lanes[worker % self.lanes.len()];
        // Saturating, so a decrement without its push cannot wrap the lane
        // into looking infinitely loaded.
        let _ = lane
            .load
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                Some(v.saturating_sub(1))
            });
    }

    /// `Err` hands the job back, which is the shed.
    pub(super) fn push_dispatch(&self, j: Box<DispatchJob>) -> Result<(), Box<DispatchJob>> {
        let lane = &self.lanes[self.pick()];
        let mut g = lane.inner.lock();
        if g.closed || g.dispatches.len() >= self.cap {
            return Err(j);
        }
        let waiting = j
            .completion
            .in_scope(|| tracing::info_span!("dispatch_queue"));
        j.completion.admitted();
        g.dispatches.push_back(QueuedDispatch {
            job: j,
            _waiting: waiting,
        });
        lane.load.fetch_add(1, Ordering::Relaxed);
        drop(g);
        lane.cv.notify_one();
        Ok(())
    }

    /// A wake is never shed, so it is placed regardless of the lane's depth.
    pub(super) fn push_wake(self: &Arc<Self>, item: WakeItem) {
        let ctx = &item.slot.ctx;
        if ctx.background.requested.load(Ordering::Acquire)
            || ctx
                .rt
                .as_ref()
                .is_some_and(|rt| rt.futures.has_background_ready(item.slot.id))
        {
            ctx.background.queued();
        }
        let Some(reservation) = item.slot.reserve_wake() else {
            return;
        };
        let queue = self.clone();
        item.slot
            .enqueue_when_idle(move || queue.push_reserved(reservation));
    }

    pub(super) fn push_reserved(&self, reservation: crate::slot::WakeReservation) {
        let slot = &reservation.slot;
        let lane = &self.lanes[self.pick()];
        let mut g = lane.inner.lock();
        if g.closed {
            return;
        }
        let waiting = tracing::info_span!(
            "wake_queue",
            tenant = %slot.ctx.tenant,
            app = %slot.ctx.module.app,
            version = %slot.ctx.module.version,
            instance = %slot.id,
            dispatch_id = slot.ctx.dispatch_id(),
        );
        g.wakes.push_back(QueuedWake {
            reservation,
            _waiting: waiting,
        });
        lane.load.fetch_add(1, Ordering::Relaxed);
        drop(g);
        lane.cv.notify_one();
    }

    /// The next job for `worker`, from its own lane only: a stealing scan
    /// would put every idle worker back on every other worker's lock. Wakes
    /// alternate with dispatches. `None` once the queue is closed and the
    /// lane drained.
    pub(super) fn pop(&self, worker: usize) -> Option<Job> {
        let lane = &self.lanes[worker % self.lanes.len()];
        let mut g = lane.inner.lock();
        loop {
            if !g.last_was_wake || g.dispatches.is_empty() {
                if let Some(wake) = g.wakes.pop_front() {
                    g.last_was_wake = true;
                    return Some(Job::Wake(wake.reservation));
                }
            }
            if let Some(dispatch) = g.dispatches.pop_front() {
                g.last_was_wake = false;
                return Some(Job::Dispatch(dispatch.job));
            }
            if g.closed {
                return None;
            }
            #[cfg(test)]
            {
                g.waiting += 1;
                lane.waiter_arrived.notify_all();
            }
            lane.cv.wait(&mut g);
            #[cfg(test)]
            {
                g.waiting -= 1;
            }
        }
    }

    /// Stops admission. `closed` and the lane are written under one lock, so
    /// a dispatch admitted before the close is still popped and served, and
    /// one arriving after it is handed back as a shed.
    pub(super) fn close(&self) {
        for lane in self.lanes.iter() {
            lane.inner.lock().closed = true;
            lane.cv.notify_all();
        }
    }

    /// Called only after closure and worker joins; a cell without workers still owns its queue.
    pub(super) fn drain_stopped(&self) -> Vec<DispatchJob> {
        self.lanes
            .iter()
            .flat_map(|lane| {
                let mut queue = lane.inner.lock();
                queue.wakes.clear();
                lane.load.store(0, Ordering::Relaxed);
                queue
                    .dispatches
                    .drain(..)
                    .map(|queued| *queued.job)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn depth(&self) -> usize {
        self.lanes
            .iter()
            .map(|l| {
                let g = l.inner.lock();
                g.wakes.len() + g.dispatches.len()
            })
            .sum()
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    use crate::pool::InstancePool;

    use std::time::{Duration, Instant};

    /// The queue never looks inside a job, so the payload is minimal.
    fn job() -> Box<DispatchJob> {
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        job_on(tx, 1)
    }

    fn job_on(
        responder: std::sync::mpsc::SyncSender<DispatchResult>,
        dispatch_id: u64,
    ) -> Box<DispatchJob> {
        let rec = isoplane_abi::dispatch::DispatchRecord {
            dispatch_id,
            kind: isoplane_abi::dispatch::DispatchKind::Http(isoplane_abi::HttpRequest {
                method: "GET".into(),
                url: "/".into(),
                path: "/".into(),
                query: vec![],
                headers: vec![],
            }),
            cancel_future: 0,
            occupancy_budget_ms: 30_000,
            pending_futures_limit: 64,
            now_ms: 0,
        };
        let activator = Arc::new(crate::fakes::FakeActivator::new(
            crate::fakes::FakeBehaviour::done(),
        ));
        let entry = Arc::new(super::super::ModuleEntry {
            instances: Arc::new(crate::admission::ApplicationInstances::new()),
            shared: Mutex::new(Vec::new()),
            tenant: "queue-test".into(),
            debug_occupancy_ms: None,
            manifest: isoplane_abi::config::AppManifest {
                guest_memory_bytes: None,
                resource_limits: Default::default(),
                validation_limits: Default::default(),
                name: "queue-test".into(),
                bindings: Default::default(),
            },
            pool: InstancePool::new(activator.clone(), 1),
            activator,
            meters: Arc::new(crate::meters::Meters::new()),
            configuration: Default::default(),
            endpoint_exceptions: Arc::new([]),
        });
        let completion = super::super::DispatchCompletion::new(
            entry,
            &rec,
            isoplane_engine::OccupancyBudget::default(),
            Arc::new(crate::mono_ns),
        )
        .expect("queue fixture correlation token");
        Box::new(DispatchJob {
            stream: None,
            upload: None,
            module: ModuleId::new("t", "v1"),
            target: Target::Handler { route: "/".into() }.into(),
            rec,
            responder: responder.into(),
            completion,
        })
    }

    /// One slot is enough for any number of wakes; the queue only moves it.
    fn a_slot() -> Arc<Slot> {
        let pool = InstancePool::new(
            Arc::new(crate::fakes::FakeActivator::new(
                crate::fakes::FakeBehaviour::done(),
            )),
            16,
        );
        let (slot, _) = pool
            .acquire(|id| {
                Arc::new(crate::fakes::instance_ctx(
                    id,
                    isoplane_abi::config::Limits::default(),
                ))
            })
            .expect("a slot");
        slot
    }

    fn wake_of(slot: &Arc<Slot>) -> WakeItem {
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

    /// Returns once a worker is waiting on every lane's `cv`. The count
    /// changes under the lane's lock, which the wait releases, and
    /// parking_lot's condition variable does not wake spuriously, so a worker
    /// counted here leaves its wait only through a notification.
    fn await_a_waiting_worker_on_every_lane(q: &WorkQueue, within: Duration) {
        let deadline = Instant::now() + within;
        for (w, lane) in q.lanes.iter().enumerate() {
            let mut g = lane.inner.lock();
            while g.waiting == 0 {
                let waited = lane.waiter_arrived.wait_until(&mut g, deadline);
                assert!(
                    g.waiting > 0 || !waited.timed_out(),
                    "no worker reached lane {w}'s wait within {within:?}"
                );
            }
        }
    }

    #[test]
    fn every_worker_has_a_lane_of_the_configured_depth() {
        let q = WorkQueue::new(128, 8);
        assert_eq!(q.lanes.len(), 8, "one lane per worker");
        assert_eq!(q.cap, 128, "a lane holds the configured depth, undivided");

        let q = WorkQueue::new(4, 64);
        assert_eq!(q.lanes.len(), 64, "one lane per worker");
        assert_eq!(
            q.cap, 4,
            "64 workers must not turn a depth of 4 into a depth of 1"
        );
    }

    #[test]
    fn a_lane_sheds_the_dispatch_past_its_depth() {
        let q = WorkQueue::new(4, 1);
        for i in 0..4 {
            assert!(
                q.push_dispatch(job()).is_ok(),
                "job {i} is inside the depth"
            );
        }
        assert!(
            q.push_dispatch(job()).is_err(),
            "the fifth dispatch on a lane of depth four must be handed back"
        );
        assert!(
            matches!(q.pop(0), Some(Job::Dispatch(_))),
            "draining makes room"
        );
        q.job_done(0);
        assert!(
            q.push_dispatch(job()).is_ok(),
            "the shed is a depth limit, not a one-way door"
        );
        q.close();
    }

    #[test]
    fn a_wake_is_never_shed() {
        let q = Arc::new(WorkQueue::new(1, 1));
        assert!(q.push_dispatch(job()).is_ok(), "the one slot");
        assert!(q.push_dispatch(job()).is_err(), "the lane is full");
        let slot = a_slot();
        q.push_wake(wake_of(&slot));
        assert!(
            matches!(q.pop(0), Some(Job::Wake(_))),
            "a wake pushed onto a full lane must still be queued, and ahead of the dispatch"
        );
        q.close();
    }

    /// Checked statistically: with one loaded lane and the rest idle, a
    /// placer that reads load lands on the loaded one only when both samples
    /// drew it, and a blind one lands there one time in N.
    #[test]
    fn power_of_two_avoids_the_loaded_lane() {
        let q = WorkQueue::new(4096, 8);
        q.lanes[3].load.store(1_000, Ordering::Relaxed);

        let mut hit_deep = 0;
        const N: usize = 20_000;
        for _ in 0..N {
            if q.pick() == 3 {
                hit_deep += 1;
            }
        }
        // Blind: about N/8. Both samples on lane 3: about N/64.
        assert!(
            hit_deep < N / 20,
            "the loaded lane was chosen {hit_deep} times in {N}; the placer is not reading load"
        );
        let seen: std::collections::HashSet<usize> = (0..2_000).map(|_| q.pick()).collect();
        assert!(
            seen.len() >= 6,
            "the sampler must reach most lanes, saw {}",
            seen.len()
        );
    }

    #[test]
    fn a_lane_keeps_counting_the_job_its_worker_is_still_running() {
        let q = WorkQueue::new(8, 1);
        assert!(q.push_dispatch(job()).is_ok(), "one job");
        let load = || q.lanes[0].load.load(Ordering::Relaxed);
        assert_eq!(load(), 1, "a queued dispatch is load");

        let taken = q.pop(0).expect("the job");
        assert_eq!(
            load(),
            1,
            "the worker is inside the guest with this job; a placer that reads zero here sends \
             it another"
        );
        drop(taken);
        q.job_done(0);
        assert_eq!(
            load(),
            0,
            "the load is released when the job finishes, not when it is taken"
        );
    }

    #[test]
    fn repeated_wakes_coalesce_into_one_queued_notification() {
        let q = Arc::new(WorkQueue::new(8, 4));
        let slot = a_slot();
        for _ in 0..400 {
            q.push_wake(wake_of(&slot));
        }
        let loads: Vec<usize> = q
            .lanes
            .iter()
            .map(|l| l.load.load(Ordering::Relaxed))
            .collect();
        assert_eq!(
            loads.iter().sum::<usize>(),
            1,
            "one instance needs one notification and the lanes report {loads:?}"
        );
    }

    #[test]
    fn continued_wakes_requeue_behind_a_waiting_dispatch_without_losing_notifications() {
        let slot = a_slot();
        let q = Arc::new(WorkQueue::new(8, 1));
        assert!(q.push_dispatch(job()).is_ok());
        q.push_wake(wake_of(&slot));
        assert!(matches!(q.pop(0), Some(Job::Wake(_))));
        q.push_wake(wake_of(&slot));
        assert!(matches!(q.pop(0), Some(Job::Dispatch(_))));
        assert!(matches!(q.pop(0), Some(Job::Wake(_))));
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
        let q = Arc::new(WorkQueue::new(8, 1));
        assert!(q.push_dispatch(job()).is_ok(), "the dispatch");
        q.push_wake(wake_of(&slot));
        assert!(
            matches!(q.pop(0), Some(Job::Wake(_))),
            "the wake queued second must come out first"
        );
        assert!(
            matches!(q.pop(0), Some(Job::Dispatch(_))),
            "and the dispatch after it"
        );
        q.close();
    }

    #[test]
    fn closing_the_queue_releases_its_workers() {
        let q = Arc::new(WorkQueue::new(64, 4));
        let hs: Vec<_> = (0..4)
            .map(|w| {
                let q = q.clone();
                std::thread::spawn(move || q.pop(w))
            })
            .collect();
        await_a_waiting_worker_on_every_lane(&q, Duration::from_secs(10));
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
        let q = WorkQueue::new(8, 1);
        assert!(q.push_dispatch(job()).is_ok(), "admitted");
        q.close();
        assert!(
            matches!(q.pop(0), Some(Job::Dispatch(_))),
            "the close must not strand a dispatch the caller was told was admitted"
        );
        assert!(q.pop(0).is_none(), "and then the lane reports closure");
        assert!(
            q.push_dispatch(job()).is_err(),
            "a dispatch after the close is handed back as a shed"
        );
    }
}
