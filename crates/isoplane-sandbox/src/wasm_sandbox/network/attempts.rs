use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use isoplane_contracts::identity::InstanceId;

/// The largest pending limit the queue can represent.
pub(super) const MAX_PENDING: u64 = Semaphore::MAX_PERMITS as u64;

/// One fair semaphore per instance with an attempt in progress or waiting.
pub(super) struct PendingConnections {
    limit: usize,
    instances: Mutex<HashMap<InstanceId, Queue>>,
}

struct Queue {
    slots: Arc<Semaphore>,
    // Includes waiters. Joining and leaving use the same lock as removal.
    users: usize,
}

/// One queue member from registration through cancellation or completion.
pub(super) struct Attempt {
    queues: Arc<PendingConnections>,
    instance: InstanceId,
    permit: Option<OwnedSemaphorePermit>,
}

/// The instance's queue stopped admitting attempts.
#[derive(Debug, thiserror::Error)]
#[error("the outbound connection queue for instance {instance} is closed")]
pub(super) struct QueueClosed {
    instance: InstanceId,
}

impl PendingConnections {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit: usize::try_from(limit.min(MAX_PENDING)).unwrap_or(Semaphore::MAX_PERMITS),
            instances: Mutex::new(HashMap::new()),
        }
    }

    /// Waits until `instance` has fewer than its limit of attempts in progress.
    pub(super) async fn begin(
        self: &Arc<Self>,
        instance: InstanceId,
    ) -> Result<Attempt, QueueClosed> {
        let slots = {
            let mut instances = self.instances.lock();
            let queue = instances.entry(instance).or_insert_with(|| Queue {
                slots: Arc::new(Semaphore::new(self.limit)),
                users: 0,
            });
            queue.users += 1;
            queue.slots.clone()
        };
        let mut attempt = Attempt {
            queues: self.clone(),
            instance,
            permit: None,
        };
        attempt.permit = Some(
            slots
                .acquire_owned()
                .await
                .map_err(|_| QueueClosed { instance })?,
        );
        Ok(attempt)
    }

    #[cfg(test)]
    pub(super) fn tracked(&self) -> usize {
        self.instances.lock().len()
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let mut instances = self.queues.instances.lock();
        if let Some(queue) = instances.get_mut(&self.instance) {
            queue.users -= 1;
            if queue.users == 0 {
                instances.remove(&self.instance);
            }
        }
        // The permit drops after unlocking, so waking a waiter takes no map lock.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll};

    fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(std::task::Waker::noop()))
    }

    #[tokio::test]
    async fn concurrent_final_releases_retire_the_instance_queue() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let queues = Arc::new(PendingConnections::new(2));
        let mut first = Vec::new();
        let mut second = Vec::new();
        for i in 1..=1024 {
            first.push(queues.begin(InstanceId::fixture(i)).await.expect("slot"));
            second.push(queues.begin(InstanceId::fixture(i)).await.expect("slot"));
        }
        // Meet just before the two releases for each independent instance.
        let together = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let release = |attempts: Vec<Attempt>| {
                for (i, attempt) in attempts.into_iter().enumerate() {
                    together.fetch_add(1, Ordering::Release);
                    while together.load(Ordering::Acquire) < (i + 1) * 2 {
                        std::thread::yield_now();
                    }
                    drop(attempt);
                }
            };
            scope.spawn(move || release(first));
            release(second);
        });
        assert_eq!(queues.tracked(), 0, "all instances have left their queues");
    }

    #[tokio::test]
    async fn attempts_beyond_the_limit_wait_in_order_and_leave_no_entry() {
        let queues = Arc::new(PendingConnections::new(2));
        let first = queues
            .begin(InstanceId::fixture(1))
            .await
            .expect("first slot");
        let second = queues
            .begin(InstanceId::fixture(1))
            .await
            .expect("second slot");
        let mut third = pin!(queues.begin(InstanceId::fixture(1)));
        let mut fourth = pin!(queues.begin(InstanceId::fixture(1)));
        assert!(
            poll_once(third.as_mut()).is_pending(),
            "the third attempt waits"
        );
        assert!(
            poll_once(fourth.as_mut()).is_pending(),
            "the fourth attempt waits"
        );
        let other = queues
            .begin(InstanceId::fixture(2))
            .await
            .expect("another instance has its own queue");
        drop(first);
        assert!(
            poll_once(fourth.as_mut()).is_pending(),
            "a later waiter cannot overtake an earlier one"
        );
        let third = match poll_once(third.as_mut()) {
            Poll::Ready(attempt) => attempt.expect("the third attempt starts"),
            Poll::Pending => panic!("a finished attempt admits the first waiter"),
        };
        drop(second);
        let fourth = match poll_once(fourth.as_mut()) {
            Poll::Ready(attempt) => attempt.expect("the fourth attempt starts"),
            Poll::Pending => panic!("the second finished attempt admits the next waiter"),
        };
        drop((third, fourth, other));
        assert_eq!(queues.tracked(), 0, "idle instances keep no queue");
    }

    #[tokio::test]
    async fn a_cancelled_waiter_leaves_the_queue_and_takes_no_slot() {
        let queues = Arc::new(PendingConnections::new(1));
        let running = queues
            .begin(InstanceId::fixture(7))
            .await
            .expect("first slot");
        {
            let mut cancelled = pin!(queues.begin(InstanceId::fixture(7)));
            assert!(
                poll_once(cancelled.as_mut()).is_pending(),
                "the waiter queues"
            );
        }
        let mut next = pin!(queues.begin(InstanceId::fixture(7)));
        assert!(
            poll_once(next.as_mut()).is_pending(),
            "the slot is still in progress"
        );
        drop(running);
        let next = match poll_once(next.as_mut()) {
            Poll::Ready(attempt) => attempt.expect("the slot is free"),
            Poll::Pending => panic!("a cancelled waiter must not take the released slot"),
        };
        drop(next);
        assert_eq!(
            queues.tracked(),
            0,
            "a cancelled waiter leaves no queue behind"
        );
        {
            let blocker = queues.begin(InstanceId::fixture(8)).await.expect("slot");
            let mut cancelled = pin!(queues.begin(InstanceId::fixture(8)));
            assert!(poll_once(cancelled.as_mut()).is_pending());
            drop(blocker);
        }
        assert_eq!(
            queues.tracked(),
            0,
            "a waiter cancelled after its slot was released leaves no queue behind"
        );
    }
}
