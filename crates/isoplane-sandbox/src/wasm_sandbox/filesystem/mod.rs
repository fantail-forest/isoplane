//! Read-only operations on one pinned namespace. A descriptor identifies a
//! node in this tree. The only mutable cursor lives in the guest.
mod packet;
mod tree;

pub(super) use packet::FileRequest;
pub(super) use tree::GuestFileSystem;
use tree::{Child, LookupError, Node, NodeKind};
pub use tree::{FileSystemError, GuestFile, GuestFiles};

use crate::wasm_sandbox::abi::Memory;
use isoplane_contracts::guest::{filesystem::Operation, imports::MAX_OUT_BUFFER_BYTES};

const OPEN_FLAG_CREATE: u32 = 1;
const OPEN_FLAG_DIRECTORY: u32 = 2;
const OPEN_FLAG_TRUNCATE: u32 = 8;
const DESCRIPTOR_FLAG_WRITE: u32 = 2;
const DESCRIPTOR_FLAG_MUTATE_DIRECTORY: u32 = 32;

#[derive(Debug)]
pub(super) enum FileError {
    BadDescriptor,
    InvalidDrop,
    InvalidMemory,
    InvalidArgument,
    Missing,
    IsDirectory,
    NotDirectory,
    Denied,
    ReadOnly,
}

pub(super) enum FileResult<'a> {
    Preopens,
    Released,
    Descriptor(Node),
    Directory(Node),
    Entry(Option<(&'a Child, u32)>),
    Data {
        bytes: &'a [u8],
        eof: bool,
    },
    Stat {
        node: Node,
        size: u64,
        modified_ns: Option<u64>,
    },
    Hash([u8; 16]),
    Kind(Node),
    ReadFlags,
    Done,
}

impl GuestFileSystem {
    /// Resolve descriptors before paths. A refused write never needs
    /// permission to read the referenced path or payload.
    pub(super) fn apply(
        &self,
        request: &mut FileRequest<'_, impl Memory>,
    ) -> Result<FileResult<'_>, FileError> {
        use Operation::*;
        let operation = request.operation();
        if operation == Directories {
            return Ok(FileResult::Preopens);
        }
        let stream = matches!(operation, DirectoryEntry | DropDirectoryStream);
        let record = request.record(self, 0, stream);
        if matches!(operation, DropDescriptor | DropDirectoryStream) {
            return record
                .map(|_| FileResult::Released)
                .ok_or(FileError::InvalidDrop);
        }
        let record = record.ok_or(FileError::BadDescriptor)?;
        let node = record.node;
        if matches!(operation, RenameAt | LinkAt) {
            let target = if operation == RenameAt { 3 } else { 4 };
            request
                .record(self, target, false)
                .ok_or(FileError::BadDescriptor)?;
        }

        match operation {
            SetSize | SetTimes | SetTimesAt | Write | WriteViaStream | AppendViaStream
            | CreateDirectoryAt | RemoveDirectoryAt | RenameAt | SymlinkAt | LinkAt
            | UnlinkFileAt => Err(FileError::ReadOnly),
            ReadViaStream => Err(if node.kind() == NodeKind::File {
                FileError::Denied
            } else {
                FileError::IsDirectory
            }),
            Read => {
                let file = self.file(node).ok_or(FileError::IsDirectory)?;
                let total = file.bytes.len();
                let position = usize::try_from(request.scalar(2))
                    .unwrap_or(usize::MAX)
                    .min(total);
                let wanted = usize::try_from(request.scalar(1))
                    .unwrap_or(usize::MAX)
                    .min(MAX_OUT_BUFFER_BYTES);
                let end = position.saturating_add(wanted).min(total);
                Ok(FileResult::Data {
                    bytes: &file.bytes[position..end],
                    eof: end == total,
                })
            }
            ReadlinkAt => {
                self.resolve(node, &request.path(1)?)?;
                // No declared node is a symlink.
                Err(FileError::InvalidArgument)
            }
            OpenAt => {
                let flags = request.scalar(4) as u32;
                let descriptor_flags = request.scalar(5) as u32;
                if flags & (OPEN_FLAG_CREATE | OPEN_FLAG_TRUNCATE) != 0
                    || descriptor_flags & (DESCRIPTOR_FLAG_WRITE | DESCRIPTOR_FLAG_MUTATE_DIRECTORY)
                        != 0
                {
                    return Err(FileError::ReadOnly);
                }
                let target = self.resolve(node, &request.path(2)?)?;
                if flags & OPEN_FLAG_DIRECTORY != 0 && target.kind() == NodeKind::File {
                    return Err(FileError::NotDirectory);
                }
                Ok(FileResult::Descriptor(target))
            }
            Stat | StatAt => {
                let node = if operation == StatAt {
                    self.resolve(node, &request.path(2)?)?
                } else {
                    node
                };
                Ok(FileResult::Stat {
                    node,
                    size: self.file(node).map_or(0, |file| file.bytes.len() as u64),
                    modified_ns: self.modified_ns(node),
                })
            }
            Hash | HashAt => {
                let node = if operation == HashAt {
                    self.resolve(node, &request.path(2)?)?
                } else {
                    node
                };
                let mut hash = [0; 16];
                if node.kind() == NodeKind::Root {
                    hash[..4].copy_from_slice(&packet::DESCRIPTOR.to_le_bytes());
                } else {
                    hash.copy_from_slice(
                        &blake3::hash(self.path(node).as_bytes()).as_bytes()[..16],
                    );
                }
                Ok(FileResult::Hash(hash))
            }
            Type => Ok(FileResult::Kind(node)),
            Flags => Ok(FileResult::ReadFlags),
            ReadDirectory if node.kind() == NodeKind::File => Err(FileError::NotDirectory),
            ReadDirectory => Ok(FileResult::Directory(node)),
            DirectoryEntry => {
                let child = self
                    .children(node)
                    .and_then(|children| children.get(record.cursor as usize));
                Ok(FileResult::Entry(
                    child.map(|child| (child, record.cursor + 1)),
                ))
            }
            Sync | Advise => Ok(FileResult::Done),
            Directories | DropDescriptor | DropDirectoryStream => {
                unreachable!("preopen and drop handled before access")
            }
        }
    }

    fn resolve(&self, from: Node, bytes: &[u8]) -> Result<Node, FileError> {
        let path = std::str::from_utf8(bytes).map_err(|_| FileError::InvalidArgument)?;
        if path.starts_with('/') {
            return Err(FileError::Denied);
        }
        if path.is_empty() || path.contains('\0') {
            return Err(FileError::Missing);
        }
        self.lookup(from, path).map_err(|error| match error {
            LookupError::NoEntry => FileError::Missing,
            LookupError::NotDirectory => FileError::NotDirectory,
            LookupError::Escape => FileError::Denied,
        })
    }
}
