//! Directory and lock authority for local installations. An open handle
//! anchors relative operations. Rechecking its name also detects a second
//! installation appearing at the same configured path.
use super::{io, protected, PrivateFileError as Error};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    io::Write,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(crate) struct FileId(u64, u64);

fn identity(meta: &Metadata) -> FileId {
    FileId(meta.dev(), meta.ino())
}

fn check(file: &File, path: &Path, dir: bool) -> Result<FileId, Error> {
    let opened = file.metadata().map_err(|e| io(path, e))?;
    let visible = std::fs::symlink_metadata(path).map_err(|e| io(path, e))?;
    protected(path, &opened, dir)?;
    protected(path, &visible, dir)?;
    if identity(&opened) != identity(&visible) {
        return Err(Error::Changed(path.into()));
    }
    Ok(identity(&opened))
}

#[derive(Clone)]
pub(crate) struct Directory(Arc<Anchor>);

struct Anchor {
    file: File,
    id: FileId,
    path: PathBuf,
    parent: Option<Directory>,
}

fn flags() -> OFlags {
    OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
}

impl Directory {
    pub(crate) fn create(path: &Path) -> Result<Self, Error> {
        super::directory(path)?;
        let fd = fs::open(
            path,
            flags() | OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        )
        .map_err(|e| io(path, e.into()))?;
        Self::bind(path, fd.into(), None)
    }

    fn bind(path: &Path, file: File, parent: Option<Self>) -> Result<Self, Error> {
        let id = check(&file, path, true)?;
        let directory = Self(Arc::new(Anchor {
            file,
            id,
            path: path.to_owned(),
            parent,
        }));
        directory.verify()?;
        Ok(directory)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0.path
    }

    pub(crate) fn id(&self) -> FileId {
        self.0.id
    }

    pub(crate) fn verify(&self) -> Result<(), Error> {
        if let Some(parent) = &self.0.parent {
            parent.verify()?;
        }
        check(&self.0.file, self.path(), true).map(|_| ())
    }

    /// Keep Linux socket addresses short even for a deeply nested
    /// installation. The caller borrows the directory for the path's lifetime.
    pub(crate) fn socket_path(&self, name: &str) -> PathBuf {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}/{name}", self.0.file.as_raw_fd()))
        }
        #[cfg(not(target_os = "linux"))]
        self.path().join(name)
    }

    fn leaf<'a>(&self, path: &'a Path) -> Result<&'a OsStr, Error> {
        path.file_name()
            .filter(|_| path.parent() == Some(self.path()))
            .ok_or_else(|| Error::Protection(path.to_owned()))
    }

    pub(crate) fn child(&self, name: &str, create: bool) -> Result<Self, Error> {
        self.verify()?;
        let path = self.path().join(name);
        let leaf = self.leaf(&path)?;
        if create {
            match fs::mkdirat(&self.0.file, leaf, Mode::RWXU) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(io(&path, e.into())),
            }
        }
        super::existing_directory(&path)?;
        let fd = fs::openat(
            &self.0.file,
            leaf,
            flags() | OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        )
        .map_err(|e| io(&path, e.into()))?;
        Self::bind(&path, fd.into(), Some(self.clone()))
    }

    pub(crate) fn entries(&self) -> Result<Vec<PathBuf>, Error> {
        self.verify()?;
        let mut paths = Vec::new();
        let entries = fs::Dir::read_from(&self.0.file).map_err(|e| io(self.path(), e.into()))?;
        for item in entries {
            let entry = item.map_err(|e| io(self.path(), e.into()))?;
            let name = entry.file_name().to_bytes();
            if !matches!(name, b"." | b"..") {
                paths.push(self.path().join(OsStr::from_bytes(name)));
            }
        }
        self.verify()?;
        Ok(paths)
    }

    pub(crate) fn read(&self, path: &Path, limit: usize) -> Result<Vec<u8>, Error> {
        self.verify()?;
        let name = self.leaf(path)?;
        let bytes = super::read_checked(path, limit, || {
            fs::openat(&self.0.file, name, flags() | OFlags::RDONLY, Mode::empty())
                .map(File::from)
                .map_err(Into::into)
        })?;
        self.verify()?;
        Ok(bytes)
    }

    /// The caller must flush the directory separately. An error here
    /// always means the old name survived. An error after rename cannot
    /// give the caller permission to undo a visible publication.
    pub(crate) fn replace_if(
        &self,
        path: &Path,
        bytes: &[u8],
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), Error> {
        self.verify()?;
        let name = self.leaf(path)?;
        let temp = format!(".staging-{}", hex::encode(rand::random::<[u8; 16]>()));
        let dir = &self.0.file;
        let mut file = File::from(
            fs::openat(
                dir,
                &temp,
                flags() | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(|e| io(path, e.into()))?,
        );
        let result = (|| {
            file.write_all(bytes)
                .and_then(|_| file.sync_all())
                .map_err(|e| io(path, e))?;
            self.verify()?;
            check(&file, &self.path().join(&temp), false)?;
            if !authorized() {
                return Err(Error::Changed(path.into()));
            }
            fs::renameat(dir, &temp, dir, name).map_err(|e| io(path, e.into()))
        })();
        if result.is_err() {
            let _ = fs::unlinkat(dir, &temp, AtFlags::empty());
        }
        result
    }

    pub(crate) fn remove(&self, path: &Path) -> Result<(), Error> {
        self.verify()?;
        fs::unlinkat(&self.0.file, self.leaf(path)?, AtFlags::empty())
            .map_err(|e| io(path, e.into()))
    }

    pub(crate) fn flush(&self) -> std::io::Result<()> {
        self.verify().map_err(std::io::Error::other)?;
        self.0.file.sync_all()?;
        self.verify().map_err(std::io::Error::other)
    }
}

