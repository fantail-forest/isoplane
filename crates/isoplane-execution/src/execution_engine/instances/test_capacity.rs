use crate::execution_engine::ExecutionConfig;
use isoplane_contracts::capacity::{
    CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
};
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Semaphore;

/// Standalone integration exercises the full process ledger. Isolated engine
/// tests supply just an application limit and manually drive worker turns.
pub(in crate::execution_engine) struct TestCapacity {
    maximum: usize,
    apps: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl TestCapacity {
    pub(in crate::execution_engine) fn for_host(cfg: &ExecutionConfig) -> Arc<Self> {
        Arc::new(Self {
            maximum: cfg.instances_per_application as usize,
            apps: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl ExecutionCapacity for TestCapacity {
    async fn reserve(
        &self,
        request: CapacityRequest,
        policy: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        policy.check(false)?;
        if let CapacityRequest::Instance { revision, .. } = request {
            let pool = self
                .apps
                .lock()
                .entry(revision.app)
                .or_insert_with(|| Arc::new(Semaphore::new(self.maximum)))
                .clone();
            return pool
                .try_acquire_owned()
                .map(CapacityLease::hold)
                .map_err(|_| CapacityError::Exhausted);
        }
        Ok(CapacityLease::hold(()))
    }
}
