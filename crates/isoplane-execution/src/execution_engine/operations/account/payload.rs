//! Every reserved or materialized byte counts until the final consumer
//! releases it. A payload may outlive both its ticket and its originating
//! request, so returning the charge cannot need the operation directory.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use isoplane_contracts::guest::result::{FutureError, ResultRecord};
use isoplane_sandbox::wasm_sandbox::{OperationError, ResultDelivery};
use tokio::sync::Notify;

use super::{OperationAccount, OperationKey};

#[derive(Debug)]
pub(super) struct ByteBudget {
    limit: usize,
    used: AtomicUsize,
    pub(super) changed: Notify,
}

impl ByteBudget {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
            changed: Notify::new(),
        })
    }

    fn empty(self: &Arc<Self>) -> ByteCharge {
        ByteCharge {
            budget: self.clone(),
            bytes: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub(super) struct ByteCharge {
    budget: Arc<ByteBudget>,
    bytes: usize,
}

impl ByteCharge {
    /// Keep the prefix already reserved even while accounting for a
    /// larger allocation. A shorter read releases the surplus immediately.
    fn resize(&mut self, bytes: usize) -> bool {
        let budget = &self.budget;
        if bytes > self.bytes {
            let extra = bytes - self.bytes;
            if budget
                .used
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(extra)
                        .filter(|total| *total <= budget.limit)
                })
                .is_err()
            {
                return false;
            }
        } else if bytes < self.bytes {
            budget.used.fetch_sub(self.bytes - bytes, Ordering::Relaxed);
            budget.changed.notify_waiters();
        }
        self.bytes = bytes;
        true
    }
}

impl Drop for ByteCharge {
    fn drop(&mut self) {
        self.resize(0);
    }
}

/// A grant binds its space to one operation. Only delivery of that
/// operation can convert the grant to an undelivered result.
pub(super) struct ReadSpace {
    pub(super) account: Arc<OperationAccount>,
    pub(super) key: OperationKey,
    pub(super) charge: ByteCharge,
}

impl ReadSpace {
    pub(super) fn bytes(&self) -> usize {
        self.charge.bytes
    }
}

impl OperationAccount {
    pub(super) async fn reserve_read(
        self: &Arc<Self>,
        key: OperationKey,
        available: usize,
    ) -> Result<ReadSpace, OperationError> {
        let bytes = available.min(self.budget.limit);
        let mut charge = self.budget.empty();
        loop {
            let notified = self.budget.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.inner.lock();
                if !state.pending(key) {
                    return Err(OperationError::Cancelled);
                }
                if bytes == 0 {
                    return Err(OperationError::BufferLimit);
                }
                if charge.resize(bytes) {
                    return Ok(ReadSpace {
                        account: self.clone(),
                        key,
                        charge,
                    });
                }
            }
            notified.await;
        }
    }
}

pub(super) struct Payload {
    pub(super) record: ResultRecord,
    pub(super) charge: ByteCharge,
    pub(super) delivery: Option<Box<dyn ResultDelivery>>,
    pub(super) since: std::time::Instant,
}

impl Payload {
    /// On a quota failure leave rollback with the producer until the
    /// account lock has been released. The guest receives a normal wake.
    pub(super) fn prepare(
        account: &OperationAccount,
        key: OperationKey,
        record: ResultRecord,
        reserved: Option<ByteCharge>,
        delivery: &mut Option<Box<dyn ResultDelivery>>,
    ) -> Self {
        let mut charge = reserved.unwrap_or_else(|| account.budget.empty());
        let bytes = record.heap_bytes();
        if !charge.resize(bytes) {
            tracing::warn!(instance = %account.instance(), future = key.id().number(),
                limit_bytes = account.budget.limit, result_bytes = bytes,
                "instance buffered-result byte limit exceeded");
            return Self::error(&account.budget, FutureError::BufferLimit);
        }
        Self {
            record,
            charge,
            delivery: delivery.take(),
            since: std::time::Instant::now(),
        }
    }

    pub(super) fn error(budget: &Arc<ByteBudget>, error: FutureError) -> Self {
        Self {
            record: ResultRecord::Err(error),
            charge: budget.empty(),
            delivery: None,
            since: std::time::Instant::now(),
        }
    }
}
