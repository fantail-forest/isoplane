//! Every reserved or materialized byte counts until the final consumer
//! releases it. A payload may outlive both its ticket and its originating
//! request, so returning the charge cannot need the operation directory.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use isoplane_contracts::{
    guest::result::{FutureError, ResultRecord},
    identity::DispatchId,
};
use isoplane_sandbox::wasm_sandbox::{
    CompletionStatus, OperationError, OperationId, OperationOwner, OperationResult,
    ReadReservation, ResultDelivery,
};
use tokio::sync::Notify;

use super::{Destination, OperationAccount, OperationKey};

#[derive(Debug)]
pub(super) struct ByteBudget {
    limit: usize,
    used: AtomicUsize,
    changed: Notify,
}

impl ByteBudget {
    pub(super) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
            changed: Notify::new(),
        })
    }

    /// A waiter must recheck its ticket when an operation is settled
    /// or revoked, even if nobody released any bytes.
    pub(super) fn wake_readers(&self) {
        self.changed.notify_waiters();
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
            budget.wake_readers();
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
struct ReadSpace {
    account: Arc<OperationAccount>,
    key: OperationKey,
    charge: ByteCharge,
    destination: Destination,
}

impl ReadReservation for ReadSpace {
    fn bytes(&self) -> usize {
        self.charge.bytes
    }

    fn complete(self: Box<Self>, value: OperationResult) -> CompletionStatus {
        self.account
            .complete_value(&self.destination, self.key, value, Some(self.charge))
    }
}

impl OperationAccount {
    pub(super) async fn reserve_read(
        self: &Arc<Self>,
        key: OperationKey,
        available: usize,
        destination: &Destination,
    ) -> Result<Box<dyn ReadReservation>, OperationError> {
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
                    return Ok(Box::new(ReadSpace {
                        account: self.clone(),
                        key,
                        charge,
                        destination: destination.clone(),
                    }));
                }
            }
            notified.await;
        }
    }
}

/// A delivery keeps its byte charge through the consuming slice.
#[derive(Debug)]
pub struct Ready {
    _charge: ByteCharge,
    pub operation: OperationId,
    pub dispatch: DispatchId,
    pub result: ResultRecord,
    pub waited: Option<std::time::Duration>,
}

pub(super) struct Payload {
    record: ResultRecord,
    charge: ByteCharge,
    delivery: Option<Box<dyn ResultDelivery>>,
    since: std::time::Instant,
}

impl Payload {
    /// Only a matching take acknowledges reversible input. The returned
    /// value retains the byte charge through the consuming slice.
    pub(super) fn deliver(mut self, operation: OperationId, receiver: OperationOwner) -> Ready {
        if let Some(delivery) = &mut self.delivery {
            delivery.delivered();
        }
        Ready {
            _charge: self.charge,
            operation,
            dispatch: receiver.dispatch(),
            result: self.record,
            waited: (!matches!(receiver, OperationOwner::Retained(_)))
                .then(|| self.since.elapsed()),
        }
    }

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
