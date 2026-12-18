//! Peek at the oldest result in one delivery scope. No result, guest
//! payload or rollback guard moves until the store and ticket agree.
use std::sync::Arc;

use isoplane_contracts::{guest::invocation::INSTANCE_WORK, identity::InstanceId};
use isoplane_sandbox::wasm_sandbox::{OperationOwner, SlicePermit};

use super::{OperationAccount, OperationKey, OperationSet, PendingOperations, Progress, Ready};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::execution_engine) enum Selection {
    Foreground,
    Background,
}

/// A transfer can change the delivery destination between selection
/// and the start of a slice. It never changes the producer key.
pub(in crate::execution_engine) struct DeliveryTicket {
    account: Arc<OperationAccount>,
    dispatch: u64,
    key: OperationKey,
}

impl DeliveryTicket {
    pub(in crate::execution_engine) fn dispatch(&self) -> u64 {
        self.dispatch
    }

    fn matches(&self, state: &OperationSet) -> bool {
        state
            .find(self.key)
            .is_some_and(|op| op.dispatch == self.dispatch)
    }
}

pub(in crate::execution_engine) enum OperationRead {
    Pending,
    Stale,
    Ready(Ready),
}

impl OperationSet {
    fn selected(&self, selection: Selection) -> Option<(OperationKey, u64)> {
        self.ready.iter().find_map(|&id| {
            let op = self.entries.get(&id)?;
            let background = op.dispatch == INSTANCE_WORK;
            (background == (selection == Selection::Background)).then(|| {
                (
                    OperationKey {
                        id,
                        ticket: op.ticket(),
                    },
                    op.dispatch,
                )
            })
        })
    }
}

impl PendingOperations {
    pub(in crate::execution_engine::operations) fn has_result(
        &self,
        instance: InstanceId,
        selection: Selection,
    ) -> bool {
        self.existing(instance)
            .is_some_and(|account| account.inner.lock().selected(selection).is_some())
    }

    pub(in crate::execution_engine) fn next(
        &self,
        instance: InstanceId,
        selection: Selection,
    ) -> Option<DeliveryTicket> {
        let account = self.existing(instance)?;
        let (key, dispatch) = account.inner.lock().selected(selection)?;
        Some(DeliveryTicket {
            account,
            dispatch,
            key,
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
        let account = &ticket.account;
        let mut state = account.inner.lock();
        if !ticket.matches(&state) || state.pending(ticket.key) {
            return;
        }
        let removed = state.remove(account.instance(), ticket.key.id);
        drop(state);
        account.cancel(removed);
    }

    fn consume(&self, ticket: &DeliveryTicket) -> OperationRead {
        let account = &ticket.account;
        let mut state = account.inner.lock();
        if !ticket.matches(&state) {
            return OperationRead::Stale;
        }
        if state.pending(ticket.key) {
            return OperationRead::Pending;
        }
        let Some(entry) = state.remove(account.instance(), ticket.key.id) else {
            return OperationRead::Stale;
        };
        drop(state);
        let Progress::Ready(mut payload) = entry.progress else {
            return OperationRead::Stale;
        };
        if let Some(delivery) = &mut payload.delivery {
            delivery.delivered();
        }
        OperationRead::Ready(Ready {
            _charge: payload.charge,
            future: ticket.key.id.0,
            dispatch: ticket.dispatch,
            result: payload.record,
            waited: (ticket.dispatch != INSTANCE_WORK).then(|| payload.since.elapsed()),
        })
    }

    /// A private initializer has its own table, receiver and disposal
    /// scope. It never consumes from a serving queue or asks for a live permit.
    pub(in crate::execution_engine::operations) fn take_initialization(
        &self,
        instance: InstanceId,
    ) -> Option<Ready> {
        let ticket = self.next(instance, Selection::Foreground)?;
        if ticket
            .key
            .ticket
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::instances::idle::FixturePool;
    use crate::fakes::{FakeActivator, FakeBehaviour};
    use isoplane_contracts::guest::result::ResultRecord;
    use isoplane_sandbox::wasm_sandbox::OperationId;

    #[test]
    fn only_a_matching_live_permit_can_consume_the_selected_result() {
        let pool = FixturePool::new(Arc::new(FakeActivator::new(FakeBehaviour::done())), 2);
        let activate = |id| Arc::new(crate::fakes::instance_ctx(id, Default::default()));
        let (first, _) = pool.acquire(activate).unwrap();
        let (peer, _) = pool.acquire(activate).unwrap();
        let table = PendingOperations::new(8);
        let id = table.alloc(first.id(), 1, "test", 4).unwrap();
        let pending = DeliveryTicket {
            account: table.existing(first.id()).unwrap(),
            key: OperationKey {
                id: OperationId(id),
                ticket: None,
            },
            dispatch: 1,
        };
        let permit = first.hold_store();
        let other = peer.hold_store();
        assert!(matches!(
            table.take(&permit, &pending),
            OperationRead::Pending
        ));
        table.complete(id, ResultRecord::Ok(vec![1, 2, 3, 4]));
        let ticket = table.next(first.id(), Selection::Foreground).unwrap();
        assert!(matches!(table.take(&other, &ticket), OperationRead::Stale));
        assert!(table.has_runnable(first.id()));
        assert_eq!(table.finish_retaining(first.id(), 1), 1);
        assert!(matches!(table.take(&permit, &ticket), OperationRead::Stale));
        let retained = table.next(first.id(), Selection::Background).unwrap();
        let OperationRead::Ready(ready) = table.take(&permit, &retained) else {
            panic!("retained delivery")
        };
        assert_eq!(ready.result, ResultRecord::Ok(vec![1, 2, 3, 4]));
        assert_eq!(ticket.account.budget.used(), 4);
        assert!(matches!(
            table.take(&permit, &retained),
            OperationRead::Stale
        ));
        drop(ready);
        assert_eq!(ticket.account.budget.used(), 0);
        let next = table.alloc(first.id(), 2, "test", 4).unwrap();
        table.complete(next, ResultRecord::Ok(vec![]));
        let last = table.next(first.id(), Selection::Foreground).unwrap();
        first.discard();
        assert!(matches!(table.take(&permit, &last), OperationRead::Stale));
        table.release_instance(first.id());
    }
}
