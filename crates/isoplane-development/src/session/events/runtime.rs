//! Route diagnostics only to the session whose tasks produced them.
use super::Events;
use crate::session::Failure;
use isoplane_contracts::observation::{ExecutionEvent, ExecutionPhase};
use tokio::sync::mpsc;
thread_local! {
    static SESSION_SUBSCRIBER: std::cell::RefCell<Option<tracing::dispatcher::DefaultGuard>> = const { std::cell::RefCell::new(None) };
}

impl Events {
    pub(in crate::session) fn run(
        &self,
        listener_threads: usize,
        filter: &str,
        session: impl std::future::Future<Output = Result<(), Failure>>,
    ) -> Result<(), Failure> {
        let subscriber = self.subscriber(filter)?;
        let worker_subscriber = subscriber.clone();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(listener_threads)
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

pub(in crate::session) async fn observe(mut events: mpsc::Receiver<ExecutionEvent>) {
    while let Some(event) = events.recv().await {
        // HTTP already has a session-local completion span.
        let ExecutionEvent::Work(event) = event else {
            continue;
        };
        match event.phase {
            ExecutionPhase::Terminal(measurement) => tracing::debug!(
                app=%event.target.revision().app,work=?measurement.work,outcome=measurement.reason.label(),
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
