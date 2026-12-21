//! Filesystem wire format. Validate the packet before looking up resources,
//! then check only the ranges the selected operation actually consumes.
use super::{tree::Node, FileError, FileResult, GuestFileSystem};
use crate::wasm_sandbox::abi::{AbiFault, Memory};
use anyhow::Result;
use isoplane_contracts::guest::filesystem::{Definition, Operation, IMPORTS, MAX_ARGUMENTS};
use isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES;
const OPEN_FLAG_CREATE: u32 = 1;
const OPEN_FLAG_DIRECTORY: u32 = 2;
const OPEN_FLAG_TRUNCATE: u32 = 8;
const DESCRIPTOR_FLAG_WRITE: u32 = 2;
const DESCRIPTOR_FLAG_MUTATE_DIRECTORY: u32 = 32;

const DESCRIPTOR_FLAG_READ: u8 = 1;
const DIRECTORY: u8 = 3;
const REGULAR_FILE: u8 = 6;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const DESCRIPTOR: u32 = 0x77534601;
const DIRECTORY_STREAM: u32 = 0x77534602;
const RECORD_BYTES: u32 = 12;

#[derive(PartialEq, Eq)]
pub(super) enum OpenMode {
    Read,
    Directory,
    Mutation,
}

pub(in crate::wasm_sandbox) struct FileRequest<'a, M> {
    memory: &'a mut M,
    definition: &'static Definition,
    arguments: [u64; MAX_ARGUMENTS],
}

impl<'a, M: Memory> FileRequest<'a, M> {
    pub(in crate::wasm_sandbox) fn decode(
        memory: &'a mut M,
        operation: u32,
        pointer: u32,
        count: u32,
    ) -> Result<Self, AbiFault> {
        let definition = IMPORTS
            .iter()
            .find(|def| def.operation as u32 == operation)
            .ok_or(AbiFault::InvalidStatus("unknown filesystem operation"))?;
        if count as usize != definition.sig.params.len() {
            return Err(AbiFault::InvalidStatus(
                "filesystem argument count mismatch",
            ));
        }
        let arguments = memory.arguments(pointer, count)?;
        Ok(Self {
            memory,
            definition,
            arguments,
        })
    }

    pub(super) fn operation(&self) -> Operation {
        self.definition.operation
    }

    /// Interpret both record positions here. Rename and link must validate
    /// their destination descriptor even though mutations are refused.
    pub(super) fn record(&mut self, files: &GuestFileSystem) -> Result<Record, FileError> {
        use Operation::*;
        let operation = self.operation();
        let kind = match operation {
            DirectoryEntry | DropDirectoryStream => DIRECTORY_STREAM,
            _ => DESCRIPTOR,
        };
        let record = read_record(files, self.memory, self.arguments[0] as u32, kind).ok_or(
            match operation {
                DropDescriptor | DropDirectoryStream => FileError::InvalidDrop,
                _ => FileError::BadDescriptor,
            },
        )?;
        let destination = match operation {
            RenameAt => self.arguments[3],
            LinkAt => self.arguments[4],
            _ => return Ok(record),
        };
        read_record(files, self.memory, destination as u32, DESCRIPTOR)
            .ok_or(FileError::BadDescriptor)?;
        Ok(record)
    }

    pub(super) fn read_range(&self, size: usize) -> std::ops::Range<usize> {
        let offset = self.arguments[2].min(size as u64) as usize;
        let limit = self.arguments[1].min(MAX_OUT_BUFFER_BYTES as u64) as usize;
        offset..offset.saturating_add(limit).min(size)
    }

    pub(super) fn open_mode(&self) -> OpenMode {
        let flags = self.arguments[4] as u32;
        let descriptor = self.arguments[5] as u32;
        if flags & (OPEN_FLAG_CREATE | OPEN_FLAG_TRUNCATE) != 0
            || descriptor & (DESCRIPTOR_FLAG_WRITE | DESCRIPTOR_FLAG_MUTATE_DIRECTORY) != 0
        {
            OpenMode::Mutation
        } else if flags & OPEN_FLAG_DIRECTORY != 0 {
            OpenMode::Directory
        } else {
            OpenMode::Read
        }
    }

    pub(super) fn path(&mut self) -> Result<Vec<u8>, FileError> {
        let index = if self.operation() == Operation::ReadlinkAt {
            1
        } else {
            2
        };
        let pointer = self.arguments[index] as u32;
        let length = self.arguments[index + 1] as u32 as usize;
        if length > MAX_OUT_BUFFER_BYTES {
            return Err(FileError::InvalidMemory);
        }
        let mut bytes = vec![0; length];
        self.memory
            .read(pointer, &mut bytes)
            .map_err(|_| FileError::InvalidMemory)?;
        Ok(bytes)
    }

