//! Select named survivors while the request still owns its admission.
//! Commit transfer and revoke the other tickets under the same owner lock.
use std::{collections::BTreeSet, sync::Arc};

use isoplane_contracts::{
    guest::{
        invocation::INSTANCE_WORK,
        result::{FutureError, ResultRecord},
    },
    identity::InstanceId,
};
use isoplane_sandbox::wasm_sandbox::OperationOwner;

use super::{callback, OwnedOperations, PendingOperations, State};

#[cfg(test)]
use super::WakeTarget;

pub(in crate::execution_engine) struct RetainedWork {
    instance: InstanceId,
    dispatch: u64,
    account: Option<Arc<OwnedOperations>>,
    ids: BTreeSet<u64>,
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
        if self.instance != instance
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
    pub(in crate::execution_engine) fn survivors(
        &self,
        instance: InstanceId,
        dispatch: u64,
    ) -> RetainedWork {
        let account = self.existing(instance);
        let mut ids = BTreeSet::new();
        if let Some(owner) = &account {
            let state = owner.inner.lock();
            let generation = state
                .generations
                .get(&OperationOwner::Dispatch { instance, dispatch })
                .map(|generation| &generation.id);
            for &id in state.pending.iter().chain(state.ready.iter()) {
                let eligible = self.entries.read_sync(&id, |_, entry| {
                    entry.dispatch == dispatch
                        && !entry.is_control()
                        && entry.ticket.is_none_or(|ticket| {
                            ticket.owner == (OperationOwner::Dispatch { instance, dispatch })
                                && Some(&ticket.generation) == generation
                        })
                });
                if eligible == Some(true) {
                    ids.insert(id);
                }
            }
        }
        RetainedWork {
            instance,
            dispatch,
            account,
            ids,
        }
    }

    /// Only listed operations keep producer correlation. A cancelled
    /// stream continuation may outlive its request, never the stream,
    /// buffered upload payload or unfinished read transaction.
    pub(in crate::execution_engine) fn finish(
        &self,
        instance: InstanceId,
        dispatch: u64,
        keep: Option<RetainedOperations>,
    ) -> OperationEnd {
        let mut end = OperationEnd::default();
        let Some(account) = self.existing(instance) else {
            return end;
        };
        let mut state = account.inner.lock();
        let keep = keep.map(|batch| batch.0).filter(|work| {
            work.instance == instance
                && work.dispatch == dispatch
                && work
                    .account
                    .as_ref()
                    .is_some_and(|source| Arc::ptr_eq(source, &account))
        });
        state
            .generations
            .retain(|owner, _| callback::destination(*owner) != dispatch);
        state.per_dispatch.remove(&dispatch);
        let ids: Vec<_> = state
            .pending
            .iter()
            .chain(state.ready.iter())
            .copied()
            .collect();
        let mut discarded = Vec::new();
        let mut rollback = Vec::new();
        let mut cancelled = Vec::new();
        for id in ids {
            if !self
                .entries
                .read_sync(&id, |_, entry| entry.dispatch == dispatch)
                .unwrap_or(false)
            {
                continue;
            }
            if keep.as_ref().is_some_and(|set| set.ids.contains(&id)) {
                self.entries.update_sync(&id, |_, entry| {
                    entry.dispatch = INSTANCE_WORK;
                    #[cfg(any(test, feature = "test-util"))]
                    {
                        end.transferred += 1;
                    }
                    let pending = state.pending.contains(&id);
                    if entry.import == "req_body_read" || (entry.import == "resp_write" && pending)
                    {
                        if let Some(task) = entry.task.take() {
                            cancelled.push(task);
                        }
                        if let Some(delivery) = entry.delivery.take() {
                            rollback.push(delivery);
                        }
                        if let Some(result) = entry.result.take() {
                            state.buffered_bytes -= result.heap_bytes();
                        }
                        if pending {
                            state.pending.remove(&id);
                            state.ready.push_back(id);
                        }
                        entry.state = State::Ready;
                        entry.result = Some(ResultRecord::Err(FutureError::Cancelled));
                        entry.ready_at = Some(std::time::Instant::now());
                        entry.finish_wait("cancelled");
                    } else if pending {
                        *state.per_dispatch.entry(INSTANCE_WORK).or_insert(0) += 1;
                    }
                });
                continue;
            }
            if let Some((_, entry)) = self.entries.remove_sync(&id) {
                end.abandoned |= entry.is_guest_work();
                state.removed(&entry);
                discarded.push(entry);
            }
            if !state.pending.remove(&id) {
                state.ready.retain(|ready| *ready != id);
            }
        }
        // Mark records stale before any abort may re-enter a completion callback.
        drop(state);
        account.space_available.notify_waiters();
        for task in cancelled {
            task.abort();
        }
        for mut entry in discarded {
            entry.cancel_task();
        }
        drop(rollback);
        end
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn end_dispatch(&self, instance: InstanceId, dispatch: u64) -> bool {
        self.finish(instance, dispatch, None).abandoned
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn finish_retaining(&self, instance: InstanceId, dispatch: u64) -> usize {
        let keep = self.survivors(instance, dispatch).accept(instance).ok();
        self.finish(instance, dispatch, keep).transferred
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::background::BackgroundWork;

    #[test]
    fn only_named_work_survives_and_the_upload_leaves_no_payload() {
        let table = PendingOperations::new(16);
        let instance = InstanceId::issue().unwrap();
        let background = BackgroundWork::new(instance, None, Default::default());
        let read = table.alloc(instance, 3, "req_body_read", 8).unwrap();
        let timer = table.alloc(instance, 3, "clock_deadline_in", 8).unwrap();
        let control = table.alloc_cancellation(instance, 3);
        table.complete(read, ResultRecord::Ok(vec![7; 16]));
        let keep = background.retain(table.survivors(instance, 3)).ok();
        assert!(keep.is_some());
        let late = table.alloc(instance, 3, "http_fetch", 8).unwrap();
        let outcome = table.finish(instance, 3, keep);
        assert!(outcome.abandoned);
        assert_eq!(outcome.transferred, 2);
        assert_eq!(
            table
                .existing(instance)
                .unwrap()
                .inner
                .lock()
                .buffered_bytes,
            0
        );
        let delivery = table.take_background_ready(instance).unwrap();
        assert_eq!(delivery.future, read);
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
        assert_eq!(table.take_background_ready(instance).unwrap().future, timer);
        assert_eq!(table.live_futures(), 0);
    }

    #[test]
    fn the_wrong_instance_and_a_retired_owner_both_return_the_batch() {
        let table = PendingOperations::new(16);
        let instance = InstanceId::issue().unwrap();
        let peer = BackgroundWork::new(InstanceId::issue().unwrap(), None, Default::default());
        let retired = BackgroundWork::new(instance, None, Default::default());
        retired.retire();
        let id = table.alloc(instance, 8, "clock_deadline_in", 8).unwrap();
        let rejected = peer.retain(table.survivors(instance, 8)).err().unwrap();
        assert!(retired.retain(rejected).is_err());
        assert!(table.finish(instance, 8, None).abandoned);
        assert_eq!(
            table.complete(id, ResultRecord::Ok(vec![])),
            WakeTarget::Orphan
        );
    }
}
