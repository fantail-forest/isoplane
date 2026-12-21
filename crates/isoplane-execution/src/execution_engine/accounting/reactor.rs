use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

use crate::execution_engine::accounting::{ApplicationUsage, OccupancyInterval};

pub(in crate::execution_engine) type AllowanceWait = Pin<Box<dyn Future<Output = ()> + Send>>;

pub(in crate::execution_engine) trait Observer: Send + Sync {
    /// Request polls run immediately; background observers can defer until credit returns.
    fn wait_for_allowance(self: Arc<Self>) -> Option<AllowanceWait> {
        None
    }
    /// A finalizing owner no longer accepts new measurement joins.
    fn started(&self) -> bool;
    fn interval(&self, ns: Option<u64>);
    fn finished(&self);
}

/// Operations and their children follow this scope; an active poll retains its owner.
#[derive(Clone, Default)]
pub(in crate::execution_engine) struct Attribution(Arc<Mutex<Option<Weak<dyn Observer>>>>);

enum PollOwner {
    /// A scope without a per-invocation record still feeds aggregate meters.
    Aggregate,
    Joined(Arc<dyn Observer>),
    Closed,
}

impl Attribution {
    pub(in crate::execution_engine) fn set(&self, observer: Arc<dyn Observer>) {
        *self.0.lock() = Some(Arc::downgrade(&observer));
    }

    fn begin_poll(&self) -> PollOwner {
        let owner = self.0.lock();
        let Some(observer) = owner.as_ref() else {
            return PollOwner::Aggregate;
        };
        // Keep the handoff lock until this poll has joined its old owner.
        // Once assigned, a scope can never fall back to aggregate-only work.
        match observer.upgrade() {
            Some(observer) if observer.started() => PollOwner::Joined(observer),
            _ => PollOwner::Closed,
        }
    }
}

use isoplane_sandbox::wasm_sandbox::task::{scoped, OperationScope, ReactorTask};

impl OperationScope for TaskUsage {
    fn measured(&self, task: ReactorTask) -> ReactorTask {
        Box::pin(self.clone().measure(task))
    }
}

#[derive(Clone)]
pub(in crate::execution_engine) struct TaskUsage {
    meters: Arc<ApplicationUsage>,
    attribution: Attribution,
}

impl TaskUsage {
    pub(in crate::execution_engine) fn new(
        meters: Arc<ApplicationUsage>,
        attribution: Attribution,
    ) -> Self {
        Self {
            meters,
            attribution,
        }
    }

    pub(in crate::execution_engine) fn occupancy_ns(&self) -> u64 {
        self.meters.occupancy_ns()
    }

    pub(in crate::execution_engine) async fn measure(self, future: impl Future<Output = ()>) {
        scoped(Arc::new(self.clone()), async {
            let mut future = pin!(future);
            let mut waiting: Option<AllowanceWait> = None;
            poll_fn(|context| loop {
                if let Some(wait) = &mut waiting {
                    if wait.as_mut().poll(context).is_pending() {
                        return std::task::Poll::Pending;
                    }
                    waiting = None;
                }
                let observer = match self.attribution.begin_poll() {
                    PollOwner::Closed => return std::task::Poll::Ready(()),
                    PollOwner::Aggregate => None,
                    PollOwner::Joined(owner) => Some(owner),
                };
                if let Some(wait) = observer
                    .as_ref()
                    .and_then(|owner| owner.clone().wait_for_allowance())
                {
                    if let Some(owner) = observer {
                        owner.finished();
                    }
                    waiting = Some(wait);
                    continue;
                }
                let _interval = PollUsage {
                    meters: &self.meters,
                    observer,
                    interval: OccupancyInterval::start(),
                };
                return future.as_mut().poll(context);
            })
            .await;
        })
        .await;
    }
}

struct PollUsage<'a> {
    meters: &'a ApplicationUsage,
    observer: Option<Arc<dyn Observer>>,
    interval: OccupancyInterval,
}

