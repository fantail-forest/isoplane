use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

/// One read-only regular file served from host memory.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GuestFile {
    /// Absolute, normalised path: a leading `/`, no empty, `.` or `..`
    /// component.
    pub path: String,
    #[serde(with = "file_bytes")]
    pub bytes: Arc<[u8]>,
    /// Reported as the file's access, modification and status-change time.
    pub modified_ns: u64,
}

/// Why a declared set is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileSystemError {
    #[error("platform file path `{path}` is not absolute")]
    RelativePath { path: String },
    #[error("platform file path `{path}` has an empty component")]
    EmptyComponent { path: String },
    #[error("platform file path `{path}` has a `.` or `..` component")]
    DotComponent { path: String },
    #[error("platform file path `{path}` is declared twice")]
    DuplicatePath { path: String },
    #[error("platform file path `{path}` is a directory on the way to `{file}`")]
    DirectoryConflict { path: String, file: String },
}

/// A position checked against a [`GuestFileSystem`] tree. Consumers interpret
/// the index in that tree; it carries no identity for its originating set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::wasm_sandbox) struct Node(u32);

const FILE_NODE: u32 = 1 << 31;

/// What a node is, for the operations that answer differently per kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::wasm_sandbox) enum NodeKind {
    Root,
    Directory,
    File,
}

impl Node {
    pub(in crate::wasm_sandbox) const ROOT: Node = Node(0);

    fn directory(index: usize) -> Node {
        Node(index as u32 + 1)
    }

    fn file(index: usize) -> Node {
        Node(FILE_NODE | index as u32)
    }

    /// The record word: `0` is the root, directories count from `1`, files
    /// carry the top bit.
    pub(in crate::wasm_sandbox) fn word(self) -> u32 {
        self.0
    }

    pub(in crate::wasm_sandbox) fn kind(self) -> NodeKind {
        if self.0 == 0 {
            NodeKind::Root
        } else if self.0 & FILE_NODE != 0 {
            NodeKind::File
        } else {
            NodeKind::Directory
        }
    }

    fn index(self) -> usize {
        match self.kind() {
            NodeKind::Root => 0,
            NodeKind::Directory => (self.0 - 1) as usize,
            NodeKind::File => (self.0 & !FILE_NODE) as usize,
        }
    }
}

/// Why a path lookup failed, in the tree's own terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::wasm_sandbox) enum LookupError {
    NoEntry,
    NotDirectory,
    Escape,
}

#[derive(Debug)]
pub(in crate::wasm_sandbox) struct Child {
    pub name: String,
    pub node: Node,
}

#[derive(Debug)]
struct Directory {
    path: String,
    parent: Node,
    children: Vec<Child>,
    /// The latest `modified_ns` of any file beneath, so a consumer that
    /// watches a directory's modification time sees a file rotate.
    modified_ns: u64,
}

#[derive(Debug, Default)]
struct Tree {
    files: Vec<GuestFile>,
    /// Shared by staging, preparation and publication, never serialized.
    digest: OnceLock<[u8; 32]>,
    /// Parallel to `files`.
    file_parents: Vec<Node>,
    directories: Vec<Directory>,
    root: Vec<Child>,
    /// The latest `modified_ns` of any file; `None` for the empty set.
    root_modified_ns: Option<u64>,
}

/// A portable, immutable declaration of paths and file contents. The
/// index is shared by every mount and rebuilt on deserialization.
#[derive(Debug, Clone, Default)]
pub struct GuestFiles(Arc<Tree>);

impl serde::Serialize for GuestFiles {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.files.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for GuestFiles {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let files = Vec::<GuestFile>::deserialize(deserializer)?;
        Self::new(files).map_err(serde::de::Error::custom)
    }
}

impl GuestFiles {
    /// Combine disjoint read-only namespaces, refusing duplicate paths and directory conflicts.
    pub fn merge(&self, other: &Self) -> Result<Self, FileSystemError> {
        if other.is_empty() {
            return Ok(self.clone());
        }
        if self.is_empty() {
            return Ok(other.clone());
        }
        Self::new(self.0.files.iter().chain(&other.0.files).cloned().collect())
    }

