//! Per-generation restore and publication fence. The engine owns restoration.
//! Only the publication task can claim and record the durable decision.
use std::sync::Arc;

use isoplane_contracts::identity::RegistrationId;
use isoplane_contracts::lifecycle::{
    FirstUseDecision, LifecycleError, RegistrationRole, SelectionDecision,
};
use tokio::sync::watch;

use crate::execution_engine::state::{PlacementError, RegistrationMode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Pending,
    Restoring,
    AwaitingDecision,
    Committing,
    Ready(SelectionDecision),
    Rejected,
    Failed(LifecycleError),
}

pub(super) struct FirstActivation {
    generation: RegistrationId,
    mode: RegistrationMode,
    phase: watch::Sender<Phase>,
}

/// Own the only outstanding private restore. A capacity refusal, abandoned
/// turn or pre-entry cancellation gives the permit back to the next start.
pub(super) struct RestorePermit(Arc<FirstActivation>);

struct DecisionOwner(Arc<FirstActivation>);

impl FirstActivation {
    /// Issue the decision channel together with the gate. A retry can
    /// observe this registration, but cannot create a second channel.
    pub(super) fn open(
        generation: RegistrationId,
        mode: RegistrationMode,
    ) -> (Arc<Self>, RegistrationRole) {
        let candidate = mode == RegistrationMode::Candidate;
        let initial = if candidate {
            Phase::Pending
        } else {
            Phase::Ready(SelectionDecision::Selected)
        };
        let gate = Arc::new(Self {
            generation,
            mode,
            phase: watch::Sender::new(initial),
        });
        let role = if candidate {
            RegistrationRole::Candidate(Box::new(DecisionOwner(gate.clone())))
        } else {
            RegistrationRole::Selected
        };
        (gate, role)
    }

    /// Retrying a candidate can only observe the original decision.
    /// A rejected gate cannot be reused even with an identical template.
    pub(super) fn observe(
        &self,
        mode: RegistrationMode,
    ) -> Result<RegistrationRole, LifecycleError> {
        #[cfg(feature = "local-debug")]
        if self.mode == RegistrationMode::Debug {
            return Err(LifecycleError::Denied);
        }
        if self.mode != mode || self.rejected() {
            return Err(LifecycleError::Stale);
        }
        Ok(if mode == RegistrationMode::Candidate {
            RegistrationRole::Observer
        } else {
            RegistrationRole::Selected
        })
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
                Phase::Rejected => {
                    return Err(PlacementError::Selection(LifecycleError::Verification))
                }
                Phase::Failed(error) => return Err(PlacementError::Selection(error)),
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
                *current = Phase::Failed(LifecycleError::Stale);
                return true;
            }
            false
        });
    }

    fn rejected(&self) -> bool {
        matches!(*self.phase.borrow(), Phase::Rejected | Phase::Failed(_))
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
}

impl RestorePermit {
    /// Report a completed restore to the same registration that granted it.
    /// Capacity misses are retryable. Failed verification retires the candidate.
    pub(super) fn restore<T>(
        self,
        generation: RegistrationId,
        restore: impl FnOnce() -> Result<T, PlacementError>,
    ) -> Result<T, PlacementError> {
        if self.0.generation != generation {
            return Err(PlacementError::Stale);
        }
        let result = restore();
        let next = match &result {
            Ok(_) => Phase::AwaitingDecision,
            Err(PlacementError::Activation(_)) => Phase::Failed(LifecycleError::Verification),
            Err(_) => return result,
        };
        if self.0.replace(Phase::Restoring, next) {
            result
        } else {
            Err(PlacementError::Selection(LifecycleError::Stale))
        }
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
                Phase::Ready(_) | Phase::Rejected => return Err(LifecycleError::Stale),
                Phase::Failed(error) => return Err(error),
                _ => changed
                    .changed()
                    .await
                    .map_err(|_| LifecycleError::Stopped)?,
            }
        }
    }

    fn confirm(&mut self, decision: SelectionDecision) -> Result<(), LifecycleError> {
        let target = match decision {
            SelectionDecision::Rejected => Phase::Rejected,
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
            Phase::Failed(LifecycleError::Verification)
        } else {
            Phase::Pending
        };
        self.0.replace(Phase::Restoring, next);
    }
}
