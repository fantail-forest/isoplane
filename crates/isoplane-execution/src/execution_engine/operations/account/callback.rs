//! Issue capabilities only from a trusted execution or preparation scope.
use std::sync::{Arc, Weak};

use isoplane_contracts::{
    guest::result::{FutureError, ResultRecord},
    identity::DispatchId,
};
use isoplane_sandbox::wasm_sandbox::{
    CompletionStatus, ControlSignal, OperationCompletion, OperationError, OperationGeneration,
    OperationId, OperationKind, OperationOwner, OperationResult, OperationTicket,
    PreparationCompletion, PreparationId, ReadReservation, ResultDelivery, SignalResult,
};

use super::{OperationAccount, OperationKey, OperationNotice, OperationSet, ReadSpace, WakeTarget};
use crate::execution_engine::state::scope::{ReadySignal, RequestBackgroundTurn};

#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::OperationValue;
#[cfg(test)]
use parking_lot::Mutex;

/// Each issued scope has exactly one route for its entire lifetime.
/// Preparation has no scheduler and cannot request a background turn.
#[derive(Clone)]
pub(in crate::execution_engine::operations) enum Destination {
    Serving {
        queue: Arc<dyn ReadySignal>,
        background: Option<Weak<dyn RequestBackgroundTurn>>,
    },
    Preparation(Arc<tokio::sync::Notify>),
}

/// Only the execution owner can mint a scope. A callback can release or
/// settle its own transferred ticket after handoff, but cannot launch new work.
pub(in crate::execution_engine) struct CompletionPort {
    account: Arc<OperationAccount>,
    owner: OperationOwner,
    generation: OperationGeneration,
    limit: u32,
    destination: Destination,
}

impl OperationAccount {
    pub(in crate::execution_engine::operations) fn authorize(
        self: &Arc<Self>,
        owner: OperationOwner,
        limit: u32,
        destination: Destination,
    ) -> Option<Arc<CompletionPort>> {
        if owner.instance() != self.instance() {
            return None;
        }
        let generation = self.inner.lock().bind(owner)?;
        Some(Arc::new(CompletionPort {
            account: self.clone(),
            owner,
            generation,
            limit,
            destination,
        }))
    }
}

impl CompletionPort {
    fn live(&self, state: &OperationSet) -> bool {
        state.generation(self.owner) == Some(self.generation)
    }

    pub(in crate::execution_engine) fn cancellation_id(&self) -> Option<OperationId> {
        self.arm(ControlSignal::Cancellation).map(OperationKey::id)
    }

    fn arm(&self, signal: ControlSignal) -> Option<OperationKey> {
        let OperationOwner::Dispatch { dispatch, .. } = self.owner else {
            return None;
        };
        if matches!(dispatch, DispatchId::NONE | DispatchId::BACKGROUND) {
            return None;
        }
        let mut state = self.account.inner.lock();
        if !self.live(&state) {
            return None;
        }
        self.account
            .alloc_control(&mut state, self.owner, signal, self.generation)
    }

    // The issuing scope can still finish a transferred operation. Each
    // mutation checks the complete ticket under the account lock.
    fn accepts(&self, ticket: OperationTicket) -> bool {
        ticket.owner == self.owner && ticket.generation == self.generation
    }
}

impl OperationAccount {
    pub(super) fn deliverable(&self, key: OperationKey) -> bool {
        self.inner.lock().find(key).is_some_and(|op| !op.pending())
    }

