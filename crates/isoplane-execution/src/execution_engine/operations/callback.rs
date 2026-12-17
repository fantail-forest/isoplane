//! Issue capabilities only from a trusted execution or preparation scope.
use super::*;
use crate::execution_engine::state::scope::ReadySignal;

pub(super) fn destination(owner: OperationOwner) -> u64 {
    match owner {
        OperationOwner::Dispatch { dispatch, .. } => dispatch,
        OperationOwner::Retained(_) => INSTANCE_WORK,
        OperationOwner::Initialization(_) => 0,
    }
}

struct Callback {
    table: Arc<PendingOperations>,
    account: Arc<OwnedOperations>,
    receiver: Arc<dyn ReadySignal>,
    owner: OperationOwner,
    generation: OperationGeneration,
    limit: u32,
}

impl PendingOperations {
    pub(crate) fn bind(
        self: &Arc<Self>,
        owner: OperationOwner,
        limit: u32,
        receiver: Arc<dyn ReadySignal>,
    ) -> Option<Arc<dyn OperationCompletion>> {
        let account = self.owned_of(owner.instance());
        let generation = {
            let mut state = account.inner.lock();
            if state.closed {
                return None;
            }
            match state.generations.entry(owner) {
                std::collections::hash_map::Entry::Occupied(existing) => *existing.get(),
                std::collections::hash_map::Entry::Vacant(vacant) => {
                    *vacant.insert(OperationGeneration::issue()?)
                }
            }
        };
        Some(Arc::new(Callback {
            table: self.clone(),
            account,
            owner,
            generation,
            limit,
            receiver,
        }))
    }
}

impl Callback {
    // A number is never reused within a table. Removing a record concurrently
    // with this check can only turn an operation into a stale one.
    fn accepts(&self, ticket: OperationTicket) -> bool {
        ticket.owner == self.owner
            && ticket.generation == self.generation
            && self
                .table
                .entries
                .read_sync(&ticket.id.0, |_, entry| entry.ticket == Some(ticket))
                .unwrap_or(false)
    }
}

impl PendingOperations {
    /// Only the first producer signals. A refused wake gives the payload
    /// and its rollback guard back immediately, even on a late completion.
    pub(in crate::execution_engine) fn publish(
        &self,
        receiver: &dyn ReadySignal,
        id: u64,
        target: WakeTarget,
    ) -> CompletionStatus {
        use crate::execution_engine::state::{ReadyWork, ScheduleResult};
        let instance = match target {
            WakeTarget::Orphan => return CompletionStatus::Stale,
            WakeTarget::Duplicate => return CompletionStatus::Duplicate,
            WakeTarget::Instance(instance) => instance,
        };
        let Some(ticket) = self.entries.read_sync(&id, |_, entry| entry.ticket) else {
            // A concurrent visit may already have consumed the work.
            return CompletionStatus::Accepted;
        };
        let id = OperationId(id);
        match receiver.wake(ReadyWork::Operation {
            instance,
            id,
            ticket,
        }) {
            ScheduleResult::Queued | ScheduleResult::Coalesced => CompletionStatus::Accepted,
            ScheduleResult::Stopped | ScheduleResult::Stale => {
                self.cancel_owned(instance, id);
                CompletionStatus::Stale
            }
        }
    }

    pub(in crate::execution_engine) fn deliverable(
        &self,
        instance: InstanceId,
        id: OperationId,
        ticket: Option<OperationTicket>,
    ) -> bool {
        self.entries
            .read_sync(&id.0, |_, entry| {
                entry.owner.instance() == instance
                    && entry.ticket == ticket
                    && entry.state == State::Ready
            })
            .unwrap_or(false)
    }
}

struct Grant {
    space: ReadSpace,
    receiver: Arc<dyn ReadySignal>,
    table: Arc<PendingOperations>,
}

impl ReadReservation for Grant {
    fn bytes(&self) -> usize {
        self.space.bytes()
    }
    fn complete(self: Box<Self>, value: OperationValue) -> CompletionStatus {
        let id = self.space.future.0;
        let target = self
            .table
            .complete_read(value.result, self.space, value.delivery);
        self.table.publish(&*self.receiver, id, target)
    }
}

