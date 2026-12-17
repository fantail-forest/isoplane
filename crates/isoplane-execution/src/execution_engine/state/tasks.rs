//! Shared termination and task ownership, with no access to guest state.
use isoplane_contracts::dispatch::Cancellation;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

/// Owns the reactor and joins tracked work. Component scopes can launch
/// and track tasks without acquiring shutdown authority.
pub(in crate::execution_engine) struct Reactor {
    runtime: Option<tokio::runtime::Runtime>,
    handle: Handle,
    cleanup: TaskTracker,
}

impl Reactor {
    pub(in crate::execution_engine) fn start(threads: usize, name: &str) -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .thread_name(format!("{name}-reactor"))
            .enable_all()
            .build()?;
        Ok(Self {
            handle: runtime.handle().clone(),
            runtime: Some(runtime),
            cleanup: TaskTracker::new(),
        })
    }

    pub(in crate::execution_engine) fn handle(&self) -> &Handle {
        &self.handle
    }

    pub(in crate::execution_engine) fn scope(
        &self,
        stopping: Cancellation,
        stopped: Arc<AtomicBool>,
    ) -> TaskScope {
        TaskScope::new(stopping, stopped, self.cleanup.clone(), self.handle.clone())
    }

    pub(in crate::execution_engine) async fn join(&self) {
        self.cleanup.close();
        self.wait().await;
    }

    pub(in crate::execution_engine) async fn wait(&self) {
        self.cleanup.wait().await;
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            // The last engine reference can be released by a reactor task.
            runtime.shutdown_background();
        }
    }
}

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
