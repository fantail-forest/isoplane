#![forbid(unsafe_code)]

use file_id::FileId;
use parking_lot::Mutex;
mod catalog;
use catalog::{Access, Catalog, Removal};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::SystemTime;

/// Target disk budget; active readers can temporarily prevent eviction.
#[derive(Clone, Copy)]
pub struct CacheBytes(pub u64);

/// Default disk budget for one project's compiled artifacts.
pub const PROJECT_CACHE_BYTES: CacheBytes = CacheBytes(5 * 1024 * 1024 * 1024);

/// Disk budget for the compiled shared runtimes one user's projects reuse.
/// An SDK's ordinary runtime takes about 150 MB and its debug runtime about
/// 80 MB, so this holds those of the SDK in use and of the three before it.
pub const RUNTIME_CACHE_BYTES: CacheBytes = CacheBytes(1024 * 1024 * 1024);

/// One entry reported by a cache inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// Bytes the entry's files occupy.
    pub bytes: u64,
    /// When a reader last leased the entry.
    pub last_used: SystemTime,
}

/// Content identity of one independently evictable artifact directory.
#[derive(Clone, Copy)]
pub struct StorageKey(pub [u8; 32]);

/// Failure to establish or maintain owned cache storage.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A filesystem operation failed at the named cache path.
    #[error("cache operation at {path}: {source}")]
    Io {
        /// Path being accessed.
        path: PathBuf,
        /// Underlying filesystem failure.
        source: std::io::Error,
    },
    /// The selected path cannot safely be managed as cache storage.
    #[error("cache path is not an owned regular directory or file: {0}")]
    Unowned(PathBuf),
}

/// One unsuccessful removal, distinct from failures opening storage.
#[derive(Debug, thiserror::Error)]
pub enum RemovalFailure {
    /// The entry could not be verified or removed.
    #[error(transparent)]
    Storage(#[from] Error),
    /// The entry still has a local or remote reader.
    #[error("cache entry is in use: {0}")]
    Busy(PathBuf),
    /// A new lease marker appeared after inventory.
    #[error("cache entry was replaced: {0}")]
    Replaced(PathBuf),
}

fn io(path: &Path, source: std::io::Error) -> Error {
    Error::Io {
        path: path.into(),
        source,
    }
}

/// A byte-bounded collection of content-keyed artifact directories.
#[derive(Clone)]
pub struct Retention {
    root: PathBuf,
    budget: CacheBytes,
    entries: Arc<LocalEntries>,
}

type LocalEntries = Mutex<HashMap<FileId, Weak<File>>>;

const CATALOG: &str = ".storage.lock";

/// Where evicted entries wait until all their files can be deleted.
const EVICTED: &str = ".evicted";

/// Keeps an entry alive across processes until its last reader releases it.
pub struct StorageLease {
    file: Option<Arc<File>>,
    directory: PathBuf,
    cache: Retention,
}

impl Retention {
    /// Open private storage. Only entries created by this cache are eligible for eviction.
    pub fn new(root: PathBuf, budget: CacheBytes) -> Result<Self, Error> {
        directory(&root)?;
        Self::resolve(&root, budget)
    }

    /// Inspection may only reopen a catalog. Neither a missing root nor an
    /// empty unmarked directory establishes a new storage domain.
    pub(super) fn existing(root: &Path, budget: CacheBytes) -> Result<Option<Self>, Error> {
        match fs::symlink_metadata(root.join(CATALOG)) {
            Ok(metadata) if metadata.is_file() => Self::resolve(root, budget).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if fs::read_dir(root)
                    .map_err(|error| io(root, error))?
                    .next()
                    .is_none()
                {
                    return Ok(None);
                }
                Err(Error::Unowned(root.into()))
            }
            Ok(_) => Err(Error::Unowned(root.into())),
            Err(error) => Err(io(root, error)),
        }
    }

