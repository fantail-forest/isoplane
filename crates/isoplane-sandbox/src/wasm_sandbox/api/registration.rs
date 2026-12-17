use super::{OperationCompletion, OperationContext, OperationTicket};
use std::sync::Arc;

/// Closing a handle revokes this ticket, including a ready but undelivered wake.
pub(in crate::wasm_sandbox) struct ReactorWork {
    ticket: OperationTicket,
    operations: Arc<dyn OperationCompletion>,
    task: tokio::task::AbortHandle,
}

impl ReactorWork {
    pub(in crate::wasm_sandbox) fn launch(
        runtime: &OperationContext,
        kind: super::OperationKind,
        import: &'static str,
        work: impl std::future::Future<Output = bool> + Send + 'static,
    ) -> Result<Option<Self>, isoplane_contracts::guest::native_io::Error> {
        let ticket = match runtime.operations.register(kind, import) {
            Ok(ticket) => ticket,
            Err(super::OperationError::Quota) => return Ok(None),
            Err(_) => {
                return Err(isoplane_contracts::guest::native_io::Error::InvalidState(
                    "operation owner closed",
                ))
            }
        };
        let completion = runtime.operations.clone();
        let task = runtime.spawn(async move {
            if completion.pending(ticket) && work.await {
                completion.ready(
                    ticket,
                    Ok(super::OperationValue {
                        bytes: Vec::new(),
                        delivery: None,
                    }),
                );
            }
        });
        Ok(Some(Self::attach(runtime, ticket, task)))
    }

    fn attach(
        runtime: &OperationContext,
        ticket: OperationTicket,
        task: tokio::task::JoinHandle<()>,
    ) -> Self {
        let task = task.abort_handle();
        runtime.operations.attach(ticket, task.clone());
        Self {
            ticket,
            operations: runtime.operations.clone(),
            task,
        }
    }
    #[cfg(feature = "test-util")]
    pub(in crate::wasm_sandbox) fn task(&self) -> tokio::task::AbortHandle {
        self.task.clone()
    }

    pub(in crate::wasm_sandbox) fn is_pending(&self) -> bool {
        self.operations.pending(self.ticket)
    }
}

impl Drop for ReactorWork {
    fn drop(&mut self) {
        self.operations.discard(self.ticket);
        self.task.abort();
    }
}
