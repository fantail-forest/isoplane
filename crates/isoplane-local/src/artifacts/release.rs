//! Immutable releases live outside the local creation cache. The reader
//! can neither compile a replacement nor install a different release.
use super::{
    baseline::BaselineLease,
    failure::{private, read_error},
    receipt::StoredBase,
};
use crate::protected;
use isoplane_contracts::{config::AppManifest, identity::BaselineId};
use isoplane_providers::artifact_manager::{ArtifactError, Manifest, ReleaseAuthority};
#[cfg(feature = "local-build")]
use isoplane_runtime_build::baseline::NativeStorage;
use isoplane_sandbox::wasm_sandbox::{
    BaselineRequest, ImageSelection, PreparedIdentity, RestoredImage, RuntimeImage, WasmSandbox,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Operator approvals consumed by one installed reader. Only the reader
/// can resolve them against the installation that supplied the receipt.
#[derive(Default)]
pub struct ReleaseApprovals {
    applications: HashMap<String, Arc<ReleaseAuthority>>,
}

impl ReleaseApprovals {
    pub fn approve(&mut self, app: &AppManifest, authority: impl Into<Arc<ReleaseAuthority>>) {
        self.applications.insert(app.name.clone(), authority.into());
    }

    pub(super) fn select(
        &self,
        registry: &Path,
        receipt: &super::DeploymentReceipt,
    ) -> Result<Option<InstalledRelease>, ArtifactError> {
        let authority = self.applications.get(&receipt.policy().name);
        // A live handoff cannot authorize a local build on a release-only host.
        #[cfg(not(feature = "local-build"))]
        if authority.is_none() {
            return Err(ArtifactError::Denied);
        }
        let layered = receipt
            .runtime_profile
            .shared_runtime_sdk_version()
            .is_some();
        if authority.is_some() && !layered {
            return Err(ArtifactError::Denied);
        }
        if layered != receipt.inputs.baseline.is_some() {
            return Err(ArtifactError::Corrupt);
        }
        Ok(authority.map(|policy| InstalledRelease::at(registry, policy.clone())))
    }
}

/// Installation policy chooses one source of native code for the whole attempt.
#[derive(Clone)]
pub(super) enum RuntimeProvision {
    /// Permit local compilation from the verified SDK.
    #[cfg(feature = "local-build")]
    Local(NativeStorage),
    /// Only an already authenticated release may satisfy this request.
    Released(Arc<ReleaseAuthority>),
}

#[derive(Clone)]
pub(super) struct InstalledRelease {
    path: PathBuf,
    authority: Arc<ReleaseAuthority>,
}

pub(super) const SIGNED_BINDING: &str = "release.bin";

impl InstalledRelease {
    /// The root comes from the trusted installation. Release names do not
    /// become file paths, and application collection never removes releases.
    pub(super) fn at(registry: &Path, authority: impl Into<Arc<ReleaseAuthority>>) -> Self {
        let authority = authority.into();
        let path = registry.join(StoredBase::release_name(&authority.storage_key()));
        Self { path, authority }
    }

    #[cfg(feature = "offline-publication")]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn binding(&self) -> Result<(Manifest, BaselineId), ArtifactError> {
        Self::read(&self.path, &self.authority)
    }

    fn read(
        path: &Path,
        authority: &ReleaseAuthority,
    ) -> Result<(Manifest, BaselineId), ArtifactError> {
        protected::existing_directory(path).map_err(private)?;
        let bytes = protected::read(&path.join(SIGNED_BINDING), 4097).map_err(private)?;
        if bytes.len() > 4096 {
            return Err(ArtifactError::Corrupt);
        }
        Manifest::decode(&bytes, authority)
    }

    #[cfg(feature = "offline-publication")]
    pub(super) fn verify_at(
        &self,
        directory: &Path,
        engine: &WasmSandbox,
        expected: Option<&Manifest>,
    ) -> Result<(BaselineId, RestoredImage), ArtifactError> {
        let (verified, id) = Self::read(directory, &self.authority)?;
        if expected.is_some_and(|manifest| manifest != &verified) {
            return Err(ArtifactError::Conflict);
        }
        Ok((id, self.load(directory, engine, &verified)?))
    }

    fn load(
        &self,
        directory: &Path,
        engine: &WasmSandbox,
        verified: &Manifest,
    ) -> Result<RestoredImage, ArtifactError> {
        let profile = self.authority.profile();
        let identity = PreparedIdentity {
            input_hash: profile.input_hash,
            initialization_hash: profile.initialization_hash,
            runtime_profile: profile.runtime_profile,
        };
        if engine.baseline_profile(identity) != *profile {
            return Err(ArtifactError::Incompatible);
        }
        let path = directory.join("prepared");
        protected::existing_directory(&path).map_err(private)?;
        // SAFETY: the operator authorizes the exact release signer and
        // profile independent of these files. The authenticated manifest
        // digest and all payloads are checked before native load. Installed
        // releases are immutable in the protected registry.
        let template = unsafe {
            engine.restore_image(
                &path,
                ImageSelection::Baseline {
                    manifest_sha256: verified.output(),
                    identity,
                },
                &[],
            )
        }
        .map_err(read_error)?;
        if !template.has_initialize() {
            return Err(ArtifactError::Corrupt);
        }
        Ok(template)
    }

    /// Verify the on-disk binding even for an already mapped base. A hit
    /// can reuse its storage only under the exact signed deployment receipt.
    pub(super) fn authorize(
        &self,
        source: &StoredBase,
        runtime: [u8; 32],
    ) -> Result<VerifiedRelease<'_>, ArtifactError> {
        if runtime != self.authority.profile().runtime_profile
            || source.key != self.authority.storage_key()
        {
            return Err(ArtifactError::Incompatible);
        }
        let (manifest, id) = self.binding()?;
        if Some(id) != source.release || manifest.output() != source.digest {
            return Err(ArtifactError::Corrupt);
        }
        Ok(VerifiedRelease {
            release: self,
            manifest,
        })
    }

    pub(super) async fn acquire(
        self,
        engine: Arc<WasmSandbox>,
        request: BaselineRequest,
    ) -> Result<(BaselineLease, StoredBase), ArtifactError> {
        if request.source.baseline_profile(&engine).as_ref().ok() != Some(self.authority.profile())
        {
            return Err(ArtifactError::Incompatible);
        }
        tokio::task::spawn_blocking(move || {
            let (manifest, id) = self.binding()?;
            let template = self.load(&self.path, &engine, &manifest)?;
            let image = RuntimeImage::loaded(engine, template, &request)
                .map_err(|_| ArtifactError::Corrupt)?;
            let stored = StoredBase {
                key: self.authority.storage_key(),
                release: Some(id),
                digest: manifest.output(),
                image: image.restored().identity().0,
            };
            Ok((
                BaselineLease {
                    image,
                    compiled: false,
                },
                stored,
            ))
        })
        .await
        .map_err(|_| ArtifactError::Unavailable)?
    }
}

pub(super) struct VerifiedRelease<'a> {
    release: &'a InstalledRelease,
    manifest: Manifest,
}

impl VerifiedRelease<'_> {
    pub(super) fn restore(self, engine: &WasmSandbox) -> Result<RestoredImage, ArtifactError> {
        self.release
            .load(&self.release.path, engine, &self.manifest)
    }
}
