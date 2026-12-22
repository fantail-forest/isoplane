use crate::catalog::{DeploymentRecords, PublicationIntent};
use isoplane_contracts::lifecycle::PublicationCondition;
use isoplane_contracts::lifecycle::TemplateReference;
use isoplane_contracts::lifecycle::{SelectionAuthority, SelectionProof, SelectionVerifier};
use isoplane_providers::application_metadata_source::{Descriptor, RecordError as MetadataError};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(test)]
use crate::artifacts::LocalArtifactStore;
use crate::artifacts::{DeploymentPin, PendingClaim, RegistrationPin};
use crate::protected::{Directory, Lock, LockMode};
mod authority;
mod references;
use authority::Transaction;
pub use authority::{DaemonLease, OperatorEndpoint};
pub(crate) use references::DurableReferences;
#[cfg(test)]
mod tests;

use crate::protected;
use serde::{Deserialize, Serialize};

use crate::artifacts::DeploymentReceipt;

/// Encoded size limit applied both when recording a selection and when reopening it.
pub const MAX_SELECTION_BYTES: usize = 1024 * 1024;

/// A local installation could not be read, selected or reclaimed.
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// Local files do not meet the operator storage protection requirements.
    #[error(transparent)]
    Protection(#[from] protected::PrivateFileError),
    /// A filesystem operation failed without establishing absence.
    #[error("{operation} {}: {source}", path.display())]
    Io {
        /// The failed operation.
        operation: &'static str,
        /// The affected path.
        path: PathBuf,
        /// The operating system failure.
        source: std::io::Error,
    },
    /// The application has not been deployed on this host.
    #[error("application `{0}` is not installed; deploy its bundle before starting the daemon")]
    Missing(String),
    /// Existing selection is corrupt; it must not authorize garbage collection.
    #[error("invalid installed application record {}: {source}", path.display())]
    Record {
        /// The affected record.
        path: PathBuf,
        /// The encoding failure.
        source: serde_json::Error,
    },
    /// A record exceeds its bounded serialization format.
    #[error("installed application record exceeds one MiB: {}", .0.display())]
    TooLarge(PathBuf),
    /// A record does not belong to its expected local owner or application.
    #[error("installed application identity does not match `{0}`")]
    Identity(String),
    /// Another process owns a mutually exclusive operation.
    #[error("another process owns {0}")]
    Busy(String),
    /// Selection is visible, but its survival across machine failure is uncertain.
    #[error("application `{app}` was selected, but flushing its selection failed: {source}")]
    Durability {
        /// The selected application.
        app: String,
        /// The filesystem flush failure.
        source: std::io::Error,
    },
}

impl RecordError {
    /// Translate a read failure once, keeping the local diagnostic available
    /// for startup. Operators may correct a bad record and retry the read.
    pub(crate) fn read_failure(&self) -> MetadataError {
        use protected::PrivateFileError;
        match self {
            Self::Missing(_) | Self::Protection(PrivateFileError::Missing(_)) => {
                MetadataError::Missing
            }
            Self::Io { source, .. } if source.kind() == std::io::ErrorKind::NotFound => {
                MetadataError::Missing
            }
            Self::Identity(_) | Self::Protection(PrivateFileError::Protection(_)) => {
                MetadataError::Denied
            }
            Self::Record { .. }
            | Self::TooLarge(_)
            | Self::Protection(PrivateFileError::Changed(_)) => MetadataError::Corrupt,
            _ => MetadataError::Unavailable,
        }
    }
}

pub(crate) fn io(operation: &'static str, path: &Path, source: std::io::Error) -> RecordError {
    RecordError::Io {
        operation,
        path: path.to_owned(),
        source,
    }
}

/// Excludes startup and other producers through the final installation handoff.
pub struct DeploymentLock {
    held: Lock,
    records: DeploymentRecords,
    staged: std::sync::OnceLock<Arc<Deployment>>,
}

/// The writer can prove which deployment issued its output without handing
/// the file pin the ability to keep the producer alive or regain its lock.
pub(crate) struct PublisherProof(std::sync::Weak<DeploymentLock>);

impl DeploymentLock {
    pub(crate) fn proof(self: &Arc<Self>) -> PublisherProof {
        PublisherProof(Arc::downgrade(self))
    }
}

struct Deployment {
    initial: Descriptor,
    bound: std::sync::OnceLock<super::BoundRevision>,
}

/// The storage capability created for a single admitted bundle. There is
/// no access to selection or a mutable record on this path.
pub(crate) struct StagedRecord {
    deployment: Arc<Deployment>,
    producer: Arc<DeploymentLock>,
}