    fn resolve(root: &Path, budget: CacheBytes) -> Result<Self, Error> {
        let root = root.canonicalize().map_err(|error| io(root, error))?;
        let entries = catalog::local_entries(&root);
        Ok(Self {
            root,
            budget,
            entries,
        })
    }

    /// Lease an entry and reclaim old inactive entries automatically.
    pub fn lease(&self, key: StorageKey) -> Result<StorageLease, Error> {
        self.lease_at(key, SystemTime::now())
    }

    fn lease_at(&self, key: StorageKey, now: SystemTime) -> Result<StorageLease, Error> {
        let lease = Catalog::open(self, Access::Create)?.lease(key, now)?;
        self.prune()?;
        Ok(lease)
    }

    /// Prune skips active readers on every platform. Releasing the last
    /// lease retries the budget, so a busy entry need not stall its callers.
    pub fn prune(&self) -> Result<(), Error> {
        let catalog = Catalog::open(self, Access::Create)?;
        catalog.delete_evicted_entries()?;
        let inventory = catalog.candidates()?;
        let mut total: u128 = inventory.iter().map(|item| u128::from(item.bytes())).sum();
        for item in inventory {
            if total <= u128::from(self.budget.0) {
                break;
            }
            match item.remove(Removal::Prune) {
                Ok(bytes) => total -= u128::from(bytes),
                Err(RemovalFailure::Busy(_) | RemovalFailure::Replaced(_)) => continue,
                Err(RemovalFailure::Storage(error)) => return Err(error),
            }
        }
        Ok(())
    }

    /// The entries this cache owns, least recently used first.
    pub(super) fn entries(&self) -> Result<Vec<Entry>, Error> {
        Catalog::open(self, Access::Existing)?.entries()
    }

    /// Keep the catalog through the final inventory. Existing Unix mappings
    /// survive a clear. Windows readers keep their key until their last drop.
    pub(super) fn clear(&self) -> Result<super::ClearReport, Error> {
        let catalog = Catalog::open(self, Access::Existing)?;
        let mut failures = Vec::new();
        let mut removed_bytes = 0_u64;
        for item in catalog.candidates()? {
            match item.remove(Removal::Clear) {
                Ok(bytes) => removed_bytes = removed_bytes.saturating_add(bytes),
                Err(error) => failures.push(error),
            }
        }
        catalog.delete_evicted_entries()?;
        Ok(super::ClearReport {
            remaining: super::CacheInventory {
                budget: self.budget,
                entries: catalog.entries()?,
            },
            removed_bytes,
            failures,
        })
    }
}

impl StorageLease {
    /// Pin the development project's application layers as a group.
    /// The provider manages the images inside. It cannot select another
    /// cache key, change the storage budget or evict individual entries.
    pub fn project_layers(root: &Path) -> Result<Self, Error> {
        if !root.is_absolute() || root.parent().is_none() {
            return Err(Error::Unowned(root.to_owned()));
        }
        let key = StorageKey(blake3::derive_key(
            "isoplane local application layers v1",
            &[],
        ));
        Retention::new(root.to_owned(), PROJECT_CACHE_BYTES)?.lease(key)
    }

    /// Directory protected from eviction for this lease's lifetime.
    pub fn directory(&self) -> &Path {
        &self.directory
    }
}

impl Drop for StorageLease {
    fn drop(&mut self) {
        {
            let _gate = self.cache.entries.lock();
            // The last reader unlocks instead of leaving that to the close: a child
            // process spawned while the lease was held keeps the open file, and
            // with it the lock, until it executes its program.
            if let Some(file) = self.file.take().and_then(Arc::into_inner) {
                if let Err(error) = fs4::FileExt::unlock(&file) {
                    tracing::warn!(%error, directory = %self.directory.display(), "artifact cache lease release failed");
                }
            }
        }
        if let Err(error) = self.cache.prune() {
            tracing::warn!(%error, "artifact cache retention failed");
        }
    }
}

