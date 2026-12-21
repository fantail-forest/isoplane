use std::future::{poll_fn, Future};
use std::pin::{pin, Pin};
use std::sync::{Arc, Weak};

use parking_lot::Mutex;

use crate::execution_engine::accounting::{ApplicationUsage, OccupancyInterval};

type AllowanceWait = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Waiting for credit or for an initializer to park is not a reactor poll.
pub(in crate::execution_engine) enum PollBlocked {
    Wait(AllowanceWait),
    Closed,
}

pub(in crate::execution_engine) trait PollAccount: Send + Sync {
    /// Check permission and join the measurement in a single decision.
    fn enter(self: Arc<Self>) -> Result<(), PollBlocked>;
    /// Charge the interval to the owner pinned at entry and release its hold.
    fn leave(&self, ns: Option<u64>);
}

/// Operations and their children follow this scope; an active poll retains its owner.
#[derive(Clone)]
#[cfg_attr(any(test, feature = "test-util"), derive(Default))]
pub(in crate::execution_engine) struct Attribution(Arc<Mutex<Option<Weak<dyn PollAccount>>>>);

/// Reassign future polls without giving the receiver the request account.
/// An interval already in progress keeps its original observer.
pub(in crate::execution_engine) struct PollTransfer<'a>(pub(super) Option<&'a Attribution>);

impl PollTransfer<'_> {
    pub(in crate::execution_engine) fn to<T: PollAccount + 'static>(self, owner: &Arc<T>) {
        if let Some(attribution) = self.0 {
            *attribution.0.lock() = Some(Arc::<T>::downgrade(owner));
        }
    }
}

impl Attribution {
    pub(in crate::execution_engine) fn new<T: PollAccount + 'static>(owner: &Arc<T>) -> Self {
        let account: Weak<dyn PollAccount> = Arc::<T>::downgrade(owner);
        Self(Arc::new(Mutex::new(Some(account))))
    }

    fn begin_poll<'a>(&self, meters: &'a ApplicationUsage) -> Result<PollUsage<'a>, PollBlocked> {
        // Hold the handoff lock through permission and attribution. A task
        // waiting on credit holds no interval and tries its current owner again.
        let binding = self.0.lock();
        let observer = if let Some(owner) = &*binding {
            let account = owner.upgrade().ok_or(PollBlocked::Closed)?;
            account.clone().enter()?;
            Some(account)
        } else {
            None
        };
        drop(binding);
        Ok(PollUsage {
            meters,
            observer,
            interval: OccupancyInterval::start(),
        })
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
                let _poll = match self.attribution.begin_poll(&self.meters) {
                    Ok(poll) => poll,
                    Err(PollBlocked::Closed) => return std::task::Poll::Ready(()),
                    Err(PollBlocked::Wait(wait)) => {
                        waiting = Some(wait);
                        continue;
                    }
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
    observer: Option<Arc<dyn PollAccount>>,
    interval: OccupancyInterval,
}

impl Drop for PollUsage<'_> {
    fn drop(&mut self) {
        let ns = self.interval.try_elapsed_ns();
        self.meters.record_interval(ns);
        if let Some(observer) = &self.observer {
            observer.leave(ns);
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
    impl PollAccount for Observed {
        fn enter(self: Arc<Self>) -> Result<(), PollBlocked> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
        fn leave(&self, _: Option<u64>) {
            self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn a_late_child_cannot_poll_through_a_closed_or_expired_owner() {
        use crate::execution_engine::background::BackgroundWork;
        use isoplane_contracts::identity::InstanceId;
        let (background, _) =
            BackgroundWork::bind(InstanceId::issue().unwrap(), None, Default::default());
        let attribution = Attribution::new(&background);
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
        drop(background);
        attempt();
        assert_eq!(ran.get(), 1, "an expired owner cannot join a poll");
    }

    #[test]
    fn child_tasks_keep_attribution_after_the_parent_finishes() {
        let meters = Arc::new(ApplicationUsage::new());
        let observed = Arc::new(Observed::default());
        let attribution = Attribution::new(&observed);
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
        let attribution = Attribution::new(&observed);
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