impl StagedRecord {
    pub(crate) fn descriptor(&self) -> &Descriptor {
        &self.deployment.initial
    }

    pub(crate) fn registry(&self) -> Result<&Directory, MetadataError> {
        self.producer.verify().map_err(|_| MetadataError::Denied)?;
        Ok(self.producer.records.artifacts())
    }

    pub(crate) fn producer(&self) -> Arc<DeploymentLock> {
        self.producer.clone()
    }

    pub(in crate::catalog) fn bind(
        &self,
        actual: &PublicationCondition,
    ) -> Result<super::BoundRevision, MetadataError> {
        self.producer.verify().map_err(|_| MetadataError::Denied)?;
        let mut expected = self.descriptor().condition.clone();
        let shared = expected.runtime.shared_runtime_sdk_version().is_some();
        if shared != actual.baseline.is_some() {
            return Err(MetadataError::Stale);
        }
        expected.baseline = actual.baseline;
        if &expected != actual {
            return Err(MetadataError::Stale);
        }
        let descriptor = Descriptor {
            condition: expected,
            ..self.descriptor().clone()
        };
        let candidate = super::DeploymentRecords::publishable(
            descriptor,
            isoplane_contracts::lifecycle::TemplateScope::Installation,
        )?;
        let record = self.deployment.bound.get_or_init(|| candidate);
        if record.describe(&actual.revision)?.condition != *actual {
            return Err(MetadataError::Stale);
        }
        Ok(record.clone())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    owner: String,
    receipt: DeploymentReceipt,
}

/// The writer consumes these exact bytes once, after first activation.
/// Abandoning a provisional route has no storage side effects.
pub(in crate::catalog) struct PendingSelection {
    store: DeploymentRecords,
    owner: String,
    app: String,
    bytes: Vec<u8>,
    claim: PendingClaim,
}

impl PendingSelection {
    pub(in crate::catalog) fn commit(self) -> Result<(), RecordError> {
        self.store
            .select_bytes(&self.owner, &self.app, &self.bytes, self.claim)
    }
}

/// One current selection per application; retired artifacts have no historical records.
#[derive(Clone)]
pub struct Installation {
    authority: Arc<SelectionAuthority>,
    root: Directory,
    selected: Directory,
    registry: Directory,
}

impl DeploymentRecords {
    /// Issued under an installation lease. The opaque deployment name
    /// never addresses an existing selection or an artifact directory.
    pub(in crate::catalog) fn reserve(
        &self,
        app: &str,
    ) -> Result<isoplane_contracts::identity::Revision, RecordError> {
        if app.trim().is_empty() {
            return Err(RecordError::Identity(app.to_owned()));
        }
        Ok(isoplane_contracts::identity::Revision::new(
            app,
            hex::encode(rand::random::<[u8; 16]>()),
        ))
    }

    pub(in crate::catalog) fn create(
        &self,
        producer: Arc<DeploymentLock>,
        descriptor: Descriptor,
    ) -> Result<StagedRecord, MetadataError> {
        producer.verify().map_err(|_| MetadataError::Denied)?;
        if !self.same_installation(&producer.records) || descriptor.owner.trim().is_empty() {
            return Err(MetadataError::Denied);
        }
        let revision = &descriptor.condition.revision;
        if descriptor.template.is_some()
            || descriptor.condition.baseline.is_some()
            || revision.app.trim().is_empty()
            || revision.version.as_str().trim().is_empty()
            || descriptor.policy.name != revision.app
        {
            return Err(MetadataError::Stale);
        }
        let candidate = Arc::new(Deployment {
            initial: descriptor,
            bound: std::sync::OnceLock::new(),
        });
        let winner = producer.staged.get_or_init(|| candidate.clone());
        if winner.initial != candidate.initial {
            return Err(MetadataError::Stale);
        }
        Ok(StagedRecord {
            deployment: winner.clone(),
            producer,
        })
    }

    fn path(&self, app: &str) -> PathBuf {
        self.0
            .selected
            .path()
            .join(format!("{}.json", blake3::hash(app.as_bytes()).to_hex()))
    }

    fn read(&self, path: &Path) -> Result<Selection, RecordError> {
        let bytes = self.0.selected.read(path, MAX_SELECTION_BYTES + 1)?;
        if bytes.len() > MAX_SELECTION_BYTES {
            return Err(RecordError::TooLarge(path.to_owned()));
        }
        let selection: Selection =
            serde_json::from_slice(&bytes).map_err(|source| RecordError::Record {
                path: path.to_owned(),
                source,
            })?;
        self.validate(&selection, path)?;
        Ok(selection)
    }

