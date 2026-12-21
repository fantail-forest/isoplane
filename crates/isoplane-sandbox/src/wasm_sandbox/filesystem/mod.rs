//! Read-only operations on one pinned namespace. A descriptor identifies a
//! node in this tree. The only mutable cursor lives in the guest.
mod packet;
mod tree;

pub(super) use packet::FileRequest;
pub(super) use tree::GuestFileSystem;
use tree::{Child, LookupError, Node};
pub use tree::{FileSystemError, GuestFile, GuestFiles};

use crate::wasm_sandbox::abi::Memory;
use isoplane_contracts::guest::filesystem::Operation;
use packet::OpenMode;

#[derive(Debug)]
enum FileError {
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

enum FileResult<'a> {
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
    RootHash,
    Hash([u8; 16]),
    Kind(Node),
    ReadFlags,
    Done,
}

impl GuestFileSystem {
    /// Consume the checked packet together with its guest memory borrow.
    /// The result and any cursor update go back to that same request.
    pub(super) fn apply(&self, mut request: FileRequest<'_, impl Memory>) -> anyhow::Result<()> {
        let result = self.evaluate(&mut request);
        request.deliver(result)
    }

    /// Resolve descriptors before paths. A refused write never needs
    /// permission to read the referenced path or payload.
    fn evaluate(
        &self,
        request: &mut FileRequest<'_, impl Memory>,
    ) -> Result<FileResult<'_>, FileError> {
        use Operation::*;
        let operation = request.operation();
        if operation == Directories {
            return Ok(FileResult::Preopens);
        }
        let record = request.record(self)?;
        if matches!(operation, DropDescriptor | DropDirectoryStream) {
            return Ok(FileResult::Released);
        }
        let node = match operation {
            ReadlinkAt | StatAt | HashAt => self.resolve(record.node, &request.path()?)?,
            _ => record.node,
        };

        match operation {
            SetSize | SetTimes | SetTimesAt | Write | WriteViaStream | AppendViaStream
            | CreateDirectoryAt | RemoveDirectoryAt | RenameAt | SymlinkAt | LinkAt
            | UnlinkFileAt => Err(FileError::ReadOnly),
            ReadViaStream => Err(if matches!(node, Node::File(_)) {
                FileError::Denied
            } else {
                FileError::IsDirectory
            }),
            Read => {
                let file = self.file(node).ok_or(FileError::IsDirectory)?;
                let range = request.read_range(file.bytes.len());
                Ok(FileResult::Data {
                    eof: range.end == file.bytes.len(),
                    bytes: &file.bytes[range],
                })
            }
            // No declared node is a symlink.
            ReadlinkAt => Err(FileError::InvalidArgument),
            OpenAt => {
                let mode = request.open_mode();
                if mode == OpenMode::Mutation {
                    return Err(FileError::ReadOnly);
                }
                let target = self.resolve(node, &request.path()?)?;
                if mode == OpenMode::Directory && matches!(target, Node::File(_)) {
                    return Err(FileError::NotDirectory);
                }
                Ok(FileResult::Descriptor(target))
            }
            Stat | StatAt => Ok(FileResult::Stat {
                node,
                size: self.file(node).map_or(0, |file| file.bytes.len() as u64),
                modified_ns: self.modified_ns(node),
            }),
            Hash | HashAt if node == Node::Root => Ok(FileResult::RootHash),
            Hash | HashAt => {
                let mut hash = [0; 16];
                hash.copy_from_slice(&blake3::hash(self.path(node).as_bytes()).as_bytes()[..16]);
                Ok(FileResult::Hash(hash))
            }
            Type => Ok(FileResult::Kind(node)),
            Flags => Ok(FileResult::ReadFlags),
            ReadDirectory if matches!(node, Node::File(_)) => Err(FileError::NotDirectory),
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
