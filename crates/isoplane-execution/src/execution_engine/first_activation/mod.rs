//! Per-generation restore and publication fence. The engine owns restoration.
//! Only the publication task can claim and record the durable decision.
use std::sync::Arc;

use isoplane_contracts::lifecycle::{LifecycleError, SelectionDecision};
use tokio::sync::watch;

use super::state::PlacementError;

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
    phase: watch::Sender<Phase>,
}

/// Own the only outstanding private restore. A capacity refusal, abandoned
/// turn or pre-entry cancellation gives the permit back to the next start.
pub(super) struct RestorePermit(Arc<FirstActivation>);

pub(super) enum RestoreResult {
    Restored,
    Failed,
}

impl FirstActivation {
    pub(super) fn open(candidate: bool) -> Arc<Self> {
        let initial = if candidate {
            Phase::Pending
        } else {
            Phase::Ready(SelectionDecision::Selected)
        };
        Arc::new(Self {
            phase: watch::Sender::new(initial),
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
                Phase::Rejected(error) => return Err(PlacementError::Selection(error)),
                _ => changed
                    .changed()
                    .await
                    .map_err(|_| PlacementError::Stopped)?,
            }
        }
    }

    /// Claim the right to commit under the same fence as withdrawal.
    pub(super) async fn first_use(&self) -> Result<(), LifecycleError> {
        let mut changed = self.phase.subscribe();
        loop {
            let phase = *changed.borrow_and_update();
            match phase {
                Phase::AwaitingDecision => {
                    if self.replace(Phase::AwaitingDecision, Phase::Committing) {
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

    pub(super) fn confirm(&self, decision: SelectionDecision) -> Result<(), LifecycleError> {
        let target = match decision {
            SelectionDecision::Rejected => Phase::Rejected(LifecycleError::Verification),
            selected => Phase::Ready(selected),
        };
        if self.replace(Phase::Committing, target) || *self.phase.borrow() == target {
            Ok(())
        } else {
            Err(LifecycleError::Stale)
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
        self: &Arc<Self>,
        permit: RestorePermit,
        result: RestoreResult,
    ) -> Result<(), PlacementError> {
        if !Arc::ptr_eq(self, &permit.0) {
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