    fn validate(&self, selection: &Selection, path: &Path) -> Result<(), RecordError> {
        let receipt = &selection.receipt;
        let app = &receipt.policy().name;
        if !receipt.has_identity() || selection.owner.trim().is_empty() || self.path(app) != path {
            return Err(RecordError::Identity(app.clone()));
        }
        Ok(())
    }

    pub(in crate::catalog) fn selections(&self, owner: &str) -> SelectionReader {
        SelectionReader {
            records: self.clone(),
            owner: owner.into(),
        }
    }

    pub(crate) fn same_installation(&self, records: &Self) -> bool {
        Arc::ptr_eq(&self.0.authority, &records.0.authority)
    }

    pub(in crate::catalog) fn confirm_selection(
        &self,
        intent: &PublicationIntent,
    ) -> Result<(), RecordError> {
        self.confirm_receipt(&intent.owner, &intent.receipt)
    }

    fn confirm_receipt(&self, owner: &str, receipt: &DeploymentReceipt) -> Result<(), RecordError> {
        let _transaction = self.transaction()?;
        let app = &receipt.policy().name;
        let current = self.read(&self.path(app))?;
        if current.owner != owner || &current.receipt != receipt {
            return Err(RecordError::Identity(app.clone()));
        }
        self.flush_selections()
    }

    fn selection_bytes(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
    ) -> Result<Vec<u8>, RecordError> {
        let path = self.path(&receipt.policy().name);
        let selection = Selection {
            owner: owner.to_owned(),
            receipt: receipt.clone(),
        };
        self.validate(&selection, &path)?;
        let bytes = serde_json::to_vec(&selection).map_err(|source| RecordError::Record {
            path: path.clone(),
            source,
        })?;
        if bytes.len() > MAX_SELECTION_BYTES {
            return Err(RecordError::TooLarge(path));
        }
        Ok(bytes)
    }

    /// A candidate is eligible for handoff only after the producer has
    /// bound the exact read-back reference to the immutable staged record.
    fn verified(
        &self,
        owner: &str,
        pin: &DeploymentPin,
        reference: &TemplateReference,
    ) -> Result<(Arc<DeploymentLock>, PendingClaim), RecordError> {
        let receipt = pin.receipt();
        let deny = || RecordError::Identity(receipt.policy().name.clone());
        let (proof, claim) = pin.publication(owner, self.artifacts()).ok_or_else(deny)?;
        let producer = proof.0.upgrade().ok_or_else(deny)?;
        if !self.same_installation(producer.verify()?) {
            return Err(deny());
        }
        let record = producer
            .staged
            .get()
            .and_then(|d| d.bound.get())
            .ok_or_else(deny)?;
        let descriptor = record.describe(&reference.revision).map_err(|_| deny())?;
        if descriptor.owner != owner
            || &descriptor.policy != receipt.policy()
            || descriptor.condition != receipt.condition()
            || descriptor.template.as_ref() != Some(reference)
            || &receipt.template() != reference
        {
            return Err(deny());
        }
        Ok((producer, claim))
    }

    /// Release the exclusive file claim for a daemon to acquire. The
    /// installation keeps its producer lease across the exchange.
    pub(in crate::catalog) fn handoff(
        &self,
        owner: &str,
        pin: DeploymentPin,
        reference: &TemplateReference,
    ) -> Result<DeploymentReceipt, RecordError> {
        let (_producer, _) = self.verified(owner, &pin, reference)?;
        Ok(pin.into_receipt())
    }

    pub(in crate::catalog) fn select(
        &self,
        exclusive: &DaemonLease,
        owner: &str,
        pin: &DeploymentPin,
        reference: &TemplateReference,
    ) -> Result<(), RecordError> {
        if !exclusive.authorizes(self) {
            return Err(RecordError::Identity(reference.revision.app.clone()));
        }
        let (_producer, claim) = self.verified(owner, pin, reference)?;
        self.encode(owner, pin.receipt(), claim)?.commit()
    }

    #[cfg(test)]
    fn select_receipt(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
        lease: &crate::artifacts::ArtifactLease,
    ) -> Result<(), RecordError> {
        self.encode(owner, receipt, lease.pending())?.commit()
    }

    pub(in crate::catalog) fn prepare_selection(
        &self,
        intent: &PublicationIntent,
        pin: &RegistrationPin,
    ) -> Result<PendingSelection, RecordError> {
        let claim = pin.selection(self, &intent.receipt)?;
        self.encode(&intent.owner, &intent.receipt, claim)
    }

