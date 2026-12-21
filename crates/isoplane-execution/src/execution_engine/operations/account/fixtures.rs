//! Scripted guests have no serving scope. Resolve their engine-wide
//! numeric handles only in tests. Production producers hold the account
//! and ticket they received before launching work.
use super::*;
use crate::execution_engine::state::scope::ReadySignal;
use isoplane_contracts::guest::invocation::INSTANCE_WORK;
use isoplane_contracts::identity::DispatchId;
#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::OperationError;
use isoplane_sandbox::wasm_sandbox::{CompletionStatus, OperationKind};

impl Operation {
    // Scripted labels identify telemetry only. Allocation, cancellation and
    // transfer always use the same typed ticket as an actual guest.
    fn waiting_for(&self, import: &str) -> bool {
        match (&self.progress, self.key) {
            (Progress::Pending(Some(wait)), _) => wait.import == import,
            (Progress::Pending(None), OperationKey::Control { signal, .. }) => match signal {
                ControlSignal::Continuation => import == "dispatch_ready",
                ControlSignal::Cancellation => import == "ctx_cancel",
                ControlSignal::Background => false,
            },
            _ => false,
        }
    }
}

impl OperationAccount {
    // Scripted producers inspect the destination instead of notifying a scheduler.
    fn fixture_target(&self, status: CompletionStatus) -> WakeTarget {
        match status {
            CompletionStatus::Accepted => WakeTarget::Instance(self.instance),
            CompletionStatus::Duplicate => WakeTarget::Duplicate,
            CompletionStatus::Stale => WakeTarget::Orphan,
        }
    }
}

impl PendingOperations {
    /// Guests driven directly by a fixture have no residency policy.
    pub(super) fn account(&self, instance: InstanceId) -> Arc<OperationAccount> {
        let entries = super::super::retained_entry_limit(
            isoplane_sandbox::wasm_sandbox::GuestResourceLimits::default().native_handles,
            isoplane_contracts::config::Limits::default().pending_futures_per_dispatch,
            crate::execution_engine::DEFAULT_REQUESTS_PER_INSTANCE,
        );
        self.open(instance, entries)
    }

    pub fn alloc(
        &self,
        instance: InstanceId,
        dispatch: u64,
        import: &'static str,
        limit: u32,
    ) -> Result<u64, OperationLimit> {
        self.allocate(
            instance,
            dispatch,
            import,
            limit,
            match import {
                "req_body_read" => OperationKind::UploadRead,
                "resp_write" => OperationKind::ResponseWrite,
                #[cfg(feature = "rust-guests")]
                "clock_deadline_in" => OperationKind::Deadline,
                _ => OperationKind::Socket,
            },
        )
    }

    pub fn alloc_rearmable(
        &self,
        instance: InstanceId,
        dispatch: u64,
        import: &'static str,
        limit: u32,
    ) -> Result<u64, OperationLimit> {
        self.allocate(instance, dispatch, import, limit, OperationKind::SocketPoll)
    }

    fn allocate(
        &self,
        instance: InstanceId,
        dispatch: u64,
        import: &'static str,
        limit: u32,
        kind: OperationKind,
    ) -> Result<u64, OperationLimit> {
        let account = self.account(instance);
        let mut state = account.inner.lock();
        let owner = match dispatch {
            INSTANCE_WORK => OperationOwner::Retained(instance),
            _ => OperationOwner::Dispatch {
                instance,
                dispatch: DispatchId::from_number(dispatch),
            },
        };
        account
            .register(&mut state, owner, limit, kind, import)
            .map(|ticket| ticket.id.number())
    }

    pub fn alloc_cancellation(&self, instance: InstanceId, dispatch: u64) -> u64 {
        self.test_control(instance, dispatch, ControlSignal::Cancellation)
    }
    #[cfg(test)]
    pub(super) fn alloc_slice_request(&self, instance: InstanceId, dispatch: u64) -> u64 {
        self.test_control(instance, dispatch, ControlSignal::Continuation)
    }

    fn test_control(&self, instance: InstanceId, dispatch: u64, signal: ControlSignal) -> u64 {
        let account = self.account(instance);
        let mut state = account.inner.lock();
        let target = OperationOwner::Dispatch {
            instance,
            dispatch: DispatchId::from_number(dispatch),
        };
        let Some(generation) = state.bind(target) else {
            return INVALID_FUTURE;
        };
        account
            .alloc_control(&mut state, target, signal, generation)
            .map_or(INVALID_FUTURE, |key| key.id().number())
    }

