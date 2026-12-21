use isoplane_contracts::identity::RegistrationIdentity;
use isoplane_contracts::observation::{ExecutionEvent, ExecutionObserver, ExecutionPhase};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
pub(in crate::execution_engine) struct ExecutionReports(Arc<dyn ExecutionObserver>);

impl ExecutionReports {
    pub(in crate::execution_engine) fn new(observer: Arc<dyn ExecutionObserver>) -> Self {
        Self(observer)
    }

    /// A failing observer cannot turn successful execution into a host
    /// failure. The provider counts refusals at its own intake.
    pub(in crate::execution_engine) fn publish(
        &self,
        target: Arc<RegistrationIdentity>,
        phase: ExecutionPhase,
    ) {
        let event = ExecutionEvent::Work(isoplane_contracts::observation::WorkEvent {
            target,
            phase,
            observed: Instant::now(),
        });
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.0.try_record(event)))
            .is_err()
        {
            tracing::error!("execution observer panicked");
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
impl Default for ExecutionReports {
    fn default() -> Self {
        // Isolated drivers exercise the closed-observer path.
        Self(Arc::new(tokio::sync::mpsc::channel(1).0))
    }
}
