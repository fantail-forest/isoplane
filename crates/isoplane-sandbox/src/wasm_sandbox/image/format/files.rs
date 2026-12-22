use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
use super::super::memory::ImageStorage;
use super::native::NativeCopy;
use super::prefetch::{ReadAhead, ReadAheadSources, WorkingSet};
use super::state::State;
use super::{Manifest, PreparedError, PreparedTemplate, Result, MANIFEST, PAYLOAD_NAMES};

/// One payload in the fixed prepared-artifact schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PreparedPayload {
    /// Serialized native module.
    Native,
    /// Sparse baseline index and payload.
    Baseline,
    /// Explicit initial state.
    State,
}

impl PreparedPayload {
    /// Canonical file name inside a published prepared-artifact directory.
    pub fn file_name(self) -> &'static str {
        PAYLOAD_NAMES[self.index()]
    }

    pub(super) fn index(self) -> usize {
        match self {
            Self::Native => 0,
            Self::Baseline => 1,
            Self::State => 2,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct FileRecord {
    pub(super) bytes: u64,
    pub(super) hash: [u8; 32],
}

impl FileRecord {
    pub(super) fn new(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.len() as u64,
            hash: *blake3::hash(bytes).as_bytes(),
        }
    }
}

fn io(operation: &'static str, path: &Path, source: std::io::Error) -> PreparedError {
    PreparedError::Io {
        operation,
        path: path.to_owned(),
        source,
    }
}

/// One encoded file of a prepared image. The image determines its name
/// and bytes. The storage provider chooses where and how to retain it.
pub enum PreparedFile<'a> {
    /// Unchanged borrowed bytes, including an empty native payload for a layer.
    Payload(PreparedPayload, &'a [u8]),
    /// The descriptor of this exact set of payloads.
    Manifest(Vec<u8>),
}

impl PreparedFile<'_> {
    /// Relative name in the prepared image format.
    pub fn file_name(&self) -> &'static str {
        match self {
            Self::Payload(payload, _) => payload.file_name(),
            Self::Manifest(_) => MANIFEST,
        }
    }

    /// Encoded contents, without copying native code or captured memory.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Payload(_, bytes) => bytes,
            Self::Manifest(bytes) => bytes,
        }
    }
}

impl PreparedTemplate {
    /// All payloads in schema order, followed by their manifest.
    pub fn files(&self) -> Result<impl Iterator<Item = PreparedFile<'_>>> {
        use PreparedPayload::{Baseline, Native, State};
        let manifest = postcard::to_allocvec(&self.data.manifest)?;
        let payloads = [Native, Baseline, State]
            .into_iter()
            .map(|payload| PreparedFile::Payload(payload, &self.data.payloads[payload.index()]));
        Ok(payloads.chain(std::iter::once(PreparedFile::Manifest(manifest))))
    }

    /// Disposable backing for the private restore check. The caller owns
    /// the parent and removes it once all files have been opened.
    #[cfg(any(target_os = "linux", test, feature = "test-util"))]
    pub(super) fn write_snapshot(&self, directory: &Path) -> Result<()> {
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(directory)
        };
        #[cfg(not(unix))]
        let created = std::fs::create_dir(directory);
        created.map_err(|e| io("create snapshot", directory, e))?;
        for part in self.files()? {
            let path = directory.join(part.file_name());
            let mut file =
                File::create_new(&path).map_err(|e| io("create snapshot file", &path, e))?;
            file.write_all(part.bytes())
                .map_err(|e| io("write snapshot", &path, e))?;
        }
        Ok(())
    }

    /// Create the backing files for a restore fixture in private scratch space.
    #[cfg(any(test, feature = "test-util"))]
    pub fn write_fixture(&self, directory: &Path) -> Result<()> {
        self.write_snapshot(directory)
    }
}