    /// Validate and index the set. Fails on a relative path, an empty, `.`
    /// or `..` component, a path declared twice, or a file whose path is a
    /// directory on the way to another file.
    pub fn new(files: Vec<GuestFile>) -> Result<Self, FileSystemError> {
        let mut files = files;
        for file in &files {
            check_path(&file.path)?;
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        if let Some(pair) = files.windows(2).find(|pair| pair[0].path == pair[1].path) {
            return Err(FileSystemError::DuplicatePath {
                path: pair[0].path.clone(),
            });
        }
        // Directory path -> the first file that implied it.
        let mut implied: BTreeMap<String, String> = BTreeMap::new();
        for file in &files {
            for ancestor in ancestors(&file.path) {
                implied
                    .entry(ancestor.to_string())
                    .or_insert_with(|| file.path.clone());
            }
        }
        for file in &files {
            if let Some(below) = implied.get(&file.path) {
                return Err(FileSystemError::DirectoryConflict {
                    path: file.path.clone(),
                    file: below.clone(),
                });
            }
        }
        let directory_index: BTreeMap<&str, usize> = implied
            .keys()
            .enumerate()
            .map(|(index, path)| (path.as_str(), index))
            .collect();
        // Every ancestor of a declared path is in `implied`, so the only
        // parent path absent from the index is the root itself.
        let parent_of = |path: &str| {
            directory_index
                .get(parent_path(path))
                .map_or(Node::ROOT, |index| Node::directory(*index))
        };
        let mut directories: Vec<Directory> = implied
            .keys()
            .map(|path| Directory {
                path: path.clone(),
                parent: parent_of(path),
                children: Vec::new(),
                modified_ns: 0,
            })
            .collect();
        for file in &files {
            for ancestor in ancestors(&file.path) {
                if let Some(index) = directory_index.get(ancestor) {
                    let directory = &mut directories[*index];
                    directory.modified_ns = directory.modified_ns.max(file.modified_ns);
                }
            }
        }
        let root_modified_ns = files.iter().map(|file| file.modified_ns).max();
        let mut root = Vec::new();
        let mut attach = |path: &str, node: Node| {
            let child = Child {
                name: base_name(path).to_string(),
                node,
            };
            match directory_index.get(parent_path(path)) {
                Some(index) => directories[*index].children.push(child),
                None => root.push(child),
            }
        };
        for (index, directory) in implied.keys().enumerate() {
            attach(directory, Node::directory(index));
        }
        for (index, file) in files.iter().enumerate() {
            attach(&file.path, Node::file(index));
        }
        root.sort_by(|a, b| a.name.cmp(&b.name));
        for directory in &mut directories {
            directory.children.sort_by(|a, b| a.name.cmp(&b.name));
        }
        let file_parents = files.iter().map(|file| parent_of(&file.path)).collect();
        Ok(Self(Arc::new(Tree {
            files,
            digest: OnceLock::new(),
            file_parents,
            directories,
            root,
            root_modified_ns,
        })))
    }

    /// Whether this tree contributes any mounted file.
    pub fn is_empty(&self) -> bool {
        self.0.files.is_empty()
    }

    /// The served content is counted independently of any archive headers.
    pub fn within_limits(&self, max_files: u32, max_bytes: u64) -> bool {
        self.0.files.len() <= max_files as usize
            && self
                .0
                .files
                .iter()
                .try_fold(max_bytes, |remaining, file| {
                    remaining.checked_sub(file.bytes.len() as u64)
                })
                .is_some()
    }

    #[cfg(feature = "local-debug")]
    pub(in crate::wasm_sandbox) fn contains_exact(&self, path: &str, bytes: &[u8]) -> bool {
        let files = &self.0.files;
        files
            .binary_search_by(|file| file.path.as_str().cmp(path))
            .is_ok_and(|index| files[index].bytes.as_ref() == bytes)
    }

    /// The declared files in path order, for inspecting mounted test data.
    #[cfg(any(test, feature = "test-util"))]
    pub fn files(&self) -> &[GuestFile] {
        &self.0.files
    }

    /// Identifies the set by what it holds: every file's path and bytes.
    /// A file's time is left out, so two sets with the same content are the
    /// same set whenever their files were written.
    pub fn content_digest(&self) -> [u8; 32] {
        *self.0.digest.get_or_init(|| {
            let mut hash = blake3::Hasher::new();
            hash.update(b"isoplane.platform-files.content.v1\0");
            hash.update(&(self.0.files.len() as u64).to_le_bytes());
            for file in &self.0.files {
                for part in [file.path.as_bytes(), &file.bytes[..]] {
                    hash.update(&(part.len() as u64).to_le_bytes());
                    hash.update(part);
                }
            }
            *hash.finalize().as_bytes()
        })
    }
}

/// The namespace selected for a store. The host's contribution is visible
/// to lookups but is never part of a captured application.
#[derive(Debug, Clone)]
pub(in crate::wasm_sandbox) struct GuestFileSystem {
    tree: Arc<Tree>,
    application: GuestFiles,
}

impl GuestFileSystem {
    pub(in crate::wasm_sandbox) fn platform(platform: &GuestFiles) -> Self {
        Self {
            tree: platform.0.clone(),
            application: GuestFiles::default(),
        }
    }

