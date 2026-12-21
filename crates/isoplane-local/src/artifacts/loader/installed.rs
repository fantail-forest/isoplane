//! Read-only access to a pinned installation. Candidate verification,
//! restart and a retry after a storage fault use the same decoder.
use super::ExecutableLoader;
use crate::artifacts::{
    failure::{private, read_error},
    receipt::StoredBase,
    store::ImageLease,
    DeploymentReceipt, RegistrationPin,
};
use crate::protected;
use isoplane_contracts::identity::{CodeTier, HostGrant};
use isoplane_providers::{
    application_metadata_source::{ApplicationMetadataSource, Descriptor},
    artifact_manager::{ArtifactError, TemplateLease},
};
use isoplane_sandbox::wasm_sandbox::{
    ImageSelection, ImageSource, NativeLoad, RestoredImage, ServingTemplate, WasmSandbox,
};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Weak},
};

pub(in crate::artifacts) struct Installation {
    owner: String,
    registry: protected::Directory,
    engine: Arc<WasmSandbox>,
    native: NativeLoad,
    bases: Mutex<HashMap<StoredBase, Weak<RestoredImage>>>,
    releases: HashMap<String, crate::artifacts::release::InstalledRelease>,
}

impl ExecutableLoader<Installation> {
    /// # Safety
    /// Native payloads in this protected registry must originate only
    /// from the trusted compiler or authenticated runtime publication.
    pub(in crate::artifacts) unsafe fn installed(
        registry: &protected::Directory,
        owner: &str,
        engine: Arc<WasmSandbox>,
        native: NativeLoad,
        releases: HashMap<String, crate::artifacts::release::InstalledRelease>,
    ) -> Result<Self, ArtifactError> {
        if owner.trim().is_empty() {
            return Err(ArtifactError::Denied);
        }
        registry.verify().map_err(private)?;
        Ok(Self {
            source: Installation {
                owner: owner.to_owned(),
                registry: registry.to_owned(),
                engine,
                native,
                bases: Mutex::default(),
                releases,
            },
        })
    }

    /// Open one revision under its file lease. Only the metadata service
    /// and a loader pinned to this exact receipt leave the storage worker.
    pub(in crate::artifacts) async fn bind(
        self: &Arc<Self>,
        pin: Arc<RegistrationPin>,
    ) -> Result<(impl ApplicationMetadataSource, ExecutableLoader<Pinned>), ArtifactError> {
        let loader = self.clone();
        tokio::task::spawn_blocking(move || {
            let installation = &loader.source;
            let (metadata, recheck) = installation.pinned(&pin, |receipt| {
                crate::catalog::installed_revision(
                    &installation.owner,
                    installation.registry.path(),
                    receipt,
                )
                .map_err(ArtifactError::from)
            })?;
            let settings = loader.clone();
            let check = pin.clone();
            let images = loader.clone();
            let backing = pin.clone();
            let source = ImageSource {
                revalidate: Box::new(move || {
                    settings
                        .source
                        .pinned(&check, |_| recheck().map_err(ArtifactError::from))
                }),
                reload: Box::new(move || {
                    images
                        .source
                        .pinned(&backing, |receipt| images.source.restore(receipt))
                }),
            };
            Ok((
                metadata,
                ExecutableLoader {
                    source: Pinned {
                        loader,
                        pin,
                        source,
                    },
                },
            ))
        })
        .await
        .map_err(|_| ArtifactError::Unavailable)?
    }
}

/// Neither the restore operation nor the grant check can be replaced
/// between metadata lookup and the first load.
pub(in crate::artifacts) struct Pinned {
    loader: Arc<ExecutableLoader<Installation>>,
    pin: Arc<RegistrationPin>,
    source: ImageSource,
}

impl ExecutableLoader<Pinned> {
    pub(in crate::artifacts) async fn load(
        self,
        descriptor: Descriptor,
        grant: HostGrant,
    ) -> Result<ImageLease, ArtifactError> {
        let Pinned {
            loader,
            pin,
            source,
        } = self.source;
        let reference = descriptor.template.ok_or(ArtifactError::Missing)?;
        if descriptor.owner != loader.source.owner
            || descriptor.condition != pin.receipt().condition()
            || descriptor.policy != pin.receipt().manifest
            || reference != pin.receipt().template()
        {
            return Err(ArtifactError::Corrupt);
        }
        grant.verify(&loader.source.owner, &reference)?;
        let (image, source) =
            tokio::task::spawn_blocking(move || (source.reload)().map(|image| (image, source)))
                .await
                .map_err(|_| ArtifactError::Unavailable)??;
        ServingTemplate::prepared(
            TemplateLease {
                reference,
                owner: descriptor.owner,
                policy: descriptor.policy,
                grant,
                tier: CodeTier::Optimized,
                image,
            },
            loader.source.engine.clone(),
            Some(source),
        )
    }
}

