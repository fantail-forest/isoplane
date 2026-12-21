//! Shared termination and task ownership, with no access to guest state.
use isoplane_contracts::dispatch::Cancellation;
use std::future::Future;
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

    pub(in crate::execution_engine) fn scope(&self, stopping: Cancellation) -> TaskScope {
        TaskScope {
            stopping,
            cleanup: self.cleanup.clone(),
            reactor: self.handle.clone(),
        }
    }

    /// Elect a single cleanup owner and stop accepting new handoffs.
    /// Existing workers can still register cleanup until they have joined.
    pub(in crate::execution_engine) fn close(&self) -> bool {
        self.cleanup.close()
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
    cleanup: TaskTracker,
    reactor: Handle,
}

/// Read the execution reactor's clock even from a worker or a caller's
/// runtime. Only isolated fixtures use the calling thread's clock.
#[cfg_attr(any(test, feature = "test-util"), derive(Default))]
pub(in crate::execution_engine) struct ReactorClock(Option<Handle>);

impl ReactorClock {
    pub(in crate::execution_engine) fn now(&self) -> tokio::time::Instant {
        let _clock = self.0.as_ref().map(Handle::enter);
        tokio::time::Instant::now()
    }
}

/// One delivery task, counted before enqueue and allowed to complete
/// through shutdown. Dropping an unused reservation releases the count.
#[must_use]
pub(in crate::execution_engine) struct Handoff<'a> {
    reactor: &'a Handle,
    reservation: tokio_util::task::task_tracker::TaskTrackerToken,
}

impl Handoff<'_> {
    pub(in crate::execution_engine) fn start(
        self,
        task: impl Future<Output = ()> + Send + 'static,
    ) {
        let reservation = self.reservation;
        self.reactor.spawn(async move {
            let _reservation = reservation;
            task.await;
        });
    }
}

impl TaskScope {
    #[cfg(test)]
    pub(in crate::execution_engine) fn fixture(stopped: bool) -> Self {
        let cleanup = TaskTracker::new();
        if stopped {
            cleanup.close();
        }
        Self {
            stopping: Cancellation::new(),
            cleanup,
            reactor: Handle::current(),
        }
    }

    pub(in crate::execution_engine) fn stopped(&self) -> bool {
        self.cleanup.is_closed()
    }

    pub(in crate::execution_engine) fn clock(&self) -> ReactorClock {
        ReactorClock(Some(self.reactor.clone()))
    }

    pub(in crate::execution_engine) fn enter(&self) -> tokio::runtime::EnterGuard<'_> {
        self.reactor.enter()
    }

    pub(in crate::execution_engine) fn reserve_handoff(&self) -> Option<Handoff<'_>> {
        let reservation = self.cleanup.token();
        (!self.stopped()).then_some(Handoff {
            reactor: &self.reactor,
            reservation,
        })
    }

    /// The parent owns the cancellation signal. Dropping one worker or
    /// callback cannot stop its peers.
    pub(in crate::execution_engine) fn spawn(
        &self,
        task: impl Future<Output = ()> + Send + 'static,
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
        let token = self.cleanup.token();
        self.reactor.spawn_blocking(move || {
            let _cleanup = token;
            task();
        });
    }
}
