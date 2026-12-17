//! Generation-specific registration, probing, reuse and retirement.
mod attempts;
#[cfg(feature = "local-debug")]
mod debug;
#[cfg(feature = "local-debug")]
pub use debug::DebugRegistration;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegistrationMode {
    Candidate,
    Selected,
    #[cfg(feature = "local-debug")]
    Debug,
}

impl RegistrationMode {
    fn from_candidate(candidate: bool) -> Self {
        if candidate {
            Self::Candidate
        } else {
            Self::Selected
        }
    }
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
use super::*;
use isoplane_contracts::identity::{CodeTier, RegistrationId};
use isoplane_contracts::lifecycle::{LifecycleError, RevisionRegistration};

use super::state::artifacts::read_error;
#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::HostGrant;

/// Immutable binding and issuance fence for a single generation. A
/// published target retains this binding through replacement or drain.
pub(super) struct Registration {
    pub(super) lease: Arc<ServingImage>,
    candidate: bool,
    first: Arc<super::first_activation::FirstActivation>,
    work: tokio::sync::watch::Sender<()>,
    accounting: Arc<accounting::GenerationAccounting>,
    authority: isoplane_contracts::identity::RegistrationAuthority,
    closed: AtomicBool,
    /// The fence closes issuance before waiting for the last right to leave.
    pins: tokio::sync::watch::Sender<()>,
    pub(super) debug_occupancy_ms: Option<u32>,
    pub(super) placement: instances::GenerationPool,
}

impl Registration {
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
    pub(super) fn first_activation(&self) -> Arc<first_activation::FirstActivation> {
        self.first.clone()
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

pub(super) struct Registrations {
    instances: Arc<InstanceManager>,
    reports: accounting::ExecutionReports,
    metrics: Arc<ExecutionMetrics>,
    selection: Option<isoplane_contracts::lifecycle::SelectionVerifier>,
    #[cfg(feature = "local-debug")]
    dedicated_debug: bool,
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
        #[cfg(feature = "local-debug")] wall_cap: u32,
        images: Option<Arc<ServingArtifacts>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            shutdown,
            templates: Arc::new(preparation::TemplatePreparation::Reader(images.clone())),
            attempts: Default::default(),
            serving: Registrations {
                instances,
                reports,
                metrics,
                selection: images.as_ref().and_then(|provider| provider.verifier()),
                #[cfg(feature = "local-debug")]
                dedicated_debug: images.is_none() && wall_cap == DEBUG_BUDGET_MS,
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

    fn admit_image(
        self: &Arc<Self>,
        lease: Arc<ServingImage>,
        mode: RegistrationMode,
    ) -> Result<RevisionRegistration, LifecycleError> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        let tenant = &lease.owner;
        let module = lease.image.module().clone();
        lease
            .verify(&module, &lease.reference.runtime)
            .map_err(read_error)?;
        let candidate = mode == RegistrationMode::Candidate;
        let debug_occupancy_ms = mode.backstop();
        #[cfg(feature = "local-debug")]
        if lease.image.requires_debug_session() != debug_occupancy_ms.is_some() {
            return Err(LifecycleError::Denied);
        }
        let authority = isoplane_contracts::identity::RegistrationAuthority::issue()
            .ok_or(LifecycleError::Unavailable)?;
        let entry = Registration {
            lease: lease.clone(),
            candidate,
            first: first_activation::FirstActivation::open(candidate),
            work: tokio::sync::watch::Sender::new(()),
            accounting: accounting::GenerationAccounting::new(
                authority.id(),
                tenant,
                &module,
                self.serving.reports.clone(),
                self.serving.metrics.clone(),
            ),
            closed: std::sync::atomic::AtomicBool::new(false),
            pins: tokio::sync::watch::Sender::new(()),
            authority,
            debug_occupancy_ms,
            placement: self
                .serving
                .instances
                .open_generation(&lease, debug_occupancy_ms.is_some()),
        };
        if mode == RegistrationMode::Selected {
            self.serving.instances.prefetch(&entry)?;
        }
        let entry = Arc::new(entry);
        let handle = entry.handle(self, candidate);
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

    /// A target issued before drain names an exact generation, independent
    /// of later route or settings changes. Other engines cannot adopt it.
    pub(super) fn resolve(
        &self,
        target: &isoplane_contracts::identity::LocalTarget,
    ) -> Result<Option<Arc<Registration>>, isoplane_contracts::dispatch::Refusal> {
        use isoplane_contracts::dispatch::Refusal;
        let generation = self
            .serving
            .issued
            .read()
            .get(&target.registration())
            .and_then(Weak::upgrade);
        let revision = Revision::new(target.app(), target.version());
        match generation {
            Some(entry) if entry.lease.owner != target.tenant() => Err(Refusal::Forbidden),
            Some(entry) if entry.lease.image.module() == &revision => Ok(Some(entry)),
            _ if self
                .serving
                .current
                .read()
                .get(&revision)
                .is_some_and(|current| current.lease.owner != target.tenant()) =>
            {
                Err(Refusal::Forbidden)
            }
            _ => Ok(None),
        }
    }
}
