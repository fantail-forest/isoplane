//! Select named survivors while the request still owns its admission.
//! Commit transfer and revoke the other tickets under the same owner lock.
#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::DispatchId;
use std::{collections::BTreeSet, sync::Arc};

use isoplane_contracts::{guest::result::FutureError, identity::InstanceId};
use isoplane_sandbox::wasm_sandbox::{OperationId, OperationKind, OperationOwner};

use super::{payload::Payload, OperationAccount, PendingOperations, Progress};

#[cfg(test)]
use super::WakeTarget;

pub(in crate::execution_engine) struct RetainedWork {
    source: OperationOwner,
    account: Option<Arc<OperationAccount>>,
    ids: BTreeSet<OperationId>,
}

/// A batch the live instance accepted. Dropping it does not transfer any
/// futures. Only finish may consume it while revoking the source generation.
pub(in crate::execution_engine) struct RetainedOperations(RetainedWork);

impl RetainedWork {
    pub(in crate::execution_engine) fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub(in crate::execution_engine) fn accept(
        self,
        instance: InstanceId,
    ) -> Result<RetainedOperations, Self> {
        if self.source.instance() != instance
            || self
                .account
                .as_ref()
                .is_some_and(|account| account.inner.lock().closed)
        {
            Err(self)
        } else {
            Ok(RetainedOperations(self))
        }
    }
}

#[derive(Default)]
pub(in crate::execution_engine) struct OperationEnd {
    pub(in crate::execution_engine) abandoned: bool,
    #[cfg(any(test, feature = "test-util"))]
    transferred: usize,
}

impl PendingOperations {
    /// Identify individual operations before detaching the request.
    /// Dispatch control events and preparation tasks never migrate.
    pub(in crate::execution_engine) fn survivors(&self, source: OperationOwner) -> RetainedWork {
        let account = self.existing(source.instance());
        let mut ids = BTreeSet::new();
        if let (OperationOwner::Dispatch { .. }, Some(owner)) = (source, &account) {
            let state = owner.inner.lock();
            let generation = state.generation(source);
            for (&id, entry) in &state.entries {
                if entry.receiver == source
                    && entry.key.ticket().is_some_and(|ticket| {
                        ticket.owner == source && Some(ticket.generation) == generation
                    })
                {
                    ids.insert(id);
                }
            }
        }
        RetainedWork {
            source,
            account,
            ids,
        }
    }

    /// Only listed operations keep producer correlation. A cancelled
    /// stream continuation may outlive its request, never the stream,
    /// buffered upload payload or unfinished read transaction.
    pub(in crate::execution_engine) fn finish(
        &self,
        source: OperationOwner,
        keep: Option<RetainedOperations>,
    ) -> OperationEnd {
        let mut end = OperationEnd::default();
        let instance = source.instance();
        let Some(account) = self.existing(instance) else {
            return end;
        };
        let mut state = account.inner.lock();
        let keep = keep.map(|batch| batch.0).filter(|work| {
            work.source == source
                && work
                    .account
                    .as_ref()
                    .is_some_and(|source| Arc::ptr_eq(source, &account))
        });
        state.receivers.remove(&source);
        let retained = OperationOwner::Retained(instance);
        let ids: Vec<_> = state
            .entries
            .iter()
            .filter_map(|(&id, entry)| (entry.receiver == source).then_some(id))
            .collect();
        let mut discarded = Vec::new();
        let mut rollback = Vec::new();
        for id in ids {
            if !keep.as_ref().is_some_and(|set| set.ids.contains(&id)) {
                if let Some(op) = state.remove(id) {
                    end.abandoned |= op.is_guest_work();
                    discarded.push(op);
                }
                continue;
            }
            let Some(entry) = state.entries.get_mut(&id) else {
                continue;
            };
            entry.receiver = retained;
            #[cfg(any(test, feature = "test-util"))]
            {
                end.transferred += 1;
            }
            let pending = entry.pending();
            // A queued upload still owns a reversible stream read.
            // A completed write carries only its acknowledgement.
            let cancel = match entry.kind() {
                Some(OperationKind::UploadRead) => true,
                Some(OperationKind::ResponseWrite) => pending,
                _ => false,
            };
            if cancel {
                let cancelled = Payload::error(&account.budget, FutureError::Cancelled);
                let mut prior = std::mem::replace(&mut entry.progress, Progress::Ready(cancelled));
                prior.end_wait("cancelled");
                rollback.push((entry.task.take(), prior));
                if pending {
                    state.ready.push_back(id);
                }
            } else if pending {
                state.receivers.entry(retained).or_default().pending += 1;
            }
        }
        // Aborts and read rollback may reenter a completion callback.
        drop(state);
        account.budget.wake_readers();
        for entry in discarded {
            entry.cancel();
        }
        drop(rollback);
        end
    }

