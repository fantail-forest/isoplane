//! A flight belongs to one deployment authority and exact publication
//! condition. Admission, last-waiter cancellation and commit are serialized.
use super::{DeploymentLifecycle, LifecycleError};
use crate::execution_engine::preparation::{Lookup, PreparationArtifacts, TemplatePreparation};
use isoplane_contracts::{
    capacity::ExecutionCapacity,
    identity::{RegistrationId, Revision, RuntimeVersion},
    lifecycle::{
        ApplicationLifecycle, DrainReport, PreparationFailure, PreparationReport,
        PublicationCondition, RegistrationSource, RevisionRegistration, TemplateReference,
    },
};
use parking_lot::Mutex;
use std::time::Instant;
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
};
use tokio::sync::watch;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

type ResultOfAttempt = Result<PreparationReport, PreparationFailure>;

#[derive(Default)]
pub(super) struct Preparations {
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
    outcome: watch::Sender<Option<ResultOfAttempt>>,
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

    fn stop(&self) {
        if !self.interest.lock().publishing {
            self.cancel.cancel();
        }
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
    async fn wait(self) -> ResultOfAttempt {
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
    owner: Arc<Preparations>,
    key: PublicationCondition,
    attempt: Arc<Attempt>,
    result: Option<ResultOfAttempt>,
}

impl Drop for Election {
    fn drop(&mut self) {
        let mut active = self.owner.active.lock();
        active.remove(&self.key);
        self.attempt.outcome.send_replace(Some(
            self.result
                .take()
                .unwrap_or(Err(LifecycleError::Unavailable.into())),
        ));
    }
}

impl<S> DeploymentLifecycle<S> {
    pub(in crate::execution_engine) async fn prepare(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> ResultOfAttempt {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped.into());
        }
        let candidate = self.templates.lookup(revision, runtime).await?;
        let (waiter, leader) = {
            let mut active = self.attempts.active.lock();
            if self.shutdown.load(Ordering::Acquire) {
                return Err(LifecycleError::Stopped.into());
            }
            let key = match candidate {
                Lookup::Ready(report) => return Ok(*report),
                Lookup::Inputs(inputs) => inputs.condition,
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
                    cancel: CancellationToken::new(),
                    outcome: watch::channel(None).0,
                });
                active.insert(key.clone(), attempt.clone());
                let election = Election {
                    owner: self.attempts.clone(),
                    key,
                    attempt: attempt.clone(),
                    result: None,
                };
                (
                    Waiter(attempt),
                    Some((election, self.attempts.tasks.token())),
                )
            }
        };
        if let Some((mut election, token)) = leader {
            let templates = self.templates.clone();
            tokio::spawn(async move {
                let _cleanup = token;
                let shared = &election.attempt;
                election.result = Some(
                    templates
                        .prepare(&election.key, shared.cancel.clone(), || shared.commit())
                        .await,
                );
                drop(election);
            });
        }
        waiter.wait().await
    }
}

/// The producer's lifecycle capability cannot acquire an execution target.
/// Its private diagnostic can be shown to the operator who supplied the input.
pub struct PreparationAccess {
    lifecycle: DeploymentLifecycle<()>,
}

impl PreparationAccess {
    pub(in crate::execution_engine) fn new(
        capacity: Arc<dyn ExecutionCapacity>,
        images: Arc<PreparationArtifacts>,
    ) -> Self {
        Self {
            lifecycle: DeploymentLifecycle {
                templates: Arc::new(TemplatePreparation::producer(images, capacity)),
                attempts: Default::default(),
                shutdown: Default::default(),
                serving: (),
            },
        }
    }

    pub fn diagnostic(
        &self,
        revision: &Revision,
    ) -> Option<Arc<isoplane_sandbox::wasm_sandbox::api::CaptureError>> {
        self.lifecycle.templates.diagnostic(revision)
    }

    fn stop(&self) {
        self.lifecycle.shutdown.store(true, Ordering::Release);
        let active = self.lifecycle.attempts.active.lock();
        for attempt in active.values() {
            attempt.stop();
        }
        self.lifecycle.attempts.tasks.close();
    }

    /// Wait through publication even after the caller stops waiting for a result.
    pub async fn close(&self) {
        self.stop();
        self.lifecycle.attempts.tasks.wait().await;
    }
}

impl Drop for PreparationAccess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[async_trait::async_trait]
impl ApplicationLifecycle for PreparationAccess {
    async fn prepare(&self, revision: &Revision, runtime: &RuntimeVersion) -> ResultOfAttempt {
        self.lifecycle.prepare(revision, runtime).await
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
