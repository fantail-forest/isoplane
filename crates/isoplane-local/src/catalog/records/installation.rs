use crate::catalog::{DeploymentRecords, PublicationIntent};
use isoplane_contracts::lifecycle::PublicationCondition;
use isoplane_contracts::lifecycle::TemplateReference;
use isoplane_contracts::lifecycle::{RegistrationSource, SelectionAuthority, SelectionVerifier};
use isoplane_providers::application_metadata_source::{Descriptor, RecordError as MetadataError};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use crate::artifacts::{ArtifactCollection, ArtifactLease};
use crate::protected;
use serde::{Deserialize, Serialize};

use crate::artifacts::DeploymentReceipt;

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

pub(crate) fn io(operation: &'static str, path: &Path, source: std::io::Error) -> RecordError {
    RecordError::Io {
        operation,
        path: path.to_owned(),
        source,
    }
}

/// The last local owner releases exclusion explicitly. A child process
/// may still hold a copy of the descriptor between fork and exec.
struct ExclusiveFile(File);

impl Drop for ExclusiveFile {
    fn drop(&mut self) {
        if let Err(error) = fs4::FileExt::unlock(&self.0) {
            tracing::warn!(%error, "could not unlock installation file before close");
        }
    }
}

/// Excludes startup and other producers through the final installation handoff.
pub struct DeploymentLock {
    _held: ExclusiveFile,
    staged: std::sync::OnceLock<Arc<Deployment>>,
    authority: Arc<SelectionAuthority>,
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
    registry: PathBuf,
}

impl StagedRecord {
    pub(crate) fn descriptor(&self) -> &Descriptor {
        &self.deployment.initial
    }

    pub(crate) fn registry(&self) -> &Path {
        &self.registry
    }

    pub(crate) fn producer(&self) -> Arc<DeploymentLock> {
        self.producer.clone()
    }

    pub(in crate::catalog) fn bind(
        &self,
        actual: &PublicationCondition,
    ) -> Result<super::BoundRevision, MetadataError> {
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

/// Exclusive right to bind the operator socket in this installation.
pub struct DaemonLease {
    _held: ExclusiveFile,
    authority: Arc<SelectionAuthority>,
    root: PathBuf,
}

impl DaemonLease {
    pub fn root(&self) -> &Path {
        &self.root
    }
}

fn lock_file(path: &Path, wait: bool) -> Result<ExclusiveFile, RecordError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .map_err(|e| io("opening lock", path, e))?;
    if wait {
        fs4::FileExt::lock(&file).map_err(|e| io("locking", path, e))?;
    } else {
        match fs4::FileExt::try_lock(&file) {
            Ok(()) => {}
            Err(fs4::TryLockError::WouldBlock) => {
                return Err(RecordError::Busy(path.display().to_string()));
            }
            Err(fs4::TryLockError::Error(error)) => {
                return Err(io("locking", path, error));
            }
        }
    }
    Ok(ExclusiveFile(file))
}

struct Transaction {
    _local: parking_lot::MutexGuard<'static, ()>,
    _file: ExclusiveFile,
}

fn transaction(registry: &Path) -> Result<Transaction, RecordError> {
    static LOCAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let local = LOCAL.lock();
    Ok(Transaction {
        _local: local,
        _file: lock_file(&registry.join("store.lock"), true)?,
    })
}

pub(crate) fn new_publication(
    registry: &Path,
) -> Result<(tempfile::TempDir, ArtifactLease), RecordError> {
    let _transaction = transaction(registry)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("artifact-");
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let directory = builder
        .tempdir_in(registry)
        .map_err(|error| io("creating publication", registry, error))?;
    let owner = ArtifactLease::create(directory.path())
        .map_err(|error| io("owning publication", directory.path(), error))?;
    Ok((directory, owner))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    owner: String,
    receipt: DeploymentReceipt,
}

/// The selected artifact and the lease keeping its recovery pathname available.
pub struct DeploymentPin {
    source: RegistrationSource,
    /// Preparation reference selected for the application.
    receipt: DeploymentReceipt,
    lease: Arc<ArtifactLease>,
    authority: PinAuthority,
}

enum PinAuthority {
    Publisher {
        owner: String,
        producer: Weak<DeploymentLock>,
    },
    Readback,
    Reader(DeploymentRecords),
}

impl DeploymentPin {
    pub fn source(&self) -> RegistrationSource {
        self.source.clone()
    }

    /// Pin the artifact produced under an exclusive staging lease.
    pub(crate) fn from_publication(
        owner: &str,
        producer: &Arc<DeploymentLock>,
        receipt: DeploymentReceipt,
        lease: ArtifactLease,
    ) -> Self {
        Self {
            source: RegistrationSource::Candidate,
            receipt,
            lease: lease.into(),
            authority: PinAuthority::Publisher {
                owner: owner.to_owned(),
                producer: Arc::downgrade(producer),
            },
        }
    }

