//! Per-generation restore and publication fence. The engine owns restoration.
//! Only the publication task can claim and record the durable decision.
use std::sync::Arc;

use isoplane_contracts::{
    identity::RegistrationId,
    lifecycle::{FirstUseDecision, LifecycleError, RegistrationRole, SelectionDecision},
};
use tokio::sync::watch;

use super::state::{PlacementError, RegistrationMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Pending,
    Restoring,
    AwaitingDecision,
    Committing,
    Ready(SelectionDecision),
    Rejected(LifecycleError),
}

pub(super) struct FirstActivation {
    registration: RegistrationId,
    phase: watch::Sender<Phase>,
}

/// Own the only outstanding private restore. A capacity refusal, abandoned
/// turn or pre-entry cancellation gives the permit back to the next start.
pub(super) struct RestorePermit(Arc<FirstActivation>);

pub(super) enum RestoreResult {
    Restored,
    Failed,
}

struct DecisionOwner(Arc<FirstActivation>);

impl FirstActivation {
    /// Issue the decision channel together with the gate. A retry can
    /// observe this registration, but cannot create a second channel.
    pub(super) fn open(
        registration: RegistrationId,
        mode: RegistrationMode,
    ) -> (Arc<Self>, RegistrationRole) {
        let candidate = mode == RegistrationMode::Candidate;
        let initial = if candidate {
            Phase::Pending
        } else {
            Phase::Ready(SelectionDecision::Selected)
        };
        let gate = Arc::new(Self {
            registration,
            phase: watch::Sender::new(initial),
        });
        let role = if candidate {
            RegistrationRole::Candidate(Box::new(DecisionOwner(gate.clone())))
        } else {
            RegistrationRole::Selected
        };
        (gate, role)
    }

    fn replace(&self, from: Phase, to: Phase) -> bool {
        self.phase.send_if_modified(|current| {
            if *current != from {
                return false;
            }
            *current = to;
            true
        })
    }

    /// Check before requesting a worker. A confirmed registration has no
    /// first-use cost beyond observing the current state.
    pub(super) async fn begin(self: &Arc<Self>) -> Result<Option<RestorePermit>, PlacementError> {
        if matches!(*self.phase.borrow(), Phase::Ready(_)) {
            return Ok(None);
        }
        let mut changed = self.phase.subscribe();
        loop {
            let phase = *changed.borrow_and_update();
            match phase {
                Phase::Pending => {
                    if self.replace(Phase::Pending, Phase::Restoring) {
                        return Ok(Some(RestorePermit(self.clone())));
                    }
                }
                Phase::Ready(_) => return Ok(None),
                Phase::Rejected(error) => return Err(PlacementError::Selection(error)),
                _ => changed
                    .changed()
                    .await
                    .map_err(|_| PlacementError::Stopped)?,
            }
        }
    }

    /// A possibly visible selection belongs to the publisher until
    /// reconciliation. Withdrawal cannot infer a rollback during that write.
    pub(super) fn withdraw(&self) {
        self.phase.send_if_modified(|current| {
            if matches!(
                current,
                Phase::Pending | Phase::Restoring | Phase::AwaitingDecision
            ) {
                *current = Phase::Rejected(LifecycleError::Stale);
                return true;
            }
            false
        });
    }

    pub(super) fn rejected(&self) -> bool {
        matches!(*self.phase.borrow(), Phase::Rejected(_))
    }
    pub(super) fn committing(&self) -> bool {
        *self.phase.borrow() == Phase::Committing
    }

    pub(super) async fn fence(&self) {
        self.withdraw();
        let mut changed = self.phase.subscribe();
        while *changed.borrow_and_update() == Phase::Committing {
            if changed.changed().await.is_err() {
                break;
            }
        }
    }

    /// A completed restore belongs to this generation, independently of
    /// the client that caused it. The worker never waits for selection.
    pub(super) fn complete(
        &self,
        permit: RestorePermit,
        result: RestoreResult,
    ) -> Result<(), PlacementError> {
        if self.registration != permit.0.registration {
            return Err(PlacementError::Stale);
        }
        let next = match result {
            RestoreResult::Restored => Phase::AwaitingDecision,
            RestoreResult::Failed => Phase::Rejected(LifecycleError::Verification),
        };
        self.replace(Phase::Restoring, next)
            .then_some(())
            .ok_or(PlacementError::Selection(LifecycleError::Stale))
    }
}

#[async_trait::async_trait]
impl FirstUseDecision for DecisionOwner {
    /// Claim the right to commit under the same fence as withdrawal.
    async fn first_use(&mut self) -> Result<(), LifecycleError> {
        let mut changed = self.0.phase.subscribe();
        loop {
            let phase = *changed.borrow_and_update();
            match phase {
                Phase::AwaitingDecision => {
                    if self.0.replace(Phase::AwaitingDecision, Phase::Committing) {
                        return Ok(());
                    }
                }
                Phase::Committing => return Ok(()),
                Phase::Ready(_) => return Err(LifecycleError::Stale),
                Phase::Rejected(error) => return Err(error),
                _ => changed
                    .changed()
                    .await
                    .map_err(|_| LifecycleError::Stopped)?,
            }
        }
    }

    fn confirm(&mut self, decision: SelectionDecision) -> Result<(), LifecycleError> {
        let target = match decision {
            SelectionDecision::Rejected => Phase::Rejected(LifecycleError::Verification),
            selected => Phase::Ready(selected),
        };
        if self.0.replace(Phase::Committing, target) || *self.0.phase.borrow() == target {
            Ok(())
        } else {
            Err(LifecycleError::Stale)
        }
    }

    fn abandon(&mut self) -> bool {
        self.0.withdraw();
        self.0.rejected()
    }
}

impl Drop for RestorePermit {
    fn drop(&mut self) {
        let next = if std::thread::panicking() {
            Phase::Rejected(LifecycleError::Verification)
        } else {
            Phase::Pending
        };
        self.0.replace(Phase::Restoring, next);
    }
}