#[tracing::instrument(name = "template_manifest_verify", skip_all)]
pub(super) fn read_manifest_receipt(
    directory: &Path,
    expected: Option<[u8; 32]>,
) -> Result<(Manifest, [u8; 32])> {
    use sha2::Digest;
    let bytes = read_manifest_bytes(directory)?;
    let digest = <[u8; 32]>::from(sha2::Sha256::digest(&bytes));
    if expected.is_some_and(|expected| expected != digest) {
        return Err(PreparedError::Incompatible(super::ImageMismatch::Digest));
    }
    Ok((postcard::from_bytes(&bytes)?, digest))
}

fn read_manifest_bytes(directory: &Path) -> Result<Vec<u8>> {
    let path = directory.join(MANIFEST);
    let file = File::open(&path).map_err(|e| io("open manifest", &path, e))?;
    // The schema has three fixed records and one engine identity, never arbitrary payload bytes.
    if file
        .metadata()
        .map_err(|e| io("stat manifest", &path, e))?
        .len()
        > 65536
    {
        return Err(PreparedError::Invalid("manifest exceeds schema bound"));
    }
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(|e| io("read manifest", &path, e))?;
    if bytes.is_empty() || bytes.len() > 65536 {
        return Err(PreparedError::Invalid("manifest length"));
    }
    Ok(bytes)
}

/// All three payloads belong to one manifest. An existing linked module
/// can satisfy the native payload without reading the same code again.
pub(super) struct Verified {
    pub(super) native: Option<NativeCopy>,
    pub(super) baseline: Baseline,
    pub(super) state: State,
    pub(super) working_set: WorkingSet,
}

/// The verifier streams the same bytes to the hasher and to the decoder's
/// snapshot. The file is only needed to process read-ahead hints.
pub(super) struct Snapshot {
    source: File,
    bytes: Vec<u8>,
}

impl Snapshot {
    fn verify(directory: &Path, manifest: &Manifest, payload: PreparedPayload) -> Result<Self> {
        let mut bytes = Vec::new();
        let source = open_verified_payload(directory, manifest, payload.index(), &mut bytes)?;
        Ok(Self { source, bytes })
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// Linux restores directly from watched pages. Other platforms populate
/// each private memory from a shared copy of the verified sparse layer.
#[cfg(target_os = "linux")]
pub(super) struct Baseline {
    source: File,
}

#[cfg(target_os = "linux")]
impl Baseline {
    fn verify(directory: &Path, manifest: &Manifest) -> Result<Self> {
        let source = open_verified_payload(
            directory,
            manifest,
            PreparedPayload::Baseline.index(),
            &mut std::io::sink(),
        )?;
        Ok(Self { source })
    }

    /// # Safety
    /// The provider retains the immutable file for the lifetime of both
    /// the watched mapping and the instance layers created from it.
    pub(super) unsafe fn into_layer(self, directory: &Path) -> Result<(ImageStorage, File)> {
        let path = directory.join(super::BASELINE);
        // SAFETY: the provider retains the immutable file's backing.
        let bytes = unsafe { memmap2::Mmap::map(&self.source) }
            .map_err(|source| io("map baseline", &path, source))?;
        let storage =
            ImageStorage::mapped(bytes).map_err(|source| io("watch baseline", &path, source))?;
        Ok((storage, self.source))
    }
}

#[cfg(not(target_os = "linux"))]
type Baseline = Snapshot;

/// Opens and verifies the payloads, copying the native one only when `native`.
pub(super) fn open_verified(
    directory: &Path,
    manifest: &Manifest,
    native: bool,
    prefetch: &[ReadAhead],
) -> Result<Verified> {
    // The payloads verify concurrently, each hashed across cores, so a cold
    // load waits on the largest payload's read rather than the sum of the
    // single-threaded hashes.
    // Each payload's span nests under the caller's load, as it did on one thread.
    let parent = tracing::Span::current();
    std::thread::scope(|scope| {
        let native = native.then(|| {
            spawn_under(scope, &parent, || {
                let mut copy =
                    NativeCopy::new().map_err(|e| io("copy native payload", directory, e))?;
                open_verified_payload(directory, manifest, 0, &mut copy)?;
                Ok(copy)
            })
        });
        let baseline = spawn_under(scope, &parent, || {
            #[cfg(target_os = "linux")]
            return Baseline::verify(directory, manifest);
            #[cfg(not(target_os = "linux"))]
            Snapshot::verify(directory, manifest, PreparedPayload::Baseline)
        });
        let state = spawn_under(scope, &parent, || {
            Snapshot::verify(directory, manifest, PreparedPayload::State)
        });
        let native = native.map(join).transpose()?;
        let baseline = join(baseline)?;
        let encoded = join(state)?;
        let sources = ReadAheadSources::new(&baseline.source, &encoded.source, manifest);
        sources.advise(prefetch)?;
        let state: State = postcard::from_bytes(&encoded.bytes)?;
        let working_set = sources.select(directory, state.read_ahead())?;
        Ok(Verified {
            native,
            baseline,
            state,
            working_set,
        })
    })
}

fn spawn_under<'scope, T: Send + 'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    parent: &tracing::Span,
    verify: impl FnOnce() -> Result<T> + Send + 'scope,
) -> std::thread::ScopedJoinHandle<'scope, Result<T>> {
    let parent = parent.clone();
    scope.spawn(move || parent.in_scope(verify))
}