    pub(in crate::wasm_sandbox) fn mount(
        platform: &GuestFiles,
        application: &GuestFiles,
    ) -> Result<Self, FileSystemError> {
        let tree = platform.merge(application)?.0;
        Ok(Self {
            tree,
            application: application.clone(),
        })
    }

    pub(in crate::wasm_sandbox) fn with_application(
        &self,
        files: &GuestFiles,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !self.has_application(),
            "template application files are already bound"
        );
        Ok(Self::mount(&GuestFiles(self.tree.clone()), files)?)
    }

    pub(in crate::wasm_sandbox) fn application(&self) -> &GuestFiles {
        &self.application
    }

    pub(in crate::wasm_sandbox) fn has_application(&self) -> bool {
        !self.application.is_empty()
    }

    /// The node a record word names, or `None` for a word outside this set.
    pub(super) fn decode(&self, word: u32) -> Option<Node> {
        let node = Node(word);
        let count = match node.kind() {
            NodeKind::Root => return Some(node),
            NodeKind::Directory => self.tree.directories.len(),
            NodeKind::File => self.tree.files.len(),
        };
        (node.index() < count).then_some(node)
    }

    pub(super) fn file(&self, node: Node) -> Option<&GuestFile> {
        match node.kind() {
            NodeKind::File => self.tree.files.get(node.index()),
            NodeKind::Root | NodeKind::Directory => None,
        }
    }

    /// A file's declared modification time; for a directory, the latest of
    /// the files beneath it; `None` only for the root of the empty set.
    pub(super) fn modified_ns(&self, node: Node) -> Option<u64> {
        match node.kind() {
            NodeKind::Root => self.tree.root_modified_ns,
            NodeKind::Directory => self
                .tree
                .directories
                .get(node.index())
                .map(|directory| directory.modified_ns),
            NodeKind::File => self
                .tree
                .files
                .get(node.index())
                .map(|file| file.modified_ns),
        }
    }

    /// A directory's children in name order; `None` for a file.
    pub(super) fn children(&self, node: Node) -> Option<&[Child]> {
        match node.kind() {
            NodeKind::Root => Some(&self.tree.root),
            NodeKind::Directory => self
                .tree
                .directories
                .get(node.index())
                .map(|directory| directory.children.as_slice()),
            NodeKind::File => None,
        }
    }

    /// The absolute path of a node; the root is `/`.
    pub(super) fn path(&self, node: Node) -> &str {
        match node.kind() {
            NodeKind::Root => "/",
            NodeKind::Directory => self
                .tree
                .directories
                .get(node.index())
                .map_or("/", |directory| directory.path.as_str()),
            NodeKind::File => self
                .tree
                .files
                .get(node.index())
                .map_or("/", |file| file.path.as_str()),
        }
    }

