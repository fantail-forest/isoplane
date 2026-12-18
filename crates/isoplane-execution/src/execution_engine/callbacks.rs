//! The engine binds one sandbox completion port to a particular live owner.
//! Only the wake destination and the optional background recipient are held
//! here. Request bookkeeping and task disposition belong to PendingOperations.
use super::{
    background::BackgroundWork,
    operations::{InstanceOperations, OperationAuthority, INSTANCE_WORK},
    state::scope::ReadySignal,
};
use isoplane_sandbox::wasm_sandbox::{
    CompletionStatus, ControlSignal, OperationCompletion, OperationError, OperationId,
    OperationKind, OperationResult, OperationTicket, PreparationCompletion, PreparationId,
    ReadReservation, SignalResult,
};
use std::sync::{Arc, Weak};

/// One wake destination per resident. Requests get distinct ports while
/// instance work keeps its generation and allowance across idle periods.
pub(super) struct InstanceCallbacks {
    operations: InstanceOperations,
    destination: Arc<dyn ReadySignal>,
    background: Weak<BackgroundWork>,
    retained: Option<Arc<CompletionPort>>,
}

impl InstanceCallbacks {
    pub(super) fn new(
        operations: InstanceOperations,
        destination: Arc<dyn ReadySignal>,
        background: Weak<BackgroundWork>,
    ) -> Self {
        Self {
            operations,
            destination,
            background,
            retained: None,
        }
    }

    pub(super) fn for_dispatch(&mut self, dispatch: u64) -> Option<Arc<CompletionPort>> {
        if dispatch != INSTANCE_WORK {
            let authority = self.operations.request(dispatch)?;
            return Some(CompletionPort::new(
                authority,
                self.destination.clone(),
                None,
            ));
        }
        if self.retained.is_none() {
            self.retained = Some(CompletionPort::new(
                self.operations.retained()?,
                self.destination.clone(),
                Some(self.background.clone()),
            ));
        }
        self.retained.clone()
    }
}

pub(super) struct CompletionPort {
    authority: OperationAuthority,
    destination: Arc<dyn ReadySignal>,
    background: Option<Weak<BackgroundWork>>,
}

impl CompletionPort {
    pub(super) fn new(
        authority: OperationAuthority,
        destination: Arc<dyn ReadySignal>,
        background: Option<Weak<BackgroundWork>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            authority,
            destination,
            background,
        })
    }

    /// Only the engine can arm the implicit future before first entry.
    pub(super) fn cancellation_id(&self) -> Option<OperationId> {
        self.authority.cancellation_id()
    }
}

#[async_trait::async_trait]
impl OperationCompletion for CompletionPort {
    fn register(
        &self,
        kind: OperationKind,
        import: &'static str,
    ) -> Result<OperationTicket, OperationError> {
        self.authority.register(kind, import)
    }
    fn attach(&self, ticket: OperationTicket, task: tokio::task::AbortHandle) -> CompletionStatus {
        self.authority.attach(ticket, task)
    }
    fn ready(&self, ticket: OperationTicket, result: OperationResult) -> CompletionStatus {
        self.authority.complete(ticket, result, &*self.destination)
    }
    fn signal(&self, signal: ControlSignal) -> SignalResult {
        match signal {
            ControlSignal::Background => {
                if self.authority.allows_background()
                    && self
                        .background
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .is_some_and(|background| background.request_turn())
                {
                    SignalResult::BackgroundRequested
                } else {
                    SignalResult::Inactive
                }
            }
            ControlSignal::Continuation | ControlSignal::Cancellation => self
                .authority
                .signal(signal, &*self.destination)
                .map_or(SignalResult::Inactive, SignalResult::ControlId),
        }
    }
    async fn reserve_read(
        &self,
        ticket: OperationTicket,
        max_bytes: usize,
    ) -> Result<Box<dyn ReadReservation>, OperationError> {
        self.authority
            .reserve_read(self.destination.clone(), ticket, max_bytes)
            .await
    }
    fn discard(&self, ticket: OperationTicket) -> CompletionStatus {
        self.authority.discard(ticket)
    }
    fn discard_id(&self, id: OperationId) -> CompletionStatus {
        self.authority.discard_id(id)
    }
    fn pending(&self, ticket: OperationTicket) -> bool {
        self.authority.pending(ticket)
    }
    #[cfg(feature = "rust-guests")]
    fn pending_for_import(&self, import: &'static str) -> usize {
        self.authority.pending_for_import(import)
    }
}

impl PreparationCompletion for CompletionPort {
    fn can_capture(&self, owner: PreparationId) -> bool {
        self.authority.can_capture(owner.instance())
    }
}