    /// Only the first producer signals. A refused wake gives the payload
    /// and its rollback guard back immediately, even on a late completion.
    pub(super) fn publish(
        self: &Arc<Self>,
        destination: &Destination,
        key: OperationKey,
        target: WakeTarget,
    ) -> CompletionStatus {
        use crate::execution_engine::state::{ReadyWork, ScheduleResult};
        match target {
            WakeTarget::Orphan => return CompletionStatus::Stale,
            WakeTarget::Duplicate => return CompletionStatus::Duplicate,
            WakeTarget::Instance(_) => {}
        };
        // A concurrent visit may already have consumed the work.
        if !self.deliverable(key) {
            return CompletionStatus::Accepted;
        }
        let queue = match destination {
            Destination::Preparation(waiter) => {
                waiter.notify_one();
                return CompletionStatus::Accepted;
            }
            Destination::Serving { queue, .. } => queue,
        };
        match queue.wake(ReadyWork::Operation(OperationNotice::new(self, key))) {
            ScheduleResult::Queued | ScheduleResult::Coalesced => CompletionStatus::Accepted,
            ScheduleResult::Stopped | ScheduleResult::Stale => {
                self.discard(key);
                CompletionStatus::Stale
            }
        }
    }
}

fn unpack(value: OperationResult) -> (ResultRecord, Option<Box<dyn ResultDelivery>>) {
    match value {
        Ok(value) => (ResultRecord::Ok(value.bytes), value.delivery),
        Err(error) => (ResultRecord::Err(error.into()), None),
    }
}

struct Grant {
    space: ReadSpace,
    destination: Destination,
}

impl ReadReservation for Grant {
    fn bytes(&self) -> usize {
        self.space.bytes()
    }
    fn complete(self: Box<Self>, value: OperationResult) -> CompletionStatus {
        let (result, delivery) = unpack(value);
        let ReadSpace {
            account,
            key,
            charge,
        } = self.space;
        let target = account.complete(key, result, Some(charge), delivery);
        account.publish(&self.destination, key, target)
    }
}

impl PreparationCompletion for CompletionPort {
    fn can_capture(&self, owner: PreparationId) -> bool {
        let account = self.account.inner.lock();
        self.owner == OperationOwner::Initialization(owner.instance())
            && self.live(&account)
            && !account.has_undelivered()
    }
}

#[async_trait::async_trait]
impl OperationCompletion for CompletionPort {
    fn signal(&self, signal: ControlSignal) -> SignalResult {
        let value = match signal {
            ControlSignal::Continuation => ResultRecord::Ok(Vec::new()),
            ControlSignal::Cancellation => ResultRecord::Err(FutureError::Cancelled),
            ControlSignal::Background => {
                let Destination::Serving {
                    background: Some(turn),
                    ..
                } = &self.destination
                else {
                    return SignalResult::Inactive;
                };
                if !matches!(self.owner, OperationOwner::Retained(_))
                    || !self.live(&self.account.inner.lock())
                {
                    return SignalResult::Inactive;
                }
                return if turn.upgrade().is_some_and(|turn| turn.request_turn()) {
                    SignalResult::BackgroundRequested
                } else {
                    SignalResult::Inactive
                };
            }
        };
        let Some(key) = self.arm(signal) else {
            return SignalResult::Inactive;
        };
        let target = self.account.complete(key, value, None, None);
        match self.account.publish(&self.destination, key, target) {
            CompletionStatus::Stale => SignalResult::Inactive,
            CompletionStatus::Accepted | CompletionStatus::Duplicate => {
                SignalResult::ControlId(key.id())
            }
        }
    }

    fn register(&self, kind: OperationKind) -> Result<OperationTicket, OperationError> {
        let mut state = self.account.inner.lock();
        if !self.live(&state) {
            return Err(OperationError::Cancelled);
        }
        let ticket = |id| OperationTicket {
            id,
            owner: self.owner,
            generation: self.generation,
            kind,
        };
        self.account
            .register(&mut state, self.owner, self.limit, ticket)
            .map_err(|error| {
                tracing::debug!(?error,owner=?self.owner,import=kind.import().name(),"operation reservation refused");
                OperationError::Quota
            })
    }
    fn attach(&self, ticket: OperationTicket, task: tokio::task::AbortHandle) -> CompletionStatus {
        if !self.accepts(ticket) {
            task.abort();
            return CompletionStatus::Stale;
        }
        self.account.attach(ticket.into(), task)
    }
    fn ready(&self, ticket: OperationTicket, value: OperationResult) -> CompletionStatus {
        if !self.accepts(ticket) {
            return CompletionStatus::Stale;
        }
        let (result, delivery) = unpack(value);
        let key = ticket.into();
        let target = self.account.complete(key, result, None, delivery);
        self.account.publish(&self.destination, key, target)
    }
    async fn reserve_read(
        &self,
        ticket: OperationTicket,
        max_bytes: usize,
    ) -> Result<Box<dyn ReadReservation>, OperationError> {
        if !self.accepts(ticket) {
            return Err(OperationError::Cancelled);
        }
        let space = self.account.reserve_read(ticket.into(), max_bytes).await?;
        Ok(Box::new(Grant {
            space,
            destination: self.destination.clone(),
        }))
    }

