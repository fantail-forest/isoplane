//! Peek at the oldest result in one delivery scope. No result, guest
//! payload or rollback guard moves until the store and ticket agree.
use std::sync::Arc;

use isoplane_contracts::{guest::invocation::INSTANCE_WORK, identity::InstanceId};
use isoplane_sandbox::wasm_sandbox::{OperationId, OperationOwner, OperationTicket, SlicePermit};

use super::{Entry, OwnedOperations, PendingOperations, ReadSpace, Ready, State};

#[cfg(test)]
use isoplane_contracts::guest::result::ResultRecord;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::execution_engine) enum Selection {
    Foreground,
    Background,
}

/// Control operations have an issued id but no guest ticket. A transferred
/// result keeps the producer's original generation and a new destination.
pub(in crate::execution_engine) struct DeliveryTicket {
    account: Arc<OwnedOperations>,
    dispatch: u64,
    id: OperationId,
    source: Option<OperationTicket>,
}

impl DeliveryTicket {
    pub(in crate::execution_engine) fn dispatch(&self) -> u64 {
        self.dispatch
    }
}

pub(in crate::execution_engine) enum OperationRead {
    Pending,
    Stale,
    Ready(Ready),
}

impl PendingOperations {
    pub(in crate::execution_engine) fn next(
        &self,
        instance: InstanceId,
        selection: Selection,
    ) -> Option<DeliveryTicket> {
        let account = self.existing(instance)?;
        let state = account.inner.lock();
        state.ready.iter().find_map(|id| {
            self.entries
                .read_sync(id, |_, entry| {
                    let background = entry.dispatch == INSTANCE_WORK;
                    (background == (selection == Selection::Background)).then(|| DeliveryTicket {
                        account: account.clone(),
                        dispatch: entry.dispatch,
                        id: OperationId(*id),
                        source: entry.ticket,
                    })
                })
                .flatten()
        })
    }

    pub(in crate::execution_engine) fn take(
        &self,
        permit: &SlicePermit<'_>,
        ticket: &DeliveryTicket,
    ) -> OperationRead {
        if !permit.permits(ticket.account.instance()) {
            return OperationRead::Stale;
        }
        self.consume(ticket)
    }

    pub(in crate::execution_engine) fn abandon(&self, ticket: DeliveryTicket) {
        let mut state = ticket.account.inner.lock();
        if let Some((_, entry)) = self.entries.remove_if_sync(&ticket.id.0, |entry| {
            ticket.matches(entry) && entry.state == State::Ready
        }) {
            state.ready.retain(|id| *id != ticket.id.0);
            state.removed(&entry);
            drop(state);
            ticket.account.space_available.notify_waiters();
            drop(entry);
        }
    }

    fn consume(&self, ticket: &DeliveryTicket) -> OperationRead {
        let account = &ticket.account;
        let mut state = account.inner.lock();
        let id = ticket.id.0;
        if state.closed {
            return OperationRead::Stale;
        }
        if state.pending.contains(&id) {
            return if self
                .entries
                .read_sync(&id, |_, entry| ticket.matches(entry))
                .unwrap_or(false)
            {
                OperationRead::Pending
            } else {
                OperationRead::Stale
            };
        }
        let Some((_, mut entry)) = self.entries.remove_if_sync(&id, |entry| {
            ticket.matches(entry) && entry.state == State::Ready
        }) else {
            return OperationRead::Stale;
        };
        state.ready.retain(|ready| *ready != id);
        let result = entry
            .result
            .take()
            .expect("a published result always has a payload");
        // Take before removal. The retained byte charge moves into the
        // returned result and lasts through guest entry.
        state.removed(&entry);
        drop(state);
        let charge = ReadSpace {
            future: ticket.id,
            owner: account.clone(),
            bytes: result.heap_bytes(),
        };
        if let Some(delivery) = &mut entry.delivery {
            delivery.get_mut().delivered();
        }
        OperationRead::Ready(Ready {
            _charge: charge,
            future: id,
            dispatch: ticket.dispatch,
            result,
            waited: if ticket.dispatch == INSTANCE_WORK {
                None
            } else {
                entry.ready_at.map(|at| at.elapsed())
            },
        })
    }

