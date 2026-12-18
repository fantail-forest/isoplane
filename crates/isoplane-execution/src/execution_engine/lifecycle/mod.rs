//! Generation-specific registration, probing, reuse and retirement.
mod attempts;
#[cfg(feature = "local-debug")]
mod debug;
#[cfg(feature = "local-debug")]
pub use debug::DebugRegistration;

impl RegistrationMode {
    fn backstop(self) -> Option<u32> {
        match self {
            Self::Candidate | Self::Selected => None,
            #[cfg(feature = "local-debug")]
            Self::Debug => Some(DEBUG_BUDGET_MS),
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
mod fixtures;
mod registration;
pub use attempts::PreparationAccess;
mod service;
#[cfg(test)]
mod tests;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
};

use isoplane_contracts::{
    identity::{RegistrationId, Revision},
    lifecycle::{LifecycleError, RevisionRegistration},
};
use parking_lot::{Mutex, RwLock};

use super::{
    accounting::{self, statistics::ExecutionMetrics, ApplicationUsage},
    first_activation,
    instances::{self, InstanceManager},
    preparation,
    state::{artifacts::ServingArtifacts, RegistrationMode},
};

#[cfg(feature = "local-debug")]
use isoplane_sandbox::wasm_sandbox::DEBUG_BUDGET_MS;

/// Immutable binding and issuance fence for a single generation. A
/// published target retains this binding through replacement or drain.
pub(super) struct Registration {
    generation: instances::GenerationPool,
    mode: RegistrationMode,
    first: Arc<super::first_activation::FirstActivation>,
    work: tokio::sync::watch::Sender<()>,
    accounting: Arc<accounting::GenerationAccounting>,
    authority: isoplane_contracts::identity::RegistrationAuthority,
    closed: AtomicBool,
    /// The fence closes issuance before waiting for the last right to leave.
    pins: tokio::sync::watch::Sender<()>,
}

impl Registration {
    pub(super) fn tenant(&self) -> &str {
        self.authority.tenant()
    }

    pub(super) fn revision(&self) -> &Revision {
        self.authority.identity().revision()
    }

    /// Drain closes issuance but preserves the identity on existing pins.
    pub(super) fn owns(&self, target: &isoplane_contracts::identity::LocalTarget) -> bool {
        Arc::ptr_eq(self.authority.identity(), target.identity())
    }

    pub(super) fn limits(&self) -> isoplane_contracts::config::Limits {
        self.generation.limits()
    }

    /// A debugger owns the whole guest for the lifetime of one request.
    pub(super) fn single_use(&self) -> bool {
        match self.mode {
            RegistrationMode::Candidate | RegistrationMode::Selected => false,
            #[cfg(feature = "local-debug")]
            RegistrationMode::Debug => true,
        }
    }

    pub(super) fn debug_backstop(&self) -> Option<u32> {
        self.mode.backstop()
    }

    pub(super) fn generation(&self) -> &instances::GenerationPool {
        &self.generation
    }

    pub(super) fn accounting(&self) -> Arc<accounting::GenerationAccounting> {
        self.accounting.clone()
    }

    pub(super) fn usage(&self) -> Arc<ApplicationUsage> {
        self.accounting.meters()
    }

    pub(super) fn id(&self) -> RegistrationId {
        self.authority.id()
    }
    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
    pub(super) fn retain_work(&self) -> tokio::sync::watch::Receiver<()> {
        self.work.subscribe()
    }
    pub(super) fn first_activation(&self) -> &Arc<first_activation::FirstActivation> {
        &self.first
    }

    #[cfg(test)]
    pub(super) fn work_count(&self) -> usize {
        self.work.receiver_count()
    }
}

pub(super) struct DeploymentLifecycle<S = Registrations> {
    shutdown: Arc<AtomicBool>,
    templates: Arc<preparation::TemplatePreparation>,
    attempts: Arc<attempts::Preparations>,
    serving: S,
}

/// Only the dedicated debugger constructor can select raw activation.
/// Backstops and worker counts configure execution, never authority.
pub(super) enum EngineSource {
    Registered(Arc<ServingArtifacts>),
    #[cfg(feature = "local-debug")]
    Debug,
    #[cfg(any(test, feature = "test-util"))]
    Isolated,
}

impl EngineSource {
    fn reader(&self) -> Option<&Arc<ServingArtifacts>> {
        match self {
            Self::Registered(images) => Some(images),
            #[cfg(feature = "local-debug")]
            Self::Debug => None,
            #[cfg(any(test, feature = "test-util"))]
            Self::Isolated => None,
        }
    }

    pub(super) fn debug_only(&self) -> bool {
        #[cfg(feature = "local-debug")]
        {
            matches!(self, Self::Debug)
        }
        #[cfg(not(feature = "local-debug"))]
        {
            false
        }
    }
}

pub(super) struct Registrations {
    source: EngineSource,
    instances: Arc<InstanceManager>,
    reports: accounting::ExecutionReports,
    metrics: Arc<ExecutionMetrics>,
    selection: Option<isoplane_contracts::lifecycle::SelectionVerifier>,
    register: Mutex<()>,
    current: RwLock<HashMap<Revision, Arc<Registration>>>,
    // Weak references keep an outstanding pin usable after withdrawal
    // without making this index an additional backing lease.
    issued: RwLock<HashMap<RegistrationId, Weak<Registration>>>,
}

impl DeploymentLifecycle {
    pub(super) fn new(
        instances: Arc<InstanceManager>,
        reports: accounting::ExecutionReports,
        metrics: Arc<ExecutionMetrics>,
        shutdown: Arc<AtomicBool>,
        source: EngineSource,
    ) -> Arc<Self> {
        let images = source.reader().cloned();
        let selection = images.as_ref().and_then(|provider| provider.verifier());
        Arc::new(Self {
            shutdown,
            templates: Arc::new(preparation::TemplatePreparation::Reader(images)),
            attempts: Default::default(),
            serving: Registrations {
                instances,
                reports,
                metrics,
                source,
                selection,
                register: Mutex::new(()),
                current: RwLock::default(),
                issued: RwLock::default(),
            },
        })
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn current(&self, revision: &Revision) -> Option<Arc<Registration>> {
        self.serving.current.read().get(revision).cloned()
    }

    /// Call only after workers stop. Retire each generation's pool without
    /// invalidating the completion fences for work still being accounted.
    pub(super) fn release_mappings(&self) {
        let published = std::mem::take(&mut *self.serving.current.write());
        for entry in published.into_values() {
            self.serving.instances.retire(&entry);
        }
    }

    fn publish_generation(
        self: &Arc<Self>,
        generation: instances::GenerationPool,
        mode: RegistrationMode,
    ) -> Result<RevisionRegistration, LifecycleError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        let tenant = generation.tenant();
        let module = generation.template().revision.clone();
        let authority = isoplane_contracts::identity::RegistrationAuthority::issue(
            tenant.to_owned(),
            module.clone(),
        )
        .ok_or(LifecycleError::Unavailable)?;
        let (first, role) = first_activation::FirstActivation::open(authority.id(), mode);
        let entry = Registration {
            mode,
            first,
            work: tokio::sync::watch::Sender::new(()),
            accounting: accounting::GenerationAccounting::new(
                &authority,
                self.serving.reports.clone(),
                self.serving.metrics.clone(),
            ),
            closed: std::sync::atomic::AtomicBool::new(false),
            pins: tokio::sync::watch::Sender::new(()),
            authority,
            generation,
        };
        if mode == RegistrationMode::Selected {
            self.serving.instances.prefetch(&entry)?;
        }
        let entry = Arc::new(entry);
        let handle = entry.handle(self, role);
        if let Some(previous) = self.install(module, entry)? {
            self.serving.instances.retire(&previous);
        }
        Ok(handle)
    }

    fn install(
        &self,
        revision: Revision,
        entry: Arc<Registration>,
    ) -> Result<Option<Arc<Registration>>, LifecycleError> {
        let mut modules = self.serving.current.write();
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        let mut generations = self.serving.issued.write();
        if generations.len() == generations.capacity() {
            generations.retain(|_, entry| entry.strong_count() != 0);
        }
        generations.insert(entry.authority.id(), Arc::downgrade(&entry));
        let previous = modules.insert(revision, entry);
        if let Some(previous) = &previous {
            previous.close();
        }
        Ok(previous)
    }

    #[cfg(test)]
    fn withdraw(&self, revision: &Revision) -> Option<Arc<Registration>> {
        let mut modules = self.serving.current.write();
        let removed = modules.remove(revision)?;
        removed.close();
        Some(removed)
    }

    pub(super) async fn settled(&self) {
        let live: Vec<_> = self
            .serving
            .issued
            .read()
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        for entry in live {
            entry.work.closed().await;
        }
    }

    pub(super) fn stop_issuance(&self) {
        for entry in self.serving.current.read().values() {
            entry.close();
        }
    }
}

impl super::state::RegisteredTargets for DeploymentLifecycle {
    /// A target issued before drain names an exact generation, independent
    /// of later route or settings changes. Other engines cannot adopt it.
    fn resolve(
        &self,
        target: &isoplane_contracts::identity::LocalTarget,
    ) -> super::state::TargetMatch {
        use super::state::TargetMatch;
        let generation = self
            .serving
            .issued
            .read()
            .get(&target.registration())
            .and_then(Weak::upgrade);
        let revision = target.revision();
        match generation {
            Some(entry) if entry.tenant() != target.tenant() => TargetMatch::WrongOwner,
            Some(entry) if entry.owns(target) => TargetMatch::Pinned(entry),
            _ if self
                .serving
                .current
                .read()
                .get(revision)
                .is_some_and(|current| current.tenant() != target.tenant()) =>
            {
                TargetMatch::WrongOwner
            }
            _ => TargetMatch::Missing,
        }
    }
}