    fn discard(&self, ticket: OperationTicket) -> CompletionStatus {
        if self.accepts(ticket) && self.account.discard(ticket.into()) {
            CompletionStatus::Accepted
        } else {
            CompletionStatus::Stale
        }
    }
    fn pending(&self, ticket: OperationTicket) -> bool {
        self.accepts(ticket) && self.account.inner.lock().pending(ticket.into())
    }
    #[cfg(feature = "rust-guests")]
    fn pending_deadlines(&self) -> usize {
        self.account.pending_deadlines()
    }

    fn discard_id(&self, id: OperationId) -> CompletionStatus {
        if matches!(self.owner, OperationOwner::Initialization(_)) {
            return CompletionStatus::Stale;
        }
        let mut state = self.account.inner.lock();
        if !self.live(&state) {
            return CompletionStatus::Stale;
        }
        let removed = state.remove(id);
        drop(state);
        if self.account.cancel(removed) {
            CompletionStatus::Accepted
        } else {
            CompletionStatus::Stale
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::PendingOperations;
    use super::*;
    use isoplane_contracts::identity::InstanceId;

    impl PendingOperations {
        fn bind(
            &self,
            owner: OperationOwner,
            limit: u32,
            receiver: Arc<dyn ReadySignal>,
        ) -> Option<Arc<CompletionPort>> {
            self.account(owner.instance()).authorize(
                owner,
                limit,
                Destination::Serving {
                    queue: receiver,
                    background: None,
                },
            )
        }
    }

    use CompletionStatus::{Accepted, Duplicate, Stale};
    use OperationKind::{Socket, SocketPoll, UploadRead};

    #[derive(Default)]
    struct Receiver(Mutex<Vec<InstanceId>>);
    impl ReadySignal for Receiver {
        fn wake(
            &self,
            ready: crate::execution_engine::state::ReadyWork,
        ) -> crate::execution_engine::state::ScheduleResult {
            self.0.lock().push(ready.instance());
            crate::execution_engine::state::ScheduleResult::Queued
        }
    }
    fn value() -> OperationValue {
        OperationValue {
            bytes: vec![12],
            delivery: None,
        }
    }

    fn result() -> ResultRecord {
        ResultRecord::Ok(vec![12])
    }

    #[test]
    fn a_discarded_cancellation_cannot_be_reissued_under_a_new_guest_number() {
        use isoplane_sandbox::wasm_sandbox::{ControlSignal::Cancellation, SignalResult};
        let instance = InstanceId::issue().unwrap();
        let table = Arc::new(PendingOperations::new(16));
        let signals = Arc::new(Receiver::default());
        let port = table
            .bind(
                OperationOwner::Dispatch {
                    instance,
                    dispatch: DispatchId::from_number(1),
                },
                1,
                signals.clone(),
            )
            .unwrap();
        let implicit = port.cancellation_id().unwrap();
        assert_eq!(port.discard_id(implicit), Accepted);
        assert_eq!(port.signal(Cancellation), SignalResult::Inactive);
        assert_eq!(table.live_futures(), 0);
        assert!(signals.0.lock().is_empty());
    }

    #[test]
    fn control_wakes_are_scoped_coalesced_and_independent_of_guest_capacity() {
        use isoplane_sandbox::wasm_sandbox::{ControlSignal::*, SignalResult::*};
        let table = Arc::new(PendingOperations::new(0));
        let instance = InstanceId::issue().unwrap();
        let signals = Arc::new(Receiver::default());
        let owner = OperationOwner::Dispatch {
            instance,
            dispatch: DispatchId::from_number(3),
        };
        let make = |authority| table.bind(authority, 0, signals.clone()).unwrap();
        let port = make(owner);
        let cancel = port.cancellation_id().unwrap();
        assert_eq!(port.register(Socket), Err(OperationError::Quota));
        let ControlId(yielded) = port.signal(Continuation) else {
            panic!("live continuation")
        };
        assert_ne!(cancel, yielded);
        for _ in 0..3 {
            assert_eq!(port.signal(Continuation), ControlId(yielded));
            assert_eq!(port.signal(Cancellation), ControlId(cancel));
            assert_eq!(port.signal(Background), Inactive);
        }
        assert_eq!(*signals.0.lock(), [instance, instance]);
        let resumed = table.take_ready(instance).unwrap();
        assert_eq!(resumed.operation, yielded);
        assert_eq!(resumed.result, ResultRecord::Ok(Vec::new()));
        let cancelled = table.take_ready(instance).unwrap();
        assert_eq!(cancelled.operation, cancel);
        assert_eq!(cancelled.result, ResultRecord::Err(FutureError::Cancelled));
        assert!(!table.end_dispatch(instance, 3));
        let replacement = make(owner);
        let ControlId(new) = replacement.signal(Continuation) else {
            panic!("new generation")
        };
        assert_eq!(port.signal(Continuation), Inactive);
        assert_eq!(port.discard_id(new), Stale);
        let init = make(OperationOwner::Initialization(instance));
        for control in [Continuation, Cancellation, Background] {
            assert_eq!(init.signal(control), Inactive);
        }
        assert_eq!(init.discard_id(new), Stale);
        assert_eq!(table.take_ready(instance).unwrap().operation, new);
        assert_eq!(*signals.0.lock(), [instance, instance, instance]);
    }

    #[tokio::test]
    async fn a_registered_read_observes_byte_exhaustion_separately_from_launch_quota() {
        let table = Arc::new(PendingOperations::new(0));
        let instance = InstanceId::issue().unwrap();
        let signals = Arc::new(Receiver::default());
        let port = table
            .bind(
                OperationOwner::Dispatch {
                    instance,
                    dispatch: DispatchId::from_number(3),
                },
                1,
                signals.clone(),
            )
            .unwrap();
        let ticket = port.register(UploadRead).unwrap();
        assert!(matches!(
            port.reserve_read(ticket, 1).await,
            Err(OperationError::BufferLimit)
        ));
        assert_eq!(port.register(Socket), Err(OperationError::Quota));
        assert_eq!(
            port.ready(ticket, Err(OperationError::BufferLimit)),
            Accepted
        );
        assert_eq!(
            table.take_ready(instance).unwrap().result,
            ResultRecord::Err(FutureError::BufferLimit)
        );
        assert_eq!(*signals.0.lock(), [instance]);
    }

    #[test]
    fn only_the_issued_ticket_can_publish_one_result() {
        let instance = InstanceId::issue().unwrap();
        let table = Arc::new(PendingOperations::new(16));
        let signals = Arc::new(Receiver::default());
        let scope = OperationOwner::Dispatch {
            instance,
            dispatch: DispatchId::from_number(9),
        };
        let port = table.bind(scope, 1, signals.clone()).unwrap();
        let ticket = port.register(Socket).unwrap();
        assert_eq!(port.register(Socket), Err(OperationError::Quota));
        let other = table
            .bind(OperationOwner::Retained(instance), 1, signals.clone())
            .unwrap();
        assert_eq!(other.ready(ticket, Ok(value())), Stale);
        for invalid in [
            OperationTicket {
                kind: SocketPoll,
                ..ticket
            },
            OperationTicket {
                owner: OperationOwner::Initialization(instance),
                ..ticket
            },
            OperationTicket {
                generation: OperationGeneration::issue().unwrap(),
                ..ticket
            },
        ] {
            assert_eq!(port.ready(invalid, Ok(value())), Stale);
            assert_eq!(port.discard(invalid), Stale);
        }
        assert!(port.pending(ticket));
        assert_eq!(port.ready(ticket, Ok(value())), Accepted);
        assert_eq!(
            port.ready(ticket, Err(OperationError::Cancelled)),
            Duplicate
        );
        assert_eq!(*signals.0.lock(), [instance]);
        assert_eq!(table.take_ready(instance).unwrap().result, result());
        assert_eq!(port.discard(ticket), Stale);
        assert_eq!(port.ready(ticket, Ok(value())), Stale);
    }

    #[test]
    fn handoff_preserves_delivery_and_revokes_launch() {
        let instance = InstanceId::issue().unwrap();
        let table = Arc::new(PendingOperations::new(16));
        let signals = Arc::new(Receiver::default());
        let scope = OperationOwner::Dispatch {
            instance,
            dispatch: DispatchId::from_number(2),
        };
        let port = table.bind(scope, 2, signals.clone()).unwrap();
        let ticket = port.register(Socket).unwrap();
        assert_eq!(table.finish_retaining(instance, 2), 1);
        assert_eq!(port.register(Socket), Err(OperationError::Cancelled));
        assert_eq!(port.ready(ticket, Ok(value())), Accepted);
        assert!(table.take_ready(instance).is_none());
        assert_eq!(
            table.take_background_ready(instance).unwrap().result,
            result()
        );
        let fresh = table.bind(scope, 1, signals.clone()).unwrap();
        let new = fresh.register(Socket).unwrap();
        assert_ne!(new.generation, ticket.generation);
        assert_eq!(port.ready(new, Ok(value())), Stale);
        table.release_instance(instance);
        assert_eq!(fresh.register(Socket), Err(OperationError::Cancelled));
        assert_eq!(fresh.ready(new, Ok(value())), Stale);
        assert_eq!(*signals.0.lock(), [instance]);
    }

    #[test]
    fn an_import_label_never_buys_control_capacity() {
        let instance = InstanceId::issue().unwrap();
        let table = Arc::new(PendingOperations::new(16));
        let signals = Arc::new(Receiver::default());
        let port = table
            .bind(
                OperationOwner::Dispatch {
                    instance,
                    dispatch: DispatchId::from_number(3),
                },
                1,
                signals,
            )
            .unwrap();
        // Only a scripted guest can supply an arbitrary label.
        let mislabeled = table.alloc(instance, 3, "ctx_cancel", 1).unwrap();
        let control = table.alloc_cancellation(instance, 3);
        assert_ne!(control, mislabeled);
        assert_eq!(port.register(Socket), Err(OperationError::Quota));
        assert!(table.cancel_owned(instance, OperationId::from(mislabeled)));
        let ticket = port.register(Socket).unwrap();
        assert_ne!(control, ticket.id.number());
        assert_eq!(port.ready(ticket, Ok(value())), Accepted);
        let next = port.register(Socket).unwrap();
        assert_eq!(port.discard(ticket), Accepted);
        assert_eq!(port.discard(next), Accepted);
        assert!(table.take_ready(instance).is_none());
        assert!(!table.end_dispatch(instance, 3));
    }

    #[tokio::test]
    async fn cancelled_tickets_abort_attachments_and_ignore_late_results() {
        let instance = InstanceId::issue().unwrap();
        let table = Arc::new(PendingOperations::new(16));
        let signals = Arc::new(Receiver::default());
        let port = table
            .bind(OperationOwner::Initialization(instance), 1, signals.clone())
            .unwrap();
        let ticket = port.register(Socket).unwrap();
        let work = tokio::spawn(std::future::pending::<()>());
        assert_eq!(port.attach(ticket, work.abort_handle()), Accepted);
        assert_eq!(port.ready(ticket, Err(OperationError::Cancelled)), Accepted);
        tokio::task::yield_now().await;
        assert!(
            work.is_finished(),
            "winning cancellation must abort the attached task before take"
        );
        assert!(work.await.unwrap_err().is_cancelled());
        assert_eq!(port.ready(ticket, Ok(value())), Duplicate);
        let late = tokio::spawn(std::future::pending::<()>());
        assert_eq!(port.attach(ticket, late.abort_handle()), Duplicate);
        assert!(late.await.unwrap_err().is_cancelled());
        assert_eq!(port.discard(ticket), Accepted);
        assert!(table.take_initialization(instance).is_none());
        assert_eq!(*signals.0.lock(), [instance]);
    }
    #[tokio::test]
    async fn a_read_keeps_its_charge_through_guest_delivery() {
        let table = Arc::new(PendingOperations::new(2));
        let instance = InstanceId::issue().unwrap();
        let signals = Arc::new(Receiver::default());
        let port = table
            .bind(
                OperationOwner::Dispatch {
                    instance,
                    dispatch: DispatchId::from_number(1),
                },
                2,
                signals.clone(),
            )
            .unwrap();
        let ticket = port.register(UploadRead).unwrap();
        let first = port.reserve_read(ticket, 4).await.unwrap();
        assert_eq!(first.bytes(), 2);
        assert_eq!(
            first.complete(Ok(OperationValue {
                bytes: vec![1, 2],
                delivery: None
            })),
            Accepted
        );
        let next = port.register(UploadRead).unwrap();
        let ready = table.take_ready(instance).unwrap();
        let waiting = port.reserve_read(next, 2);
        tokio::pin!(waiting);
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "an in-use result still occupies its allowance"
        );
        drop(ready);
        let next_read = waiting.await.unwrap();
        assert_eq!(port.discard(next), Accepted);
        assert_eq!(next_read.complete(Ok(value())), Stale);
        assert_eq!(*signals.0.lock(), [instance]);
        let retry = port.register(UploadRead).unwrap();
        assert_eq!(port.reserve_read(retry, 2).await.unwrap().bytes(), 2);
    }

    #[test]
    fn a_refused_wake_releases_only_its_own_payload() {
        use crate::execution_engine::state::{ReadyWork, ScheduleResult};
        struct Reply(ScheduleResult);
        impl ReadySignal for Reply {
            fn wake(&self, ready: ReadyWork) -> ScheduleResult {
                assert!(matches!(
                    ready,
                    ReadyWork::Operation(OperationNotice {
                        key: OperationKey::Guest(_),
                        ..
                    })
                ));
                self.0
            }
        }
        for decision in [ScheduleResult::Stale, ScheduleResult::Stopped] {
            let table = Arc::new(PendingOperations::new(2));
            let instance = InstanceId::issue().unwrap();
            let scope = OperationOwner::Dispatch {
                instance,
                dispatch: DispatchId::from_number(1),
            };
            let waiting = table
                .bind(scope, 2, Arc::new(Reply(ScheduleResult::Coalesced)))
                .unwrap();
            let first = waiting.register(Socket).unwrap();
            assert_eq!(waiting.ready(first, Ok(value())), Accepted);
            let refused = table.bind(scope, 2, Arc::new(Reply(decision))).unwrap();
            let stale = refused.register(Socket).unwrap();
            assert_eq!(refused.ready(stale, Ok(value())), Stale);
            assert_eq!(refused.discard(stale), Stale);
            let kept = table.take_ready(instance).unwrap();
            assert_eq!(kept.operation, first.id);
            assert_eq!(kept.result, result());
            assert_eq!(table.existing(instance).unwrap().budget.used(), 1);
            assert!(!table.has_ready(instance));
        }
    }
}
