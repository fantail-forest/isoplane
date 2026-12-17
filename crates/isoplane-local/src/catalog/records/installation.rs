use crate::catalog::DeploymentRecords;
use isoplane_contracts::lifecycle::{RegistrationSource, SelectionAuthority, SelectionVerifier};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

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
}

/// Exclusive right to bind the operator socket in this installation.
pub struct DaemonLease {
    _held: ExclusiveFile,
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

pub fn new_publication(registry: &Path) -> Result<(tempfile::TempDir, ArtifactLease), RecordError> {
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
    lease: std::sync::Arc<ArtifactLease>,
    store: Option<DeploymentRecords>,
}

impl DeploymentPin {
    pub fn source(&self) -> RegistrationSource {
        self.source.clone()
    }

    /// Pin the artifact produced under an exclusive staging lease.
    pub(crate) fn from_publication(receipt: DeploymentReceipt, lease: ArtifactLease) -> Self {
        Self {
            source: RegistrationSource::Candidate,
            receipt,
            lease: lease.into(),
            store: None,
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
            store: None,
        }
    }

    pub(crate) fn into_parts(self) -> (DeploymentReceipt, ArtifactBacking) {
        let lease = ArtifactBacking {
            _owner: self.lease,
            _cleanup: self.store.map(|store| RetiredArtifact {
                app: self.receipt.manifest.name.clone(),
                key: String::from(self.receipt.artifact_key.clone()),
                store,
            }),
        };
        (self.receipt, lease)
    }
}

/// The activator keeps the recovery directory pinned through the last execution,
/// including terminal cleanup that outlives its HTTP transport.
pub struct ArtifactBacking {
    // Fields drop in order: the collector may claim this artifact only after the owner releases it.
    _owner: std::sync::Arc<ArtifactLease>,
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

/// One current selection per application; retired artifacts have no historical records.
#[derive(Clone)]
pub struct Installation {
    authority: std::sync::Arc<SelectionAuthority>,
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
            authority: std::sync::Arc::new(SelectionAuthority::issue()),
            root: root.to_owned(),
            selected,
            registry,
        }))
    }

    /// Excludes another daemon using the same application state until dropped.
    pub fn daemon(&self) -> Result<DaemonLease, RecordError> {
        Ok(DaemonLease {
            _held: lock_file(&self.0.root.join("daemon.lock"), false)?,
            root: self.0.root.clone(),
        })
    }

    /// Serializes local deployment producers without blocking a serving daemon.
    pub fn deployment(&self) -> Result<DeploymentLock, RecordError> {
        Ok(DeploymentLock {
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

    pub fn inventory<'a>(&'a self, owner: &'a str, apps: &'a [&'a str]) -> SelectionInventory<'a> {
        SelectionInventory {
            records: self,
            owner,
            apps,
        }
    }

    #[cfg(test)]
    fn load(&self, owner: &str, apps: &[&str]) -> Result<Vec<DeploymentPin>, RecordError> {
        self.inventory(owner, apps).selected()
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
            store: Some(self.clone()),
        })
    }

    fn artifact(&self, receipt: &DeploymentReceipt) -> PathBuf {
        self.0
            .registry
            .join(String::from(receipt.artifact_key.clone()))
    }

    pub fn confirm_selection(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
    ) -> Result<(), RecordError> {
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

    /// Select a complete receipt while holding the producer lease.
    pub fn select_receipt(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
    ) -> Result<(), RecordError> {
        self.prepare_selection(owner, receipt)?()
    }

    /// Encode and validate once at deployment. Publish these same bytes only after
    /// the candidate activates; until then the previous selection stays durable.
    pub fn prepare_selection(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
    ) -> Result<impl FnOnce() -> Result<(), RecordError> + Send + use<>, RecordError> {
        let bytes = self.selection_bytes(owner, receipt)?;
        let owner = owner.to_owned();
        let app = receipt.manifest.name.clone();
        let store = self.clone();
        Ok(move || store.select_bytes(&owner, &app, &bytes))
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
    pub fn retain_configured(&self, owner: &str, apps: &[&str]) -> Result<(), RecordError> {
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
            if !apps.contains(&app.as_str()) {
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

/// The complete configured inventory, resolved under one selection transaction.
/// Resolving a candidate by receipt never mints a startup proof.
pub struct SelectionInventory<'a> {
    records: &'a DeploymentRecords,
    owner: &'a str,
    apps: &'a [&'a str],
}
impl SelectionInventory<'_> {
    pub fn selected(&self) -> Result<Vec<DeploymentPin>, RecordError> {
        let _transaction = self.records.transaction()?;
        self.apps
            .iter()
            .map(|app| {
                let selection = match self.records.read(&self.records.path(app)) {
                    Err(RecordError::Protection(protected::PrivateFileError::Missing(_))) => {
                        return Err(RecordError::Missing((*app).to_owned()));
                    }
                    result => result?,
                };
                if selection.owner != self.owner || selection.receipt.manifest.name != *app {
                    return Err(RecordError::Identity((*app).to_owned()));
                }
                let template = selection
                    .receipt
                    .template()
                    .map_err(|_| RecordError::Identity((*app).to_owned()))?;
                let proof = self
                    .records
                    .0
                    .authority
                    .selected(&template)
                    .map_err(|_| RecordError::Identity((*app).to_owned()))?;
                let mut pin = self.records.pin(selection.receipt)?;
                pin.source = RegistrationSource::Selected(proof);
                Ok(pin)
            })
            .collect()
    }

    pub fn retire_omitted(&self) -> Result<(), RecordError> {
        self.records.retain_configured(self.owner, self.apps)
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
        store.retain_configured("owner", &[]).unwrap();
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
        let selected = records.inventory("owner", &["app"]).selected().unwrap();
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
        records.confirm_selection("owner", &receipt).unwrap();
        assert!(matches!(
            records.confirm_selection("owner", &other),
            Err(RecordError::Identity(_))
        ));
        let mut changed = receipt;
        changed.manifest.bindings.fetch_allowlist = Some(vec![]);
        assert!(matches!(
            records.confirm_selection("owner", &changed),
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
            .confirm_selection("owner", &receipt)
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
