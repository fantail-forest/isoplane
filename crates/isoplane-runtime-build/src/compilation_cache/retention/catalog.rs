//! A catalog guard serializes lease issuance and eviction across cache
//! owners. A candidate borrows the guard that observed its marker.
use super::RemovalFailure;
use super::{
    directory, io, Entry, Error, LocalEntries, Retention, StorageKey, StorageLease, EVICTED,
};
use file_id::FileId;
use parking_lot::Mutex;
use parking_lot::MutexGuard;
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
    time::SystemTime,
};

const LEASE: &str = ".lease";

pub(super) fn local_entries(root: &Path) -> Arc<LocalEntries> {
    static ROOTS: OnceLock<Mutex<HashMap<PathBuf, Weak<LocalEntries>>>> = OnceLock::new();
    let mut roots = ROOTS.get_or_init(Mutex::default).lock();
    roots.retain(|_, entries| entries.strong_count() != 0);
    if let Some(entries) = roots.get(root).and_then(Weak::upgrade) {
        return entries;
    }
    let entries = Arc::new(Mutex::default());
    roots.insert(root.into(), Arc::downgrade(&entries));
    entries
}

pub(super) struct Catalog<'a> {
    // Close the process lock before allowing another local owner to open it.
    _file: File,
    entries: MutexGuard<'a, HashMap<FileId, Weak<File>>>,
    cache: &'a Retention,
}

pub(super) struct Candidate<'a> {
    catalog: &'a Catalog<'a>,
    path: PathBuf,
    identity: FileId,
    entry: Entry,
}

pub(super) enum Access {
    Existing,
    Create,
}

pub(super) enum Removal {
    Prune,
    Clear,
}

/// Both inventory and removal require a directory and its own regular
/// lease marker. A removal additionally matches the original file identity.
fn owned_marker(directory: &Path) -> Option<(PathBuf, fs::Metadata)> {
    if !fs::symlink_metadata(directory).ok()?.is_dir() {
        return None;
    }
    let path = directory.join(LEASE);
    let metadata = fs::symlink_metadata(&path).ok()?;
    metadata.is_file().then_some((path, metadata))
}

impl Candidate<'_> {
    pub(super) fn bytes(&self) -> u64 {
        self.entry.bytes
    }

    /// Local readers share one file. Avoid opening another descriptor for a
    /// local lease, since closing it could release process-owned locks.
    fn exclude_readers(&self, marker: &Path) -> Result<(), RemovalFailure> {
        if self.catalog.entries.contains_key(&self.identity) {
            return Err(RemovalFailure::Busy(self.path.clone()));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(marker)
            .map_err(|error| io(marker, error))?;
        // The catalog still excludes new readers after closing the marker.
        match fs4::FileExt::try_lock(&file) {
            Ok(()) => Ok(()),
            Err(fs4::TryLockError::WouldBlock) => Err(RemovalFailure::Busy(self.path.clone())),
            Err(fs4::TryLockError::Error(error)) => Err(io(marker, error).into()),
        }
    }

    pub(super) fn remove(self, policy: Removal) -> Result<u64, RemovalFailure> {
        let Some((marker, _)) = owned_marker(&self.path) else {
            return Err(Error::Unowned(self.path).into());
        };
        let observed = file_id::get_file_id(&marker).map_err(|error| io(&marker, error))?;
        if observed != self.identity {
            return Err(RemovalFailure::Replaced(self.path));
        }
        // Only an explicit Unix clear can unlink a reader's mapped entry.
        if cfg!(windows) || matches!(policy, Removal::Prune) {
            self.exclude_readers(&marker)?;
        }
        self.catalog.evict(&self.path)?;
        Ok(self.entry.bytes)
    }
}

impl<'a> Catalog<'a> {
    pub(super) fn open(cache: &'a Retention, access: Access) -> Result<Self, Error> {
        let mut entries = cache.entries.lock();
        let path = cache.root.join(super::CATALOG);
        let file = open_lock(&path, access)?;
        fs4::FileExt::lock(&file).map_err(|error| io(&path, error))?;
        entries.retain(|_, file| file.strong_count() != 0);
        Ok(Self {
            _file: file,
            entries,
            cache,
        })
    }