pub(crate) enum LockMode {
    /// A marker is only created in a freshly reserved directory.
    Create,
    Existing,
    Try,
    Wait,
}

pub(crate) struct Lock {
    file: File,
    directory: Directory,
    path: PathBuf,
}

impl Lock {
    pub(crate) fn acquire(
        directory: &Directory,
        name: &str,
        mode: LockMode,
    ) -> Result<Option<Self>, Error> {
        directory.verify()?;
        let path = directory.path().join(name);
        let leaf = directory.leaf(&path)?;
        let create = match mode {
            LockMode::Create => OFlags::CREATE | OFlags::EXCL,
            LockMode::Existing => OFlags::empty(),
            LockMode::Try | LockMode::Wait => OFlags::CREATE,
        };
        let file = File::from(
            fs::openat(
                &directory.0.file,
                leaf,
                flags() | OFlags::RDWR | create,
                Mode::RUSR | Mode::WUSR,
            )
            .map_err(|e| io(&path, e.into()))?,
        );
        check(&file, &path, false)?;
        if matches!(mode, LockMode::Wait) {
            fs4::FileExt::lock(&file).map_err(|e| io(&path, e))?;
        } else {
            match fs4::FileExt::try_lock(&file) {
                Ok(()) => {}
                Err(fs4::TryLockError::WouldBlock) => return Ok(None),
                Err(fs4::TryLockError::Error(error)) => return Err(io(&path, error)),
            }
        }
        let lock = Self {
            file,
            directory: directory.clone(),
            path,
        };
        lock.verify()?;
        Ok(Some(lock))
    }

    pub(crate) fn verify(&self) -> Result<(), Error> {
        self.directory.verify()?;
        check(&self.file, &self.path, false).map(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn inherited(&self) -> File {
        self.file.try_clone().unwrap()
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // A child process may still have a copy between fork and exec.
        if let Err(error) = fs4::FileExt::unlock(&self.file) {
            tracing::warn!(%error,"could not release private file lock before close");
        }
    }
}