    pub(super) fn deliver(self, result: Result<FileResult<'_>, FileError>) -> Result<()> {
        let operation = self.operation();
        let descriptor = self.arguments[0] as u32;
        let retptr = self.arguments[self.definition.sig.params.len() - 1] as u32;
        let ResultLayout { size, offset } = result_layout(operation);
        let memory = self.memory;
        let answer = match result {
            Err(failure) => return error(memory, retptr, offset, code(failure)?),
            Ok(answer) => answer,
        };
        if matches!(answer, FileResult::Released) {
            memory.write(descriptor, &[0; RECORD_BYTES as usize])?;
            return memory.free(descriptor, RECORD_BYTES);
        }

        memory.check(retptr, size)?;
        let mut result = [0u8; 104];
        let payload = &mut result[offset..size];
        let mut advance = None;
        match answer {
            FileResult::Preopens => {
                let root = record(memory, DESCRIPTOR, Node::Root)?;
                let [path, _] = allocate_list(memory, b"/")?;
                let mut entry = [0u8; 12];
                write_words(&mut entry, &[root, path, 1]);
                let [entries, _] = allocate_list(memory, &entry)?;
                write_words(&mut result[..8], &[entries, 1]);
            }
            FileResult::Descriptor(node) => {
                write_words(payload, &[record(memory, DESCRIPTOR, node)?])
            }
            FileResult::Directory(node) => {
                write_words(payload, &[record(memory, DIRECTORY_STREAM, node)?])
            }
            FileResult::Entry(Some((child, next))) => {
                let name = allocate_list(memory, child.name.as_bytes())?;
                payload[0] = 1;
                payload[4] = descriptor_type(child.node);
                write_words(&mut payload[8..16], &name);
                advance = Some(next);
            }
            FileResult::Data { bytes, eof } => {
                let list = allocate_list(memory, bytes)?;
                write_words(&mut payload[..8], &list);
                payload[8] = u8::from(eof);
            }
            FileResult::Stat {
                node,
                size,
                modified_ns,
            } => stat(node, size, modified_ns, payload),
            FileResult::RootHash => payload[..4].copy_from_slice(&DESCRIPTOR.to_le_bytes()),
            FileResult::Hash(hash) => payload.copy_from_slice(&hash),
            FileResult::Kind(node) => payload[0] = descriptor_type(node),
            FileResult::ReadFlags => payload[0] = DESCRIPTOR_FLAG_READ,
            FileResult::Entry(None) | FileResult::Done => {}
            FileResult::Released => unreachable!("drop carries no result area"),
        }
        memory.write(retptr, &result[..size])?;
        if let Some(next) = advance {
            let cursor = descriptor
                .checked_add(8)
                .ok_or(AbiFault::InvalidMemory("invalid directory cursor"))?;
            memory.write(cursor, &next.to_le_bytes())?;
        }
        Ok(())
    }
}

fn code(error: FileError) -> Result<u8, AbiFault> {
    Ok(match error {
        FileError::BadDescriptor => 3,
        FileError::InvalidArgument => 12,
        FileError::IsDirectory => 14,
        FileError::Missing => 20,
        FileError::NotDirectory => 24,
        FileError::Denied => 31,
        FileError::ReadOnly => 33,
        FileError::InvalidDrop => {
            return Err(AbiFault::InvalidStatus("invalid filesystem resource drop"))
        }
        FileError::InvalidMemory => {
            return Err(AbiFault::InvalidMemory("invalid filesystem path range"))
        }
    })
}

const FILE_NODE: u32 = 1 << 31;

impl Node {
    /// Zero denotes the root, directories count from one and files carry bit 31.
    pub(super) fn word(self) -> u32 {
        match self {
            Self::Root => 0,
            Self::Directory(index) => index + 1,
            Self::File(index) => index | FILE_NODE,
        }
    }
}

impl GuestFileSystem {
    pub(super) fn decode(&self, word: u32) -> Option<Node> {
        let node = match word {
            0 => Node::Root,
            FILE_NODE.. => Node::File(word & !FILE_NODE),
            _ => Node::Directory(word - 1),
        };
        self.contains(node).then_some(node)
    }
}

