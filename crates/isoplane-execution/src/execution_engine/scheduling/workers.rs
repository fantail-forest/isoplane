use std::sync::{Arc, Weak};

use super::SliceScheduler;
use crate::execution_engine::{
    completion::{InvocationCompletion, TurnRecovery},
    shutdown::ShutdownStatus,
};

#[cfg(test)]
use std::sync::atomic::Ordering;

impl SliceScheduler {
    pub(super) fn recover(&self, interrupted: TurnRecovery) {
        let owner = interrupted.owner().clone();
        self.instances
            .interrupt(&owner, |turn| self.completion.recover(interrupted, turn));
    }

    pub(in crate::execution_engine) fn start_workers(self: &Arc<Self>) -> std::io::Result<()> {
        let mut handles = self.workers.lock();
        for i in 0..self.worker_count {
            let me = Arc::downgrade(self);
            let queue = self.ready.clone();
            let name = format!("{}-exec-{i}", self.name);
            let subscriber = tracing::dispatcher::get_default(Clone::clone);
            handles.push(std::thread::Builder::new().name(name).spawn(move || {
                tracing::dispatcher::with_default(&subscriber, || {
                    SliceScheduler::exec_loop(me, queue, i);
                });
            })?);
        }
        Ok(())
    }

    /// Stop wakes the queue before joining. Pre-existing grants and
    /// dispatches in a closed lane still carry accepted ownership.
    pub(in crate::execution_engine) fn join_workers(&self) -> ShutdownStatus {
        let mut result = ShutdownStatus::Stopped;
        let current = std::thread::current().id();
        let workers = std::mem::take(&mut *self.workers.lock());
        for handle in workers {
            if handle.thread().id() != current && handle.join().is_err() {
                result = ShutdownStatus::Failed;
                tracing::error!(engine=%self.name,"a scheduler worker panicked while stopping");
            }
        }
        for job in self.ready.drain_stopped() {
            InvocationCompletion::stop_unstarted(job);
        }
        result
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn include_worker(&self, handle: std::thread::JoinHandle<()>) {
        self.workers.lock().push(handle);
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn finish_without_scheduler(&self) {
        self.close();
        Self::exec_loop(Weak::new(), self.ready.clone(), 0);
    }

    /// One execution thread. The job body is caught: a host panic inside a
    /// dispatch ends that owner and its resources without taking the thread.
    /// The completion owner outlives unwinding, including acquisition faults
    /// before an instance exists.
    fn exec_loop(me: Weak<Self>, queue: Arc<super::ReadyQueue>, worker: usize) {
        queue.attach_worker(worker);
        while let Some((selection, _running)) = queue.take_turn(worker) {
            let scheduler = me.upgrade();
            if let Some(scheduler) = &scheduler {
                let mut recovery = selection.recovery();
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    scheduler.run_turn(selection, &mut recovery);
                }));
                if ran.is_err() {
                    scheduler.note_caught_panic("dispatch");
                    if let Some(interrupted) = recovery {
                        scheduler.recover(interrupted);
                    }
                }
            } else {
                selection.stop();
            }
        }
    }

    fn note_caught_panic(&self, stage: &'static str) {
        #[cfg(test)]
        self.caught_panics.fetch_add(1, Ordering::Relaxed);
        tracing::error!(
            engine = %self.name, stage,
            "a host panic was caught at the thread boundary; a guest fault is a trap, so this \
             is a host bug"
        );
    }

    /// Host faults counted independently of the application.
    #[cfg(test)]
    fn caught_panics(&self) -> u64 {
        self.caught_panics.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests;