    pub fn receipt(&self) -> &DeploymentReceipt {
        &self.receipt
    }

    /// The publisher retains its original lease through selection. This
    /// readback pin cannot trigger retirement while it verifies staging.
    pub(crate) fn readback(&self) -> Self {
        Self {
            source: RegistrationSource::Candidate,
            receipt: self.receipt.clone(),
            lease: self.lease.clone(),
            authority: PinAuthority::Readback,
        }
    }

    pub(crate) fn into_parts(self) -> (DeploymentReceipt, ArtifactBacking) {
        let lease = ArtifactBacking {
            _owner: self.lease,
            _cleanup: match self.authority {
                PinAuthority::Reader(store) => Some(RetiredArtifact {
                    app: self.receipt.manifest.name.clone(),
                    key: String::from(self.receipt.artifact_key.clone()),
                    store,
                }),
                PinAuthority::Publisher { .. } | PinAuthority::Readback => None,
            },
        };
        (self.receipt, lease)
    }
}

/// The activator keeps the recovery directory pinned through the last execution,
/// including terminal cleanup that outlives its HTTP transport.
pub struct ArtifactBacking {
    // Fields drop in order: the collector may claim this artifact only after the owner releases it.
    _owner: Arc<ArtifactLease>,
    _cleanup: Option<RetiredArtifact>,
}

struct RetiredArtifact {
    app: String,
    key: String,
    store: DeploymentRecords,
}

impl Drop for RetiredArtifact {
    fn drop(&mut self) {
        if let Err(error) = self.store.collect_retired(&self.app, &self.key) {
            tracing::warn!(%error, "could not reclaim drained artifact");
        }
    }
}

/// The writer consumes these exact bytes once, after first activation.
/// Abandoning a provisional route has no storage side effects.
pub(in crate::catalog) struct PendingSelection {
    store: DeploymentRecords,
    owner: String,
    app: String,
    bytes: Vec<u8>,
}

impl PendingSelection {
    pub(in crate::catalog) fn commit(self) -> Result<(), RecordError> {
        self.store.select_bytes(&self.owner, &self.app, &self.bytes)
    }
}

/// One current selection per application; retired artifacts have no historical records.
#[derive(Clone)]
pub struct Installation {
    authority: Arc<SelectionAuthority>,
    root: PathBuf,
    selected: PathBuf,
    registry: PathBuf,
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
        if !Arc::ptr_eq(&self.0.authority, &producer.authority)
            || descriptor.owner.trim().is_empty()
        {
            return Err(MetadataError::Denied);
        }
        let revision = &descriptor.condition.revision;
        if descriptor.template.is_some()
            || descriptor.condition.baseline.is_some()
            || revision.app.trim().is_empty()
            || revision.version.trim().is_empty()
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
            registry: self.0.registry.clone(),
        })
    }

    pub(crate) fn registry(&self) -> &Path {
        &self.0.registry
    }
    pub fn verifier(&self) -> SelectionVerifier {
        self.0.authority.verifier()
    }
    /// Resolve the operator-owned registry without opening the catalog.
    pub(crate) fn registry_path(root: &Path) -> PathBuf {
        root.join("registry")
    }

    /// Opens protected local state, creating empty directories when absent.
    pub fn open(root: &Path) -> Result<Self, RecordError> {
        protected::directory(root)?;
        let selected = root.join("selected");
        let registry = Self::registry_path(root);
        protected::directory(&selected)?;
        Ok(Self(Installation {
            authority: Arc::new(SelectionAuthority::issue()),
            root: root.to_owned(),
            selected,
            registry,
        }))
    }

    /// Excludes another daemon using the same application state until dropped.
    pub fn daemon(&self) -> Result<DaemonLease, RecordError> {
        Ok(DaemonLease {
            authority: self.0.authority.clone(),
            _held: lock_file(&self.0.root.join("daemon.lock"), false)?,
            root: self.0.root.clone(),
        })
    }

    /// Serializes local deployment producers without blocking a serving daemon.
    pub fn deployment(&self) -> Result<DeploymentLock, RecordError> {
        Ok(DeploymentLock {
            staged: std::sync::OnceLock::new(),
            authority: self.0.authority.clone(),
            _held: lock_file(&self.0.root.join("deploy.lock"), false)?,
        })
    }

    fn transaction(&self) -> Result<Transaction, RecordError> {
        transaction(&self.0.registry)
    }

    fn path(&self, app: &str) -> PathBuf {
        self.0
            .selected
            .join(format!("{}.json", blake3::hash(app.as_bytes()).to_hex()))
    }

    fn read(&self, path: &Path) -> Result<Selection, RecordError> {
        let bytes = protected::read(path, MAX_SELECTION_BYTES + 1)?;
        if bytes.len() > MAX_SELECTION_BYTES {
            return Err(RecordError::TooLarge(path.to_owned()));
        }
        serde_json::from_slice(&bytes).map_err(|source| RecordError::Record {
            path: path.to_owned(),
            source,
        })
    }

    pub(in crate::catalog) fn read_selections<'a>(
        &'a self,
        owner: &'a str,
    ) -> Result<SelectionRead<'a>, RecordError> {
        if owner.trim().is_empty() {
            return Err(RecordError::Identity(owner.to_owned()));
        }
        Ok(SelectionRead {
            records: self,
            owner,
            _transaction: self.transaction()?,
        })
    }

    #[cfg(test)]
    fn load(&self, owner: &str, apps: &[&str]) -> Result<Vec<DeploymentPin>, RecordError> {
        let read = self.read_selections(owner)?;
        apps.iter().map(|app| read.pin(app)).collect()
    }

    pub(in crate::catalog) fn candidate(
        &self,
        receipt: DeploymentReceipt,
    ) -> Result<DeploymentPin, RecordError> {
        let _transaction = self.transaction()?;
        self.pin(receipt)
    }

    fn pin(&self, receipt: DeploymentReceipt) -> Result<DeploymentPin, RecordError> {
        let directory = self.artifact(&receipt);
        let lease = ArtifactLease::try_acquire(&directory)
            .map_err(|e| io("pinning installed artifact", &directory, e))?
            .ok_or_else(|| RecordError::Busy(directory.display().to_string()))?;
        Ok(DeploymentPin {
            source: RegistrationSource::Candidate,
            receipt,
            lease: lease.into(),
            authority: PinAuthority::Reader(self.clone()),
        })
    }

    fn artifact(&self, receipt: &DeploymentReceipt) -> PathBuf {
        self.0
            .registry
            .join(String::from(receipt.artifact_key.clone()))
    }

    pub(in crate::catalog) fn same_installation(&self, records: &Self) -> bool {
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
        let app = &receipt.manifest.name;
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
        let path = self.path(&receipt.manifest.name);
        let selection = Selection {
            owner: owner.to_owned(),
            receipt: receipt.clone(),
        };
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
    pub(in crate::catalog) fn verified(
        &self,
        owner: &str,
        pin: &DeploymentPin,
        reference: &TemplateReference,
    ) -> Result<Arc<DeploymentLock>, RecordError> {
        let receipt = pin.receipt();
        let deny = || RecordError::Identity(receipt.manifest.name.clone());
        let PinAuthority::Publisher {
            owner: issued,
            producer,
        } = &pin.authority
        else {
            return Err(deny());
        };
        let producer = producer.upgrade().ok_or_else(deny)?;
        if owner != issued || !Arc::ptr_eq(&self.0.authority, &producer.authority) {
            return Err(deny());
        }
        let record = producer
            .staged
            .get()
            .and_then(|d| d.bound.get())
            .ok_or_else(deny)?;
        let descriptor = record.describe(&reference.revision).map_err(|_| deny())?;
        if descriptor.owner != owner
            || descriptor.policy != receipt.manifest
            || descriptor.condition != receipt.condition()
            || descriptor.template.as_ref() != Some(reference)
            || receipt.template().as_ref().ok() != Some(reference)
        {
            return Err(deny());
        }
        Ok(producer)
    }

    pub(in crate::catalog) fn select(
        &self,
        exclusive: &DaemonLease,
        owner: &str,
        pin: &DeploymentPin,
        reference: &TemplateReference,
    ) -> Result<(), RecordError> {
        if !Arc::ptr_eq(&self.0.authority, &exclusive.authority) {
            return Err(RecordError::Identity(reference.revision.app.clone()));
        }
        let _producer = self.verified(owner, pin, reference)?;
        self.encode(owner, pin.receipt())?.commit()
    }

    #[cfg(test)]
    fn select_receipt(&self, owner: &str, receipt: &DeploymentReceipt) -> Result<(), RecordError> {
        self.encode(owner, receipt)?.commit()
    }

    pub(in crate::catalog) fn prepare_selection(
        &self,
        intent: &PublicationIntent,
    ) -> Result<PendingSelection, RecordError> {
        self.encode(&intent.owner, &intent.receipt)
    }

    fn encode(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
    ) -> Result<PendingSelection, RecordError> {
        Ok(PendingSelection {
            bytes: self.selection_bytes(owner, receipt)?,
            owner: owner.to_owned(),
            app: receipt.manifest.name.clone(),
            store: self.clone(),
        })
    }

    fn select_bytes(&self, owner: &str, app: &str, bytes: &[u8]) -> Result<(), RecordError> {
        let _transaction = self.transaction()?;
        if owner.trim().is_empty() || app.trim().is_empty() {
            return Err(RecordError::Identity(app.to_owned()));
        }
        let path = self.path(app);
        match self.read(&path) {
            Ok(old) if old.owner != owner || old.receipt.manifest.name != app => {
                return Err(RecordError::Identity(app.to_owned()));
            }
            Ok(_) | Err(RecordError::Protection(protected::PrivateFileError::Missing(_))) => {}
            Err(error) => return Err(error),
        }
        let mut temporary = tempfile::NamedTempFile::new_in(&self.0.selected)
            .map_err(|e| io("creating selection", &path, e))?;
        temporary
            .write_all(bytes)
            .map_err(|e| io("writing selection", &path, e))?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|e| io("flushing selection", &path, e))?;
        temporary
            .persist(&path)
            .map_err(|e| io("selecting application", &path, e.error))?;
        File::open(&self.0.selected)
            .and_then(|directory| directory.sync_all())
            .map_err(|source| RecordError::Durability {
                app: app.to_owned(),
                source,
            })
    }

    /// Retires applications removed from a successfully restored host configuration.
    pub(in crate::catalog) fn retain_configured(
        &self,
        restored: crate::catalog::routes::publication::RestoredSet<'_>,
    ) -> Result<(), RecordError> {
        let owner = restored.owner(self)?;
        let _transaction = self.transaction()?;
        let mut obsolete = Vec::new();
        for entry in std::fs::read_dir(&self.0.selected)
            .map_err(|e| io("reading selections", &self.0.selected, e))?
        {
            let path = entry
                .map_err(|e| io("reading selection", &self.0.selected, e))?
                .path();
            if !path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                continue;
            }
            let selection = self.read(&path)?;
            let app = &selection.receipt.manifest.name;
            if selection.owner != owner || self.path(app) != path {
                return Err(RecordError::Identity(app.clone()));
            }
            if !restored.contains(app) {
                obsolete.push(path);
            }
        }
        for path in obsolete {
            std::fs::remove_file(&path)
                .map_err(|e| io("retiring removed application", &path, e))?;
        }
        File::open(&self.0.selected)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| io("flushing selections", &self.0.selected, e))
    }

    fn flush_selections(&self) -> Result<(), RecordError> {
        File::open(&self.0.selected)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| {
                io(
                    "flushing selected deployments before reclamation",
                    &self.0.selected,
                    e,
                )
            })
    }

    /// Removes only unselected app artifacts whose producer and execution leases have ended.
    /// Shared runtime baselines and the uninitialized compiler cache remain reusable.
    pub fn collect(&self) -> Result<(), RecordError> {
        let _transaction = self.transaction()?;
        self.flush_selections()?;
        let mut selected = HashSet::new();
        for entry in std::fs::read_dir(&self.0.selected)
            .map_err(|e| io("reading selections", &self.0.selected, e))?
        {
            let path = entry
                .map_err(|e| io("reading selection", &self.0.selected, e))?
                .path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let selection = self.read(&path)?;
                if self.path(&selection.receipt.manifest.name) != path {
                    return Err(RecordError::Identity(selection.receipt.manifest.name));
                }
                selected.insert(String::from(selection.receipt.artifact_key));
            }
        }
        ArtifactCollection::at(&self.0.registry).collect(&selected)
    }

    fn collect_retired(&self, app: &str, key: &str) -> Result<(), RecordError> {
        let _transaction = self.transaction()?;
        match self.read(&self.path(app)) {
            Ok(selection) => {
                if selection.receipt.manifest.name != app {
                    return Err(RecordError::Identity(app.to_owned()));
                }
                if String::from(selection.receipt.artifact_key) == key {
                    return Ok(());
                }
            }
            Err(RecordError::Protection(protected::PrivateFileError::Missing(_))) => {}
            Err(error) => return Err(error),
        }
        self.flush_selections()?;
        ArtifactCollection::at(&self.0.registry).retired(key)
    }
}

