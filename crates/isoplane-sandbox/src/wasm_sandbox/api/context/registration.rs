//! Bind each reactor job to the ticket issued for it. The task may finish
//! before its handle is attached. Both notifications use the same binding.
use super::{OperationContext, OperationExecutor};
use crate::wasm_sandbox::api::{
    OperationCompletion, OperationError, OperationId, OperationKind, OperationResult,
    OperationTicket, OperationValue, ReadReservation,
};
use std::{future::Future, sync::Arc};
use tokio::task::AbortHandle;

/// What a spawned job can do after leaving the guest call. Only this
/// ticket can receive its result or supply a reservation for a read.
#[derive(Clone)]
pub(in crate::wasm_sandbox) struct Registration {
    ticket: OperationTicket,
    receiver: Arc<dyn OperationCompletion>,
}

impl Registration {
    pub(in crate::wasm_sandbox) fn settle(self, result: OperationResult) {
        self.receiver.ready(self.ticket, result);
    }

    pub(in crate::wasm_sandbox) async fn reserve_read(
        &self,
        available: usize,
    ) -> Result<Box<dyn ReadReservation>, OperationError> {
        self.receiver.reserve_read(self.ticket, available).await
    }

    fn pending(&self) -> bool {
        self.receiver.pending(self.ticket)
    }
}

/// The guest call borrows its executor only until it launches or settles.
pub(in crate::wasm_sandbox) struct Operation<'a> {
    registration: Registration,
    executor: &'a OperationExecutor,
}

impl<'a> Operation<'a> {
    pub(in crate::wasm_sandbox) fn begin(
        context: &'a OperationContext,
        kind: OperationKind,
    ) -> Result<Self, OperationError> {
        let ticket = context.operations.register(kind)?;
        Ok(Self {
            registration: Registration {
                ticket,
                receiver: context.operations.clone(),
            },
            executor: &context.executor,
        })
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn pending_deadlines(&self) -> usize {
        self.registration.receiver.pending_deadlines()
    }

    pub(in crate::wasm_sandbox) fn id(&self) -> OperationId {
        self.registration.ticket.id
    }

    pub(in crate::wasm_sandbox) fn settle(self, result: OperationResult) {
        self.registration.settle(result);
    }

    pub(in crate::wasm_sandbox) fn spawn<F: Future<Output = ()> + Send + 'static>(
        self,
        start: impl FnOnce(Registration) -> F,
    ) -> AbortHandle {
        let registration = self.registration;
        let handle = self.executor.spawn(start(registration.clone()));
        registration
            .receiver
            .attach(registration.ticket, handle.clone());
        handle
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
        let operation = match Operation::begin(runtime.0, kind) {
            Ok(operation) => operation,
            Err(OperationError::Quota) => return Ok(None),
            Err(_) => {
                return Err(isoplane_contracts::guest::native_io::Error::InvalidState(
                    "operation owner closed",
                ))
            }
        };
        let registration = operation.registration.clone();
        let task = operation.spawn(move |completion| async move {
            if completion.pending() && work.await {
                completion.settle(Ok(OperationValue::default()));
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
