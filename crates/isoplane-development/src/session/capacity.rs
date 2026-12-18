//! A development session serves one revision at a time. Project-scoped
//! semaphores require no server catalog or operator configuration.
use isoplane_contracts::capacity::{
    CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
};
use isoplane_contracts::guest::WASM_PAGE_SIZE;
use isoplane_execution::execution_engine::ExecutionConfig;
use std::sync::Arc;
use tokio::sync::{Semaphore, TryAcquireError};

/// The loopback listener and guest reactor each receive the full I/O
/// allowance. Keep this split for every replacement in a project session.
pub(super) struct ProjectWorkers {
    guest: usize,
    io: usize,
}

impl ProjectWorkers {
    pub(super) fn available() -> Self {
        Self::allocate(std::thread::available_parallelism().map_or(1, usize::from))
    }

    fn allocate(cpus: usize) -> Self {
        let io = (cpus / 4).max(1);
        Self {
            guest: cpus.saturating_sub(io).max(1),
            io,
        }
    }

    pub(super) fn listener(&self) -> usize {
        self.io
    }

    pub(super) fn execution(&self, name: String) -> ExecutionConfig {
        ExecutionConfig {
            name,
            exec_threads: self.guest,
            reactor_threads: self.io,
            ..ExecutionConfig::default()
        }
    }
}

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
                    policy.check(self.pages.is_closed())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_pools_round_toward_execution_and_keep_each_pool_alive() {
        for (cpus, execution, asynchronous) in [
            (1, 1, 1),
            (2, 1, 1),
            (3, 2, 1),
            (4, 3, 1),
            (7, 6, 1),
            (8, 6, 2),
            (16, 12, 4),
        ] {
            let workers = ProjectWorkers::allocate(cpus);
            let engine = workers.execution("project".into());
            assert_eq!(
                (
                    engine.exec_threads,
                    engine.reactor_threads,
                    workers.listener()
                ),
                (execution, asynchronous, asynchronous),
                "local allocation for {cpus} CPUs must favor execution and retain both I/O pools"
            );
        }
    }
}