    fn locate(&self, id: OperationId) -> Option<(Arc<OperationAccount>, OperationKey)> {
        self.accounts.values().into_iter().find_map(|account| {
            let key = account.inner.lock().entries.get(&id)?.key;
            Some((account, key))
        })
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn notice(&self, id: OperationId) -> Option<OperationNotice> {
        self.locate(id)
            .map(|(account, key)| OperationNotice::new(&account, key))
    }

    pub fn complete(&self, id: u64, result: ResultRecord) -> WakeTarget {
        self.complete_with_delivery(id, result, None)
    }

    pub(crate) fn complete_with_delivery(
        &self,
        id: u64,
        result: ResultRecord,
        delivery: Option<Box<dyn ResultDelivery>>,
    ) -> WakeTarget {
        let Some((account, key)) = self.locate(OperationId::from(id)) else {
            return WakeTarget::Orphan;
        };
        account.fixture_target(account.commit(key, result, None, delivery))
    }

    pub(in crate::execution_engine) fn settle_fixture(
        &self,
        receiver: Arc<dyn ReadySignal>,
        id: u64,
        result: ResultRecord,
    ) {
        if let Some((account, key)) = self.locate(OperationId::from(id)) {
            account.complete(
                &Destination::Serving {
                    queue: receiver,
                    background: None,
                },
                key,
                result,
                None,
                None,
            );
        }
    }

    pub fn attach_task(&self, id: u64, task: tokio::task::AbortHandle) -> CompletionStatus {
        if let Some((account, key)) = self.locate(OperationId::from(id)) {
            account.attach(key, task)
        } else {
            task.abort();
            CompletionStatus::Stale
        }
    }

    #[cfg(test)]
    pub(super) async fn reserve_read(
        &self,
        id: OperationId,
        available: usize,
    ) -> Result<ReadSpace, OperationError> {
        let (account, key) = self.locate(id).ok_or(OperationError::Cancelled)?;
        account.reserve_read(key, available).await
    }

    #[cfg(test)]
    pub(super) fn complete_read(
        &self,
        result: ResultRecord,
        space: ReadSpace,
        delivery: Option<Box<dyn ResultDelivery>>,
    ) -> WakeTarget {
        let status = space
            .account
            .commit(space.key, result, Some(space.charge), delivery);
        space.account.fixture_target(status)
    }

    pub fn cancel_owned(&self, instance: InstanceId, id: OperationId) -> bool {
        let Some(account) = self.existing(instance) else {
            return false;
        };
        let removed = account.inner.lock().remove(id);
        account.cancel(removed)
    }

    pub fn has_ready(&self, instance: InstanceId) -> bool {
        self.existing(instance)
            .is_some_and(|account| !account.inner.lock().ready.is_empty())
    }

    #[cfg(test)]
    pub(super) fn holds_guest_work(&self, instance: InstanceId) -> bool {
        self.existing(instance)
            .is_some_and(|account| account.inner.lock().has_undelivered())
    }

    pub fn pending_for_import(&self, instance: InstanceId, import: &str) -> usize {
        self.existing(instance).map_or(0, |account| {
            account
                .inner
                .lock()
                .entries
                .values()
                .filter(|op| op.waiting_for(import))
                .count()
        })
    }

    pub fn pending_of_dispatch(
        &self,
        instance: InstanceId,
        dispatch: u64,
        import: &str,
    ) -> Vec<u64> {
        let Some(account) = self.existing(instance) else {
            return Vec::new();
        };
        let state = account.inner.lock();
        state
            .entries
            .iter()
            .filter_map(|(id, op)| {
                (op.receiver.dispatch().number() == dispatch && op.waiting_for(import))
                    .then_some(id.number())
            })
            .collect()
    }

    fn ids(&self, include_control: bool) -> Vec<u64> {
        let mut ids = Vec::new();
        for account in self.accounts.values() {
            ids.extend(account.inner.lock().entries.iter().filter_map(|(id, op)| {
                (include_control || !op.is_control()).then_some(id.number())
            }));
        }
        ids.sort_unstable();
        ids
    }

    pub fn live_future_ids(&self) -> Vec<u64> {
        self.ids(true)
    }

    pub fn live_guest_future_ids(&self) -> Vec<u64> {
        self.ids(false)
    }

    pub fn live_futures(&self) -> usize {
        self.accounts
            .values()
            .iter()
            .map(|account| account.inner.lock().entries.len())
            .sum()
    }
}
