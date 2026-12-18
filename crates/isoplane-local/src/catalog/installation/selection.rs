//! Deployment-only authority. The lock spans package staging, publication
//! readback and either selection or the complete live exchange.
use super::{AdmittedPackage, DeploymentInstallation};
use crate::artifacts::RuntimeProvision;
use crate::{
    artifacts::{
        BundleError, BundleStaging, DeploymentReceipt, InstallationInput, LocalArtifactStore,
        PreparationArtifacts, Production,
    },
    catalog::{DeploymentPin, DeploymentRecords, RecordError},
    settings::SourceError,
};
use isoplane_contracts::{
    capacity::InitializationLimits,
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
    lifecycle::{TemplateReference, TemplateScope},
};
use isoplane_providers::{
    application_metadata_source::Descriptor,
    application_secret_source::{ApplicationSecretSource, SettingsSnapshot},
    artifact_manager::{ArtifactError, ReleaseAuthority},
};
use isoplane_sandbox::wasm_sandbox::{
    ApplicationBundle, NetworkAuthority, PreparationNetwork, WasmSandbox,
};
use std::{path::Path, sync::Arc};

#[derive(Debug, thiserror::Error)]
pub enum InstallationError {
    #[error("deployment outside the installation authority")]
    Denied,
    #[error("another process owns the deployment lock")]
    Busy,
    #[error("opening the local runtime cache: {0}")]
    RuntimeCache(#[source] anyhow::Error),
    #[error("invalid deployment inputs: {0}")]
    Inputs(#[source] InputError),
    #[error("the staged revision no longer matches its verified publication")]
    Stale,
    #[error("deployment record: {0}")]
    Record(#[source] RecordError),
    #[error("offline selection visible with unconfirmed durability: {0}")]
    Unconfirmed(#[source] RecordError),
    #[error("deployment artifact: {0}")]
    Artifact(#[from] ArtifactError),
    #[error("deployment cancelled before selection")]
    Cancelled,
    #[error("deployment storage unavailable")]
    Unavailable,
}

/// The producer can report an invalid input without printing the package,
/// the private settings or the selection itself.
#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("staging the application package: {0}")]
    Package(#[source] BundleError),
    #[error("freezing application settings: {0}")]
    Settings(#[source] SourceError),
    #[error("installed application record exceeds one MiB")]
    SelectionSize,
}

impl From<SourceError> for InstallationError {
    fn from(error: SourceError) -> Self {
        Self::Inputs(InputError::Settings(error))
    }
}

impl From<BundleError> for InstallationError {
    fn from(error: BundleError) -> Self {
        match error {
            BundleError::Denied => Self::Denied,
            BundleError::Conflict => Self::Stale,
            other => Self::Inputs(InputError::Package(other)),
        }
    }
}

impl From<RecordError> for InstallationError {
    fn from(error: RecordError) -> Self {
        match error {
            RecordError::Busy(_) => Self::Busy,
            RecordError::Identity(_) => Self::Stale,
            RecordError::TooLarge(_) => Self::Inputs(InputError::SelectionSize),
            RecordError::Durability { .. } => Self::Unconfirmed(error),
            error => Self::Record(error),
        }
    }
}

/// The command keeps this lease through its last handoff attempt.
pub struct InstallationLease {
    authority: Arc<()>,
    records: DeploymentRecords,
    producer: Arc<crate::catalog::DeploymentLock>,
    packages: Arc<BundleStaging>,
    live_exchange: std::sync::atomic::AtomicBool,
}

impl Drop for InstallationLease {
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

/// Operator policy for one admitted package. The caller supplies no path
/// or compiler. A pinned release excludes access to local compilation.
pub struct InstallationRequest {
    pub policy: AppManifest,
    pub engine: Arc<WasmSandbox>,
    pub release: Option<ReleaseAuthority>,
    pub network: PreparationNetwork,
    pub limits: InitializationLimits,
}

/// A staged application cannot update traffic or select itself.
pub struct StagedRevision {
    producer: Arc<crate::catalog::DeploymentLock>,
    revision: Revision,
    runtime: RuntimeVersion,
    provider: Arc<LocalArtifactStore<Production>>,
}

impl StagedRevision {
    pub fn revision(&self) -> &Revision {
        &self.revision
    }
    pub fn runtime(&self) -> &RuntimeVersion {
        &self.runtime
    }
    pub fn artifacts(&self) -> Arc<PreparationArtifacts> {
        self.provider.clone()
    }

    async fn verify(
        self,
        lease: &InstallationLease,
        reference: &TemplateReference,
    ) -> Result<DeploymentPin, InstallationError> {
        if !Arc::ptr_eq(&self.producer, &lease.producer) {
            return Err(InstallationError::Denied);
        }
        if reference.scope != TemplateScope::Installation
            || self.revision != reference.revision
            || self.runtime != reference.runtime
        {
            return Err(InstallationError::Stale);
        }
        let pin = self
            .provider
            .take_publication(reference)
            .await
            .map_err(|error| match error {
                ArtifactError::Denied => InstallationError::Denied,
                ArtifactError::Conflict | ArtifactError::Missing => InstallationError::Stale,
                error => InstallationError::Artifact(error),
            })?;
        Ok(pin)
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
    LiveOwner(Box<DeploymentReceipt>),
}

impl DeploymentInstallation {
    /// # Safety
    /// The root is the operator's private installation. Only trusted
    /// Isoplane publishers may populate its native registry and code cache.
    pub unsafe fn begin(&self, root: &Path) -> Result<InstallationLease, InstallationError> {
        let records = DeploymentRecords::open(root)?;
        let producer = Arc::new(records.deployment()?);
        Ok(InstallationLease {
            authority: self.authority.clone(),
            records,
            producer,
            packages: Arc::default(),
            live_exchange: Default::default(),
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
        let provision = lease.provision(&request)?;
        let revision = lease.records.reserve(&request.policy.name)?;
        let settings = self
            .freeze(&revision)?
            .snapshot(&revision)
            .await
            .map_err(ArtifactError::from)?;
        self.stage_bound(lease, package, request, provision, settings)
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
        self.check(lease)?;
        let provision = lease.provision(&request)?;
        self.stage_bound(lease, package, request, provision, settings)
            .await
    }

    async fn stage_bound(
        &self,
        lease: &InstallationLease,
        package: AdmittedPackage,
        mut request: InstallationRequest,
        provision: RuntimeProvision,
        settings: SettingsSnapshot,
    ) -> Result<StagedRevision, InstallationError> {
        let revision = settings.revision().clone();
        let grant = settings
            .authorize(&self.owner, &revision)
            .map_err(|_| InstallationError::Denied)?;
        if request.network.tenant != self.owner
            || request.network.allowlist != request.policy.bindings.fetch_allowlist
        {
            return Err(InstallationError::Denied);
        }
        let NetworkAuthority::Public { exceptions, .. } = &mut request.network.destinations else {
            return Err(InstallationError::Denied);
        };
        if !exceptions.is_empty() && exceptions.as_slice() != grant.destinations().as_ref() {
            return Err(InstallationError::Denied);
        }
        *exceptions = grant.destinations().to_vec();
        let staging = lease.packages.clone();
        let records = lease.records.clone();
        let producer = lease.producer.clone();
        let owner = self.owner.clone();
        let runtime = package.runtime.clone();
        let inputs = tokio::task::spawn_blocking(move || {
            let package = staging.stage(settings.revision(), &request.policy, package)?;
            let bundle = ApplicationBundle::new(
                package.module,
                request.engine.configuration(),
                package.runtime,
                &request.policy,
                package.files,
                Some(request.network),
                request.limits,
            );
            let descriptor = Descriptor {
                owner,
                policy: request.policy,
                condition: bundle
                    .staged_condition(&settings, 1)
                    .map_err(|_| ArtifactError::Corrupt)?,
                template: None,
            };
            let record = records
                .create(producer, descriptor)
                .map_err(|error| match error {
                    isoplane_providers::application_metadata_source::RecordError::Denied => {
                        InstallationError::Denied
                    }
                    isoplane_providers::application_metadata_source::RecordError::Stale => {
                        InstallationError::Stale
                    }
                    other => InstallationError::Artifact(other.into()),
                })?;
            Ok::<_, InstallationError>(InstallationInput::new(
                record,
                settings,
                bundle,
                request.engine,
                provision,
            ))
        })
        .await
        .map_err(|_| InstallationError::Unavailable)??;
        let provider = LocalArtifactStore::producer(inputs);
        Ok(StagedRevision {
            revision,
            runtime,
            provider: Arc::new(provider),
            producer: lease.producer.clone(),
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
        let ownership = lease.records.daemon();
        if cancel.is_cancelled() {
            return Err(InstallationError::Cancelled);
        }
        match ownership {
            Ok(exclusive) => {
                lease
                    .records
                    .select(&exclusive, &self.owner, &pin, reference)?;
                Ok(OfflineSelection::Committed)
            }
            Err(RecordError::Busy(_)) => {
                let _producer = lease.records.verified(&self.owner, &pin, reference)?;
                lease
                    .live_exchange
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
    /// Choose the runtime before allocating a revision or freezing settings.
    /// A released runtime must also work with local compilation disabled.
    fn provision(
        &self,
        request: &InstallationRequest,
    ) -> Result<RuntimeProvision, InstallationError> {
        if let Some(release) = &request.release {
            return Ok(RuntimeProvision::Released(Arc::new(release.clone())));
        }
        let directory = self.producer.compiler_directory()?;
        // SAFETY: begin established operator ownership of this installation.
        // Only the local compiler populates its private code cache.
        let compiler = unsafe {
            isoplane_runtime_build::compilation_cache::CompilationCache::from_trusted_directory(
                directory,
            )
        }
        .map_err(InstallationError::RuntimeCache)?;
        Ok(RuntimeProvision::Local(compiler))
    }

    pub fn operator(&self) -> crate::catalog::OperatorDirectory<'_> {
        self.producer.operator()
    }

    /// A definite control reply means the daemon either pinned the image
    /// or refused it. An unanswered exchange must defer collection.
    pub fn confirmed_handoff(&self) {
        self.live_exchange
            .store(false, std::sync::atomic::Ordering::Release)
    }
}