fn directory(path: &Path) -> Result<(), Error> {
    if path.is_symlink() {
        return Err(Error::Unowned(path.into()));
    }
    super::storage::create_directory(path).map_err(|error| io(path, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_test_support::{run_successfully, ChildTest};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn releasing_the_last_reader_enforces_the_budget() {
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let reader = cache.lease(StorageKey([1; 32])).unwrap();
        let path = reader.directory().to_path_buf();
        fs::write(path.join("module.cwasm"), b"compiled").unwrap();
        cache.prune().unwrap();
        assert!(
            path.exists(),
            "a mapped artifact must survive retention while leased"
        );
        drop(reader);
        assert!(
            !path.exists(),
            "releasing the final reader must reclaim over-budget artifacts automatically"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_child_process_holding_a_released_lease_file_does_not_delay_reclamation() {
        const CHILD: ChildTest = ChildTest::new(
            "compilation_cache::retention::tests::a_child_process_holding_a_released_lease_file_does_not_delay_reclamation",
        );
        if CHILD.child_value().is_some() {
            // Keeps its inherited copy of the lease file open until the parent closes this pipe.
            std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let reader = cache.lease(StorageKey([1; 32])).unwrap();
        let path = reader.directory().to_path_buf();
        fs::write(path.join("module.cwasm"), b"compiled").unwrap();
        // Any process spawned while a lease is held shares its open lease file
        // from its fork until it executes. Passing the file as standard error
        // keeps it open for the child's whole life.
        let inherited = reader.file.as_ref().unwrap().try_clone().unwrap();
        let mut command = CHILD.command("1");
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(inherited);
        let mut child = command.spawn().unwrap();
        drop(command);
        drop(reader);
        let reclaimed = !path.exists();
        drop(child.stdin.take());
        assert!(
            child.wait().unwrap().success(),
            "the child must hold the lease file until released"
        );
        assert!(
            reclaimed,
            "releasing the final reader must reclaim its artifact while a child process still holds the lease file open"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_that_cannot_be_deleted_yet_frees_its_key() {
        use isoplane_test_support::TemporaryPermissions;
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let reader = cache.lease(StorageKey([1; 32])).unwrap();
        let path = reader.directory().to_path_buf();
        // One of these stops the deletion on any filesystem: a directory that
        // refuses changes where permissions are enforced, and a file that is
        // still open on NFS.
        let sealed = path.join("sealed");
        fs::create_dir(&sealed).unwrap();
        fs::write(sealed.join("module.cwasm"), b"compiled").unwrap();
        let _open = File::open(sealed.join("module.cwasm")).unwrap();
        let _sealed = TemporaryPermissions::mode(&sealed, 0o500).unwrap();
        drop(reader);
        let waiting = root.path().join(EVICTED).join("0");
        assert!(
            waiting.join("sealed").is_dir() && !path.exists(),
            "an entry whose files cannot all be deleted must wait outside its key"
        );
        let again = cache
            .lease(StorageKey([1; 32]))
            .expect("the key must be leasable while its evicted entry waits for deletion");
        assert!(
            !again.directory().join("sealed").exists(),
            "a new lease of the key must start from an empty entry"
        );
        fs::write(again.directory().join("module.cwasm"), b"compiled").unwrap();
        drop(again);
        assert!(
            !path.exists() && waiting.is_dir() && !waiting.with_file_name("1").exists(),
            "a later eviction must complete beside the one still waiting"
        );
    }

    #[test]
    fn a_later_prune_deletes_what_an_eviction_left_behind() {
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let left = root.path().join(EVICTED).join("0");
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("module.cwasm"), b"compiled").unwrap();
        cache.prune().unwrap();
        assert!(
            !left.exists(),
            "retention must delete an evicted entry an earlier attempt left behind"
        );
    }

    #[cfg(unix)]
    #[test]
    fn clearing_a_live_entry_allows_repeated_leases_of_its_replacement() {
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let original = cache.lease(StorageKey([1; 32])).unwrap();
        fs::write(original.directory().join("module"), b"original").unwrap();
        let mut original_file = File::open(original.directory().join("module")).unwrap();

        assert!(cache.clear().unwrap().failures.is_empty());
        let replacement = cache.lease(StorageKey([1; 32])).unwrap();
        fs::write(replacement.directory().join("module"), b"new").unwrap();
        let third = cache
            .lease(StorageKey([1; 32]))
            .expect("another reader must be able to lease the recreated entry");
        assert_eq!(cache.entries().unwrap().len(), 1);
        assert_eq!(cache.entries().unwrap()[0].bytes, 3);
        drop(replacement);
        cache.prune().unwrap();
        assert!(third.directory().join("module").is_file());
        let path = third.directory().to_path_buf();
        drop(third);
        assert!(
            !path.exists(),
            "an old reader must not keep the replacement over budget"
        );
        assert_eq!(cache.entries().unwrap(), []);
        let mut content = String::new();
        std::io::Read::read_to_string(&mut original_file, &mut content).unwrap();
        assert_eq!(content, "original");
        drop(original);
    }

    #[cfg(unix)]
    #[test]
    fn pruning_reclaims_an_entry_another_process_recreated_beside_an_old_reader() {
        const CHILD: ChildTest = ChildTest::new(
            "compilation_cache::retention::tests::pruning_reclaims_an_entry_another_process_recreated_beside_an_old_reader",
        );
        if let Some(root) = CHILD.child_value() {
            let cache = Retention::new(root.into(), CacheBytes(u64::MAX)).unwrap();
            assert!(cache.clear().unwrap().failures.is_empty());
            let replacement = cache.lease(StorageKey([1; 32])).unwrap();
            fs::write(replacement.directory().join("module"), b"replacement").unwrap();
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let original = cache.lease(StorageKey([1; 32])).unwrap();
        fs::write(original.directory().join("module"), b"original").unwrap();
        run_successfully(
            &mut CHILD.command(root.path()),
            "recreate the entry from another process",
        );
        assert_eq!(cache.entries().unwrap()[0].bytes, 11);
        cache.prune().unwrap();
        assert!(
            !original.directory().exists(),
            "an old local reader must not prevent pruning another process's replacement"
        );
        let replacement = cache.lease(StorageKey([1; 32])).unwrap();
        fs::write(replacement.directory().join("module"), b"new").unwrap();
        let third = cache.lease(StorageKey([1; 32])).unwrap();
        drop(replacement);
        cache.prune().unwrap();
        assert!(third.directory().join("module").is_file());
        drop(third);
        assert!(
            !original.directory().exists(),
            "an old local reader must not protect another process's released replacement"
        );
        assert_eq!(cache.entries().unwrap(), []);
    }

    #[test]
    fn another_cache_owner_cannot_evict_a_live_reader() {
        const CHILD: ChildTest = ChildTest::new(
            "compilation_cache::retention::tests::another_cache_owner_cannot_evict_a_live_reader",
        );
        if let Some(path) = CHILD.child_value() {
            let path = PathBuf::from(path);
            Retention::new(path.parent().unwrap().into(), CacheBytes(0))
                .unwrap()
                .prune()
                .unwrap();
            assert!(
                path.join("module").is_file(),
                "another process must preserve a live reader"
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let first = cache.lease(StorageKey([1; 32])).unwrap();
        let other = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let second = other.lease(StorageKey([1; 32])).unwrap();
        fs::write(first.directory().join("module"), b"compiled").unwrap();
        drop(first);
        assert!(
            second.directory().exists(),
            "a second independent owner must retain its mapped artifact"
        );
        run_successfully(
            &mut CHILD.command(second.directory()),
            "prune from another cache owner",
        );
        let path = second.directory().to_path_buf();
        drop(second);
        assert!(
            !path.exists(),
            "the final local reader releases the cross-process lease"
        );
    }

    #[test]
    fn least_recently_used_artifacts_are_evicted_first() {
        let root = tempfile::tempdir().unwrap();
        let roomy = Retention::new(root.path().into(), CacheBytes(u64::MAX)).unwrap();
        // Neither artifact is leased when the cache is pruned, so only when
        // each was last used can decide between them. The older use has the
        // later key and was written second.
        let [newer, older] = [(1, 2), (2, 1)].map(|(key, seconds)| {
            let lease = roomy
                .lease_at(
                    StorageKey([key; 32]),
                    UNIX_EPOCH + Duration::from_secs(seconds),
                )
                .unwrap();
            fs::write(lease.directory().join("module"), b"1234").unwrap();
            lease.directory().to_path_buf()
        });
        Retention::new(root.path().into(), CacheBytes(4))
            .unwrap()
            .prune()
            .unwrap();
        assert!(
            !older.exists(),
            "the least recently used artifact must make room"
        );
        assert!(
            newer.exists(),
            "the more recently used artifact fits and must stay"
        );
    }

    #[test]
    fn entries_report_each_owned_artifact_least_recently_used_first() {
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(u64::MAX)).unwrap();
        for (key, seconds, content) in [(2, 20, &b"12345"[..]), (1, 10, &b"123"[..])] {
            let lease = cache
                .lease_at(
                    StorageKey([key; 32]),
                    UNIX_EPOCH + Duration::from_secs(seconds),
                )
                .unwrap();
            fs::write(lease.directory().join("module"), content).unwrap();
        }
        fs::create_dir(root.path().join("customer")).unwrap();
        assert_eq!(
            cache.entries().unwrap(),
            [(3, 10), (5, 20)].map(|(bytes, seconds)| Entry {
                bytes,
                last_used: UNIX_EPOCH + Duration::from_secs(seconds),
            }),
            "an inventory must list owned entries only, oldest use first"
        );
    }

    #[test]
    fn clearing_evicts_leased_and_released_entries_and_leaves_unowned_directories() {
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(u64::MAX)).unwrap();
        let released = cache.lease(StorageKey([1; 32])).unwrap();
        let released_path = released.directory().to_path_buf();
        fs::write(released_path.join("module"), b"compiled").unwrap();
        drop(released);
        let leased = cache.lease(StorageKey([2; 32])).unwrap();
        fs::write(leased.directory().join("module"), b"compiled").unwrap();
        let unknown = root.path().join("customer");
        fs::create_dir(&unknown).unwrap();
        fs::write(unknown.join("data"), b"keep").unwrap();

        let failures = cache.clear().unwrap().failures;

        assert!(
            !released_path.exists(),
            "clearing must evict an entry no reader has leased"
        );
        if cfg!(windows) {
            // A Windows clear must report a leased entry even on a filesystem
            // that would allow renaming an open directory.
            assert_eq!(
                (failures.len(), leased.directory().exists()),
                (1, true),
                "an entry a reader holds open must be reported, not half removed: {failures:?}"
            );
            let directory = leased.directory().to_path_buf();
            drop(leased);
            assert!(
                cache.clear().unwrap().failures.is_empty() && !directory.exists(),
                "clearing again after the reader has gone must evict its entry"
            );
        } else {
            assert!(
                failures.is_empty() && !leased.directory().exists(),
                "clearing must evict an entry a reader has leased: {failures:?}"
            );
        }
        assert_eq!(cache.entries().unwrap(), [], "a cleared cache owns nothing");
        assert!(
            unknown.join("data").exists(),
            "clearing must leave unowned directories untouched"
        );
    }

    #[test]
    fn unknown_directories_are_not_adopted_by_retention() {
        let root = tempfile::tempdir().unwrap();
        let cache = Retention::new(root.path().into(), CacheBytes(0)).unwrap();
        let unknown = root.path().join("customer");
        fs::create_dir(&unknown).unwrap();
        fs::write(unknown.join("data"), b"keep").unwrap();
        cache.prune().unwrap();
        assert!(
            unknown.join("data").exists(),
            "retention must leave unowned directories untouched"
        );
    }
}
