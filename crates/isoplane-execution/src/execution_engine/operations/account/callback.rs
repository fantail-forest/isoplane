//! Issue capabilities only from a trusted execution or preparation scope.
use std::sync::Arc;

use isoplane_contracts::{
    guest::result::{FutureError, ResultRecord},
    identity::{DispatchId, InstanceId},
};
use isoplane_sandbox::wasm_sandbox::{
    CompletionStatus, ControlSignal, OperationError, OperationGeneration, OperationId,
    OperationKind, OperationOwner, OperationResult, OperationTicket, ReadReservation,
    ResultDelivery,
};

use super::{
    OperationAccount, OperationKey, OperationNotice, OperationSet, PendingOperations, ReadSpace,
    WakeTarget,
};
use crate::execution_engine::state::scope::ReadySignal;

#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::OperationValue;
#[cfg(test)]
use parking_lot::Mutex;

/// Only the execution owner can mint a scope. A callback can release or
/// settle its own transferred ticket after handoff, but cannot launch new work.
pub(in crate::execution_engine) struct OperationAuthority {
    account: Arc<OperationAccount>,
    owner: OperationOwner,
    generation: OperationGeneration,
    limit: u32,
}

impl OperationAccount {
    pub(in crate::execution_engine::operations) fn authorize(
        self: &Arc<Self>,
        owner: OperationOwner,
        limit: u32,
    ) -> Option<OperationAuthority> {
        if owner.instance() != self.instance() {
            return None;
        }
        let generation = self.inner.lock().bind(owner)?;
        Some(OperationAuthority {
            account: self.clone(),
            owner,
            generation,
            limit,
        })
    }
}

impl OperationAuthority {
    fn live(&self, state: &OperationSet) -> bool {
        state.generation(self.owner) == Some(self.generation)
    }

    pub(in crate::execution_engine) fn can_capture(&self, instance: InstanceId) -> bool {
        let account = self.account.inner.lock();
        self.owner == OperationOwner::Initialization(instance)
            && self.live(&account)
            && !account.has_undelivered()
    }

