//! Isolated pool exercises do not need a deployed executable.
use super::*;
use crate::execution_engine::state::scope::{InstanceExecution, LivePlatform};
use {
    isoplane_sandbox::wasm_sandbox::image::InstanceSource,
    isoplane_sandbox::wasm_sandbox::InstanceStore,
};

pub(in crate::execution_engine) struct FixturePool {
    source: Arc<dyn InstanceSource>,
    pool: IdleInstances,
}

impl std::ops::Deref for FixturePool {
    type Target = IdleInstances;
    fn deref(&self) -> &Self::Target {
        &self.pool
    }
}

impl FixturePool {
    pub(in crate::execution_engine) fn new(
        source: Arc<dyn InstanceSource>,
        max_idle: usize,
    ) -> Self {
        Self {
            source,
            pool: IdleInstances::new(max_idle),
        }
    }

    pub(in crate::execution_engine) fn acquire(
        &self,
        make: impl FnOnce(InstanceId) -> Arc<InstanceExecution>,
    ) -> anyhow::Result<(Arc<ResidentInstance>, Allocation)> {
        if let Some(slot) = self.pool.reusable(None, |_| {}) {
            return Ok((slot, Allocation::Reused));
        }
        let id = InstanceId::issue().unwrap();
        let ctx = make(id);
        let guest = self.source.activate(LivePlatform::boxed(ctx.clone()))?;
        let store = InstanceStore::fixture(ctx.clone(), guest);
        Ok((
            Arc::new(ResidentInstance::new(id, ctx, store)),
            Allocation::Restored,
        ))
    }
}
