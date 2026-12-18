//! Number operations once per engine. A single instance account owns each
//! registration, its result, task and delivery order. A private initializer
//! uses the same state transitions in a separate directory.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use isoplane_contracts::identity::InstanceId;
use isoplane_sandbox::wasm_sandbox::{OperationId, OperationOwner};

use super::state::index::ShardedMap;

mod account;
pub(super) mod preparation;

use account::OperationAccount;
pub(super) use account::OperationNotice;
pub use account::Ready;
pub(super) use account::{
    OperationAuthority, OperationRead, OperationReadiness, RetainedOperations, RetainedWork,
    Selection,
};
pub use isoplane_contracts::guest::invocation::INSTANCE_WORK;
#[cfg(any(test, feature = "test-util"))]
pub use isoplane_contracts::guest::invocation::INVALID_FUTURE;

/// The owner whose retained or pending future limit refused allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingCapScope {
    /// Outstanding work attributed to one dispatch.
    Dispatch,
    /// Retained entries shared by all work in an instance.
    Instance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// An allocation refused by a dispatch or retained-instance entry limit.
pub struct OperationLimit {
    /// Which ownership limit refused the operation.
    pub scope: PendingCapScope,
    /// Maximum entries allowed in that scope.
    pub limit: u32,
    /// Entries already occupying that scope.
    pub outstanding: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeTarget {
    /// The owning instance has a deliverable result.
    Instance(InstanceId),
    /// The future had no owner any more; the result is dropped.
    Orphan,
    /// Already completed; not a guest-visible event.
    Duplicate,
}

fn retained_entry_limit(
    native_handles: usize,
    pending_per_request: u32,
    requests: std::num::NonZeroU16,
) -> u32 {
    native_handles
        .saturating_add(usize::from(requests.get()).saturating_mul(pending_per_request as usize))
        .min(u32::MAX as usize) as u32
}

/// A callback can issue IDs without holding any other instance alive.
struct OperationIds(AtomicU64);

impl OperationIds {
    fn issue(&self) -> Option<OperationId> {
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .ok()
            .map(OperationId)
    }
}

/// Look up the instance which owns a request. Only the ID sequence
/// is shared across accounts. A preparation has a private sequence.
pub struct PendingOperations {
    ids: Arc<OperationIds>,
    accounts: ShardedMap<InstanceId, Arc<OperationAccount>>,
    buffered_budget_bytes: usize,
}

impl PendingOperations {
    pub fn new(buffered_budget_bytes: usize) -> Self {
        Self {
            ids: Arc::new(OperationIds(AtomicU64::new(1))),
            accounts: ShardedMap::new(64),
            buffered_budget_bytes,
        }
    }

    /// Bind the allocation ceiling when the first scope on a resident
    /// opens. A join or a background turn cannot change existing grants.
    pub(super) fn open_instance(
        &self,
        instance: InstanceId,
        native_handles: usize,
        pending_per_request: u32,
        requests: std::num::NonZeroU16,
    ) -> InstanceOperations {
        let entries = retained_entry_limit(native_handles, pending_per_request, requests);
        InstanceOperations {
            account: self.open(instance, entries),
            request_limit: pending_per_request,
            retained_limit: native_handles.min(u32::MAX as usize) as u32,
        }
    }

    fn open(&self, instance: InstanceId, entries: u32) -> Arc<OperationAccount> {
        self.accounts.get_or_insert_with(instance, || {
            OperationAccount::new(
                instance,
                self.ids.clone(),
                self.buffered_budget_bytes,
                entries,
            )
        })
    }

    fn existing(&self, instance: InstanceId) -> Option<Arc<OperationAccount>> {
        self.accounts.with(&instance, Arc::clone)
    }

    pub fn has_runnable(&self, instance: InstanceId) -> bool {
        self.has_result(instance, Selection::Foreground)
    }

    pub(super) fn has_background_ready(&self, instance: InstanceId) -> bool {
        self.has_result(instance, Selection::Background)
    }

    #[cfg(feature = "rust-guests")]
    pub fn pending_for_import(&self, instance: InstanceId, import: &str) -> usize {
        self.existing(instance)
            .map_or(0, |account| account.pending_for_import(import))
    }

    pub fn pending_total(&self, instance: InstanceId) -> usize {
        self.existing(instance)
            .map_or(0, |account| account.pending_total())
    }

    /// Remove only this instance from the directory before cancelling its
    /// tasks. A late callback still points to its original, closed account.
    pub fn release_instance(&self, instance: InstanceId) {
        if let Some(account) = self.accounts.remove(&instance) {
            account.close();
        }
    }
}

/// Launch authority is scoped to one resident account. A closed account
/// stays closed even if a caller holds this handle past retirement.
pub(super) struct InstanceOperations {
    account: Arc<OperationAccount>,
    request_limit: u32,
    retained_limit: u32,
}

impl InstanceOperations {
    pub(super) fn request(&self, dispatch: u64) -> Option<OperationAuthority> {
        let instance = self.account.instance();
        self.account.authorize(
            OperationOwner::Dispatch { instance, dispatch },
            self.request_limit,
        )
    }

    pub(super) fn retained(&self) -> Option<OperationAuthority> {
        self.account.authorize(
            OperationOwner::Retained(self.account.instance()),
            self.retained_limit,
        )
    }
}