pub(super) struct Record {
    pub(super) node: Node,
    pub(super) cursor: u32,
}

fn record(memory: &mut impl Memory, kind: u32, node: Node) -> Result<u32> {
    let pointer = memory.allocate(RECORD_BYTES)?;
    if pointer == 0 || pointer >= (1 << 31) {
        return Err(AbiFault::InvalidMemory("invalid filesystem allocation").into());
    }
    let mut words = [0; RECORD_BYTES as usize];
    write_words(&mut words, &[kind, node.word(), 0]);
    memory.write(pointer, &words)?;
    Ok(pointer)
}

/// Decodes a record of `kind` whose index is valid in the current `files` set.
/// Records contain no set identity; indices are interpreted against this set.
fn read_record(
    files: &GuestFileSystem,
    memory: &mut impl Memory,
    pointer: u32,
    kind: u32,
) -> Option<Record> {
    if pointer == 0 || pointer >= (1 << 31) {
        return None;
    }
    let mut bytes = [0; RECORD_BYTES as usize];
    if memory.read(pointer, &mut bytes).is_err() {
        return None;
    }
    let word = |index: usize| {
        u32::from_le_bytes([
            bytes[index],
            bytes[index + 1],
            bytes[index + 2],
            bytes[index + 3],
        ])
    };
    if word(0) != kind {
        return None;
    }
    let node = files.decode(word(4))?;
    if kind == DIRECTORY_STREAM && matches!(node, Node::File(_)) {
        return None;
    }
    Some(Record {
        node,
        cursor: word(8),
    })
}

fn error(memory: &mut impl Memory, pointer: u32, offset: usize, code: u8) -> Result<()> {
    let mut bytes = [0; 9];
    bytes[0] = 1;
    bytes[offset] = code;
    memory.write(pointer, &bytes[..=offset])
}

/// Copy `bytes` into a fresh guest allocation and return the canonical
/// `(pointer, length)` pair; the empty list is `(0, 0)`.
fn allocate_list(memory: &mut impl Memory, bytes: &[u8]) -> Result<[u32; 2]> {
    if bytes.is_empty() {
        return Ok([0, 0]);
    }
    let length = u32::try_from(bytes.len())?;
    let pointer = memory.allocate(length)?;
    if pointer == 0 || pointer >= (1 << 31) {
        return Err(AbiFault::InvalidMemory("invalid filesystem allocation").into());
    }
    memory.write(pointer, bytes)?;
    Ok([pointer, length])
}

fn write_words(out: &mut [u8], words: &[u32]) {
    for (slot, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *slot = word.to_le_bytes();
    }
}

/// `descriptor-stat` as the canonical ABI lays it out: type at 0, link
/// count at 8, size at 16, then three `option<datetime>` of 24 bytes each
/// (flag, seconds at +8, nanoseconds at +16) from 24. Every timestamp is
/// the node's modification time, which for a directory is the newest file
/// beneath it, so a consumer polling a directory sees a file rotate.
fn stat(node: Node, size: u64, modified_ns: Option<u64>, out: &mut [u8]) {
    out[0] = descriptor_type(node);
    out[8..16].copy_from_slice(&1u64.to_le_bytes());
    out[16..24].copy_from_slice(&size.to_le_bytes());
    if let Some(modified_ns) = modified_ns {
        let seconds = modified_ns / NANOS_PER_SECOND;
        let nanoseconds = (modified_ns % NANOS_PER_SECOND) as u32;
        for timestamp in out[24..96].as_chunks_mut::<24>().0 {
            timestamp[0] = 1;
            timestamp[8..16].copy_from_slice(&seconds.to_le_bytes());
            timestamp[16..20].copy_from_slice(&nanoseconds.to_le_bytes());
        }
    }
}

fn descriptor_type(node: Node) -> u8 {
    match node {
        Node::Root | Node::Directory(_) => DIRECTORY,
        Node::File(_) => REGULAR_FILE,
    }
}

/// Where a call's result record puts its payload.
struct ResultLayout {
    /// The record's size in bytes.
    size: usize,
    /// The payload's offset in the record, after the discriminant and its padding.
    offset: usize,
}