    /// The last request has left. Preserve only instance work and its
    /// budget, including any charges already held by a running slice.
    pub(in crate::execution_engine) fn release_idle(&self, instance: InstanceId) {
        let Some(account) = self.existing(instance) else {
            return;
        };
        let mut state = account.inner.lock();
        let retained = OperationOwner::Retained(instance);
        state.receivers.retain(|owner, _| *owner == retained);
        let ids: Vec<_> = state
            .entries
            .iter()
            .filter_map(|(&id, entry)| (entry.receiver != retained).then_some(id))
            .collect();
        let discarded: Vec<_> = ids.into_iter().filter_map(|id| state.remove(id)).collect();
        drop(state);
        if !discarded.is_empty() {
            account.budget.wake_readers();
            for entry in discarded {
                entry.cancel();
            }
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn end_dispatch(&self, instance: InstanceId, dispatch: u64) -> bool {
        self.finish(
            OperationOwner::Dispatch {
                instance,
                dispatch: DispatchId::from_number(dispatch),
            },
            None,
        )
        .abandoned
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn finish_retaining(&self, instance: InstanceId, dispatch: u64) -> usize {
        let owner = OperationOwner::Dispatch {
            instance,
            dispatch: DispatchId::from_number(dispatch),
        };
        let keep = self.survivors(owner).accept(instance).ok();
        self.finish(owner, keep).transferred
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::background::BackgroundWork;
    use isoplane_contracts::guest::result::ResultRecord;

    #[test]
    fn only_named_work_survives_and_the_upload_leaves_no_payload() {
        let table = PendingOperations::new(16);
        let instance = InstanceId::issue().unwrap();
        let (background, _) = BackgroundWork::bind(instance, None, Default::default());
        let read = table.alloc(instance, 3, "req_body_read", 8).unwrap();
        let timer = table.alloc(instance, 3, "clock_deadline_in", 8).unwrap();
        let control = table.alloc_cancellation(instance, 3);
        table.complete(read, ResultRecord::Ok(vec![7; 16]));
        let source = OperationOwner::Dispatch {
            instance,
            dispatch: DispatchId::from_number(3),
        };
        let keep = background.settlement().retain(table.survivors(source)).ok();
        assert!(keep.is_some());
        let late = table.alloc(instance, 3, "http_fetch", 8).unwrap();
        let outcome = table.finish(source, keep);
        assert!(outcome.abandoned);
        assert_eq!(outcome.transferred, 2);
        assert_eq!(table.existing(instance).unwrap().budget.used(), 0);
        let delivery = table.take_background_ready(instance).unwrap();
        assert_eq!(delivery.operation.number(), read);
        assert_eq!(delivery.result, ResultRecord::Err(FutureError::Cancelled));
        for missing in [read, control, late] {
            assert_eq!(
                table.complete(missing, ResultRecord::Ok(vec![])),
                WakeTarget::Orphan
            );
        }
        assert_eq!(
            table.complete(timer, ResultRecord::Ok(vec![3])),
            WakeTarget::Instance(instance)
        );
        assert_eq!(
            table
                .take_background_ready(instance)
                .unwrap()
                .operation
                .number(),
            timer
        );
        assert_eq!(table.live_futures(), 0);
    }

    #[test]
    fn the_wrong_instance_and_a_retired_owner_both_return_the_batch() {
        let table = PendingOperations::new(16);
        let instance = InstanceId::issue().unwrap();
        let (peer, _) =
            BackgroundWork::bind(InstanceId::issue().unwrap(), None, Default::default());
        let (retired, _) = BackgroundWork::bind(instance, None, Default::default());
        retired.retire();
        let id = table.alloc(instance, 8, "clock_deadline_in", 8).unwrap();
        let source = OperationOwner::Dispatch {
            instance,
            dispatch: DispatchId::from_number(8),
        };
        let rejected = peer
            .settlement()
            .retain(table.survivors(source))
            .err()
            .unwrap();
        assert!(retired.settlement().retain(rejected).is_err());
        assert!(table.finish(source, None).abandoned);
        assert_eq!(
            table.complete(id, ResultRecord::Ok(vec![])),
            WakeTarget::Orphan
        );
    }
}
