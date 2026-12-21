//! A runtime-only source and its immutable, verified starting state.
use crate::wasm_sandbox::{
    api::{CaptureError, ModuleInput, ModuleProfile, ModulePurpose},
    SandboxProfile, WasmSandbox,
};
use crate::wasm_sandbox::{CaptureOutput, PreparedIdentity, RestoredImage, VerifiedCapture};
use std::sync::Arc;

/// The only code and filesystem visible to runtime initialization.
#[derive(Clone)]
pub struct RuntimeSource {
    pub module: ModuleInput,
    pub engine: SandboxProfile,
    pub policy: ModuleProfile,
}

pub type BaselineRequest = isoplane_providers::artifact_manager::BaselineRequest<RuntimeSource>;

/// A verified runtime plus the portable description of its captured state.
pub type BaselineImage =
    isoplane_providers::artifact_manager::BaselineImage<RuntimeImage, CaptureOutput>;

impl RuntimeSource {
    /// Include the whole target policy, excluding volatile timestamps and
    /// the diagnostic jitdump switch. Execution budgets do not affect reuse.
    pub fn identity(&self) -> Result<PreparedIdentity, postcard::Error> {
        self.identity_for(&self.engine)
    }

    fn identity_for(&self, engine: &SandboxProfile) -> Result<PreparedIdentity, postcard::Error> {
        let mut hash = blake3::Hasher::new();
        hash.update(b"isoplane.runtime-baseline.v1\0");
        hash.update(&engine.platform_files.content_digest());
        let mut target = engine.clone();
        target.platform_files = Default::default();
        hash.update(&postcard::to_allocvec(&(
            target,
            self.policy.memory_limit,
            self.policy.guest_memory_bytes,
            self.policy.limits,
        ))?);
        Ok(PreparedIdentity {
            input_hash: self.module.digest().0,
            runtime_profile: self.policy.runtime.digest()?,
            initialization_hash: *hash.finalize().as_bytes(),
        })
    }

    /// Bind a release to the local target, actual code-generation settings
    /// and the exact engine feature set admitted for this runtime.
    pub fn baseline_profile(
        &self,
        engine: &WasmSandbox,
    ) -> Result<isoplane_providers::artifact_manager::BaselineProfile, CaptureError> {
        Ok(engine.baseline_profile(self.check_engine(engine)?))
    }

    /// Return the precise baseline identity accepted by this engine.
    pub fn check_engine(&self, engine: &WasmSandbox) -> Result<PreparedIdentity, CaptureError> {
        let identity = self.identity().map_err(CaptureError::Encoding)?;
        if self.policy.purpose != ModulePurpose::Baseline
            || identity != self.bound_identity(engine)?
        {
            return Err(CaptureError::InvalidRequest(
                "incompatible runtime build profile",
            ));
        }
        Ok(identity)
    }

    pub(super) fn bound_identity(
        &self,
        engine: &WasmSandbox,
    ) -> Result<PreparedIdentity, CaptureError> {
        self.identity_for(&engine.stores.profile)
            .map_err(CaptureError::Encoding)
    }
}

/// A runtime baseline published in a directory, identified by the manifest
/// digest recorded by local selection.
#[cfg(all(target_os = "linux", any(test, feature = "test-util")))]
#[derive(Clone)]
pub struct PublishedBaseline {
    directory: std::path::PathBuf,
    manifest_sha256: [u8; 32],
}

#[cfg(all(target_os = "linux", any(test, feature = "test-util")))]
impl PublishedBaseline {
    /// # Safety
    /// The directory must contain output from the controlled local compiler.
    /// Nothing may change or remove the files in `directory` while any
    /// preparation or template uses the baseline: preparation maps them and
    /// runs the native code they hold.
    pub unsafe fn new(directory: std::path::PathBuf, manifest_sha256: [u8; 32]) -> Self {
        Self {
            directory,
            manifest_sha256,
        }
    }

    /// Loads the baseline for the exact runtime request.
    /// Fails with [`CaptureError::Engine`] if `request`'s engine cannot be
    /// constructed, and with [`CaptureError::Input`] unless the manifest has
    /// the recorded digest and names the baseline `request` derives, for
    /// that engine.
    pub fn load(&self, request: &BaselineRequest) -> Result<RuntimeImage, CaptureError> {
        let engine =
            WasmSandbox::new(request.source.engine.clone()).map_err(CaptureError::Engine)?;
        let identity = request.source.identity().map_err(CaptureError::Encoding)?;
        // SAFETY: `PublishedBaseline::new`'s caller keeps the directory's
        // files unchanged while any preparation or template uses them.
        let template = unsafe {
            engine.restore_image(
                &self.directory,
                crate::wasm_sandbox::ImageSelection::Baseline {
                    manifest_sha256: self.manifest_sha256,
                    identity,
                },
                &[],
            )
        }
        .map_err(|error| CaptureError::Input(error.into()))?;
        RuntimeImage::loaded(Arc::new(engine), template, request)
    }
}

/// Only an admitted baseline can cross into application preparation.
/// Clones share the engine, executable backing and any storage pins.
#[derive(Clone)]
pub struct RuntimeImage {
    engine: Arc<WasmSandbox>,
    restored: RestoredImage,
}

impl RuntimeImage {
    pub fn loaded(
        engine: Arc<WasmSandbox>,
        restored: RestoredImage,
        request: &BaselineRequest,
    ) -> Result<Self, CaptureError> {
        let identity = request.source.check_engine(&engine)?;
        Self::verified(engine, restored, identity)
    }

    fn verified(
        engine: Arc<WasmSandbox>,
        restored: RestoredImage,
        identity: PreparedIdentity,
    ) -> Result<Self, CaptureError> {
        if !restored.matches_baseline(engine.stores(), identity) {
            return Err(CaptureError::InvalidRequest(
                "a runtime baseline must match its engine, source and application initializer",
            ));
        }
        Ok(Self { engine, restored })
    }

    pub fn identity(&self) -> PreparedIdentity {
        self.restored.prepared_identity()
    }
    pub fn engine(&self) -> &Arc<WasmSandbox> {
        &self.engine
    }
    pub fn restored(&self) -> &RestoredImage {
        &self.restored
    }
}

impl VerifiedCapture {
    /// Bind the encoded result to the checked runtime identity. The live
    /// initialization store has already been consumed by the sandbox.
    pub(in crate::wasm_sandbox) fn baseline(
        self,
        engine: &Arc<WasmSandbox>,
        identity: PreparedIdentity,
        started: std::time::Instant,
        spent_ns: u64,
        compiled: bool,
    ) -> Result<BaselineImage, CaptureError> {
        let (product, template) = self.encode(started, spent_ns, compiled)?;
        let baseline = RuntimeImage::verified(engine.clone(), template, identity)?;
        Ok(BaselineImage { baseline, product })
    }
}