    fn parent(&self, node: Node) -> Option<Node> {
        match node.kind() {
            NodeKind::Root => None,
            NodeKind::Directory => self
                .tree
                .directories
                .get(node.index())
                .map(|directory| directory.parent),
            NodeKind::File => self.tree.file_parents.get(node.index()).copied(),
        }
    }

    /// Resolve a guest-relative path from `from`, one component at a time.
    /// `.` and empty components stay put; `..` climbs, and at the root it
    /// stays there only when the whole path is made of such components
    /// (libc's synthetic parent entry), otherwise it is an escape.
    pub(super) fn lookup(&self, from: Node, path: &str) -> Result<Node, LookupError> {
        let named = path.split('/').any(|part| !is_synthetic(part));
        let mut current = from;
        for part in path.split('/') {
            if current.kind() == NodeKind::File {
                return Err(LookupError::NotDirectory);
            }
            match part {
                "" | "." => {}
                ".." => match self.parent(current) {
                    Some(parent) => current = parent,
                    None if named => return Err(LookupError::Escape),
                    None => {}
                },
                name => {
                    current = self
                        .children(current)
                        .ok_or(LookupError::NotDirectory)?
                        .iter()
                        .find(|child| child.name == name)
                        .map(|child| child.node)
                        .ok_or(LookupError::NoEntry)?;
                }
            }
        }
        Ok(current)
    }
}

fn is_synthetic(part: &str) -> bool {
    part.is_empty() || part == "." || part == ".."
}

fn check_path(path: &str) -> Result<(), FileSystemError> {
    let Some(rest) = path.strip_prefix('/') else {
        return Err(FileSystemError::RelativePath { path: path.into() });
    };
    for part in rest.split('/') {
        if part.is_empty() {
            return Err(FileSystemError::EmptyComponent { path: path.into() });
        }
        if part == "." || part == ".." {
            return Err(FileSystemError::DotComponent { path: path.into() });
        }
    }
    Ok(())
}

/// The directories between the root and `path`, shortest first, excluding
/// the root and `path` itself.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/')
        .skip(1)
        .map(move |(index, _)| &path[..index])
}

