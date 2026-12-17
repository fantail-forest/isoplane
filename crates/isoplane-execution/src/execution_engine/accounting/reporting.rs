use isoplane_contracts::identity::{RegistrationId, Revision};
use isoplane_contracts::observation::{ExecutionEvent, ExecutionObserver, ExecutionPhase};
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
pub(in crate::execution_engine) struct ExecutionReports(
    pub(in crate::execution_engine) Arc<dyn ExecutionObserver>,
);

impl ExecutionReports {
    /// A failing observer cannot turn successful execution into a host
    /// failure. The provider counts refusals at its own intake.
    pub(in crate::execution_engine) fn publish(
        &self,
        registration: RegistrationId,
        revision: Revision,
        phase: ExecutionPhase,
    ) {
        let event = ExecutionEvent::Work(isoplane_contracts::observation::WorkEvent {
            registration,
            revision,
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
