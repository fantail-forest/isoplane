//! Deployment-only authority. The lock spans package staging, publication
//! readback and either selection or the complete live exchange.
use super::{
    AdmittedPackage, DeploymentInstallation, InstallationError, InstallationStorage,
    UnconfirmedWrite,
};
use crate::{
    artifacts::{
        BundleStaging, DeploymentReceipt, InstallationPreparation, InstallationRequest,
        InstallationTarget, LocalArtifactStore, PreparationArtifacts,
    },
    catalog::{DeploymentPin, DeploymentRecords, RecordError},
};
use isoplane_contracts::{
    identity::{Revision, RuntimeVersion},
    lifecycle::{TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::Descriptor,
    application_secret_source::{ApplicationSecretSource, SettingsSnapshot},
    artifact_manager::ArtifactError,
};
use std::{path::Path, sync::Arc};

/// The command keeps this lease through its last handoff attempt.
pub struct InstallationLease {
    authority: Arc<()>,
    active: Arc<ActiveInstallation>,
}

/// The lease cannot be copied by its caller. Filesystem workers keep
/// exclusion until they return, even when the caller stops awaiting them.
struct ActiveInstallation {
    records: DeploymentRecords,
    producer: Arc<crate::catalog::DeploymentLock>,
    packages: BundleStaging,
    live_exchange: std::sync::atomic::AtomicBool,
}

impl Drop for ActiveInstallation {
    fn drop(&mut self) {
        // A socket reply may be lost before the daemon can pin the
        // publication. Leave ambiguous candidates for recovery.
        if self
            .live_exchange
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        LocalArtifactStore::collect(&self.producer);
    }
}

/// A staged application cannot update traffic or select itself.
pub struct StagedRevision {
    producer: Arc<crate::catalog::DeploymentLock>,
    revision: Revision,
    runtime: RuntimeVersion,
    provider: InstallationPreparation,
}

impl StagedRevision {
    /// New revision reserved for this producer.
    pub fn revision(&self) -> &Revision {
        &self.revision
    }
    /// Runtime required by the admitted package.
    pub fn runtime(&self) -> &RuntimeVersion {
        &self.runtime
    }
    /// Read the staged inputs and conditionally publish their prepared image. Selection
    /// requires the original installation lease.
    pub fn artifacts(&self) -> Arc<PreparationArtifacts> {
        self.provider.artifacts()
    }

    async fn verify(
        self,
        lease: &InstallationLease,
        reference: &TemplateReference,
    ) -> Result<DeploymentPin, InstallationError> {
        if !Arc::ptr_eq(&self.producer, &lease.active.producer) {
            return Err(InstallationError::Denied);
        }
        if reference.scope != TemplateScope::Installation
            || self.revision != reference.revision
            || self.runtime != reference.runtime
        {
            return Err(InstallationError::Stale);
        }
        self.provider.handoff(reference).await.map_err(Into::into)
    }

    /// A fixture may install the verified pin into a running test host.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn into_pin(
        self,
        lease: &InstallationLease,
        reference: &TemplateReference,
    ) -> Result<DeploymentPin, InstallationError> {
        self.verify(lease, reference).await
    }
}

/// The producer must keep its installation lease through any live exchange.
pub enum OfflineSelection {
    /// The exact receipt is durable and will take effect at startup.
    Committed,
    /// The daemon owns selection. Hand off this receipt while keeping the lease.
    LiveOwner(Box<DeploymentReceipt>),
}

impl DeploymentInstallation {
    /// Obtain exclusion before opening the package or reserving a revision.
    ///
    /// # Safety
    /// The root is the operator's private installation. Only trusted
    /// Isoplane publishers may populate its native registry and code cache.
    pub async unsafe fn begin(&self, root: &Path) -> Result<InstallationLease, InstallationError> {
        let root = root.to_owned();
        let active = tokio::task::spawn_blocking(move || {
            let records = DeploymentRecords::open(&root)?;
            let producer = Arc::new(records.deployment()?);
            Ok::<_, InstallationError>(ActiveInstallation {
                records,
                producer,
                packages: Default::default(),
                live_exchange: Default::default(),
            })
        })
        .await
        .map_err(|_| InstallationStorage::Worker)??;
        Ok(InstallationLease {
            authority: self.authority.clone(),
            active: Arc::new(active),
        })
    }

    fn check(&self, lease: &InstallationLease) -> Result<(), InstallationError> {
        if !Arc::ptr_eq(&self.authority, &lease.authority) {
            return Err(InstallationError::Denied);
        }
        Ok(())
    }

