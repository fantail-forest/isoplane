//! Route diagnostics only to the session whose tasks produced them.
use super::Events;
use isoplane_contracts::observation::{ExecutionEvent, ExecutionPhase};
use tokio::sync::mpsc;
thread_local! {
    static SESSION_SUBSCRIBER: std::cell::RefCell<Option<tracing::dispatcher::DefaultGuard>> = const { std::cell::RefCell::new(None) };
}

impl Events {
    pub(crate) fn run<T>(
        &self,
        filter: &str,
        session: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let subscriber = self.subscriber(filter)?;
        let worker_subscriber = subscriber.clone();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(isoplane_execution::execution_engine::ThreadAllocation::local().outer)
            .on_thread_start(move || {
                SESSION_SUBSCRIBER.with_borrow_mut(|guard| {
                    *guard = Some(tracing::dispatcher::set_default(&worker_subscriber));
                });
            })
            .on_thread_stop(|| {
                SESSION_SUBSCRIBER.with_borrow_mut(|guard| drop(guard.take()));
            })
            .enable_all()
            .build()?;
        tracing::dispatcher::with_default(&subscriber, || runtime.block_on(session))
    }
}

pub(crate) async fn observe(mut events: mpsc::Receiver<ExecutionEvent>) {
    while let Some(event) = events.recv().await {
        // HTTP already has a session-local completion span.
        let ExecutionEvent::Work(event) = event else {
            continue;
        };
        match event.phase {
            ExecutionPhase::Terminal(measurement) => tracing::debug!(
                app=%event.revision.app,work=?measurement.work,outcome=measurement.reason.label(),
                occupied_ns=measurement.occupied_ns,"development execution settled"),
            ExecutionPhase::Admission {
                invocation,
                decision: Err(cause),
            } => tracing::debug!(
                %invocation,%cause,"development request refused"),
            ExecutionPhase::Admission {
                decision: Ok(()), ..
            } => {}
        }
    }
}
