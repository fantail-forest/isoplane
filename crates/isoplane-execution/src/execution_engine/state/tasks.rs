//! Shared termination and task ownership, with no access to guest state.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

#[derive(Clone)]
pub(in crate::execution_engine) struct TaskScope {
    stopped: Arc<AtomicBool>,
    cleanup: TaskTracker,
    reactor: Handle,
}

impl TaskScope {
    pub(in crate::execution_engine) fn new(
        stopped: Arc<AtomicBool>,
        cleanup: TaskTracker,
        reactor: Handle,
    ) -> Self {
        Self {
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
}
