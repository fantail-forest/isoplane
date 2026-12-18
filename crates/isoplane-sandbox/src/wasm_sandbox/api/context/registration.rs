//! Bind each reactor job to the ticket issued for it. The task may finish
//! before its handle is attached. Both notifications use the same binding.
use super::{OperationContext, OperationExecutor};
use crate::wasm_sandbox::api::{
    OperationCompletion, OperationError, OperationKind, OperationResult, OperationTicket,
    OperationValue, ReadReservation,
};
use isoplane_contracts::guest::result::{FutureError, ResultRecord};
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
        import: &'static str,
    ) -> Result<Self, OperationError> {
        let ticket = receiver.register(kind, import)?;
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
#[derive(Clone)]
pub(in crate::wasm_sandbox) struct Operation {
    registration: Registration,
    executor: OperationExecutor,
    #[cfg(feature = "rust-guests")]
    connections: super::ConnectionContext,
    #[cfg(feature = "rust-guests")]
    http: Option<Arc<dyn crate::wasm_sandbox::api::HttpTransport>>,
}

impl Operation {
    pub(in crate::wasm_sandbox) fn begin(
        context: OperationContext,
        import: &'static str,
    ) -> Result<Self, OperationError> {
        let registration = Registration::open(
            context.operations,
            OperationKind::for_import(import),
            import,
        )?;
        Ok(Self {
            registration,
            executor: context.executor,
            #[cfg(feature = "rust-guests")]
            connections: context.connections,
            #[cfg(feature = "rust-guests")]
            http: context.http,
        })
    }

    pub(in crate::wasm_sandbox) fn id(&self) -> u64 {
        self.registration.ticket.id.0
    }

    pub(in crate::wasm_sandbox) fn complete(&self, result: ResultRecord) -> u64 {
        self.settle(OperationValue::from_record(result))
    }

    pub(in crate::wasm_sandbox) fn settle(&self, result: OperationResult) -> u64 {
        self.registration.ready(result);
        self.id()
    }

    pub(in crate::wasm_sandbox) fn spawn(
        &self,
        task: impl Future<Output = ()> + Send + 'static,
    ) -> AbortHandle {
        self.registration.spawn(&self.executor, task)
    }

    pub(in crate::wasm_sandbox) async fn reserve_read(
        &self,
        available: usize,
    ) -> Result<Box<dyn ReadReservation>, FutureError> {
        let Registration { receiver, ticket } = &self.registration;
        receiver
            .reserve_read(*ticket, available)
            .await
            .map_err(FutureError::from)
    }

    #[cfg(feature = "rust-guests")]
    pub(in crate::wasm_sandbox) fn connections(&self) -> &super::ConnectionContext {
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
        runtime: &OperationContext,
        kind: OperationKind,
        import: &'static str,
        work: impl Future<Output = bool> + Send + 'static,
    ) -> Result<Option<Self>, isoplane_contracts::guest::native_io::Error> {
        let registration = match Registration::open(runtime.operations.clone(), kind, import) {
            Ok(registration) => registration,
            Err(OperationError::Quota) => return Ok(None),
            Err(_) => {
                return Err(isoplane_contracts::guest::native_io::Error::InvalidState(
                    "operation owner closed",
                ))
            }
        };
        let completion = registration.clone();
        let task = registration.spawn(&runtime.executor, async move {
            if completion.pending() && work.await {
                completion.ready(Ok(OperationValue {
                    bytes: Vec::new(),
                    delivery: None,
                }));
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