fn parent_path(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(index) => &path[..index],
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> GuestFile {
        modified(path, 0)
    }

    fn modified(path: &str, modified_ns: u64) -> GuestFile {
        GuestFile {
            path: path.into(),
            bytes: Arc::from(&b"x"[..]),
            modified_ns,
        }
    }

    fn bundle() -> GuestFileSystem {
        GuestFileSystem::platform(
            &GuestFiles::new(vec![
                modified("/etc/ssl/certs/ca-certificates.crt", 500),
                modified("/etc/hostname", 700),
                modified("/usr/share/zoneinfo/UTC", 300),
            ])
            .expect("a well-formed set"),
        )
    }

    #[test]
    fn a_set_is_identified_by_its_paths_and_bytes_and_not_by_its_times() {
        let set = |files: &[(&str, &[u8], u64)]| {
            GuestFiles::new(
                files
                    .iter()
                    .map(|&(path, bytes, modified_ns)| GuestFile {
                        path: path.into(),
                        bytes: bytes.into(),
                        modified_ns,
                    })
                    .collect(),
            )
            .expect("a well-formed set")
            .content_digest()
        };
        let original = set(&[("/a", b"one", 5), ("/b", b"two", 6)]);
        assert_eq!(original, set(&[("/b", b"two", 900), ("/a", b"one", 0)]));
        for (change, changed) in [
            ("bytes", set(&[("/a", b"one", 5), ("/b", b"twO", 6)])),
            ("path", set(&[("/a", b"one", 5), ("/c", b"two", 6)])),
            ("a missing file", set(&[("/a", b"one", 5)])),
            (
                "a byte moved from content to path",
                set(&[("/ao", b"ne", 5), ("/b", b"two", 6)]),
            ),
        ] {
            assert_ne!(original, changed, "{change}");
        }
    }

    #[test]
    fn a_directory_is_modified_when_its_newest_file_beneath_was() {
        let files = bundle();
        let at = |path: &str| {
            let node = files.lookup(Node::ROOT, path).expect(path);
            files.modified_ns(node)
        };
        assert_eq!(
            at("etc/ssl/certs"),
            Some(500),
            "a leaf directory carries its file's time"
        );
        assert_eq!(
            at("etc/ssl"),
            Some(500),
            "an intermediate directory carries the newest time beneath it"
        );
        assert_eq!(
            at("etc"),
            Some(700),
            "a directory with a newer sibling file reports that file's time"
        );
        assert_eq!(
            at("usr"),
            Some(300),
            "an unrelated subtree keeps its own time"
        );
        assert_eq!(
            files.modified_ns(Node::ROOT),
            Some(700),
            "the root reports the newest file anywhere"
        );
        assert_eq!(
            GuestFileSystem::platform(&GuestFiles::default()).modified_ns(Node::ROOT),
            None,
            "the root of the empty set has no file to take a time from"
        );
    }

    #[test]
    fn a_relative_path_is_refused() {
        assert_eq!(
            GuestFiles::new(vec![file("etc/hostname")]).err(),
            Some(FileSystemError::RelativePath {
                path: "etc/hostname".into()
            }),
            "a declared path must be absolute so it resolves from the preopened root"
        );
    }

    #[test]
    fn an_empty_component_is_refused() {
        for path in ["/etc//hostname", "/etc/hostname/"] {
            assert_eq!(
                GuestFiles::new(vec![file(path)]).err(),
                Some(FileSystemError::EmptyComponent { path: path.into() }),
                "an unnormalised path would never match a guest lookup"
            );
        }
    }

    #[test]
    fn a_dot_component_is_refused() {
        for path in ["/etc/./hostname", "/etc/../hostname"] {
            assert_eq!(
                GuestFiles::new(vec![file(path)]).err(),
                Some(FileSystemError::DotComponent { path: path.into() }),
                "a declared path must be normalised so the tree has one name per node"
            );
        }
    }

    #[test]
    fn a_duplicate_path_is_refused() {
        assert_eq!(
            GuestFiles::new(vec![file("/etc/hostname"), file("/etc/hostname")]).err(),
            Some(FileSystemError::DuplicatePath {
                path: "/etc/hostname".into()
            }),
            "two files cannot share one path"
        );
    }

    #[test]
    fn a_file_on_the_way_to_another_file_is_refused() {
        assert_eq!(
            GuestFiles::new(vec![
                file("/etc"),
                file("/etc-x"),
                file("/etc/ssl/certs/ca-certificates.crt")
            ])
            .err(),
            Some(FileSystemError::DirectoryConflict {
                path: "/etc".into(),
                file: "/etc/ssl/certs/ca-certificates.crt".into()
            }),
            "a path cannot be both a file and an implied directory"
        );
    }

    #[test]
    fn the_empty_set_has_only_the_root() {
        let empty = GuestFiles::default();
        assert!(empty.files().is_empty(), "the default set declares nothing");
        let files = GuestFileSystem::platform(&empty);
        assert_eq!(
            files.children(Node::ROOT).map(<[Child]>::len),
            Some(0),
            "the root of an empty set has no entries"
        );
        assert_eq!(
            files.lookup(Node::ROOT, "etc"),
            Err(LookupError::NoEntry),
            "nothing is declared, so nothing resolves"
        );
    }

    #[test]
    fn implied_directories_are_listed_in_name_order() {
        let files = bundle();
        let names = |node| -> Vec<String> {
            files
                .children(node)
                .expect("a directory")
                .iter()
                .map(|child| child.name.clone())
                .collect()
        };
        assert_eq!(
            names(Node::ROOT),
            ["etc", "usr"],
            "root lists its implied directories"
        );
        let etc = files.lookup(Node::ROOT, "etc").expect("etc exists");
        assert_eq!(
            names(etc),
            ["hostname", "ssl"],
            "a directory lists files and directories together, by name"
        );
    }

    #[test]
    fn a_path_resolves_stepwise_and_at_once_to_the_same_file() {
        let files = bundle();
        let at_once = files
            .lookup(Node::ROOT, "etc/ssl/certs/ca-certificates.crt")
            .expect("the file resolves in one lookup");
        let etc = files.lookup(Node::ROOT, "etc").expect("etc");
        let ssl = files.lookup(etc, "ssl").expect("ssl");
        let certs = files.lookup(ssl, "certs").expect("certs");
        let stepwise = files
            .lookup(certs, "ca-certificates.crt")
            .expect("the file resolves from its directory");
        assert_eq!(at_once, stepwise, "both routes name the same node");
        assert_eq!(at_once.kind(), NodeKind::File, "the leaf is a file");
        assert_eq!(
            files.path(at_once),
            "/etc/ssl/certs/ca-certificates.crt",
            "the node carries its absolute path"
        );
    }

    #[test]
    fn dot_dot_climbs_inside_the_tree_but_never_out_of_it() {
        let files = bundle();
        let certs = files.lookup(Node::ROOT, "etc/ssl/certs").expect("certs");
        assert_eq!(
            files.lookup(certs, "../../hostname"),
            files.lookup(Node::ROOT, "etc/hostname"),
            "a parent step inside the tree resolves like the absolute path"
        );
        assert_eq!(
            files.lookup(Node::ROOT, ".."),
            Ok(Node::ROOT),
            "libc's synthetic parent of the root is the root"
        );
        assert_eq!(
            files.lookup(Node::ROOT, "../etc/hostname"),
            Err(LookupError::Escape),
            "a parent step past the root combined with a lookup is an escape"
        );
        assert_eq!(
            files.lookup(certs, "../../../.."),
            Ok(Node::ROOT),
            "climbing past the root without naming anything lands on the root, as at the root"
        );
        assert_eq!(
            files.lookup(certs, "../../../../etc/hostname"),
            Err(LookupError::Escape),
            "climbing past the root to name something is an escape from a subdirectory too"
        );
    }

    #[test]
    fn a_path_through_a_file_is_not_a_directory() {
        let files = bundle();
        assert_eq!(
            files.lookup(Node::ROOT, "etc/hostname/x"),
            Err(LookupError::NotDirectory),
            "a file has no entries beneath it"
        );
        let hostname = files.lookup(Node::ROOT, "etc/hostname").expect("hostname");
        assert_eq!(
            files.lookup(hostname, "."),
            Err(LookupError::NotDirectory),
            "a lookup relative to a file descriptor cannot proceed"
        );
    }

    #[test]
    fn undeclared_siblings_and_parents_do_not_exist() {
        let files = bundle();
        for path in [
            "etc/passwd",
            "var",
            "etc/ssl/private",
            "usr/share/zoneinfo/Etc",
        ] {
            assert_eq!(
                files.lookup(Node::ROOT, path),
                Err(LookupError::NoEntry),
                "`{path}` is not declared and must not exist"
            );
        }
    }

    #[test]
    fn record_words_round_trip_and_out_of_range_indices_are_refused() {
        let files = bundle();
        let file = files.lookup(Node::ROOT, "etc/hostname").expect("hostname");
        let directory = files.lookup(Node::ROOT, "usr/share").expect("share");
        for node in [Node::ROOT, directory, file] {
            assert_eq!(
                files.decode(node.word()),
                Some(node),
                "a record word must name the node it was written for"
            );
        }
        assert_eq!(
            files.decode(Node::directory(99).word()),
            None,
            "a directory index outside the set is not a node"
        );
        assert_eq!(
            files.decode(Node::file(3).word()),
            None,
            "a file index outside the set is not a node"
        );
        assert_eq!(
            GuestFileSystem::platform(&GuestFiles::default()).decode(Node::file(0).word()),
            None,
            "the empty set has no file nodes"
        );
    }
}

/// File contents as one byte string rather than a sequence of single bytes,
/// which decodes byte by byte. Postcard and JSON encode both the same way.
mod file_bytes {
    use serde::Deserialize;
    use std::sync::Arc;

    pub(super) fn serialize<S: serde::Serializer>(
        bytes: &Arc<[u8]>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<[u8]>, D::Error> {
        serde_bytes::ByteBuf::deserialize(deserializer).map(|bytes| Arc::from(bytes.into_vec()))
    }
}