    /// A private initializer has its own table, receiver and disposal
    /// scope. It never consumes from a serving queue or asks for a live permit.
    pub(super) fn take_initialization(&self, instance: InstanceId) -> Option<Ready> {
        let ticket = self.next(instance, Selection::Foreground)?;
        if ticket
            .source
            .is_some_and(|source| source.owner != OperationOwner::Initialization(instance))
        {
            return None;
        }
        match self.consume(&ticket) {
            OperationRead::Ready(result) => Some(result),
            _ => None,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn take_ready(&self, owner: InstanceId) -> Option<Ready> {
        self.fixture_result(owner, Selection::Foreground)
    }
    #[cfg(any(test, feature = "test-util"))]
    pub fn take_background_ready(&self, owner: InstanceId) -> Option<Ready> {
        self.fixture_result(owner, Selection::Background)
    }
    #[cfg(any(test, feature = "test-util"))]
    fn fixture_result(&self, owner: InstanceId, selection: Selection) -> Option<Ready> {
        while let Some(ticket) = self.next(owner, selection) {
            if let OperationRead::Ready(result) = self.consume(&ticket) {
                return Some(result);
            }
        }
        None
    }
}

impl DeliveryTicket {
    fn matches(&self, entry: &Entry) -> bool {
        Arc::ptr_eq(&entry.owner, &self.account)
            && self.source == entry.ticket
            && self.dispatch == entry.dispatch
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::instances::idle::FixturePool;
    use crate::fakes::{FakeActivator, FakeBehaviour};
    use isoplane_sandbox::wasm_sandbox::WasmSandbox;

    #[test]
    fn only_a_matching_live_permit_can_consume_the_selected_result() {
        let pool = FixturePool::new(Arc::new(FakeActivator::new(FakeBehaviour::done())), 2);
        let activate = |id| Arc::new(crate::fakes::instance_ctx(id, Default::default()));
        let (first, _) = pool.acquire(activate).unwrap();
        let (peer, _) = pool.acquire(activate).unwrap();
        let table = PendingOperations::new(8);
        let id = table.alloc(first.id, 1, "test", 4).unwrap();
        let pending = DeliveryTicket {
            account: table.existing(first.id).unwrap(),
            id: OperationId(id),
            dispatch: 1,
            source: None,
        };
        let permit = WasmSandbox::claim(&first.store).unwrap();
        let other = WasmSandbox::claim(&peer.store).unwrap();
        assert!(matches!(
            table.take(&permit, &pending),
            OperationRead::Pending
        ));
        table.complete(id, ResultRecord::Ok(vec![1, 2, 3, 4]));
        let ticket = table.next(first.id, Selection::Foreground).unwrap();
        assert!(matches!(table.take(&other, &ticket), OperationRead::Stale));
        assert!(table.has_runnable(first.id));
        assert_eq!(table.finish_retaining(first.id, 1), 1);
        assert!(matches!(table.take(&permit, &ticket), OperationRead::Stale));
        let retained = table.next(first.id, Selection::Background).unwrap();
        let OperationRead::Ready(ready) = table.take(&permit, &retained) else {
            panic!("retained delivery")
        };
        assert_eq!(ready.result, ResultRecord::Ok(vec![1, 2, 3, 4]));
        assert_eq!(ticket.account.inner.lock().buffered_bytes, 4);
        assert!(matches!(
            table.take(&permit, &retained),
            OperationRead::Stale
        ));
        drop(ready);
        assert_eq!(ticket.account.inner.lock().buffered_bytes, 0);
        let next = table.alloc(first.id, 2, "test", 4).unwrap();
        table.complete(next, ResultRecord::Ok(vec![]));
        let last = table.next(first.id, Selection::Foreground).unwrap();
        first.discard();
        assert!(matches!(table.take(&permit, &last), OperationRead::Stale));
        table.release_instance(first.id);
    }
}