#[async_trait::async_trait]
impl OperationCompletion for Callback {
    fn reserve(
        &self,
        kind: OperationKind,
        import: &'static str,
    ) -> Result<OperationTicket, OperationError> {
        let mut state = self.account.inner.lock();
        if state.closed || state.generations.get(&self.owner) != Some(&self.generation) {
            return Err(OperationError::Cancelled);
        }
        let launch = Launch {
            dispatch: destination(self.owner),
            import,
            limit: self.limit,
            rearmable: kind == OperationKind::RearmablePoll,
            scope: Some((self.owner, self.generation)),
        };
        let id = self
            .table
            .register(&self.account, &mut state, launch)
            .map_err(|error| {
                tracing::debug!(?error,owner=?self.owner,import,"operation reservation refused");
                OperationError::Quota
            })?;
        Ok(OperationTicket {
            id: OperationId(id),
            owner: self.owner,
            generation: self.generation,
            kind,
        })
    }
    fn attach(&self, ticket: OperationTicket, task: tokio::task::AbortHandle) -> CompletionStatus {
        if !self.accepts(ticket) {
            task.abort();
            return CompletionStatus::Stale;
        }
        self.table.attach_task(ticket.id.0, task)
    }
    fn complete(&self, ticket: OperationTicket, result: ResultRecord) -> CompletionStatus {
        if !self.accepts(ticket) {
            return CompletionStatus::Stale;
        }
        self.table.publish(
            &*self.receiver,
            ticket.id.0,
            self.table.complete(ticket.id.0, result),
        )
    }
    async fn reserve_read(
        &self,
        ticket: OperationTicket,
        max_bytes: usize,
    ) -> Result<Box<dyn ReadReservation>, OperationError> {
        if !self.pending(ticket) {
            return Err(OperationError::Cancelled);
        }
        let space = self
            .table
            .reserve_read(ticket.id, max_bytes)
            .await
            .map_err(|error| match error {
                FutureError::BufferLimit => OperationError::Quota,
                FutureError::Cancelled => OperationError::Cancelled,
                // A byte reservation performs no guest or transport operation.
                other => {
                    tracing::error!(?other, "unexpected read allowance error");
                    OperationError::Cancelled
                }
            })?;
        Ok(Box::new(Grant {
            space,
            receiver: self.receiver.clone(),
            table: self.table.clone(),
        }))
    }

