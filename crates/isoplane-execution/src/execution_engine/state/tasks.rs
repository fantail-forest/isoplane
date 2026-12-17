//! Shared termination and task ownership, with no access to guest state.
use isoplane_contracts::dispatch::Cancellation;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

#[derive(Clone)]
pub(in crate::execution_engine) struct TaskScope {
    stopping: Cancellation,
    stopped: Arc<AtomicBool>,
    cleanup: TaskTracker,
    reactor: Handle,
}

impl TaskScope {
    pub(in crate::execution_engine) fn new(
        stopping: Cancellation,
        stopped: Arc<AtomicBool>,
        cleanup: TaskTracker,
        reactor: Handle,
    ) -> Self {
        Self {
            stopping,
            stopped,
            cleanup,
            reactor,
        }
    }

    pub(in crate::execution_engine) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub(in crate::execution_engine) fn token(&self) -> impl Send + 'static {
        self.cleanup.token()
    }
    pub(in crate::execution_engine) fn reactor(&self) -> &Handle {
        &self.reactor
    }

    /// The parent owns the cancellation signal. Dropping one worker or
    /// callback cannot stop its peers.
    pub(in crate::execution_engine) fn spawn(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> tokio::task::AbortHandle {
        let stopping = self.stopping.clone();
        self.cleanup
            .spawn_on(
                async move {
                    tokio::select! {
                        biased;
                        ()=stopping.cancelled()=> (),
                        ()=task=> (),
                    }
                },
                &self.reactor,
            )
            .abort_handle()
    }
    pub(in crate::execution_engine) fn blocking(&self, task: impl FnOnce() + Send + 'static) {
        let token = self.token();
        self.reactor.spawn_blocking(move || {
            let _cleanup = token;
            task();
        });
    }
}