impl Drop for PollUsage<'_> {
    fn drop(&mut self) {
        let ns = self.interval.try_elapsed_ns();
        self.meters.record_interval(ns);
        if let Some(observer) = &self.observer {
            observer.interval(ns);
            observer.finished();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_sandbox::wasm_sandbox::task::inherit;
    use std::task::{Context, Poll, Waker};

    #[derive(Default)]
    struct Observed(std::sync::atomic::AtomicU64);
    impl Observer for Observed {
        fn started(&self) -> bool {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            true
        }
        fn interval(&self, _: Option<u64>) {}
        fn finished(&self) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn a_late_child_cannot_poll_through_a_closed_or_expired_owner() {
        use crate::execution_engine::background::BackgroundWork;
        use isoplane_contracts::identity::InstanceId;
        let background = Arc::new(BackgroundWork::new(
            InstanceId::issue().unwrap(),
            None,
            Default::default(),
        ));
        let observer: Arc<dyn Observer> = background.clone();
        let attribution = Attribution::default();
        attribution.set(observer.clone());
        let task = TaskUsage::new(Arc::new(ApplicationUsage::new()), attribution);
        let ran = std::cell::Cell::new(0);
        let attempt = || {
            let mut context = Context::from_waker(Waker::noop());
            let mut future = pin!(task.clone().measure(async {
                ran.set(ran.get() + 1);
            }));
            assert_eq!(future.as_mut().poll(&mut context), Poll::Ready(()));
        };
        attempt();
        assert_eq!(ran.get(), 1);
        background.retire();
        attempt();
        assert_eq!(ran.get(), 1, "a retired owner cannot join a poll");
        drop(observer);
        drop(background);
        attempt();
        assert_eq!(ran.get(), 1, "an expired owner cannot join a poll");
    }

    #[test]
    fn child_tasks_keep_attribution_after_the_parent_finishes() {
        let meters = Arc::new(ApplicationUsage::new());
        let observed = Arc::new(Observed::default());
        let attribution = Attribution::default();
        let observer: Arc<dyn Observer> = observed.clone();
        attribution.set(observer.clone());
        let task = TaskUsage::new(meters.clone(), attribution);
        let mut child = None;
        let mut parent = Box::pin(task.measure(async {
            child = Some(Box::pin(inherit(std::future::pending())));
        }));
        let mut context = Context::from_waker(Waker::noop());
        crate::execution_engine::accounting::clock::with_readings([100, 140], || {
            assert_eq!(parent.as_mut().poll(&mut context), Poll::Ready(()));
        });
        drop(parent);
        assert_eq!(observed.0.load(std::sync::atomic::Ordering::Relaxed), 0);
        let mut unrelated = Box::pin(inherit(std::future::pending()));
        crate::execution_engine::accounting::clock::with_readings([], || {
            assert_eq!(unrelated.as_mut().poll(&mut context), Poll::Pending);
        });
        let mut child = child.expect("parent created a child task");
        crate::execution_engine::accounting::clock::with_readings([1_000_000, 1_000_030], || {
            assert_eq!(child.as_mut().poll(&mut context), Poll::Pending);
        });
        assert_eq!(meters.occupancy_ns(), 70);
        drop(child);
        assert_eq!(observed.0.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn only_active_polls_are_measured_and_cancellation_releases_the_task() {
        let meters = Arc::new(ApplicationUsage::new());
        let observed = Arc::new(Observed::default());
        let attribution = Attribution::default();
        let observer: Arc<dyn Observer> = observed.clone();
        attribution.set(observer.clone());
        let task = TaskUsage::new(meters.clone(), attribution);
        let mut future = Box::pin(task.measure(std::future::pending()));
        let mut context = Context::from_waker(Waker::noop());
        crate::execution_engine::accounting::clock::with_readings(
            [100, 140, 1_000_000, 1_000_060],
            || {
                assert_eq!(future.as_mut().poll(&mut context), Poll::Pending);
                assert_eq!(meters.occupancy_ns(), 40);
                assert_eq!(future.as_mut().poll(&mut context), Poll::Pending);
                assert_eq!(
                    meters.occupancy_ns(),
                    100,
                    "time between polls is unmeasured"
                );
            },
        );
        assert_eq!(observed.0.load(std::sync::atomic::Ordering::Relaxed), 0);
        drop(future);
        assert_eq!(observed.0.load(std::sync::atomic::Ordering::Relaxed), 0);
    }
}