    fn encode(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
        claim: PendingClaim,
    ) -> Result<PendingSelection, RecordError> {
        Ok(PendingSelection {
            bytes: self.selection_bytes(owner, receipt)?,
            claim,
            owner: owner.to_owned(),
            app: receipt.policy().name.clone(),
            store: self.clone(),
        })
    }

    fn select_bytes(
        &self,
        owner: &str,
        app: &str,
        bytes: &[u8],
        claim: PendingClaim,
    ) -> Result<(), RecordError> {
        let transaction = self.transaction()?;
        let path = self.path(app);
        match self.read(&path) {
            Ok(old) if old.owner != owner || old.receipt.policy().name != app => {
                return Err(RecordError::Identity(app.to_owned()));
            }
            Ok(_) | Err(RecordError::Protection(protected::PrivateFileError::Missing(_))) => {}
            Err(error) => return Err(error),
        }
        if !claim.verify() {
            return Err(RecordError::Identity(app.into()));
        }
        self.0.selected.replace_if(&path, bytes, || {
            transaction.verify(self).is_ok() && claim.verify()
        })?;
        self.0
            .selected
            .flush()
            .map_err(|source| RecordError::Durability {
                app: app.to_owned(),
                source,
            })
    }

    /// Retires applications removed from a successfully restored host configuration.
    pub(in crate::catalog) fn retain_configured(
        &self,
        restored: crate::catalog::routes::RestoredSet<'_>,
    ) -> Result<(), RecordError> {
        let owner = restored.owner(self)?;
        let _transaction = self.transaction()?;
        let mut obsolete = Vec::new();
        for path in self.0.selected.entries()? {
            if !path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                continue;
            }
            let selection = self.read(&path)?;
            let app = &selection.receipt.policy().name;
            if selection.owner != owner {
                return Err(RecordError::Identity(app.clone()));
            }
            if !restored.contains(app) {
                obsolete.push(path);
            }
        }
        for path in obsolete {
            self.0.selected.remove(&path)?;
        }
        self.flush_selections()
    }

    fn flush_selections(&self) -> Result<(), RecordError> {
        self.0
            .selected
            .flush()
            .map_err(|e| io("flushing selections", self.0.selected.path(), e))
    }

    #[cfg(test)]
    fn collect(&self) -> Result<crate::artifacts::CollectionReport, RecordError> {
        let producer = self.deployment()?;
        LocalArtifactStore::collect(&producer).checked()
    }
}

/// A configured inventory can read selections for one owner. It never
/// receives a writable records handle or the authority to issue new proofs.
pub(in crate::catalog) struct SelectionReader {
    records: DeploymentRecords,
    owner: String,
}

impl SelectionReader {
    pub(in crate::catalog) fn read(&self) -> Result<SelectionRead<'_>, RecordError> {
        if self.owner.trim().is_empty() {
            return Err(RecordError::Identity(self.owner.clone()));
        }
        Ok(SelectionRead {
            owner: &self.owner,
            transaction: self.records.transaction()?,
        })
    }
}

/// Startup owns this read transaction only while it is acquiring every
/// configured pin. A candidate read can never issue a selection proof.
pub(crate) struct SelectionRead<'a> {
    owner: &'a str,
    transaction: Transaction<'a>,
}

impl SelectionRead<'_> {
    /// Let the artifact store check its issuer and the outstanding read
    /// without releasing the transaction or lending the installation.
    pub(crate) fn verify(&self, records: &DeploymentRecords) -> Result<(), RecordError> {
        self.transaction.verify(records)
    }

    /// Prove the selection read from this owner's record. The inventory
    /// acquires its artifact backing before releasing the transaction.
    pub(in crate::catalog) fn selected(
        &self,
        app: &str,
    ) -> Result<(DeploymentReceipt, TemplateReference, SelectionProof), RecordError> {
        if app.trim().is_empty() {
            return Err(RecordError::Identity(app.into()));
        }
        let records = self.transaction.records()?;
        let selection = match records.read(&records.path(app)) {
            Err(RecordError::Protection(protected::PrivateFileError::Missing(_))) => {
                return Err(RecordError::Missing(app.to_owned()))
            }
            result => result?,
        };
        if selection.owner != self.owner || selection.receipt.policy().name != app {
            return Err(RecordError::Identity(app.to_owned()));
        }
        let template = selection.receipt.template();
        let proof = records
            .0
            .authority
            .selected(&template)
            .map_err(|_| RecordError::Identity(app.to_owned()))?;
        Ok((selection.receipt, template, proof))
    }
}
