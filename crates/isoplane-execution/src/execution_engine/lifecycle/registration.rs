use std::sync::{atomic::Ordering, Arc, Weak};

use isoplane_contracts::{
    identity::{CodeTier, RegistrationId, RegistrationTarget},
    lifecycle::{
        DrainReport, LifecycleError, RegistrationEndpoint, ReuseHold, RevisionRegistration,
        SelectionDecision,
    },
};

use super::{DeploymentLifecycle, Registration, RegistrationMode};

/// Cloning a publication handle keeps the backing alive, without granting
/// access to scheduling, storage or any other registration.
struct Endpoint {
    entry: Arc<Registration>,
    lifecycle: Weak<DeploymentLifecycle>,
}

impl Registration {
    pub(in crate::execution_engine) fn target(
        self: &Arc<Self>,
        tier: CodeTier,
    ) -> RegistrationTarget {
        let registration = Arc::downgrade(self);
        self.authority.publish(
            self.tenant().to_owned(),
            self.revision().clone(),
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
        lifecycle: &Arc<DeploymentLifecycle>,
        can_decide: bool,
    ) -> RevisionRegistration {
        use isoplane_contracts::lifecycle::RegistrationRole;
        let role = if can_decide {
            RegistrationRole::Candidate
        } else if self.mode == RegistrationMode::Candidate {
            RegistrationRole::Observer
        } else {
            RegistrationRole::Selected
        };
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

#[async_trait::async_trait]
impl RegistrationEndpoint for Endpoint {
    fn matches_policy(&self, policy: &isoplane_contracts::config::AppManifest) -> bool {
        self.entry.generation.matches_policy(policy)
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
        if let Some(lifecycle) = self.lifecycle.upgrade() {
            lifecycle.retire_generation(&self.entry);
        }
    }

    fn hold_reuse(&self, successor: RegistrationId) -> Result<ReuseHold, LifecycleError> {
        let lifecycle = self.lifecycle.upgrade().ok_or(LifecycleError::Stopped)?;
        let retire = self.lifecycle.clone();
        lifecycle
            .serving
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
        self.serving
            .issued
            .read()
            .get(generation)
            .and_then(Weak::upgrade)
    }

    pub(super) fn retire_generation(&self, entry: &Arc<Registration>) {
        let mut modules = self.serving.current.write();
        let revision = entry.revision();
        if modules
            .get(revision)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            modules.remove(revision);
            entry.close();
            drop(modules);
            self.serving.instances.retire(entry);
        }
    }
}
