//! An atomic ledger for one server. The engine owns placement and eviction.
//! The server accounts for resources across revisions and initialization.
use isoplane_contracts::capacity::{
    CapacityError, CapacityLease, CapacityRequest, ExecutionCapacity, ReservationPolicy,
};
use isoplane_contracts::identity::{InstanceId, InvocationId, Revision};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Clone, Copy)]
pub struct CapacityLimits {
    pub instances: u32,
    pub instances_per_application: u32,
    pub requests_per_instance: u16,
    pub memory_per_instance: u64,
    pub workers: usize,
}

impl CapacityLimits {
    pub fn server(server: &crate::configuration::CommandInputs) -> Self {
        Self {
            instances: server.engine.max_instances,
            instances_per_application: server.host.execution.instances_per_application,
            requests_per_instance: server.host.execution.requests_per_instance.get(),
            memory_per_instance: isoplane_contracts::config::memory_ceiling_bytes(
                server.engine.memory_limit_mib << 20,
            ),
            workers: server.host.execution.exec_threads,
        }
    }
}

#[derive(Default)]
struct Counts {
    instances: u32,
    memory: u64,
}

#[derive(Default)]
struct Ledger {
    closed: bool,
    process: Counts,
    apps: HashMap<String, Counts>,
    residents: HashMap<InstanceId, Revision>,
    slots: HashMap<InstanceId, u16>,
    owners: HashSet<InvocationId>,
    workers: usize,
}

/// A diagnostic reader cannot reserve, pause or close capacity.
#[derive(Default, Clone)]
pub(crate) struct StartGauge(Arc<AtomicBool>);

impl StartGauge {
    pub(crate) fn paused(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

struct Authority {
    starts: StartGauge,
    limits: CapacityLimits,
    ledger: Mutex<Ledger>,
    changed: Notify,
}

/// The only handle that can pause or close the local capacity authority.
/// Existing leases remain charged through a pause or shutdown.
pub struct LocalExecutionCapacity(Arc<Authority>);

impl LocalExecutionCapacity {
    pub fn new(limits: CapacityLimits) -> Self {
        Self(Arc::new(Authority {
            limits,
            starts: Default::default(),
            ledger: Mutex::default(),
            changed: Notify::new(),
        }))
    }

    pub fn paused(&self) -> bool {
        self.0.starts.paused()
    }

    pub(crate) fn start_gauge(&self) -> StartGauge {
        self.0.starts.clone()
    }
    pub fn pause_starts(&self, paused: bool) {
        let state = self.0.ledger.lock();
        if state.closed || self.paused() == paused {
            return;
        }
        self.0.starts.0.store(paused, Ordering::Release);
        drop(state);
        self.0.changed.notify_waiters();
    }

    pub fn close(&self) {
        self.0.ledger.lock().closed = true;
        self.0.changed.notify_waiters();
    }

    fn try_grant(
        &self,
        request: &CapacityRequest,
        policy: ReservationPolicy,
    ) -> Result<bool, CapacityError> {
        use CapacityRequest::*;
        let limits = self.0.limits;
        let mut state = self.0.ledger.lock();
        policy.check(state.closed)?;
        let app = &request.revision().app;
        let application = state.apps.get(app);
        match request {
            Instance { revision, instance } => {
                if limits.instances == 0
                    || limits.instances_per_application == 0
                    || state.residents.contains_key(instance)
                {
                    return Err(CapacityError::Exhausted);
                }
                if self.paused()
                    || state.process.instances >= limits.instances
                    || application
                        .is_some_and(|counts| counts.instances >= limits.instances_per_application)
                {
                    return Ok(false);
                }
                state.process.instances += 1;
                state.apps.entry(app.clone()).or_default().instances += 1;
                state.residents.insert(*instance, revision.clone());
            }
            Memory {
                revision,
                instance,
                bytes,
            } => {
                let total = limits
                    .memory_per_instance
                    .saturating_mul(u64::from(limits.instances));
                let per_app = limits
                    .memory_per_instance
                    .saturating_mul(u64::from(limits.instances_per_application));
                if *bytes == 0
                    || *bytes > limits.memory_per_instance.min(total).min(per_app)
                    || instance.is_some_and(|id| state.residents.get(&id) != Some(revision))
                {
                    return Err(CapacityError::Exhausted);
                }
                if self.paused()
                    || *bytes > total - state.process.memory
                    || application.is_some_and(|counts| *bytes > per_app - counts.memory)
                {
                    return Ok(false);
                }
                state.process.memory += bytes;
                state.apps.entry(app.clone()).or_default().memory += bytes;
            }
            RequestSlot {
                revision,
                instance,
                invocation,
            } => {
                if limits.requests_per_instance == 0
                    || state.residents.get(instance) != Some(revision)
                    || state.owners.contains(invocation)
                {
                    return Err(CapacityError::Exhausted);
                }
                if state.slots.get(instance).copied().unwrap_or_default()
                    >= limits.requests_per_instance
                {
                    return Ok(false);
                }
                *state.slots.entry(*instance).or_default() += 1;
                state.owners.insert(*invocation);
            }
            WorkerTurn { .. } => {
                if limits.workers == 0 {
                    return Err(CapacityError::Exhausted);
                }
                if state.workers == limits.workers {
                    return Ok(false);
                }
                state.workers += 1;
            }
        }
        Ok(true)
    }
}

struct Charge {
    authority: Arc<Authority>,
    request: CapacityRequest,
}

impl Drop for Charge {
    fn drop(&mut self) {
        use CapacityRequest::*;
        let mut state = self.authority.ledger.lock();
        let app = &self.request.revision().app;
        match &self.request {
            Instance { instance, .. } => {
                state.residents.remove(instance);
                state.process.instances -= 1;
                if let Some(counts) = state.apps.get_mut(app) {
                    counts.instances -= 1;
                }
            }
            Memory { bytes, .. } => {
                state.process.memory -= bytes;
                if let Some(counts) = state.apps.get_mut(app) {
                    counts.memory -= bytes;
                }
            }
            RequestSlot {
                instance,
                invocation,
                ..
            } => {
                state.owners.remove(invocation);
                if let Some(slots) = state.slots.get_mut(instance) {
                    *slots -= 1;
                    if *slots == 0 {
                        state.slots.remove(instance);
                    }
                }
            }
            WorkerTurn { .. } => state.workers -= 1,
        }
        if state
            .apps
            .get(app)
            .is_some_and(|counts| counts.instances == 0 && counts.memory == 0)
        {
            state.apps.remove(app);
        }
        drop(state);
        self.authority.changed.notify_waiters();
    }
}

#[async_trait::async_trait]
impl ExecutionCapacity for LocalExecutionCapacity {
    fn starts_paused(&self) -> bool {
        self.paused()
    }
    async fn reserve(
        &self,
        request: CapacityRequest,
        policy: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.try_grant(&request, policy)? {
                return Ok(CapacityLease::hold(Charge {
                    authority: self.0.clone(),
                    request,
                }));
            }
            match policy {
                ReservationPolicy::TryNow(_) => return Err(CapacityError::Exhausted),
                ReservationPolicy::Wait(None) => changed.await,
                ReservationPolicy::Wait(Some(at)) => {
                    tokio::select! {
                        () = changed => {},
                        () = tokio::time::sleep_until(at) => {},
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
