//! A development session serves one revision at a time. Project-scoped
//! semaphores require no server catalog or operator configuration.
use isoplane_contracts::capacity::{
    CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
};
use isoplane_contracts::guest::WASM_PAGE_SIZE;
use isoplane_execution::execution_engine::ExecutionConfig;
use std::sync::Arc;
use tokio::sync::{Semaphore, TryAcquireError};

pub(super) struct ProjectCapacity {
    stores: Arc<Semaphore>,
    pages: Arc<Semaphore>,
    requests: Arc<Semaphore>,
    workers: Arc<Semaphore>,
}

impl ProjectCapacity {
    pub(super) fn new(config: &ExecutionConfig) -> Self {
        let stores = config.instances_per_application as usize;
        let slots = stores.saturating_mul(usize::from(config.requests_per_instance.get()));
        let pages_per_store =
            (isoplane_contracts::config::WASM32_MEMORY_MAX_BYTES / WASM_PAGE_SIZE as u64) as usize;
        Self {
            stores: Arc::new(Semaphore::new(stores)),
            pages: Arc::new(Semaphore::new(
                stores
                    .saturating_mul(pages_per_store)
                    .min(Semaphore::MAX_PERMITS),
            )),
            requests: Arc::new(Semaphore::new(slots.min(Semaphore::MAX_PERMITS))),
            workers: Arc::new(Semaphore::new(config.exec_threads)),
        }
    }
}

#[async_trait::async_trait]
impl ExecutionCapacity for ProjectCapacity {
    async fn reserve(
        &self,
        request: CapacityRequest,
        policy: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        use CapacityRequest::*;
        let (pool, count) = match request {
            Instance { .. } => (&self.stores, 1),
            RequestSlot { .. } => (&self.requests, 1),
            WorkerTurn { .. } => (&self.workers, 1),
            Memory { bytes, .. } => {
                if bytes == 0 || bytes > isoplane_contracts::config::WASM32_MEMORY_MAX_BYTES {
                    return Err(CapacityError::Exhausted);
                }
                (&self.pages, bytes.div_ceil(WASM_PAGE_SIZE as u64) as u32)
            }
        };
        policy.check(pool.is_closed())?;
        let permit = match policy {
            ReservationPolicy::TryNow(_) => {
                pool.clone()
                    .try_acquire_many_owned(count)
                    .map_err(|e| match e {
                        TryAcquireError::Closed => CapacityError::Stopped,
                        TryAcquireError::NoPermits => CapacityError::Exhausted,
                    })?
            }
            ReservationPolicy::Wait(deadline) => {
                let wait = pool.clone().acquire_many_owned(count);
                match deadline {
                    Some(at) => tokio::time::timeout_at(at, wait)
                        .await
                        .map_err(|_| CapacityError::Expired)?,
                    None => wait.await,
                }
                .map_err(|_| CapacityError::Stopped)?
            }
        };
        policy.check(pool.is_closed())?;
        Ok(CapacityLease::hold(permit))
    }
}
