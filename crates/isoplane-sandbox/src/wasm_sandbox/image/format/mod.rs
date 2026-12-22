mod files;
mod layer;
pub(super) use layer::LayerKind;
mod native;
pub(in crate::wasm_sandbox) use native::{LinkedModule, NativeIndex};
mod prefetch;
pub(super) use prefetch::WorkingSet;
mod restore;
pub(in crate::wasm_sandbox) use restore::ImageReader;
pub use restore::ImageSelection;
mod state;

use serde::{Deserialize, Serialize};

#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::WasmSandbox;
use crate::wasm_sandbox::{image::TemplateImage, RestoredImage};

pub use files::{PreparedFile, PreparedPayload};
pub use prefetch::ReadAhead;

const FORMAT: u32 = 10;
const MAGIC: [u8; 8] = *b"ISOPPREP";
const NATIVE: &str = "template.cwasm";
const BASELINE: &str = "baseline.bin";
const STATE: &str = "state.bin";
const MANIFEST: &str = "manifest.bin";
const PAYLOAD_NAMES: [&str; 3] = [NATIVE, BASELINE, STATE];

/// Trusted input and toolchain identities supplied by preparation and expected by execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedIdentity {
    /// Hash of the input admitted by the trusted preparation caller.
    pub input_hash: [u8; 32],
    /// Digest of the exact runtime/toolchain profile, established outside guest input.
    pub runtime_profile: [u8; 32],
    /// Digest of declared initialization inputs and policy.
    pub initialization_hash: [u8; 32],
}

impl PreparedIdentity {
    /// One stable key for the complete input, target and initialization
    /// identity. Each digest occupies exactly 32 bytes.
    pub fn digest(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        hash.update(&self.input_hash);
        hash.update(&self.runtime_profile);
        hash.update(&self.initialization_hash);
        *hash.finalize().as_bytes()
    }
}

/// Distinguish a mismatch with a trusted reference from a valid image
/// built for a different engine, ABI or runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ImageMismatch {
    #[error("manifest digest")]
    Digest,
    #[error("initialization inputs")]
    Inputs,
    #[error("base template")]
    Base,
    #[error("{0}")]
    Profile(&'static str),
}