    pub(super) fn lease(
        &mut self,
        key: StorageKey,
        now: SystemTime,
    ) -> Result<StorageLease, Error> {
        let name: String = key.0.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = self.cache.root.join(name);
        let marker = path.join(LEASE);
        if path.exists() && !marker.is_file() {
            return Err(Error::Unowned(path));
        }
        directory(&path)?;
        if marker.is_symlink() {
            return Err(Error::Unowned(marker));
        }
        let identity = match file_id::get_file_id(&marker) {
            Ok(identity) => Some(identity),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(io(&marker, error)),
        };
        // NFS locks can belong to a process rather than an individual open handle.
        // Looking up identity through metadata avoids opening and closing a live marker,
        // which could release those locks. A cleared entry's key can name a new file.
        let file = match identity
            .and_then(|identity| self.entries.get(&identity))
            .and_then(Weak::upgrade)
        {
            Some(file) => file,
            None => {
                let file = Arc::new(open_lock(&marker, Access::Create)?);
                fs4::FileExt::lock_shared(file.as_ref()).map_err(|error| io(&marker, error))?;
                let identity = file_id::get_file_id(&marker).map_err(|error| io(&marker, error))?;
                self.entries.insert(identity, Arc::downgrade(&file));
                file
            }
        };
        file.set_modified(now).map_err(|error| io(&marker, error))?;
        Ok(StorageLease {
            file: Some(file),
            directory: path,
            cache: self.cache.clone(),
        })
    }

    pub(super) fn entries(&self) -> Result<Vec<Entry>, Error> {
        Ok(self
            .candidates()?
            .into_iter()
            .map(|candidate| candidate.entry)
            .collect())
    }

    /// Tie each observed key to its lease file. A replacement at the same
    /// path gets a distinct identity and needs a fresh decision.
    pub(super) fn candidates(&self) -> Result<Vec<Candidate<'_>>, Error> {
        let mut inventory = Vec::new();
        for entry in fs::read_dir(&self.cache.root).map_err(|error| io(&self.cache.root, error))? {
            let path = entry.map_err(|error| io(&self.cache.root, error))?.path();
            // A marker in a customer directory does not make it cache-owned.
            let Some(key) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if key.len() != 64
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                continue;
            }
            let Some((marker, metadata)) = owned_marker(&path) else {
                continue;
            };
            let touched = metadata.modified().map_err(|error| io(&marker, error))?;
            inventory.push(Candidate {
                catalog: self,
                identity: file_id::get_file_id(&marker).map_err(|error| io(&marker, error))?,
                entry: Entry {
                    last_used: touched,
                    bytes: size(&path)?,
                },
                path,
            });
        }
        inventory.sort_unstable_by(|a, b| {
            (a.entry.last_used, &a.path).cmp(&(b.entry.last_used, &b.path))
        });
        Ok(inventory)
    }

    /// Moves an entry out of its key before deleting it. Deleting in place
    /// could stop after the lease marker was gone, and a directory without its
    /// marker is refused as unowned by every later lease of that key. NFS
    /// stops there whenever another process still has a file open, such as a
    /// child spawned while the entry was leased.
    fn evict(&self, entry: &Path) -> Result<(), Error> {
        let evicted = self.cache.root.join(EVICTED);
        directory(&evicted)?;
        let mut number = 0_u32;
        let destination = loop {
            let candidate = evicted.join(number.to_string());
            if fs::symlink_metadata(&candidate).is_err() {
                break candidate;
            }
            number += 1;
        };
        fs::rename(entry, &destination).map_err(|error| io(entry, error))?;
        delete_evicted(&destination);
        Ok(())
    }

    /// Retries the deletions earlier evictions could not finish.
    pub(super) fn delete_evicted_entries(&self) -> Result<(), Error> {
        let evicted = self.cache.root.join(EVICTED);
        if evicted.is_symlink() {
            return Err(Error::Unowned(evicted));
        }
        let entries = match fs::read_dir(&evicted) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(io(&evicted, error)),
        };
        for entry in entries {
            let entry = entry.map_err(|error| io(&evicted, error))?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.parse::<u32>().is_ok())
            {
                delete_evicted(&entry.path());
            }
        }
        Ok(())
    }
}

/// Deletes an evicted entry, leaving what cannot be deleted yet for the next attempt.
fn delete_evicted(path: &Path) {
    // macOS keeps a `._name` file beside an entry on filesystems without
    // extended attributes, and deletes it with the entry.
    let deleted = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match deleted {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(%error, path = %path.display(), "evicted cache entry is not fully deleted yet");
        }
        Ok(()) | Err(_) => {}
    }
}

fn open_lock(path: &Path, access: Access) -> Result<File, Error> {
    if path.is_symlink() {
        return Err(Error::Unowned(path.into()));
    }
    OpenOptions::new()
        .create(matches!(access, Access::Create))
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| io(path, error))
}

fn size(path: &Path) -> Result<u64, Error> {
    match existing_size(path) {
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => Ok(0),
        result => result,
    }
}

fn existing_size(path: &Path) -> Result<u64, Error> {
    let metadata = fs::symlink_metadata(path).map_err(|error| io(path, error))?;
    if metadata.is_symlink() {
        return Ok(0);
    }
    if !metadata.is_dir() {
        return Ok(metadata.len());
    }
    let mut bytes = 0_u64;
    for entry in fs::read_dir(path).map_err(|error| io(path, error))? {
        bytes = bytes.saturating_add(size(&entry.map_err(|error| io(path, error))?.path())?);
    }
    Ok(bytes)
}