fn join<T>(handle: std::thread::ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    handle
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// A few hashing threads: more costs more in coordination than it saves on a
/// payload read in large blocks.
fn hash_pool() -> Result<&'static rayon::ThreadPool> {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    if let Some(pool) = POOL.get() {
        return Ok(pool);
    }
    let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get().min(8));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|index| format!("payload-hash-{index}"))
        .build()
        .map_err(|error| PreparedError::Engine(error.into()))?;
    Ok(POOL.get_or_init(|| pool))
}

/// Verifies one payload against the manifest, writing each block it hashes
/// to `copy`.
fn open_verified_payload(
    directory: &Path,
    manifest: &Manifest,
    index: usize,
    copy: &mut impl Write,
) -> Result<File> {
    const READ_BYTES: usize = 8 << 20;
    let _payload = tracing::info_span!(
        "template_payload_verify",
        payload = PAYLOAD_NAMES[index],
        bytes = manifest.files[index].bytes
    )
    .entered();
    let path = directory.join(PAYLOAD_NAMES[index]);
    let mut file = File::open(&path).map_err(|e| io("open payload", &path, e))?;
    let record = &manifest.files[index];
    if file
        .metadata()
        .map_err(|e| io("stat immutable payload", &path, e))?
        .len()
        != record.bytes
    {
        return Err(PreparedError::Invalid(
            "immutable payload differs from manifest",
        ));
    }
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; READ_BYTES];
    let mut bytes = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| io("verify payload", &path, e))?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        if bytes > record.bytes {
            return Err(PreparedError::Invalid("payload differs from manifest"));
        }
        hash_pool()?.install(|| hash.update_rayon(&buffer[..read]));
        copy.write_all(&buffer[..read])
            .map_err(|e| io("copy verified payload", &path, e))?;
    }
    if bytes != record.bytes || hash.finalize().as_bytes() != &record.hash {
        return Err(PreparedError::Invalid("payload differs from manifest"));
    }
    file.rewind()
        .map_err(|e| io("rewind verified payload", &path, e))?;
    Ok(file)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn fixture() -> (
        tempfile::TempDir,
        super::super::PreparedIdentity,
        crate::wasm_sandbox::WasmSandbox,
    ) {
        let directory = tempfile::tempdir().expect("fixture directory");
        let engine = crate::wasm_sandbox::WasmSandbox::new(crate::wasm_sandbox::SandboxProfile {
            max_instances: 4,
            ..Default::default()
        })
        .expect("engine");
        let wasm = wat::parse_str(
            "(module (memory (export \"memory\") 1) (data (i32.const 7) \"held inode\"))",
        )
        .expect("wasm");
        let identity = super::super::PreparedIdentity {
            input_hash: [7; 32],
            runtime_profile: [8; 32],
            initialization_hash: [3; 32],
        };

        engine
            .prepare_template_with_files(
                &wasm,
                identity,
                crate::wasm_sandbox::GuestFiles::default(),
            )
            .expect("prepare")
            .write_fixture(&directory.path().join("version"))
            .expect("mapped publication");
        (directory, identity, engine)
    }

    #[test]
    fn the_native_code_loaded_is_the_code_verified_after_path_replacement() {
        let (directory, _, engine) = fixture();
        let path = directory.path().join("version");
        let manifest = read_manifest_receipt(&path, None).expect("manifest").0;
        let files = open_verified(&path, &manifest, true, &[]).expect("verify held files");
        std::fs::rename(path.join(super::super::NATIVE), path.join("old-native"))
            .expect("replace path");
        std::fs::write(
            path.join(super::super::NATIVE),
            b"replacement is not native code",
        )
        .expect("replacement");
        let native = files.native.expect("the native payload was requested");
        // SAFETY: the fixture locally compiled these bytes, and verification checked the private copy.
        let module =
            unsafe { native.deserialize(engine.native_images()) }.expect("load the verified copy");
        assert!(
            module.get_export("memory").is_some(),
            "the verified native code must survive path replacement"
        );
        assert!(
            open_verified(&path, &manifest, true, &[]).is_err(),
            "a later load must reject the replacement"
        );
    }

    #[test]
    fn mapping_rejects_same_length_payload_tampering() {
        let (directory, _, _) = fixture();
        let path = directory.path().join("version");
        let manifest = read_manifest_receipt(&path, None).expect("manifest").0;
        for name in PAYLOAD_NAMES {
            let payload = path.join(name);
            let original = std::fs::read(&payload).expect("read payload");
            let mut changed = original.clone();
            changed[0] ^= 1;
            std::fs::remove_file(&payload).expect("remove payload");
            std::fs::write(&payload, changed).expect("replace payload");
            assert!(
                matches!(
                    open_verified(&path, &manifest, true, &[]),
                    Err(PreparedError::Invalid(_))
                ),
                "mapping must reject same-length tampering in {name}"
            );
            std::fs::write(&payload, original).expect("restore payload");
        }
    }

    #[test]
    fn read_ahead_rejects_unbounded_or_overlapping_ranges() {
        let (directory, _, _) = fixture();
        let path = directory.path().join("version");
        let manifest = read_manifest_receipt(&path, None).expect("manifest").0;
        for ranges in [
            vec![ReadAhead {
                payload: PreparedPayload::Native,
                offset_bytes: 0,
                length_bytes: 0,
            }],
            vec![ReadAhead {
                payload: PreparedPayload::Native,
                offset_bytes: u64::MAX,
                length_bytes: 1,
            }],
            vec![ReadAhead {
                payload: PreparedPayload::Native,
                offset_bytes: 0,
                length_bytes: manifest.files[0].bytes + 1,
            }],
            vec![
                ReadAhead {
                    payload: PreparedPayload::Native,
                    offset_bytes: 0,
                    length_bytes: 2,
                },
                ReadAhead {
                    payload: PreparedPayload::Native,
                    offset_bytes: 1,
                    length_bytes: 2,
                },
            ],
        ] {
            assert!(
                matches!(
                    open_verified(&path, &manifest, true, &ranges),
                    Err(PreparedError::Invalid(_))
                ),
                "malformed read-ahead must fail before kernel advice"
            );
        }
        open_verified(
            &path,
            &manifest,
            true,
            &[ReadAhead {
                payload: PreparedPayload::Native,
                offset_bytes: 0,
                length_bytes: manifest.files[0].bytes,
            }],
        )
        .expect("whole-file bounded hint");
    }
}