/// A prepared artifact failed admission or materialization before activation.
#[derive(Debug, thiserror::Error)]
pub enum PreparedError {
    /// A filesystem operation failed.
    #[error("prepared artifact {operation} at {path}: {source}")]
    Io {
        operation: &'static str,
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Metadata has an unsupported or malformed encoding.
    #[error("prepared artifact encoding: {0}")]
    Encoding(#[from] postcard::Error),
    /// A compatibility identity did not match this worker or requested application.
    #[error("prepared artifact incompatible {0}")]
    Incompatible(ImageMismatch),
    /// A payload or explicit state violates its recorded representation.
    #[error("invalid prepared artifact: {0}")]
    Invalid(&'static str),
    /// The compiler or native deserializer refused the prepared module.
    #[error("prepared template engine operation: {0:#}")]
    Engine(#[source] anyhow::Error),
}

type Result<T> = std::result::Result<T, PreparedError>;

#[derive(Serialize, Deserialize)]
struct Manifest {
    magic: [u8; 8],
    format: u32,
    abi_rev: u32,
    engine: String,
    identity: PreparedIdentity,
    module_hash: [u8; 32],
    files: [files::FileRecord; 3],
    /// The module hash of the template this one is a layer over; its native
    /// code and unchanged memory come from that template.
    base: Option<[u8; 32]>,
}

/// Fully prepared native code and explicit initial state, awaiting atomic publication.
///
/// Only engine capture or the unsafe trusted-builder decoder can establish native-code provenance.
/// General deserialization cannot create a trusted product:
///
/// ```compile_fail,E0277
/// use isoplane_sandbox::wasm_sandbox::PreparedTemplate;
///
/// fn deserialize_untrusted(bytes: &[u8]) -> Result<PreparedTemplate, postcard::Error> {
///     postcard::from_bytes(bytes)
/// }
/// ```
#[derive(Clone)]
pub struct PreparedTemplate {
    data: std::sync::Arc<PreparedTemplateData>,
}

impl Serialize for PreparedTemplate {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.data.serialize(serializer)
    }
}

#[derive(Serialize, Deserialize)]
struct PreparedTemplateData {
    manifest: Manifest,
    #[serde(with = "byte_payloads")]
    payloads: [Vec<u8>; 3],
    #[serde(skip)]
    packet: std::sync::OnceLock<Vec<u8>>,
}

impl PreparedTemplate {
    /// Digest of the exact manifest that publication will write. All
    /// native and captured payload lengths and digests are covered.
    pub fn manifest_sha256(&self) -> Result<[u8; 32]> {
        self.data.manifest.sha256()
    }
}

impl Manifest {
    fn sha256(&self) -> Result<[u8; 32]> {
        use sha2::Digest;
        Ok(sha2::Sha256::digest(postcard::to_allocvec(self)?).into())
    }
}

/// The payloads as byte strings, which postcard copies whole instead of element by element;
/// the encoding is the same as three sequences of bytes.
mod byte_payloads {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        payloads: &[Vec<u8>; 3],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let [native, image, state] = payloads;
        (
            serde_bytes::Bytes::new(native),
            serde_bytes::Bytes::new(image),
            serde_bytes::Bytes::new(state),
        )
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<[Vec<u8>; 3], D::Error> {
        let (native, image, state) = <(
            serde_bytes::ByteBuf,
            serde_bytes::ByteBuf,
            serde_bytes::ByteBuf,
        )>::deserialize(deserializer)?;
        Ok([native.into_vec(), image.into_vec(), state.into_vec()])
    }
}

/// A producer must prove its persisted copy can be deserialized on
/// restart, even if it still holds the source template in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeLoad {
    VerifyPublication,
    ShareVerified,
}

/// The encoding needs only the target's stable compatibility key and
/// memory ceiling, independent of the live sandbox and its store pool.
#[derive(Clone, Copy)]
pub(super) struct ImageTarget<'a> {
    compiler: &'a str,
    memory_limit: u64,
}

#[cfg(any(test, feature = "test-util"))]
impl WasmSandbox {
    /// Compiles a module and captures the baseline it instantiates to, without running an
    /// initializer, with immutable application files recorded in the artifact.
    pub fn prepare_template_with_files(
        &self,
        template_wasm: &[u8],
        identity: PreparedIdentity,
        application_files: crate::wasm_sandbox::GuestFiles,
    ) -> Result<PreparedTemplate> {
        let filesystem = crate::wasm_sandbox::filesystem::GuestFileSystem::mount(
            self.stores().platform_files(),
            &application_files,
        )
        .map_err(|error| PreparedError::Engine(error.into()))?;
        for payload in wasmparser::Parser::new(0).parse_all(template_wasm) {
            if matches!(
                payload.map_err(|error| PreparedError::Engine(error.into()))?,
                wasmparser::Payload::StartSection { .. }
            ) {
                return Err(PreparedError::Invalid(
                    "prepared portable input still has a start function",
                ));
            }
        }
        let template = self
            .load_template(template_wasm)
            .and_then(|template| template.bind_filesystem(filesystem))
            .map_err(PreparedError::Engine)?;
        template.encode_unchanged(self.image_reader().target(), identity)
    }
}

enum ImageOrigin {
    #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
    Unchanged,
    Initialized {
        base: Option<[u8; 32]>,
    },
}

impl TemplateImage {
    /// Capture an admitted whole module without an initializer using its
    /// verified native mapping. No second compilation is needed.
    #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
    pub(super) fn encode_unchanged(
        &self,
        target: ImageTarget<'_>,
        identity: PreparedIdentity,
    ) -> Result<PreparedTemplate> {
        self.encode_image(
            target,
            identity,
            self.inner.image.encoded().to_vec(),
            &state::State::capture(self),
            ImageOrigin::Unchanged,
        )
    }

    /// Record each payload once. The initialized module identity covers
    /// the same ordered digests that a reader checks against the files.
    fn encode_image(
        &self,
        target: ImageTarget<'_>,
        identity: PreparedIdentity,
        memory: Vec<u8>,
        state: &state::State,
        origin: ImageOrigin,
    ) -> Result<PreparedTemplate> {
        let base = match origin {
            #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
            ImageOrigin::Unchanged => None,
            ImageOrigin::Initialized { base } => base,
        };
        let native = match base {
            Some(_) => Vec::new(),
            None => self
                .inner
                .module()
                .serialize()
                .map_err(|error| PreparedError::Engine(error.into()))?,
        };
        let payloads = [native, memory, postcard::to_allocvec(state)?];
        let files = payloads
            .each_ref()
            .map(|bytes| files::FileRecord::new(bytes));
        let module_hash = match origin {
            #[cfg(any(test, feature = "test-util", feature = "rust-guests"))]
            ImageOrigin::Unchanged => self.hash.0,
            ImageOrigin::Initialized { .. } => {
                let mut hash = blake3::Hasher::new();
                hash.update(b"isoplane.initialization-layer.v1\0");
                hash.update(&self.hash.0);
                hash.update(&postcard::to_allocvec(&identity)?);
                hash.update(&postcard::to_allocvec(&base)?);
                for record in &files {
                    hash.update(&record.hash);
                }
                *hash.finalize().as_bytes()
            }
        };
        let manifest = Manifest {
            magic: MAGIC,
            format: FORMAT,
            abi_rev: self.abi_rev,
            engine: target.compiler.to_owned(),
            identity,
            module_hash,
            files,
            base,
        };
        Ok(PreparedTemplate {
            data: PreparedTemplateData {
                manifest,
                payloads,
                packet: Default::default(),
            }
            .into(),
        })
    }
}

impl Manifest {
    fn check(&self, target: ImageTarget<'_>, expected: PreparedIdentity) -> Result<()> {
        if self.magic != MAGIC || self.format != FORMAT {
            return Err(PreparedError::Incompatible(ImageMismatch::Profile(
                "schema",
            )));
        }
        if self.abi_rev != isoplane_contracts::guest::ABI_REV {
            return Err(PreparedError::Incompatible(ImageMismatch::Profile("ABI")));
        }
        if self.engine != target.compiler {
            return Err(PreparedError::Incompatible(ImageMismatch::Profile(
                "engine/CPU profile",
            )));
        }
        if self.identity.runtime_profile != expected.runtime_profile {
            return Err(PreparedError::Incompatible(ImageMismatch::Profile(
                "runtime profile",
            )));
        }
        if self.identity != expected {
            return Err(PreparedError::Incompatible(ImageMismatch::Inputs));
        }
        Ok(())
    }
}

impl PreparedTemplateData {
    /// Fails unless every payload has the length and digest the manifest records.
    fn verify_payloads(&self) -> Result<()> {
        for (record, payload) in self.manifest.files.iter().zip(&self.payloads) {
            if record.bytes != payload.len() as u64
                || &record.hash != blake3::hash(payload).as_bytes()
            {
                return Err(PreparedError::Invalid("builder payload digest or length"));
            }
        }
        Ok(())
    }
}

impl PreparedTemplate {
    /// A provider retry must see the same immutable packet. Storage that
    /// takes the three files directly never needs this allocation.
    pub(in crate::wasm_sandbox::image) fn packet(&self) -> Result<&[u8]> {
        if let Some(packet) = self.data.packet.get() {
            return Ok(packet);
        }
        let bytes = self.encode_builder_output()?;
        Ok(self.data.packet.get_or_init(|| bytes))
    }