    /// Resolve a fresh deployment and freeze only its owner's private inputs.
    pub async fn stage(
        &self,
        lease: &InstallationLease,
        package: AdmittedPackage,
        request: InstallationRequest,
    ) -> Result<StagedRevision, InstallationError> {
        self.check(lease)?;
        let capture = self.capture.clone();
        let (target, revision, source) = lease
            .stage_work(move |active| {
                let target = request.open(&active.producer, package)?;
                let revision = active.records.reserve(target.application())?;
                let source = capture.freeze(&revision)?;
                Ok((target, revision, source))
            })
            .await?;
        let settings = source
            .snapshot(&revision)
            .await
            .map_err(ArtifactError::from)?;
        self.stage_bound(lease, target, settings).await
    }

    /// Tests control the version and configuration bytes. All admission,
    /// authority, preparation and publication logic remains in production.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn stage_frozen(
        &self,
        lease: &InstallationLease,
        package: AdmittedPackage,
        request: InstallationRequest,
        settings: SettingsSnapshot,
    ) -> Result<StagedRevision, InstallationError> {
        self.check(lease)?;
        let target = lease
            .stage_work(move |active| request.open(&active.producer, package))
            .await?;
        self.stage_bound(lease, target, settings).await
    }

    async fn stage_bound(
        &self,
        lease: &InstallationLease,
        target: InstallationTarget,
        settings: SettingsSnapshot,
    ) -> Result<StagedRevision, InstallationError> {
        let (input, target) = target.authorize(&self.owner, settings)?;
        let revision = target.revision().clone();
        let owner = self.owner.clone();
        let runtime = input.runtime().clone();
        let inputs = lease
            .stage_work(move |active| {
                let bundle = active.packages.stage(target.revision(), input)?;
                target.bind(bundle, |policy, condition| {
                    let descriptor = Descriptor {
                        owner,
                        policy,
                        condition,
                        template: None,
                    };
                    active
                        .records
                        .create(active.producer.clone(), descriptor)
                        .map_err(InstallationError::from)
                })
            })
            .await?;
        Ok(StagedRevision {
            revision,
            runtime,
            provider: InstallationPreparation::new(inputs),
            producer: lease.active.producer.clone(),
        })
    }

    /// A busy daemon lock is the only live path. Release this publication
    /// before the daemon pins it, while the caller still owns deployment.
    pub async fn select_offline(
        &self,
        lease: &InstallationLease,
        staged: StagedRevision,
        reference: &TemplateReference,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<OfflineSelection, InstallationError> {
        self.check(lease)?;
        let pin = staged.verify(lease, reference).await?;
        let active = lease.active.clone();
        let owner = self.owner.clone();
        let reference = reference.clone();
        let cancel = cancel.clone();
        // Once selection has started, wait for the actual outcome. Losing
        // this worker is different from losing a staging worker because a
        // durable selection may already be visible.
        tokio::task::spawn_blocking(move || active.select(&owner, pin, &reference, &cancel))
            .await
            .map_err(|_| UnconfirmedWrite::Interrupted)?
    }
}

impl ActiveInstallation {
    fn select(
        &self,
        owner: &str,
        pin: DeploymentPin,
        reference: &TemplateReference,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<OfflineSelection, InstallationError> {
        let ownership = self.records.daemon();
        if cancel.is_cancelled() {
            return Err(InstallationError::Cancelled);
        }
        match ownership {
            Ok(exclusive) => {
                self.records.select(&exclusive, owner, &pin, reference)?;
                Ok(OfflineSelection::Committed)
            }
            Err(RecordError::Busy(_)) => {
                let _producer = self.records.verified(owner, &pin, reference)?;
                self.live_exchange
                    .store(true, std::sync::atomic::Ordering::Release);
                let receipt = pin.receipt().clone();
                drop(pin);
                Ok(OfflineSelection::LiveOwner(Box::new(receipt)))
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl InstallationLease {
    async fn stage_work<T: Send + 'static>(
        &self,
        run: impl FnOnce(&ActiveInstallation) -> Result<T, InstallationError> + Send + 'static,
    ) -> Result<T, InstallationError> {
        let active = self.active.clone();
        tokio::task::spawn_blocking(move || run(&active))
            .await
            .map_err(|_| InstallationStorage::Worker)?
    }

    /// Finish normal cleanup off the command task. A cancelled caller
    /// still releases the lease when the last storage operation finishes.
    pub async fn close(self) {
        if tokio::task::spawn_blocking(move || drop(self))
            .await
            .is_err()
        {
            tracing::warn!("deployment cleanup stopped before reporting completion");
        }
    }

    /// Borrow the operator endpoint for this installation's live handoff.
    pub fn operator(&self) -> crate::catalog::OperatorDirectory<'_> {
        self.active.producer.operator()
    }

    /// A definite control reply means the daemon either pinned the image
    /// or refused it. An unanswered exchange must defer collection.
    pub fn confirmed_handoff(&self) {
        self.active
            .live_exchange
            .store(false, std::sync::atomic::Ordering::Release)
    }
}