impl Installation {
    fn pinned<T>(
        &self,
        pin: &RegistrationPin,
        read: impl FnOnce(&DeploymentReceipt) -> Result<T, ArtifactError>,
    ) -> Result<T, ArtifactError> {
        pin.verify(&self.registry).map_err(private)?;
        let data = read(pin.receipt())?;
        pin.verify(&self.registry).map_err(private)?;
        Ok(data)
    }

    fn restore(&self, receipt: &DeploymentReceipt) -> Result<RestoredImage, ArtifactError> {
        let reference = receipt.template();
        self.registry.verify().map_err(private)?;
        let artifact = self.registry.path().join(receipt.artifact_key.as_str());
        let directory = artifact.join("prepared");
        let runtime = reference
            .runtime
            .digest()
            .map_err(|_| ArtifactError::Incompatible)?;
        let has_base = reference.runtime.shared_runtime_sdk_version().is_some();
        let release = self.releases.get(&reference.revision.app);
        // A running server knows only the pins approved at startup.
        // A live handoff cannot grant it permission to use a local image.
        #[cfg(not(feature = "local-build"))]
        if release.is_none() {
            return Err(ArtifactError::Denied);
        }
        if release.is_some() && !has_base {
            return Err(ArtifactError::Denied);
        }
        if has_base != receipt.inputs.baseline.is_some() {
            return Err(ArtifactError::Corrupt);
        }
        let base = receipt
            .inputs
            .baseline
            .as_ref()
            .map(|source| self.baseline(&artifact, source, runtime, release))
            .transpose()?;
        let selection = ImageSelection::Installed {
            manifest_sha256: reference.manifest_sha256,
            runtime_profile: runtime,
            native: self.native,
            base: base.as_deref(),
        };
        // SAFETY: the loader is issued only for the private trusted registry.
        // The caller pins this exact immutable publication through the last
        // reload. The baseline has its own durable digest and never changes.
        let mut image =
            unsafe { self.engine.restore_image(&directory, selection, &[]) }.map_err(read_error)?;
        if !image.matches_application(&receipt.condition(), base.as_deref()) {
            return Err(ArtifactError::Corrupt);
        }
        if let Some(base) = base {
            image.retain_storage(base);
        }
        Ok(image)
    }

    fn baseline(
        &self,
        artifact: &Path,
        source: &StoredBase,
        runtime: [u8; 32],
        release: Option<&crate::artifacts::release::InstalledRelease>,
    ) -> Result<Arc<RestoredImage>, ArtifactError> {
        let name = source.name();
        let link = protected::read(&artifact.join("baseline"), name.len() + 1).map_err(private)?;
        if link != name.as_bytes() {
            return Err(ArtifactError::Corrupt);
        }
        let signed = match (source.release, release) {
            (Some(_), Some(policy)) => Some(policy.authorize(source, runtime)?),
            (None, None) => {
                let receipt = self.registry.path().join(format!(".{name}.sha256"));
                if protected::read(&receipt, 33).map_err(private)? != source.digest {
                    return Err(ArtifactError::Corrupt);
                }
                None
            }
            _ => return Err(ArtifactError::Denied),
        };
        let mut bases = self.bases.lock();
        if let Some(base) = bases
            .get(source)
            .and_then(Weak::upgrade)
            .filter(|base| !base.storage_failed())
        {
            return Ok(base);
        }
        let base = match signed {
            Some(release) => release.restore(&self.engine)?,
            None => {
                let path = self.registry.path().join(name);
                // SAFETY: the installed reader owns the protected root.
                // Only the trusted builder publishes these immutable local
                // images and the application collector cannot remove them.
                unsafe {
                    self.engine.restore_image(
                        &path,
                        ImageSelection::Installed {
                            manifest_sha256: source.digest,
                            runtime_profile: runtime,
                            native: self.native,
                            base: None,
                        },
                        &[],
                    )
                }
                .map_err(read_error)?
            }
        };
        if base.identity().0 != source.image || !base.has_initialize() {
            return Err(ArtifactError::Corrupt);
        }
        let base = Arc::new(base);
        bases.retain(|_, image| image.strong_count() != 0);
        bases.insert(source.clone(), Arc::downgrade(&base));
        Ok(base)
    }
}