fn result_layout(operation: Operation) -> ResultLayout {
    use Operation::*;
    match operation {
        Stat | StatAt => ResultLayout {
            size: 104,
            offset: 8,
        },
        Hash | HashAt => ResultLayout {
            size: 24,
            offset: 8,
        },
        Write => ResultLayout {
            size: 16,
            offset: 8,
        },
        Read => ResultLayout {
            size: 16,
            offset: 4,
        },
        ReadlinkAt => ResultLayout {
            size: 12,
            offset: 4,
        },
        DirectoryEntry => ResultLayout {
            size: 20,
            offset: 4,
        },
        OpenAt | ReadDirectory | ReadViaStream | WriteViaStream | AppendViaStream => {
            ResultLayout { size: 8, offset: 4 }
        }
        Directories => ResultLayout { size: 8, offset: 4 },
        DropDescriptor | DropDirectoryStream => ResultLayout { size: 0, offset: 0 },
        Advise | Flags | Type | SetSize | SetTimes | SetTimesAt | Sync | CreateDirectoryAt
        | RemoveDirectoryAt | RenameAt | SymlinkAt | LinkAt | UnlinkFileAt => {
            ResultLayout { size: 2, offset: 1 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm_sandbox::filesystem::{GuestFile, GuestFiles};
    use std::sync::Arc;

    fn call(
        files: &GuestFileSystem,
        memory: &mut impl Memory,
        definition: &'static Definition,
        arguments: &[u64],
    ) -> Result<()> {
        let packet: Vec<_> = arguments
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect();
        memory.write(64, &packet)?;
        let request = FileRequest::decode(
            memory,
            definition.operation as u32,
            64,
            arguments.len() as u32,
        )?;
        files.apply(request)
    }

    /// Flat guest memory with a bump allocator, so an encoding can be read
    /// back byte for byte.
    struct FlatMemory {
        bytes: Vec<u8>,
        next: u32,
    }

    impl FlatMemory {
        fn new() -> Self {
            FlatMemory {
                bytes: vec![0; 1 << 16],
                next: 0x1000,
            }
        }
        fn word(&self, at: usize) -> u32 {
            u32::from_le_bytes([
                self.bytes[at],
                self.bytes[at + 1],
                self.bytes[at + 2],
                self.bytes[at + 3],
            ])
        }
        fn u64(&self, at: usize) -> u64 {
            let mut raw = [0; 8];
            raw.copy_from_slice(&self.bytes[at..at + 8]);
            u64::from_le_bytes(raw)
        }
        fn list(&self, at: usize) -> &[u8] {
            let (pointer, length) = (self.word(at) as usize, self.word(at + 4) as usize);
            &self.bytes[pointer..pointer + length]
        }
    }

    impl Memory for FlatMemory {
        fn check(&mut self, pointer: u32, length: usize) -> Result<(), AbiFault> {
            crate::wasm_sandbox::abi::region(pointer as usize, length, self.bytes.len())?;
            Ok(())
        }

        fn read(&mut self, pointer: u32, bytes: &mut [u8]) -> Result<(), AbiFault> {
            let start = pointer as usize;
            let source = self
                .bytes
                .get(start..start + bytes.len())
                .ok_or(AbiFault::InvalidMemory("read outside flat memory"))?;
            bytes.copy_from_slice(source);
            Ok(())
        }
        fn write(&mut self, pointer: u32, bytes: &[u8]) -> Result<()> {
            let start = pointer as usize;
            let target = self
                .bytes
                .get_mut(start..start + bytes.len())
                .ok_or_else(|| anyhow::anyhow!("write outside flat memory"))?;
            target.copy_from_slice(bytes);
            Ok(())
        }
        fn allocate(&mut self, size_bytes: u32) -> Result<u32> {
            let pointer = self.next;
            self.next += (size_bytes + 15) & !15;
            Ok(pointer)
        }
        fn free(&mut self, _pointer: u32, _size_bytes: u32) -> Result<()> {
            Ok(())
        }
    }

    const MODIFIED_NS: u64 = 1_700_000_000_123_456_789;
    const RET: u32 = 0x200;

    fn files() -> GuestFileSystem {
        GuestFileSystem::platform(
            &GuestFiles::new(vec![GuestFile {
                path: "/etc/ssl/certs/ca-certificates.crt".into(),
                bytes: Arc::from(&b"-----BEGIN CERTIFICATE-----"[..]),
                modified_ns: MODIFIED_NS,
            }])
            .expect("one declared file"),
        )
    }

    fn definition(operation: Operation) -> &'static Definition {
        &IMPORTS[operation as usize]
    }

    fn open(files: &GuestFileSystem, memory: &mut FlatMemory, path: &str) -> u32 {
        let root = record(memory, DESCRIPTOR, Node::Root).expect("root record");
        let path_at = memory.allocate(path.len() as u32).expect("path bytes");
        memory
            .write(path_at, path.as_bytes())
            .expect("path written");
        call(
            files,
            memory,
            definition(Operation::OpenAt),
            &[
                root.into(),
                0,
                path_at.into(),
                path.len() as u64,
                0,
                0,
                RET.into(),
            ],
        )
        .expect("open-at executes");
        assert_eq!(
            memory.bytes[RET as usize], 0,
            "open-at must succeed for {path}"
        );
        memory.word(RET as usize + 4)
    }

    #[test]
    fn a_file_stat_is_encoded_as_the_canonical_descriptor_stat() {
        let files = files();
        let mut memory = FlatMemory::new();
        let file = open(&files, &mut memory, "etc/ssl/certs/ca-certificates.crt");
        call(
            &files,
            &mut memory,
            definition(Operation::Stat),
            &[file.into(), RET.into()],
        )
        .expect("stat executes");
        let at = RET as usize;
        assert_eq!(memory.bytes[at], 0, "stat succeeds");
        assert_eq!(
            memory.bytes[at + 8],
            REGULAR_FILE,
            "type at payload offset 0"
        );
        assert_eq!(memory.u64(at + 16), 1, "link count at payload offset 8");
        assert_eq!(memory.u64(at + 24), 27, "size at payload offset 16");
        for (name, base) in [("access", 32), ("modification", 56), ("status-change", 80)] {
            assert_eq!(memory.bytes[at + base], 1, "{name} timestamp is present");
            assert_eq!(
                memory.u64(at + base + 8),
                1_700_000_000,
                "{name} seconds at option payload offset 8"
            );
            assert_eq!(
                memory.word(at + base + 16),
                123_456_789,
                "{name} nanoseconds at option payload offset 16"
            );
        }
    }

    #[test]
    fn a_directory_stat_carries_the_newest_file_time_beneath_it() {
        let files = files();
        let mut memory = FlatMemory::new();
        let certs = open(&files, &mut memory, "etc/ssl/certs");
        call(
            &files,
            &mut memory,
            definition(Operation::Stat),
            &[certs.into(), RET.into()],
        )
        .expect("stat executes");
        let at = RET as usize;
        assert_eq!(
            memory.bytes[at + 8],
            DIRECTORY,
            "the implied directory is a directory"
        );
        assert_eq!(memory.u64(at + 24), 0, "a directory has no size");
        for base in [32, 56, 80] {
            assert_eq!(
                (
                    memory.bytes[at + base],
                    memory.u64(at + base + 8),
                    memory.word(at + base + 16)
                ),
                (1, 1_700_000_000, 123_456_789),
                "each directory timestamp is its newest file's modification time"
            );
        }
    }

    #[test]
    fn a_directory_entry_is_encoded_as_the_canonical_option_record() {
        let files = files();
        let mut memory = FlatMemory::new();
        let certs = open(&files, &mut memory, "etc/ssl/certs");
        call(
            &files,
            &mut memory,
            definition(Operation::ReadDirectory),
            &[certs.into(), RET.into()],
        )
        .expect("read-directory executes");
        let stream = memory.word(RET as usize + 4);
        call(
            &files,
            &mut memory,
            definition(Operation::DirectoryEntry),
            &[stream.into(), RET.into()],
        )
        .expect("read-directory-entry executes");
        let at = RET as usize;
        assert_eq!(memory.bytes[at], 0, "the entry read succeeds");
        assert_eq!(
            memory.bytes[at + 4],
            1,
            "the option flag at payload offset 0 is some"
        );
        assert_eq!(
            memory.bytes[at + 8],
            REGULAR_FILE,
            "entry type at option payload offset 0"
        );
        assert_eq!(
            memory.list(at + 12),
            b"ca-certificates.crt",
            "the name's (pointer, length) at option payload offset 4"
        );
        call(
            &files,
            &mut memory,
            definition(Operation::DirectoryEntry),
            &[stream.into(), RET.into()],
        )
        .expect("read-directory-entry executes again");
        assert_eq!(
            &memory.bytes[at..at + 20],
            &[0; 20],
            "the second read is EOF: ok, none"
        );
    }

    #[test]
    fn a_file_read_is_encoded_as_the_canonical_list_and_eof_pair() {
        let files = files();
        let mut memory = FlatMemory::new();
        let file = open(&files, &mut memory, "etc/ssl/certs/ca-certificates.crt");
        call(
            &files,
            &mut memory,
            definition(Operation::Read),
            &[file.into(), 5, 11, RET.into()],
        )
        .expect("read executes");
        let at = RET as usize;
        assert_eq!(memory.bytes[at], 0, "the read succeeds");
        assert_eq!(
            memory.list(at + 4),
            b"CERTI",
            "the list's (pointer, length) at payload offset 0 holds the slice from the offset"
        );
        assert_eq!(
            memory.bytes[at + 12],
            0,
            "the eof flag at payload offset 8 is clear mid-file"
        );
        call(
            &files,
            &mut memory,
            definition(Operation::Read),
            &[file.into(), 100, 11, RET.into()],
        )
        .expect("read executes");
        assert_eq!(
            memory.list(at + 4),
            b"CERTIFICATE-----",
            "a read past the end returns what remains"
        );
        assert_eq!(
            memory.bytes[at + 12],
            1,
            "reaching the end sets the eof flag"
        );
    }

    #[test]
    fn a_metadata_hash_is_encoded_as_two_words_after_the_result_tag() {
        let files = files();
        let mut memory = FlatMemory::new();
        let file = open(&files, &mut memory, "etc/ssl/certs/ca-certificates.crt");
        call(
            &files,
            &mut memory,
            definition(Operation::Hash),
            &[file.into(), RET.into()],
        )
        .expect("metadata-hash executes");
        let at = RET as usize;
        let expected = blake3::hash(b"/etc/ssl/certs/ca-certificates.crt");
        assert_eq!(memory.bytes[at], 0, "the hash succeeds");
        assert_eq!(
            &memory.bytes[at + 8..at + 24],
            &expected.as_bytes()[..16],
            "lower at payload offset 0 and upper at 8 are the path hash"
        );
    }

    #[test]
    fn only_a_delivered_entry_consumes_the_directory_cursor() {
        let files = files();
        let mut memory = FlatMemory::new();
        let directory = open(&files, &mut memory, "etc");
        call(
            &files,
            &mut memory,
            definition(Operation::ReadDirectory),
            &[directory.into(), RET.into()],
        )
        .unwrap();
        let stream = memory.word(RET as usize + 4);
        let cursor = stream as usize + 8;
        let first_free = memory.next;
        let truncated = memory.bytes.len() as u64 - 19;
        assert!(call(
            &files,
            &mut memory,
            definition(Operation::DirectoryEntry),
            &[stream.into(), truncated]
        )
        .is_err());
        assert_eq!(memory.word(cursor), 0, "an undelivered entry remains next");
        assert_eq!(
            memory.next, first_free,
            "no name allocation before checking the result window"
        );
        for present in [true, false] {
            call(
                &files,
                &mut memory,
                definition(Operation::DirectoryEntry),
                &[stream.into(), RET.into()],
            )
            .unwrap();
            assert_eq!(memory.bytes[RET as usize + 4], u8::from(present));
            if present {
                assert_eq!(memory.list(RET as usize + 12), b"ssl");
            }
            assert_eq!(memory.word(cursor), 1, "EOF never consumes a second entry");
        }
    }

    #[test]
    fn a_descriptor_record_names_its_node_and_a_stream_carries_its_cursor() {
        let files = files();
        let mut memory = FlatMemory::new();
        let etc = open(&files, &mut memory, "etc");
        let at = etc as usize;
        assert_eq!(
            memory.word(at),
            DESCRIPTOR,
            "word 0 is the descriptor magic"
        );
        let node = files
            .decode(memory.word(at + 4))
            .expect("word 1 names a node");
        assert_eq!(
            files.path(node),
            "/etc",
            "word 1 names the opened directory"
        );
        assert_eq!(memory.word(at + 8), 0, "a descriptor's cursor word is zero");
        call(
            &files,
            &mut memory,
            definition(Operation::ReadDirectory),
            &[etc.into(), RET.into()],
        )
        .expect("read-directory executes");
        let stream = memory.word(RET as usize + 4) as usize;
        assert_eq!(
            memory.word(stream),
            DIRECTORY_STREAM,
            "word 0 is the stream magic"
        );
        assert_eq!(
            memory.word(stream + 4),
            node.word(),
            "a stream names the directory it enumerates"
        );
        call(
            &files,
            &mut memory,
            definition(Operation::DirectoryEntry),
            &[(stream as u32).into(), RET.into()],
        )
        .expect("read-directory-entry executes");
        assert_eq!(
            memory.word(stream + 8),
            1,
            "each entry read advances the cursor in the record"
        );
    }
}
