//! Bind each reactor job to the ticket issued for it. The task may finish
//! before its handle is attached. Both notifications use the same binding.
use super::{OperationContext, OperationExecutor};
use crate::wasm_sandbox::api::{
    OperationCompletion, OperationError, OperationId, OperationKind, OperationResult,
    OperationTicket, OperationValue, ReadReservation,
};
use std::{future::Future, sync::Arc};
use tokio::task::AbortHandle;

#[derive(Clone)]
struct Registration {
    ticket: OperationTicket,
    receiver: Arc<dyn OperationCompletion>,
}

impl Registration {
    fn open(
        receiver: Arc<dyn OperationCompletion>,
        kind: OperationKind,
    ) -> Result<Self, OperationError> {
        let ticket = receiver.register(kind)?;
        Ok(Self { ticket, receiver })
    }

    fn spawn(
        &self,
        executor: &OperationExecutor,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> AbortHandle {
        let handle = executor.spawn(task).abort_handle();
        self.receiver.attach(self.ticket, handle.clone());
        handle
    }

    fn ready(&self, result: OperationResult) {
        self.receiver.ready(self.ticket, result);
    }

    fn pending(&self) -> bool {
        self.receiver.pending(self.ticket)
    }
}

/// A launch consumes the supplied context. The resulting operation can
/// report only against its own registration.
pub(in crate::wasm_sandbox) struct Operation {
    registration: Registration,
    executor: OperationExecutor,
    #[cfg(feature = "rust-guests")]
    connections: super::OutboundConnections,
    #[cfg(feature = "rust-guests")]
    http: Option<Arc<dyn crate::wasm_sandbox::api::HttpTransport>>,
}

impl Operation {
    pub(in crate::wasm_sandbox) fn begin(
        context: OperationContext,
        kind: OperationKind,
    ) -> Result<Self, OperationError> {
        let registration = Registration::open(context.operations, kind)?;
        Ok(Self {
            registration,
            executor: context.executor,
            #[cfg(feature = "rust-guests")]
            connections: context.connections,
            #[cfg(feature = "rust-guests")]
            http: context.http,
        })
    }

    pub(in crate::wasm_sandbox) fn id(&self) -> OperationId {
        self.registration.ticket.id
    }

    pub(in crate::wasm_sandbox) fn settle(self, result: OperationResult) {
        self.registration.ready(result);
    }

    pub(in crate::wasm_sandbox) fn spawn<F: Future<Output = ()> + Send + 'static>(
        self,
        start: impl FnOnce(Self) -> F,
    ) -> AbortHandle {
        let registration = self.registration.clone();
        let executor = self.executor.clone();
        registration.spawn(&executor, start(self))
    }

    pub(in crate::wasm_sandbox) async fn reserve_read(
        &self,
        available: usize,
    ) -> Result<Box<dyn ReadReservation>, OperationError> {
        let Registration { receiver, ticket } = &self.registration;
        receiver.reserve_read(*ticket, available).await
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn pending_deadlines(&self) -> usize {
        self.registration.receiver.pending_deadlines()
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn connections(&self) -> &super::OutboundConnections {
        &self.connections
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn http(
        &self,
    ) -> Option<&dyn crate::wasm_sandbox::api::HttpTransport> {
        self.http.as_deref()
    }
}

/// Closing a handle revokes this ticket, including a ready but undelivered wake.
/// The retained handle does not keep the executor or connection context alive.
pub(in crate::wasm_sandbox) struct ReactorWork {
    registration: Registration,
    task: AbortHandle,
}

impl ReactorWork {
    pub(in crate::wasm_sandbox) fn launch(
        runtime: super::NativeReactor<'_>,
        kind: OperationKind,
        work: impl Future<Output = bool> + Send + 'static,
    ) -> Result<Option<Self>, isoplane_contracts::guest::native_io::Error> {
        let registration = match Registration::open(runtime.0.operations.clone(), kind) {
            Ok(registration) => registration,
            Err(OperationError::Quota) => return Ok(None),
            Err(_) => {
                return Err(isoplane_contracts::guest::native_io::Error::InvalidState(
                    "operation owner closed",
                ))
            }
        };
        let completion = registration.clone();
        let task = registration.spawn(&runtime.0.executor, async move {
            if completion.pending() && work.await {
                completion.ready(Ok(OperationValue::default()));
            }
        });
        Ok(Some(Self { registration, task }))
    }

    #[cfg(feature = "test-util")]
    pub(in crate::wasm_sandbox) fn task(&self) -> AbortHandle {
        self.task.clone()
    }

    pub(in crate::wasm_sandbox) fn is_pending(&self) -> bool {
        self.registration.pending()
    }
}

impl Drop for ReactorWork {
    fn drop(&mut self) {
        self.registration.receiver.discard(self.registration.ticket);
        self.task.abort();
    }
}
