//! A flight belongs to one deployment authority and exact publication
//! condition. Admission, last-waiter cancellation and commit are serialized.
use super::{DeploymentLifecycle, LifecycleError};
use crate::execution_engine::preparation::{
    CaptureDiagnostic, Lookup, PreparationArtifacts, PreparationResult, TemplatePreparation,
};
use isoplane_contracts::{
    capacity::ExecutionCapacity,
    identity::{RegistrationId, Revision, RuntimeVersion},
    lifecycle::{
        ApplicationLifecycle, DrainReport, PublicationCondition, RegistrationSource,
        RevisionRegistration, TemplateReference,
    },
};
use parking_lot::Mutex;
use std::{collections::HashMap, sync::Arc, time::Instant};
use tokio::sync::watch;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

struct Preparations {
    templates: TemplatePreparation,
    active: Mutex<HashMap<PublicationCondition, Arc<Attempt>>>,
    tasks: TaskTracker,
}

#[derive(Default)]
struct Interest {
    waiters: usize,
    publishing: bool,
}

struct Attempt {
    interest: Mutex<Interest>,
    cancel: CancellationToken,
    outcome: watch::Sender<Option<PreparationResult>>,
}

impl Attempt {
    fn commit(&self) -> bool {
        let mut state = self.interest.lock();
        if state.waiters == 0 || self.cancel.is_cancelled() {
            return false;
        }
        state.publishing = true;
        true
    }
}

struct Waiter(Arc<Attempt>);

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut state = self.0.interest.lock();
        state.waiters -= 1;
        if state.waiters == 0 && !state.publishing {
            self.0.cancel.cancel();
        }
    }
}

impl Waiter {
    async fn wait(self) -> PreparationResult {
        let mut results = self.0.outcome.subscribe();
        loop {
            if let Some(result) = results.borrow_and_update().clone() {
                return result;
            }
            results
                .changed()
                .await
                .map_err(|_| LifecycleError::Unavailable)?;
        }
    }
}

/// Dropping the elected task, even on unwind, releases its key and wakes
/// waiters. A cancelled initializer cannot race another copy during cleanup.
struct Election {
    owner: Arc<DeploymentLifecycle<Preparations>>,
    key: PublicationCondition,
    attempt: Arc<Attempt>,
    result: Option<PreparationResult>,
}

impl Election {
    async fn run(mut self) {
        let preparation = &self.owner.scope.templates;
        let attempt = &self.attempt;
        self.result = Some(
            preparation
                .prepare(&self.key, attempt.cancel.clone(), || attempt.commit())
                .await,
        );
    }
}

impl Drop for Election {
    fn drop(&mut self) {
        let mut active = self.owner.scope.active.lock();
        active.remove(&self.key);
        self.attempt.outcome.send_replace(Some(
            self.result
                .take()
                .unwrap_or(Err(LifecycleError::Unavailable.into())),
        ));
    }
}

impl DeploymentLifecycle<Preparations> {
    async fn prepare(
        self: &Arc<Self>,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> PreparationResult {
        let candidate = self
            .shutdown
            .run_until_cancelled(self.scope.templates.lookup(revision, runtime))
            .await
            .ok_or(LifecycleError::Stopped)?;
        let (waiter, leader) = {
            let mut active = self.scope.active.lock();
            let key = match self.while_running(candidate)? {
                Lookup::Ready(report) => return Ok(*report),
                Lookup::Required(condition) => *condition,
            };
            if let Some(attempt) = active.get(&key) {
                let mut state = attempt.interest.lock();
                if attempt.cancel.is_cancelled() {
                    return Err(LifecycleError::Stopped.into());
                }
                state.waiters += 1;
                (Waiter(attempt.clone()), None)
            } else {
                let attempt = Arc::new(Attempt {
                    interest: Mutex::new(Interest {
                        waiters: 1,
                        publishing: false,
                    }),
                    cancel: self.shutdown.child_token(),
                    outcome: watch::channel(None).0,
                });
                active.insert(key.clone(), attempt.clone());
                let election = Election {
                    owner: self.clone(),
                    key,
                    attempt: attempt.clone(),
                    result: None,
                };
                let task = self.scope.tasks.track_future(election.run());
                (Waiter(attempt), Some(task))
            }
        };
        if let Some(task) = leader {
            tokio::spawn(task);
        }
        waiter.wait().await
    }
}

/// The producer's lifecycle capability cannot acquire an execution target.
/// Its private diagnostic can be shown to the operator who supplied the input.
pub struct PreparationAccess {
    lifecycle: Arc<DeploymentLifecycle<Preparations>>,
}

impl PreparationAccess {
    pub(in crate::execution_engine) fn new(
        capacity: Arc<dyn ExecutionCapacity>,
        images: Arc<PreparationArtifacts>,
        connections: Arc<isoplane_sandbox::wasm_sandbox::PreparationConnections>,
        stop: &CancellationToken,
    ) -> Self {
        Self {
            lifecycle: Arc::new(DeploymentLifecycle {
                shutdown: stop.child_token(),
                scope: Preparations {
                    templates: TemplatePreparation::new(images, capacity, connections),
                    active: Default::default(),
                    tasks: TaskTracker::new(),
                },
            }),
        }
    }

    fn stop(&self) {
        self.lifecycle.shutdown.cancel();
        // Serialize closing the tracker with the last election that
        // observed a live producer. A publication owns no stop signal.
        let _active = self.lifecycle.scope.active.lock();
        self.lifecycle.scope.tasks.close();
    }

    /// Wait through publication even after the caller stops waiting for a result.
    pub async fn close(&self) {
        self.stop();
        self.lifecycle.scope.tasks.wait().await;
    }
}

impl Drop for PreparationAccess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[async_trait::async_trait]
impl ApplicationLifecycle<CaptureDiagnostic> for PreparationAccess {
    async fn prepare(&self, revision: &Revision, runtime: &RuntimeVersion) -> PreparationResult {
        let result = self.lifecycle.prepare(revision, runtime).await;
        if self.lifecycle.shutdown.is_cancelled() {
            self.close().await;
        }
        result
    }

    async fn register(
        &self,
        _: &Revision,
        _: TemplateReference,
        _: RegistrationSource,
    ) -> Result<RevisionRegistration, LifecycleError> {
        Err(LifecycleError::Denied)
    }
    async fn check_ready(&self, _: &RegistrationId, _: Instant) -> Result<(), LifecycleError> {
        Err(LifecycleError::Denied)
    }
    async fn drain(&self, _: &RegistrationId, _: Instant) -> Result<DrainReport, LifecycleError> {
        Err(LifecycleError::Denied)
    }
}

#[cfg(test)]
mod tests;
