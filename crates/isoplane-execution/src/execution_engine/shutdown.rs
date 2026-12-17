//! One termination per engine. The first caller closes intake and hands
//! ownership to the engine before it can suspend. Every caller observes the
//! same result, even when the first caller is itself cancelled.
use super::*;
use futures::FutureExt;

/// Result shared by all callers of [ExecutionEngine::shutdown].
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum ShutdownStatus {
    /// Workers exited and all accepted owners settled.
    Stopped,
    /// A worker or the cleanup task panicked.
    Failed,
}

impl ExecutionEngine {
    /// Close intake immediately, cancel host operations and join cleanup.
    /// An unspent route pin is not accepted work and cannot delay shutdown.
    pub async fn shutdown(&self) -> ShutdownStatus {
        let mut status = self.termination.subscribe();
        if self.close_admission() {
            let Some(engine) = self.handle.upgrade() else {
                self.termination.send_replace(Some(ShutdownStatus::Failed));
                return ShutdownStatus::Failed;
            };
            self.rt.reactor.spawn(async move {
                let stopped = std::panic::AssertUnwindSafe(engine.join_cleanup())
                    .catch_unwind()
                    .await
                    .unwrap_or(ShutdownStatus::Failed);
                engine.termination.send_replace(Some(stopped));
            });
        }
        loop {
            if let Some(result) = *status.borrow_and_update() {
                return result;
            }
            if status.changed().await.is_err() {
                return ShutdownStatus::Failed;
            }
        }
    }

    /// Drive the ordinary termination protocol in synchronous test fixtures.
    #[cfg(any(test, feature = "test-util"))]
    pub fn shutdown_blocking(&self) {
        assert_eq!(
            futures::executor::block_on(self.shutdown()),
            ShutdownStatus::Stopped
        );
    }

    fn close_admission(&self) -> bool {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.scheduler.close();
        self.lifecycle.stop_issuance();
        true
    }

    pub(super) fn stop_on_drop(&self) {
        if self.close_admission() {
            self.stop_workers();
        }
    }

    async fn join_cleanup(self: &Arc<Self>) -> ShutdownStatus {
        let engine = self.clone();
        let Ok(result) = tokio::task::spawn_blocking(move || engine.stop_workers()).await else {
            return ShutdownStatus::Failed;
        };
        self.cleanup.close();
        self.cleanup.wait().await;
        // A final reactor poll can outlive its worker. Wait until the
        // terminal receipt and usage observation have both been published.
        self.lifecycle.settled().await;
        result
    }

    fn stop_workers(&self) -> ShutdownStatus {
        self.instances.fence_reclamation();
        let mut result = ShutdownStatus::Stopped;
        let me = std::thread::current().id();
        for h in self.scheduler.workers.lock().drain(..) {
            // The last strong reference can live on a pool thread, so `Drop`
            // runs there; joining yourself is a deadlock.
            if h.thread().id() == me {
                continue;
            }
            h.thread().unpark();
            if h.join().is_err() {
                result = ShutdownStatus::Failed;
                tracing::error!(cell = %self.cfg.name, "an executor thread panicked on its way out");
            }
        }
        for job in self.scheduler.drain_stopped() {
            InvocationCompletion::stop_unstarted(job);
        }
        self.completion.stop_active();
        self.lifecycle.release_mappings();
        self.instances.stop();
        result
    }
}
