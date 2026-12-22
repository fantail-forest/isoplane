//! Writer, reader and collector share the same exclusion protocol. The
//! process table also covers filesystems where exclusive locks are reentrant
//! for the same process. Only the lease itself can issue a pending
//! claim. Selection cannot acquire a new lease or keep a reader alive.
use crate::protected::{Directory, FileId, Lock, LockMode, PrivateFileError as Error};
use parking_lot::Mutex;
use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, OnceLock, Weak},
};

fn claims() -> &'static Mutex<HashSet<FileId>> {
    static TABLE: OnceLock<Mutex<HashSet<FileId>>> = OnceLock::new();
    TABLE.get_or_init(Mutex::default)
}

// Fields drop in order. Even a concurrent verifier must close its
// copy of the file before a local claimant can re-open the marker.
struct Claim {
    file: Lock,
    _slot: Slot,
}

struct Slot(FileId);

impl Drop for Slot {
    fn drop(&mut self) {
        claims().lock().remove(&self.0);
    }
}

pub(crate) struct ArtifactLease {
    lock: Arc<Claim>,
    directory: Directory,
}

pub(crate) struct PendingClaim {
    lock: Weak<Claim>,
}

impl PendingClaim {
    pub(crate) fn verify(&self) -> bool {
        self.lock
            .upgrade()
            .is_some_and(|guard| guard.file.verify().is_ok())
    }
}

impl ArtifactLease {
    pub(super) fn id(&self) -> FileId {
        self.directory.id()
    }
    pub(super) fn directory(&self) -> &Path {
        self.directory.path()
    }

    pub(super) fn verify(&self) -> Result<(), Error> {
        self.lock.file.verify()
    }

    pub(super) fn flush(&self) -> std::io::Result<()> {
        self.verify().map_err(std::io::Error::other)?;
        self.directory.flush()
    }

    /// Bound to this claim even if the same directory is acquired again.
    pub(crate) fn pending(&self) -> PendingClaim {
        PendingClaim {
            lock: Arc::downgrade(&self.lock),
        }
    }

    pub(super) fn reserve(directory: Directory) -> Result<Self, Error> {
        let path = directory.path().to_owned();
        Self::claim(directory, LockMode::Create)?.ok_or(Error::Changed(path))
    }

    pub(super) fn existing(directory: Directory) -> Result<Option<Self>, Error> {
        Self::claim(directory, LockMode::Existing)
    }

    fn claim(directory: Directory, mode: LockMode) -> Result<Option<Self>, Error> {
        let mut active = claims().lock();
        let id = directory.id();
        if active.contains(&id) {
            return Ok(None);
        }
        let Some(guard) = Lock::acquire(&directory, "owner.lock", mode)? else {
            return Ok(None);
        };
        let lock = Arc::new(Claim {
            file: guard,
            _slot: Slot(id),
        });
        active.insert(id);
        Ok(Some(Self { lock, directory }))
    }

    #[cfg(test)]
    pub(crate) fn create(path: &Path) -> Result<Self, Error> {
        Self::reserve(Directory::create(path)?)
    }

    #[cfg(test)]
    pub(crate) fn try_acquire(path: &Path) -> Result<Option<Self>, Error> {
        Self::existing(Directory::create(path)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn private_dir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn a_released_owner_can_be_replaced_while_a_child_process_holds_its_lock_file() {
        let directory = private_dir();
        let owner = ArtifactLease::create(directory.path()).unwrap();
        // What a forked child holds until it executes: the same open file, and so the same lock.
        let inherited = owner.lock.file.inherited();
        drop(owner);
        assert!(
            ArtifactLease::try_acquire(directory.path()).unwrap().is_some(),
            "a released preparation must be claimable while another holder of its lock file is open"
        );
        drop(inherited);
    }

    #[test]
    fn cleanup_cannot_claim_a_live_preparation_in_the_same_process() {
        let directory = private_dir();
        let owner = ArtifactLease::create(directory.path()).unwrap();
        assert!(ArtifactLease::try_acquire(directory.path())
            .unwrap()
            .is_none());
        drop(owner);
        assert!(ArtifactLease::try_acquire(directory.path())
            .unwrap()
            .is_some());
    }
}
