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
        self.reclamation.fence();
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
            Self::cancel_queued_dispatch(job);
        }
        for (_, starts) in self.instances.starts.drain() {
            for (_, job) in starts {
                Self::cancel_queued_dispatch(job);
            }
        }
        for (id, dispatches) in self.instances.active.drain() {
            let slot = self.instances.resident(id);
            for dispatch in dispatches.into_inner() {
                let owner = dispatch.completion;
                owner.select(TerminalReason::Stopped, 503);
                let state = slot
                    .as_ref()
                    .and_then(|slot| slot.ctx.dispatch(dispatch.dispatch_id));
                let stream = state
                    .as_ref()
                    .and_then(|state| state.scope.streams.take_reply());
                let _response = stream.as_ref().map(|stream| stream.clone().settlement());
                let _completion = owner.settlement();
                if let Some(stream) = stream {
                    stream.fail("cell_stopped".into());
                }
                if let Some(state) = state {
                    state.request_cancellation();
                }
                if let Some(slot) = &slot {
                    slot.ctx.end_dispatch(dispatch.dispatch_id);
                }
                self.rt.futures.end_dispatch(id, dispatch.dispatch_id);
                if let Some(sender) = dispatch.responder {
                    owner.answer(&sender, owner.failure_result(503, "cell_stopped"));
                }
            }
            if let Some(slot) = slot {
                slot.discard();
                self.instances.forget(&slot);
            }
            self.rt.futures.release_instance(id);
        }
        let entries: Vec<_> = self.lifecycle.modules.read().values().cloned().collect();
        for entry in entries {
            entry.pool.retire();
        }
        self.instances.stop();
        result
    }
}