    /// Encodes complete preparation output for the host.
    pub fn encode_builder_output(&self) -> Result<Vec<u8>> {
        Ok(postcard::to_allocvec(self)?)
    }
}

/// `base` when `manifest` names it as the template it was captured over;
/// refuses a layer without its base and a base for anything but a layer.
fn matching_base<'a>(
    manifest: &Manifest,
    base: Option<&'a RestoredImage>,
) -> Result<Option<&'a TemplateImage>> {
    match (manifest.base, base) {
        (None, None) => Ok(None),
        (Some(expected), Some(base)) if base.identity().0 == expected => {
            if manifest.files[0].bytes != 0 {
                return Err(PreparedError::Invalid(
                    "a layer over a base carries no native code",
                ));
            }
            Ok(Some(&base.template))
        }
        (Some(_), Some(_)) => Err(PreparedError::Incompatible(ImageMismatch::Base)),
        (Some(_), None) => Err(PreparedError::Incompatible(ImageMismatch::Base)),
        (None, Some(_)) => Err(PreparedError::Incompatible(ImageMismatch::Base)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared() -> (WasmSandbox, PreparedTemplate, PreparedIdentity) {
        let engine = WasmSandbox::new(crate::wasm_sandbox::SandboxProfile {
            max_instances: 4,
            max_memory_bytes: 1 << 20,
            ..Default::default()
        })
        .expect("engine");
        let wasm = wat::parse_str("(module (memory (export \"memory\") 1) (global (export \"g\") (mut i32) (i32.const 9)) (data (i32.const 7) \"state\"))").expect("wasm");
        let identity = PreparedIdentity {
            input_hash: [1; 32],
            runtime_profile: [2; 32],
            initialization_hash: [3; 32],
        };
        let prepared = engine
            .prepare_template_with_files(
                &wasm,
                identity,
                crate::wasm_sandbox::GuestFiles::default(),
            )
            .expect("prepare");
        (engine, prepared, identity)
    }

    #[test]
    fn builder_output_retains_complete_prepared_payloads() {
        let (engine, prepared, identity) = prepared();
        let bytes = prepared.encode_builder_output().expect("encode");
        // SAFETY: this function created the output with this engine's trusted producer.
        let decoded = unsafe { engine.decode_builder_output(&bytes, identity) }.expect("decode");
        assert_eq!(
            decoded.data.payloads, prepared.data.payloads,
            "builder transport must retain native code and complete explicit state"
        );
    }

    #[test]
    fn builder_output_with_inconsistent_state_is_rejected() {
        let (engine, mut prepared, identity) = prepared();
        let data = std::sync::Arc::get_mut(&mut prepared.data).unwrap();
        data.payloads[1][32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        data.manifest.files[1] = files::FileRecord::new(&data.payloads[1]);
        let bytes = prepared.encode_builder_output().expect("encode");
        // SAFETY: this is a deliberately malformed output from the test-owned producer, not customer code.
        assert!(
            matches!(
                unsafe { engine.decode_builder_output(&bytes, identity) },
                Err(PreparedError::Invalid(_))
            ),
            "a builder's invalid sparse index must fail before publication"
        );
    }
}
