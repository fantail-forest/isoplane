use super::*;
use isoplane_contracts::capacity::{CapacityError, CapacityRequest, ReservationPolicy, WorkClass};
use isoplane_contracts::identity::LocalTarget;
use isoplane_contracts::lifecycle::{
    DrainReport, RegistrationEndpoint, ReuseHold, SelectionDecision,
};

/// Cloning a publication handle keeps the backing alive, without granting
/// access to scheduling, storage or any other registration.
struct Endpoint {
    entry: Arc<Registration>,
    engine: Weak<ExecutionEngine>,
}

impl Registration {
    pub(super) fn target(self: &Arc<Self>, tier: CodeTier) -> LocalTarget {
        let registration = Arc::downgrade(self);
        self.authority.publish(
            self.lease.owner.clone(),
            self.lease.reference.revision.clone(),
            tier,
            move || {
                let entry = registration.upgrade()?;
                let pin = entry.pins.subscribe();
                if entry.closed.load(Ordering::Acquire) {
                    return None;
                }
                Some(Arc::new((entry, pin)))
            },
        )
    }

    pub(super) fn handle(
        self: &Arc<Self>,
        engine: &Arc<ExecutionEngine>,
        can_decide: bool,
    ) -> RevisionRegistration {
        use isoplane_contracts::lifecycle::RegistrationRole;
        let role = if can_decide {
            RegistrationRole::Candidate
        } else if self.candidate {
            RegistrationRole::Observer
        } else {
            RegistrationRole::Selected
        };
        RevisionRegistration::new(
            self.target(self.lease.tier),
            self.lease.reference.clone(),
            Arc::new(Endpoint {
                entry: self.clone(),
                engine: Arc::downgrade(engine),
            }),
            role,
        )
    }

    pub(super) fn close(&self) {
        let mut hold = self.reuse.lock();
        self.closed.store(true, Ordering::Release);
        self.first.withdraw();
        *hold = None;
    }

    fn remaining(&self) -> DrainReport {
        DrainReport {
            pins: self.pins.receiver_count(),
            work: self.work.receiver_count(),
            decision_pending: self.first.committing(),
        }
    }
}

#[async_trait::async_trait]
impl RegistrationEndpoint for Endpoint {
    fn matches_policy(&self, policy: &isoplane_contracts::config::AppManifest) -> bool {
        &self.entry.lease.policy == policy
    }
    async fn first_use(&self) -> Result<(), LifecycleError> {
        self.entry.first.first_use().await
    }
    fn confirm(&self, decision: SelectionDecision) -> Result<(), LifecycleError> {
        self.entry.first.confirm(decision)
    }
    fn abandon(&self) {
        self.entry.first.withdraw();
        if self.entry.first.rejected() {
            self.retire();
        }
    }
    fn retire(&self) {
        if let Some(engine) = self.engine.upgrade() {
            engine.retire_generation(&self.entry);
        }
    }

    fn hold_reuse(&self, successor: RegistrationId) -> Result<ReuseHold, LifecycleError> {
        let engine = self.engine.upgrade().ok_or(LifecycleError::Stopped)?;
        if engine.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        let entry = self.entry.clone();
        let mut hold = entry.reuse.lock();
        if entry.closed.load(Ordering::Acquire) || entry.authority.id() == successor {
            return Err(LifecycleError::Stale);
        }
        if *hold == Some(successor) {
            return Err(LifecycleError::Stale);
        }
        *hold = Some(successor);
        engine.instances.retire(&entry);
        drop(hold);
        let engine = self.engine.clone();
        Ok(ReuseHold::new(move |decision| {
            let mut current = entry.reuse.lock();
            if *current != Some(successor) {
                return;
            }
            if decision == SelectionDecision::Rejected {
                *current = None;
                entry.pool.resume();
            } else {
                // Prevent another hold from being issued between accepting
                // the successor and removing this entry from the index.
                entry.closed.store(true, Ordering::Release);
                drop(current);
                if let Some(engine) = engine.upgrade() {
                    engine.retire_generation(&entry);
                }
            }
        }))
    }
}

impl ExecutionEngine {
    fn generation(&self, generation: &RegistrationId) -> Option<Arc<Registration>> {
        self.lifecycle
            .generations
            .read()
            .get(generation)
            .and_then(Weak::upgrade)
    }

    fn retire_generation(&self, entry: &Arc<Registration>) {
        let mut modules = self.lifecycle.modules.write();
        let revision = entry.lease.image.module();
        if modules
            .get(revision)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            modules.remove(revision);
            entry.close();
            drop(modules);
            self.instances.retire(entry);
        }
    }

    /// Close issuance before observing the deadline. An existing dispatch
    /// right may become accepted work, so always wait for pins first.
    pub(super) async fn drain_generation(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<DrainReport, LifecycleError> {
        let Some(entry) = self.generation(generation) else {
            return Ok(DrainReport::default());
        };
        self.retire_generation(&entry);
        let wait = async {
            entry.first.fence().await;
            entry.pins.closed().await;
            entry.work.closed().await;
        };
        if Instant::now() < deadline {
            let _ = tokio::time::timeout_at(deadline.into(), wait).await;
        }
        let report = entry.remaining();
        if !report.is_empty() {
            return Err(LifecycleError::TimedOut(report));
        }
        Ok(report)
    }

    /// Check one private restore. The result is never used for a request or
    /// for selecting a deployment. A failed probe cannot poison first use.
    pub(super) async fn probe(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<(), LifecycleError> {
        let validate = || {
            if self.shutdown.load(Ordering::Acquire) {
                return Err(LifecycleError::Stopped);
            }
            let entry = self.generation(generation).ok_or(LifecycleError::Stale)?;
            if entry.closed.load(Ordering::Acquire) {
                return Err(LifecycleError::Stale);
            }
            if Instant::now() >= deadline {
                return Err(LifecycleError::Unavailable);
            }
            Ok(entry)
        };
        let entry = validate()?;
        let pin = entry.work.subscribe();
        validate()?;
        let expires = Some(deadline.into());
        let request = CapacityRequest::WorkerTurn {
            revision: entry.lease.image.module().clone(),
            work: WorkClass::Readiness(*generation),
        };
        let worker = self
            .capacity
            .reserve(request, ReservationPolicy::TryNow(expires))
            .await
            .map_err(|e| match e {
                CapacityError::Stopped => LifecycleError::Stopped,
                _ => LifecycleError::Unavailable,
            })?;
        validate()?;
        let result = self
            .instances
            .restore_private(self, &entry, expires)
            .map(drop);
        drop(worker);
        drop(pin);
        validate()?;
        result.map_err(|e| match e {
            PlacementError::Activation(_) => LifecycleError::Verification,
            PlacementError::Stopped => LifecycleError::Stopped,
            _ => LifecycleError::Unavailable,
        })
    }
}
