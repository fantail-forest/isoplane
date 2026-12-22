//! Deployment-only authority. The lock spans package staging, publication
//! readback and either selection or the complete live exchange.
use super::{
    AdmittedPackage, DeploymentInstallation, InstallationError, InstallationRequest,
    InstallationStorage, UnconfirmedWrite,
};
use crate::{
    artifacts::{
        BundleInput, BundleStaging, DeploymentPin, DeploymentReceipt, InstallationPreparation,
        InstallationTarget, LocalArtifactStore, PreparationArtifacts,
    },
    catalog::{DeploymentRecords, RecordError},
};
use isoplane_contracts::{
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
    lifecycle::{TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::Descriptor, application_secret_source::SettingsSnapshot,
};
use isoplane_sandbox::wasm_sandbox::{NetworkAuthority, PreparationNetwork};
use std::{path::Path, sync::Arc};

/// The command keeps this lease through its last handoff attempt.
pub struct InstallationLease {
    authority: Arc<super::SettingsCapture>,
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
    LiveOwner {
        /// Exact verified receipt, ready for transmission after publication release.
        receipt: Box<DeploymentReceipt>,
        /// One attempt, including any protocol retry, under the producer lock.
        handoff: LiveHandoff,
    },
}

enum SettingsInput {
    Configured,
    #[cfg(any(test, feature = "test-util"))]
    Frozen(SettingsSnapshot),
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
            authority: self.capture.clone(),
            active: Arc::new(active),
        })
    }

    fn check(&self, lease: &InstallationLease) -> Result<(), InstallationError> {
        if !Arc::ptr_eq(&self.capture, &lease.authority) {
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
        self.stage_with(lease, package, request, SettingsInput::Configured)
            .await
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
        self.stage_with(lease, package, request, SettingsInput::Frozen(settings))
            .await
    }

    /// Keep source capture, package admission and record creation in a
    /// single filesystem job. It retains exclusion if the caller leaves.
    async fn stage_with(
        &self,
        lease: &InstallationLease,
        package: AdmittedPackage,
        request: InstallationRequest,
        input: SettingsInput,
    ) -> Result<StagedRevision, InstallationError> {
        self.check(lease)?;
        let active = lease.active.clone();
        let capture = self.capture.clone();
        tokio::task::spawn_blocking(move || {
            let InstallationRequest {
                policy,
                engine,
                release,
                network,
                limits,
            } = request;
            let target = InstallationTarget::open(&active.producer, engine, release, limits)?;
            let settings = match input {
                SettingsInput::Configured => {
                    let revision = active.records.reserve(&policy.name)?;
                    capture.freeze(&revision)?
                }
                #[cfg(any(test, feature = "test-util"))]
                SettingsInput::Frozen(settings) => settings,
            };
            let owner = capture.owner().to_owned();
            let network = Self::authorize_network(&owner, &policy, &settings, network)?;
            let revision = settings.revision().clone();
            let runtime = package.runtime.clone();
            let bundle = active
                .packages
                .stage(&revision, BundleInput { policy, package })?;
            let provider = target.bind(bundle, settings, network, |policy, condition| {
                let descriptor = Descriptor {
                    owner,
                    policy,
                    condition,
                    template: None,
                };
                Ok(active.records.create(active.producer.clone(), descriptor)?)
            })?;
            Ok(StagedRevision {
                revision,
                runtime,
                provider,
                producer: active.producer.clone(),
            })
        })
        .await
        .map_err(|_| InstallationStorage::Worker)?
    }

    /// Only the installation may bind the operator's destinations to
    /// the frozen settings. The package stager never receives either.
    fn authorize_network(
        owner: &str,
        policy: &AppManifest,
        settings: &SettingsSnapshot,
        mut network: PreparationNetwork,
    ) -> Result<PreparationNetwork, InstallationError> {
        let grant = settings
            .authorize(owner, settings.revision())
            .map_err(|_| InstallationError::Denied)?;
        if network.tenant != owner || network.allowlist != policy.bindings.fetch_allowlist {
            return Err(InstallationError::Denied);
        }
        let NetworkAuthority::Public { exceptions, .. } = &mut network.destinations else {
            return Err(InstallationError::Denied);
        };
        let destinations = grant.destinations();
        if !exceptions.is_empty() && exceptions.as_slice() != destinations.as_ref() {
            return Err(InstallationError::Denied);
        }
        *exceptions = destinations.to_vec();
        Ok(network)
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
        let owner = self.capture.owner().to_owned();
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
        self: Arc<Self>,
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
                Ok(OfflineSelection::LiveOwner {
                    receipt: Box::new(receipt),
                    handoff: LiveHandoff(self),
                })
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl InstallationLease {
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
}

/// Issued only on a live lock conflict. Dropping this without a definite
/// outcome leaves the receipt available for the daemon and later recovery.
pub struct LiveHandoff(Arc<ActiveInstallation>);

impl LiveHandoff {
    /// Keep the producer lock while borrowing the live installation's socket.
    pub fn operator(&self) -> crate::catalog::OperatorEndpoint<'_> {
        self.0.producer.operator()
    }

    /// A definite reply or failure before transmission permits collection.
    pub fn resolved(self) {
        self.0
            .live_exchange
            .store(false, std::sync::atomic::Ordering::Release);
    }
}