/// Startup owns this read transaction only while it is acquiring every
/// configured pin. A candidate read can never issue a selection proof.
pub(in crate::catalog) struct SelectionRead<'a> {
    records: &'a DeploymentRecords,
    owner: &'a str,
    _transaction: Transaction,
}

impl SelectionRead<'_> {
    pub(in crate::catalog) fn pin(&self, app: &str) -> Result<DeploymentPin, RecordError> {
        if app.trim().is_empty() {
            return Err(RecordError::Identity(app.into()));
        }
        let selection = match self.records.read(&self.records.path(app)) {
            Err(RecordError::Protection(protected::PrivateFileError::Missing(_))) => {
                return Err(RecordError::Missing(app.to_owned()))
            }
            result => result?,
        };
        if selection.owner != self.owner || selection.receipt.manifest.name != app {
            return Err(RecordError::Identity(app.to_owned()));
        }
        let template = selection
            .receipt
            .template()
            .map_err(|_| RecordError::Identity(app.to_owned()))?;
        let proof = self
            .records
            .0
            .authority
            .selected(&template)
            .map_err(|_| RecordError::Identity(app.to_owned()))?;
        let mut pin = self.records.pin(selection.receipt)?;
        pin.source = RegistrationSource::Selected(proof);
        Ok(pin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts::ArtifactLocator;

    fn store() -> (tempfile::TempDir, DeploymentRecords) {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let store = DeploymentRecords::open(root.path()).unwrap();
        protected::directory(&store.0.registry).unwrap();
        (root, store)
    }

    #[test]
    fn startup_releases_exclusion_even_while_a_child_inherits_the_file() {
        let (_root, records) = store();
        let startup = records.deployment().unwrap();
        // A child between fork and exec holds the same open file description.
        let inherited = startup._held.0.try_clone().unwrap();
        assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
        drop(startup);
        let next = records
            .deployment()
            .expect("the child must not prolong startup");
        drop(inherited);
        assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
        drop(next);
    }

    fn publication(
        store: &DeploymentRecords,
        app: &str,
        version: &str,
    ) -> (DeploymentReceipt, ArtifactLease, PathBuf) {
        let directory = tempfile::Builder::new()
            .prefix("artifact-")
            .tempdir_in(&store.0.registry)
            .unwrap();
        let lease = ArtifactLease::create(directory.path()).unwrap();
        let path = directory.keep();
        let receipt = DeploymentReceipt {
            inputs: crate::artifacts::StoredInputs::fixture(
                isoplane_contracts::identity::SettingsIdentity([0; 32]),
            ),
            version: version.into(),
            artifact_key: ArtifactLocator::try_from(
                path.file_name().unwrap().to_str().unwrap().to_owned(),
            )
            .unwrap(),
            manifest_sha256: "00".repeat(32),
            settings_digest: "11".repeat(32),
            runtime_profile: isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
                sdk_version: "1.0.0".into(),
            },
            manifest: toml::from_str(&format!("name = {app:?}")).unwrap(),
        };
        (receipt, lease, path)
    }

    #[tokio::test]
    async fn the_complete_inventory_is_pinned_in_configuration_order_or_nothing_is_held() {
        use crate::catalog::LocalApplicationCatalog;
        use isoplane_providers::application_metadata_source::{
            ApplicationMetadataSource, LookupError,
        };
        let (_root, records) = store();
        let (alpha, pin, path) = publication(&records, "alpha", "first");
        records.select_receipt("owner", &alpha).unwrap();
        drop(pin);

        let startup = |names: &[&str]| LocalApplicationCatalog::startup(&records, "owner", names);
        assert!(startup(&[]).selected().await.unwrap().is_empty());
        let incomplete = startup(&["alpha", "beta"]);
        assert!(matches!(
            incomplete.selected().await,
            Err(LookupError::Unknown)
        ));
        assert!(matches!(incomplete.failure(),Some(RecordError::Missing(app)) if app=="beta"));
        assert!(ArtifactLease::try_acquire(&path).unwrap().is_some());

        let (mut beta, pin, _) = publication(&records, "beta", "second");
        beta.runtime_profile = isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
            sdk_version: "2.0.1".into(),
        };
        records.select_receipt("owner", &beta).unwrap();
        drop(pin);
        let complete = startup(&["beta", "alpha"]).selected().await.unwrap();
        assert_eq!(complete.len(), 2);
        for (loaded, receipt) in complete.iter().zip([&beta, &alpha]) {
            assert_eq!(loaded.revision, receipt.revision());
            assert_eq!(loaded.policy, receipt.manifest);
            assert_eq!(loaded.runtime, receipt.runtime_profile);
            assert_eq!(loaded.template, receipt.template().unwrap());
            records
                .verifier()
                .check(&loaded.proof, &loaded.template)
                .unwrap();
        }
        assert!(ArtifactLease::try_acquire(&path).unwrap().is_none());
        drop(complete);
        assert!(ArtifactLease::try_acquire(&path).unwrap().is_some());
        let foreign = LocalApplicationCatalog::startup(&records, "other", &["alpha"]);
        assert!(matches!(foreign.selected().await, Err(LookupError::Denied)));
    }

    #[test]
    fn an_installation_can_only_complete_the_record_it_staged() {
        let (_root, records) = store();
        let (_other, other) = store();
        let producer = Arc::new(records.deployment().unwrap());
        let (receipt, _pin, _) = publication(&records, "app", "version");
        let mut condition = receipt.condition();
        condition.baseline = None;
        let descriptor = Descriptor {
            condition,
            owner: "owner".into(),
            policy: receipt.manifest.clone(),
            template: None,
        };
        assert!(matches!(
            other.create(producer.clone(), descriptor.clone()),
            Err(MetadataError::Denied)
        ));
        let staged = records
            .create(producer.clone(), descriptor.clone())
            .unwrap();
        let second = records
            .create(producer.clone(), descriptor.clone())
            .unwrap();
        assert_eq!(second.descriptor(), staged.descriptor());
        let mut rival = descriptor.clone();
        rival.condition.settings.0[0] ^= 1;
        assert!(matches!(
            records.create(producer.clone(), rival),
            Err(MetadataError::Stale)
        ));
        let mut changed = receipt.condition();
        changed.bundle[0] ^= 1;
        assert!(matches!(staged.bind(&changed), Err(MetadataError::Stale)));
        assert!(matches!(
            staged.bind(&descriptor.condition),
            Err(MetadataError::Stale)
        ));
        let bound = staged.bind(&receipt.condition()).unwrap();
        let current = receipt.template().unwrap();
        bound
            .commit_template(receipt.condition(), current.clone())
            .unwrap();
        let again = second.bind(&receipt.condition()).unwrap();
        assert_eq!(
            again.describe(&receipt.revision()).unwrap().template,
            Some(current)
        );
        let mut other_base = receipt.condition();
        other_base.baseline.as_mut().unwrap()[0] ^= 1;
        assert!(matches!(
            second.bind(&other_base),
            Err(MetadataError::Stale)
        ));
        drop(producer);
        assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
        drop((staged, second));
        drop(records.deployment().unwrap());
    }

    #[test]
    fn offline_selection_requires_both_owners_and_the_exact_publication() {
        let (_root, records) = store();
        let (_other, foreign) = store();
        let exclusive = records.daemon().unwrap();
        let producer = Arc::new(records.deployment().unwrap());
        let (first, lease, _) = publication(&records, "app", "one");
        let reference = first.template().unwrap();
        let pin = DeploymentPin::from_publication("owner", &producer, first.clone(), lease);
        let other = foreign.daemon().unwrap();
        assert!(records
            .select(&exclusive, "owner", &pin, &reference)
            .is_err());
        let mut condition = first.condition();
        condition.baseline = None;
        let staged = records
            .create(
                producer.clone(),
                Descriptor {
                    owner: "owner".into(),
                    policy: first.manifest.clone(),
                    condition,
                    template: None,
                },
            )
            .unwrap();
        let publication = staged.bind(&first.condition()).unwrap();
        assert!(records
            .select(&exclusive, "owner", &pin, &reference)
            .is_err());
        publication
            .commit_template(first.condition(), reference.clone())
            .unwrap();
        drop(staged);
        assert!(records.select(&other, "owner", &pin, &reference).is_err());
        assert!(records
            .select(&exclusive, "other", &pin, &reference)
            .is_err());
        assert!(records
            .select(&exclusive, "owner", &pin.readback(), &reference)
            .is_err());
        let mut changed = reference.clone();
        changed.settings.0[0] ^= 1;
        assert!(records.select(&exclusive, "owner", &pin, &changed).is_err());
        assert!(foreign.select(&other, "owner", &pin, &reference).is_err());
        assert!(!records.path("app").exists());
        records
            .select(&exclusive, "owner", &pin, &reference)
            .unwrap();
        records.confirm_receipt("owner", &first).unwrap();
        drop(producer);
        assert!(records
            .select(&exclusive, "owner", &pin, &reference)
            .is_err());
    }

    #[test]
    fn pending_selection_owns_the_checked_bytes_until_a_single_commit() {
        let (_root, records) = store();
        let (one, _pin, _) = publication(&records, "app", "one");
        let mut intent = PublicationIntent {
            owner: "owner".into(),
            hosts: vec!["app.local".into()],
            receipt: one.clone(),
        };
        let pending = records.prepare_selection(&intent).unwrap();
        drop(records.prepare_selection(&intent).unwrap());
        assert!(!records.path("app").exists());
        intent.receipt.version.push('x');
        pending.commit().unwrap();
        records.confirm_receipt("owner", &one).unwrap();
        assert!(records.confirm_selection(&intent).is_err());
    }

    #[test]
    fn replacement_retains_only_the_selected_and_live_backing_artifacts() {
        let (_root, store) = store();
        let (old, producer, old_path) = publication(&store, "one", "first");
        store.select_receipt("owner", &old).unwrap();
        drop(producer);
        let running = store.load("owner", &["one"]).unwrap();
        let (second, producer, second_path) = publication(&store, "one", "second");
        store.select_receipt("owner", &second).unwrap();
        drop(producer);
        let (third, producer, third_path) = publication(&store, "one", "third");
        store.select_receipt("owner", &third).unwrap();
        drop(producer);
        store.collect().unwrap();
        assert!(
            old_path.is_dir(),
            "the active recovery pathname must remain available"
        );
        assert!(
            !second_path.exists(),
            "unused intermediate deployment is not history"
        );
        assert!(
            third_path.is_dir(),
            "selection survives without a running daemon"
        );
        let (_, execution) = running.into_iter().next().unwrap().into_parts();
        protected::write_new(&store.path("unrelated"), b"{").unwrap();
        drop(execution);
        assert!(!old_path.exists(), "retirement follows the last live owner");
        assert_eq!(
            store.load("owner", &["one"]).unwrap()[0].receipt.version,
            "third"
        );
    }

    #[test]
    fn abandoned_preparation_cannot_replace_or_reclaim_another_apps_selection() {
        let (_root, store) = store();
        let (first, owner, first_path) = publication(&store, "one", "first");
        store.select_receipt("owner", &first).unwrap();
        drop(owner);
        let before = std::fs::read(store.path("one")).unwrap();
        let (_failed, producer, failed_path) = publication(&store, "two", "failed");
        store.collect().unwrap();
        assert!(
            failed_path.exists(),
            "a producer owns its unpublished output"
        );
        drop(producer);
        store.collect().unwrap();
        assert!(!failed_path.exists());
        assert!(first_path.exists());
        assert_eq!(std::fs::read(store.path("one")).unwrap(), before);
        assert!(matches!(
            store.load("owner", &["two"]),
            Err(RecordError::Missing(_))
        ));
    }

    #[test]
    fn corrupt_selection_refuses_both_replacement_and_garbage_collection() {
        let (_root, store) = store();
        let (first, producer, first_path) = publication(&store, "one", "first");
        store.select_receipt("owner", &first).unwrap();
        drop(producer);
        std::fs::write(store.path("one"), b"broken record").unwrap();
        let (next, producer, next_path) = publication(&store, "one", "next");
        assert!(matches!(
            store.select_receipt("owner", &next),
            Err(RecordError::Record { .. })
        ));
        drop(producer);
        assert!(matches!(store.collect(), Err(RecordError::Record { .. })));
        assert!(first_path.exists() && next_path.exists());
        assert_eq!(std::fs::read(store.path("one")).unwrap(), b"broken record");
    }

    #[test]
    fn oversized_records_and_owner_changes_are_refused_without_replacement() {
        let (_root, store) = store();
        let (receipt, _producer, _path) = publication(&store, "one", "first");
        store.select_receipt("owner", &receipt).unwrap();
        let before = std::fs::read(store.path("one")).unwrap();
        assert!(matches!(
            store.select_receipt("other", &receipt),
            Err(RecordError::Identity(_))
        ));
        assert_eq!(std::fs::read(store.path("one")).unwrap(), before);
        let mut oversized = before;
        oversized.resize(1024 * 1024, b' ');
        oversized.push(b'x');
        std::fs::write(store.path("one"), oversized).unwrap();
        assert!(matches!(store.collect(), Err(RecordError::TooLarge(_))));
    }

    #[test]
    fn oversized_replacements_preserve_readable_selections_and_collection() {
        fn sized(mut receipt: DeploymentReceipt, bytes: usize) -> DeploymentReceipt {
            receipt.manifest.bindings.fetch_allowlist = Some(vec![String::new()]);
            let overhead = serde_json::to_vec(&Selection {
                owner: "owner".into(),
                receipt: receipt.clone(),
            })
            .unwrap()
            .len();
            receipt.manifest.bindings.fetch_allowlist = Some(vec!["x".repeat(bytes - overhead)]);
            receipt
        }

        let (_root, store) = store();
        let (first, producer, first_path) = publication(&store, "one", "first");
        let first = sized(first, 1024 * 1024);
        store.select_receipt("owner", &first).unwrap();
        drop(producer);
        let before = std::fs::read(store.path("one")).unwrap();
        assert_eq!(before.len(), 1024 * 1024);
        assert_eq!(
            store.load("owner", &["one"]).unwrap()[0].receipt.version,
            "first"
        );

        let (sibling, producer, sibling_path) = publication(&store, "two", "sibling");
        store.select_receipt("owner", &sibling).unwrap();
        drop(producer);
        let sibling_before = std::fs::read(store.path("two")).unwrap();
        let (next, producer, next_path) = publication(&store, "one", "next");
        let next = sized(next, 1024 * 1024 + 1);
        assert!(matches!(
            store.select_receipt("owner", &next),
            Err(RecordError::TooLarge(_))
        ));
        assert_eq!(std::fs::read(store.path("one")).unwrap(), before);
        assert_eq!(std::fs::read(store.path("two")).unwrap(), sibling_before);
        drop(producer);
        store.collect().unwrap();
        assert!(first_path.is_dir() && sibling_path.is_dir());
        assert!(!next_path.exists());
        assert_eq!(
            store.load("owner", &["one"]).unwrap()[0].receipt.version,
            "first"
        );
    }

    #[test]
    fn configured_app_retirement_preserves_current_apps_and_live_old_files() {
        let (_root, store) = store();
        let (first, producer, path) = publication(&store, "one", "first");
        store.select_receipt("owner", &first).unwrap();
        drop(producer);
        let running = store.load("owner", &["one"]).unwrap();
        let routes = crate::catalog::RoutePublication::installed(store.clone(), "owner", 2);
        let mut guard = routes.begin_startup().unwrap();
        routes.finish_startup(&mut guard, &[]).unwrap();
        drop(guard);
        store.collect().unwrap();
        assert!(path.exists());
        assert!(matches!(
            store.load("owner", &["one"]),
            Err(RecordError::Missing(_))
        ));
        drop(running);
        store.collect().unwrap();
        assert!(!path.exists());
    }
    #[test]
    fn collection_reclaims_a_crash_before_marker_creation_but_never_an_allocated_owner() {
        let (_root, store) = store();
        let abandoned = store.0.registry.join("artifact-crashed");
        {
            let _transaction = store.transaction().unwrap();
            std::fs::create_dir(&abandoned).unwrap();
        }
        let (active, owner) = new_publication(&store.0.registry).unwrap();
        store.collect().unwrap();
        assert!(!abandoned.exists());
        assert!(active.path().is_dir());
        let path = active.keep();
        drop(owner);
        store.collect().unwrap();
        assert!(!path.exists());
    }
    #[test]
    fn durable_selection_is_bound_to_the_full_receipt_and_issuing_installation() {
        use isoplane_contracts::lifecycle::LifecycleError;
        let (root, records) = store();
        let (receipt, producer, _) = publication(&records, "app", "v1");
        records.select_receipt("owner", &receipt).unwrap();
        drop(producer);
        let candidate = records.candidate(receipt.clone()).unwrap();
        assert!(matches!(candidate.source(), RegistrationSource::Candidate));
        drop(candidate);
        let selected = records.load("owner", &["app"]).unwrap();
        let RegistrationSource::Selected(proof) = selected[0].source() else {
            panic!("startup did not supply proof")
        };
        let image = receipt.template().unwrap();
        let verifier = records.verifier();
        verifier.check(&proof, &image).unwrap();
        let unrelated = DeploymentRecords::open(root.path()).unwrap();
        assert_eq!(
            unrelated.verifier().check(&proof, &image),
            Err(LifecycleError::Denied)
        );
        let mut other = receipt.clone();
        other.settings_digest = "af".repeat(32);
        assert_eq!(
            verifier.check(&proof, &other.template().unwrap()),
            Err(LifecycleError::Stale)
        );
        records.confirm_receipt("owner", &receipt).unwrap();
        assert!(matches!(
            records.confirm_receipt("owner", &other),
            Err(RecordError::Identity(_))
        ));
        let mut changed = receipt;
        changed.manifest.bindings.fetch_allowlist = Some(vec![]);
        assert!(matches!(
            records.confirm_receipt("owner", &changed),
            Err(RecordError::Identity(_))
        ));
    }

    #[test]
    fn startup_excludes_producers_until_readiness_even_for_an_empty_inventory() {
        use crate::catalog::{PublicationError, RoutePublication};
        let (_root, records) = store();
        let (receipt, pin, _) = publication(&records, "old", "v1");
        records.select_receipt("owner", &receipt).unwrap();
        drop(pin);
        let routes = RoutePublication::installed(records.clone(), "owner", 5);
        let peer = RoutePublication::installed(records.clone(), "owner", 5);
        let producer = records.deployment().unwrap();
        assert!(matches!(
            routes.begin_startup(),
            Err(PublicationError::Unavailable)
        ));
        drop(producer);
        let mut guard = routes.begin_startup().unwrap();
        assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
        assert!(matches!(
            peer.begin_startup(),
            Err(PublicationError::Unavailable)
        ));
        assert_eq!(
            routes.finish_startup(&mut guard, &["unregistered"]),
            Err(PublicationError::Stale)
        );
        records
            .confirm_receipt("owner", &receipt)
            .expect("a failed set must not remove omitted applications");
        routes.finish_startup(&mut guard, &[]).unwrap();
        assert!(matches!(
            records.load("owner", &["old"]),
            Err(RecordError::Missing(_))
        ));
        assert!(
            matches!(records.deployment(), Err(RecordError::Busy(_))),
            "the guard still owns startup until listeners are ready"
        );
        drop(guard);
        drop(records.deployment().unwrap());
        assert!(matches!(
            routes.begin_startup(),
            Err(PublicationError::Unavailable)
        ));
    }

    #[test]
    fn a_guard_is_bound_to_the_routes_that_acquired_it() {
        use crate::catalog::{PublicationError, RoutePublication};
        let (_root, records) = store();
        let (_other, foreign) = store();
        let routes = RoutePublication::installed(records.clone(), "owner", 1);
        let peer = RoutePublication::installed(foreign, "owner", 1);
        let mut guard = routes.begin_startup().unwrap();
        let _peer_guard = peer.begin_startup().unwrap();
        assert_eq!(
            peer.finish_startup(&mut guard, &[]),
            Err(PublicationError::Denied)
        );
        drop(guard);
        let mut fresh = routes.begin_startup().unwrap();
        routes.finish_startup(&mut fresh, &[]).unwrap();
    }
}