    pub(in crate::execution_engine) fn allows_background(&self) -> bool {
        matches!(self.owner, OperationOwner::Retained(_)) && self.live(&self.account.inner.lock())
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

    pub(in crate::execution_engine) fn signal(
        &self,
        signal: ControlSignal,
        receiver: &dyn ReadySignal,
    ) -> Option<OperationId> {
        let value = match signal {
            ControlSignal::Continuation => ResultRecord::Ok(Vec::new()),
            ControlSignal::Cancellation => ResultRecord::Err(FutureError::Cancelled),
            ControlSignal::Background => return None,
        };
        let key = self.arm(signal)?;
        let target = self.account.complete(key, value, None, None);
        match self.account.publish(receiver, key, target) {
            CompletionStatus::Stale => None,
            CompletionStatus::Accepted | CompletionStatus::Duplicate => Some(key.id()),
        }
    }

    pub(in crate::execution_engine) fn discard_id(&self, id: OperationId) -> CompletionStatus {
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

    // The issuing scope can still finish a transferred operation. Each
    // mutation checks the complete ticket under the account lock.
    fn accepts(&self, ticket: OperationTicket) -> bool {
        ticket.owner == self.owner && ticket.generation == self.generation
    }
}

/// Scheduling can validate notifications without obtaining the ability to
/// settle an operation or extend the lifetime of the execution host.
#[derive(Clone)]
pub(in crate::execution_engine) struct OperationReadiness(std::sync::Weak<PendingOperations>);

impl OperationReadiness {
    pub(in crate::execution_engine) fn deliverable(&self, notice: OperationNotice) -> bool {
        self.0.upgrade().is_some_and(|table| {
            table
                .existing(notice.instance)
                .is_some_and(|account| account.deliverable(notice.key))
        })
    }

    pub(in crate::execution_engine) fn background(&self, instance: InstanceId) -> bool {
        self.0
            .upgrade()
            .is_some_and(|table| table.has_background_ready(instance))
    }
}

impl PendingOperations {
    pub(in crate::execution_engine) fn readiness(self: &Arc<Self>) -> OperationReadiness {
        OperationReadiness(Arc::downgrade(self))
    }
}

impl OperationAccount {
    fn deliverable(&self, key: OperationKey) -> bool {
        self.inner.lock().find(key).is_some_and(|op| !op.pending())
    }

    /// Only the first producer signals. A refused wake gives the payload
    /// and its rollback guard back immediately, even on a late completion.
    pub(super) fn publish(
        &self,
        receiver: &dyn ReadySignal,
        key: OperationKey,
        target: WakeTarget,
    ) -> CompletionStatus {
        use crate::execution_engine::state::{ReadyWork, ScheduleResult};
        let instance = match target {
            WakeTarget::Orphan => return CompletionStatus::Stale,
            WakeTarget::Duplicate => return CompletionStatus::Duplicate,
            WakeTarget::Instance(instance) => instance,
        };
        // A concurrent visit may already have consumed the work.
        if !self.deliverable(key) {
            return CompletionStatus::Accepted;
        }
        match receiver.wake(ReadyWork::Operation(OperationNotice { instance, key })) {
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
    receiver: Arc<dyn ReadySignal>,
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
        account.publish(&*self.receiver, key, target)
    }
}

impl OperationAuthority {
    pub(in crate::execution_engine) fn register(
        &self,
        kind: OperationKind,
    ) -> Result<OperationTicket, OperationError> {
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
    pub(in crate::execution_engine) fn attach(
        &self,
        ticket: OperationTicket,
        task: tokio::task::AbortHandle,
    ) -> CompletionStatus {
        if !self.accepts(ticket) {
            task.abort();
            return CompletionStatus::Stale;
        }
        self.account.attach(ticket.into(), task)
    }
    pub(in crate::execution_engine) fn complete(
        &self,
        ticket: OperationTicket,
        value: OperationResult,
        receiver: &dyn ReadySignal,
    ) -> CompletionStatus {
        if !self.accepts(ticket) {
            return CompletionStatus::Stale;
        }
        let (result, delivery) = unpack(value);
        let key = ticket.into();
        let target = self.account.complete(key, result, None, delivery);
        self.account.publish(receiver, key, target)
    }
    pub(in crate::execution_engine) async fn reserve_read(
        &self,
        receiver: Arc<dyn ReadySignal>,
        ticket: OperationTicket,
        max_bytes: usize,
    ) -> Result<Box<dyn ReadReservation>, OperationError> {
        if !self.accepts(ticket) {
            return Err(OperationError::Cancelled);
        }
        let space = self
            .account
            .reserve_read(ticket.into(), max_bytes)
            .await
            .map_err(|error| match error {
                FutureError::BufferLimit => OperationError::BufferLimit,
                FutureError::Cancelled => OperationError::Cancelled,
                // A byte reservation performs no guest or transport operation.
                other => {
                    tracing::error!(?other, "unexpected read allowance error");
                    OperationError::Cancelled
                }
            })?;
        Ok(Box::new(Grant { space, receiver }))
    }

    pub(in crate::execution_engine) fn discard(&self, ticket: OperationTicket) -> CompletionStatus {
        if self.accepts(ticket) && self.account.discard(ticket.into()) {
            CompletionStatus::Accepted
        } else {
            CompletionStatus::Stale
        }
    }
    pub(in crate::execution_engine) fn pending(&self, ticket: OperationTicket) -> bool {
        self.accepts(ticket) && self.account.inner.lock().pending(ticket.into())
    }
    #[cfg(feature = "rust-guests")]
    pub(in crate::execution_engine) fn pending_deadlines(&self) -> usize {
        self.account.pending_deadlines()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::callbacks::CompletionPort;
    use isoplane_sandbox::wasm_sandbox::OperationCompletion;

    impl PendingOperations {
        fn bind(
            &self,
            owner: OperationOwner,
            limit: u32,
            receiver: Arc<dyn ReadySignal>,
        ) -> Option<Arc<CompletionPort>> {
            let authority = self.account(owner.instance()).authorize(owner, limit)?;
            Some(CompletionPort::new(authority, receiver))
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
        assert_eq!(resumed.future, yielded.0);
        assert_eq!(resumed.result, ResultRecord::Ok(Vec::new()));
        let cancelled = table.take_ready(instance).unwrap();
        assert_eq!(cancelled.future, cancel.0);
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
        assert_eq!(table.take_ready(instance).unwrap().future, new.0);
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
        assert_eq!(
            other.ready(ticket, OperationValue::from_record(result())),
            Stale
        );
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
            assert_eq!(
                port.ready(invalid, OperationValue::from_record(result())),
                Stale
            );
            assert_eq!(port.discard(invalid), Stale);
        }
        assert!(port.pending(ticket));
        assert_eq!(
            port.ready(ticket, OperationValue::from_record(result())),
            Accepted
        );
        assert_eq!(
            port.ready(
                ticket,
                OperationValue::from_record(ResultRecord::Err(FutureError::Cancelled))
            ),
            Duplicate
        );
        assert_eq!(*signals.0.lock(), [instance]);
        assert_eq!(table.take_ready(instance).unwrap().result, result());
        assert_eq!(port.discard(ticket), Stale);
        assert_eq!(
            port.ready(ticket, OperationValue::from_record(result())),
            Stale
        );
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
        assert_eq!(
            port.ready(ticket, OperationValue::from_record(result())),
            Accepted
        );
        assert!(table.take_ready(instance).is_none());
        assert_eq!(
            table.take_background_ready(instance).unwrap().result,
            result()
        );
        let fresh = table.bind(scope, 1, signals.clone()).unwrap();
        let new = fresh.register(Socket).unwrap();
        assert_ne!(new.generation, ticket.generation);
        assert_eq!(
            port.ready(new, OperationValue::from_record(result())),
            Stale
        );
        table.release_instance(instance);
        assert_eq!(fresh.register(Socket), Err(OperationError::Cancelled));
        assert_eq!(
            fresh.ready(new, OperationValue::from_record(result())),
            Stale
        );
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
        assert!(table.cancel_owned(instance, OperationId(mislabeled)));
        let ticket = port.register(Socket).unwrap();
        assert_ne!(control, ticket.id.0);
        assert_eq!(
            port.ready(ticket, OperationValue::from_record(result())),
            Accepted
        );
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
        assert_eq!(
            port.ready(
                ticket,
                OperationValue::from_record(ResultRecord::Err(FutureError::Cancelled))
            ),
            Accepted
        );
        tokio::task::yield_now().await;
        assert!(
            work.is_finished(),
            "winning cancellation must abort the attached task before take"
        );
        assert!(work.await.unwrap_err().is_cancelled());
        assert_eq!(
            port.ready(ticket, OperationValue::from_record(result())),
            Duplicate
        );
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
            first.complete(OperationValue::from_record(ResultRecord::Ok(vec![1, 2]))),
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
        assert_eq!(
            next_read.complete(OperationValue::from_record(result())),
            Stale
        );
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
            assert_eq!(
                waiting.ready(first, OperationValue::from_record(result())),
                Accepted
            );
            let refused = table.bind(scope, 2, Arc::new(Reply(decision))).unwrap();
            let stale = refused.register(Socket).unwrap();
            assert_eq!(
                refused.ready(stale, OperationValue::from_record(result())),
                Stale
            );
            assert_eq!(refused.discard(stale), Stale);
            let kept = table.take_ready(instance).unwrap();
            assert_eq!(kept.future, first.id.0);
            assert_eq!(kept.result, result());
            assert_eq!(table.existing(instance).unwrap().budget.used(), 1);
            assert!(!table.has_ready(instance));
        }
    }
}
