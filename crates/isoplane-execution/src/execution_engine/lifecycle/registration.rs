use std::sync::{atomic::Ordering, Arc, Weak};

use isoplane_contracts::{
    identity::{CodeTier, RegistrationId, RegistrationTarget},
    lifecycle::{
        DrainReport, LifecycleError, RegistrationEndpoint, RegistrationRole, ReuseHold,
        RevisionRegistration,
    },
};

use super::{DeploymentLifecycle, Registration};

/// Cloning a publication handle keeps the backing alive, without granting
/// access to scheduling, storage or any other registration.
struct Endpoint {
    entry: Arc<Registration>,
    lifecycle: Weak<DeploymentLifecycle>,
}

/// A retained task can join work on its own generation. Keeping the
/// source on an idle store does not keep the store's pool alive.
pub(in crate::execution_engine) struct WorkSource(Weak<Registration>);

/// Work can outlive removal from the pool and the current map. A
/// repeated drain must still find the charge and its exact generation.
#[must_use = "release the lease only after settling the work"]
pub(in crate::execution_engine) struct WorkLease {
    _work: tokio::sync::watch::Receiver<()>,
    _owner: Arc<Registration>,
}

impl WorkLease {
    pub(in crate::execution_engine) fn new(owner: Arc<Registration>) -> Self {
        Self {
            _work: owner.work.subscribe(),
            _owner: owner,
        }
    }
}

impl WorkSource {
    pub(in crate::execution_engine) fn join(&self) -> Option<WorkLease> {
        self.0.upgrade().map(WorkLease::new)
    }
}

impl Registration {
    pub(in crate::execution_engine) fn work_source(self: &Arc<Self>) -> WorkSource {
        WorkSource(Arc::downgrade(self))
    }

    pub(in crate::execution_engine) fn target(
        self: &Arc<Self>,
        tier: CodeTier,
    ) -> RegistrationTarget {
        let registration = Arc::downgrade(self);
        self.authority.publish(tier, move || {
            let entry = registration.upgrade()?;
            let pin = entry.pins.subscribe();
            if entry.closed.load(Ordering::Acquire) {
                return None;
            }
            Some(Arc::new((entry, pin)))
        })
    }

    pub(super) fn handle(
        self: &Arc<Self>,
        lifecycle: &Arc<DeploymentLifecycle>,
        role: RegistrationRole,
    ) -> RevisionRegistration {
        RevisionRegistration::new(
            self.target(self.generation.tier()),
            self.generation.template().clone(),
            Arc::new(Endpoint {
                entry: self.clone(),
                lifecycle: Arc::downgrade(lifecycle),
            }),
            role,
        )
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.first.withdraw();
        self.generation.close_holds();
    }

    pub(in crate::execution_engine) async fn fence(&self) {
        self.first.fence().await;
        self.pins.closed().await;
        self.work.closed().await;
    }

    pub(in crate::execution_engine) fn close_issuance(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(in crate::execution_engine) fn remaining(&self) -> DrainReport {
        DrainReport {
            pins: self.pins.receiver_count(),
            work: self.work.receiver_count(),
            decision_pending: self.first.committing(),
        }
    }
}

impl RegistrationEndpoint for Endpoint {
    fn matches_policy(&self, policy: &isoplane_contracts::config::AppManifest) -> bool {
        self.entry.generation.matches_policy(policy)
    }
    fn retire(&self) {
        if let Some(lifecycle) = self.lifecycle.upgrade() {
            lifecycle.retire_generation(&self.entry);
        }
    }

    fn hold_reuse(&self, successor: RegistrationId) -> Result<ReuseHold, LifecycleError> {
        let lifecycle = self.lifecycle.upgrade().ok_or(LifecycleError::Stopped)?;
        let retire = self.lifecycle.clone();
        lifecycle
            .scope
            .instances
            .hold_reuse(self.entry.clone(), successor, move |entry| {
                if let Some(lifecycle) = retire.upgrade() {
                    lifecycle.retire_generation(entry);
                }
            })
    }
}

impl DeploymentLifecycle {
    pub(super) fn generation(&self, generation: &RegistrationId) -> Option<Arc<Registration>> {
        self.scope
            .issued
            .read()
            .get(generation)
            .and_then(Weak::upgrade)
    }

    pub(super) fn retire_generation(&self, entry: &Arc<Registration>) {
        let mut registrations = self.scope.current.write();
        let revision = entry.revision();
        if registrations
            .get(revision)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            registrations.remove(revision);
            entry.close();
            drop(registrations);
            self.scope.instances.retire(entry);
        }
    }
}
