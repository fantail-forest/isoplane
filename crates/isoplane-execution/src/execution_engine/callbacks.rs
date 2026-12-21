//! The engine binds one sandbox completion port to a particular live owner.
//! Only the wake destination and the optional background recipient are held
//! here. Request bookkeeping and task disposition belong to PendingOperations.
use super::{
    operations::OperationAuthority,
    state::scope::{ReadySignal, RequestBackgroundTurn},
};
use isoplane_sandbox::wasm_sandbox::{
    CompletionStatus, ControlSignal, OperationCompletion, OperationError, OperationId,
    OperationKind, OperationResult, OperationTicket, PreparationCompletion, PreparationId,
    ReadReservation, SignalResult,
};
use std::sync::{Arc, Weak};

pub(super) struct CompletionPort {
    authority: OperationAuthority,
    destination: Arc<dyn ReadySignal>,
    background: Option<Weak<dyn RequestBackgroundTurn>>,
}

impl CompletionPort {
    pub(super) fn new(
        authority: OperationAuthority,
        destination: Arc<dyn ReadySignal>,
    ) -> Arc<Self> {
        Arc::new(Self {
            authority,
            destination,
            background: None,
        })
    }

    pub(super) fn retained(
        authority: OperationAuthority,
        destination: Arc<dyn ReadySignal>,
        background: Weak<dyn RequestBackgroundTurn>,
    ) -> Arc<Self> {
        Arc::new(Self {
            authority,
            destination,
            background: Some(background),
        })
    }

    /// Only the engine can arm the implicit future before first entry.
    pub(super) fn cancellation_id(&self) -> Option<OperationId> {
        self.authority.cancellation_id()
    }
}

#[async_trait::async_trait]
impl OperationCompletion for CompletionPort {
    fn register(&self, kind: OperationKind) -> Result<OperationTicket, OperationError> {
        self.authority.register(kind)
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
    fn pending_deadlines(&self) -> usize {
        self.authority.pending_deadlines()
    }
}

impl PreparationCompletion for CompletionPort {
    fn can_capture(&self, owner: PreparationId) -> bool {
        self.authority.can_capture(owner.instance())
    }
}