    fn discard(&self, ticket: OperationTicket) -> CompletionStatus {
        if self.accepts(ticket) && self.table.cancel_owned(self.owner.instance(), ticket.id) {
            CompletionStatus::Accepted
        } else {
            CompletionStatus::Stale
        }
    }
    fn pending(&self, ticket: OperationTicket) -> bool {
        self.accepts(ticket) && self.table.is_pending(self.owner.instance(), ticket.id)
    }
    #[cfg(feature = "rust-guests")]
    fn pending_for_import(&self, import: &'static str) -> usize {
        self.table.pending_for_import(self.owner.instance(), import)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use CompletionStatus::{Accepted, Duplicate, Stale};
    use OperationKind::{RearmablePoll, Task};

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
    fn only_the_issued_ticket_can_publish_one_result() {
        let instance = InstanceId::issue().unwrap();
        let table = Arc::new(PendingOperations::new(16));
        let signals = Arc::new(Receiver::default());
        let scope = OperationOwner::Dispatch {
            instance,
            dispatch: 9,
        };
        let port = table.bind(scope, 1, signals.clone()).unwrap();
        let ticket = port.reserve(Task, "resolve").unwrap();
        assert_eq!(port.reserve(Task, "resolve"), Err(OperationError::Quota));
        let other = table
            .bind(OperationOwner::Retained(instance), 1, signals.clone())
            .unwrap();
        assert_eq!(other.complete(ticket, result()), Stale);
        for invalid in [
            OperationTicket {
                kind: RearmablePoll,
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
            assert_eq!(port.complete(invalid, result()), Stale);
            assert_eq!(port.discard(invalid), Stale);
        }
        assert!(port.pending(ticket));
        assert_eq!(port.complete(ticket, result()), Accepted);
        assert_eq!(
            port.complete(ticket, ResultRecord::Err(FutureError::Cancelled)),
            Duplicate
        );
        assert_eq!(*signals.0.lock(), [instance]);
        assert_eq!(table.take_ready(instance).unwrap().result, result());
        assert_eq!(port.discard(ticket), Stale);
        assert_eq!(port.complete(ticket, result()), Stale);
    }

    #[test]
    fn handoff_preserves_delivery_and_revokes_launch() {
        let instance = InstanceId::issue().unwrap();
        let table = Arc::new(PendingOperations::new(16));
        let signals = Arc::new(Receiver::default());
        let scope = OperationOwner::Dispatch {
            instance,
            dispatch: 2,
        };
        let port = table.bind(scope, 2, signals.clone()).unwrap();
        let ticket = port.reserve(Task, "connect").unwrap();
        assert_eq!(table.finish_retaining(instance, 2), 1);
        assert_eq!(port.reserve(Task, "second"), Err(OperationError::Cancelled));
        assert_eq!(port.complete(ticket, result()), Accepted);
        assert!(table.take_ready(instance).is_none());
        assert_eq!(
            table.take_background_ready(instance).unwrap().result,
            result()
        );
        let fresh = table.bind(scope, 1, signals.clone()).unwrap();
        let new = fresh.reserve(Task, "connect").unwrap();
        assert_ne!(new.generation, ticket.generation);
        assert_eq!(port.complete(new, result()), Stale);
        table.release_instance(instance);
        assert_eq!(
            fresh.reserve(Task, "connect"),
            Err(OperationError::Cancelled)
        );
        assert_eq!(fresh.complete(new, result()), Stale);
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
                    dispatch: 3,
                },
                1,
                signals,
            )
            .unwrap();
        let ticket = port.reserve(Task, "ctx_cancel").unwrap();
        let control = table.alloc_cancellation(instance, 3);
        assert_ne!(control, ticket.id.0);
        assert_eq!(port.complete(ticket, result()), Accepted);
        let next = port.reserve(Task, "resolve").unwrap();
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
        let ticket = port.reserve(Task, "resolve").unwrap();
        let work = tokio::spawn(std::future::pending::<()>());
        assert_eq!(port.attach(ticket, work.abort_handle()), Accepted);
        assert_eq!(
            port.complete(ticket, ResultRecord::Err(FutureError::Cancelled)),
            Accepted
        );
        tokio::task::yield_now().await;
        assert!(
            work.is_finished(),
            "winning cancellation must abort the attached task before take"
        );
        assert!(work.await.unwrap_err().is_cancelled());
        assert_eq!(port.complete(ticket, result()), Duplicate);
        let late = tokio::spawn(std::future::pending::<()>());
        assert_eq!(port.attach(ticket, late.abort_handle()), Duplicate);
        assert!(late.await.unwrap_err().is_cancelled());
        assert_eq!(port.discard(ticket), Accepted);
        assert!(table.take_ready(instance).is_none());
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
                    dispatch: 1,
                },
                2,
                signals.clone(),
            )
            .unwrap();
        let ticket = port.reserve(Task, "upload").unwrap();
        let first = port.reserve_read(ticket, 4).await.unwrap();
        assert_eq!(first.bytes(), 2);
        assert_eq!(
            first.complete(OperationValue {
                result: ResultRecord::Ok(vec![1, 2]),
                delivery: None
            }),
            Accepted
        );
        let next = port.reserve(Task, "upload").unwrap();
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
            next_read.complete(OperationValue {
                result: result(),
                delivery: None
            }),
            Stale
        );
        assert_eq!(*signals.0.lock(), [instance]);
        let retry = port.reserve(Task, "upload").unwrap();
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
                    ReadyWork::Operation {
                        ticket: Some(_),
                        ..
                    }
                ));
                self.0
            }
        }
        for decision in [ScheduleResult::Stale, ScheduleResult::Stopped] {
            let table = Arc::new(PendingOperations::new(2));
            let instance = InstanceId::issue().unwrap();
            let scope = OperationOwner::Dispatch {
                instance,
                dispatch: 1,
            };
            let waiting = table
                .bind(scope, 2, Arc::new(Reply(ScheduleResult::Coalesced)))
                .unwrap();
            let first = waiting.reserve(Task, "first").unwrap();
            assert_eq!(waiting.complete(first, result()), Accepted);
            let refused = table.bind(scope, 2, Arc::new(Reply(decision))).unwrap();
            let stale = refused.reserve(Task, "second").unwrap();
            assert_eq!(refused.complete(stale, result()), Stale);
            assert_eq!(refused.discard(stale), Stale);
            let kept = table.take_ready(instance).unwrap();
            assert_eq!(kept.future, first.id.0);
            assert_eq!(kept.result, result());
            assert_eq!(
                table
                    .existing(instance)
                    .unwrap()
                    .inner
                    .lock()
                    .buffered_bytes,
                1
            );
            assert!(!table.has_ready(instance));
        }
    }
}
