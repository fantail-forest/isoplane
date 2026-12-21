//! Immutable image selection. A reader retains its acquired backing while
//! a later restore can obtain a fresh mapping of the same publication.
use super::{RestoredImage, TemplateImage};
use crate::wasm_sandbox::{api::ActivationError, runtime::StoreRuntime};
use isoplane_contracts::identity::Revision;
use isoplane_providers::artifact_manager::{ArtifactError, TemplateLease};
use parking_lot::RwLock;
use std::sync::Arc;

/// A reload produced a different template for the registered module.
#[derive(Debug, thiserror::Error)]
#[error("reloading module {module} produced a different template")]
pub struct ReloadedTemplateDiffers {
    pub module: Revision,
}

/// Storage operations bound to one immutable publication. A provider can
/// verify the current grant without reopening the executable payload.
pub struct ImageSource<I = RestoredImage> {
    /// Check that the pinned settings still authorize this image.
    pub revalidate: Box<dyn Fn() -> Result<(), ArtifactError> + Send + Sync>,
    /// Retrieve the same image after a backing failure.
    pub reload: Box<dyn Fn() -> Result<I, ArtifactError> + Send + Sync>,
}

/// Restore is synchronous. Yield once on an unavailable provider read
/// without sleeping on an execution worker or retrying the activation.
fn restore_read<T>(read: impl Fn() -> Result<T, ArtifactError>) -> Result<T, ArtifactError> {
    match read() {
        Err(ArtifactError::Unavailable) => {
            std::thread::yield_now();
            read()
        }
        result => result,
    }
}

pub(in crate::wasm_sandbox) struct PublishedImage {
    revision: Revision,
    backing: RwLock<Arc<TemplateImage>>,
    source: Option<ImageSource<TemplateImage>>,
}

impl RestoredImage {
    /// The checked manifest of this exact image. A provider can bind a
    /// baseline receipt without resolving its storage name again.
    pub fn manifest_sha256(&self) -> Result<[u8; 32], ArtifactError> {
        self.template
            .inner
            .origin
            .filter(|origin| origin.module == self.identity())
            .map(|origin| origin.sha256)
            .ok_or(ArtifactError::Corrupt)
    }
}

impl PublishedImage {
    /// Only the format reader issues RestoredImage. Keep the original
    /// authority with the backing through verification and every reload.
    pub(in crate::wasm_sandbox) fn bind(
        lease: TemplateLease<RestoredImage>,
        source: Option<ImageSource>,
    ) -> Result<TemplateLease<Self>, ArtifactError> {
        let TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier,
            image,
        } = lease;
        if image.manifest_sha256()? != reference.manifest_sha256 || image.has_initialize() {
            return Err(ArtifactError::Corrupt);
        }
        if reference.runtime.digest().ok() != Some(image.prepared_identity().runtime_profile) {
            return Err(ArtifactError::Incompatible);
        }
        let image = Self {
            revision: reference.revision.clone(),
            backing: RwLock::new(Arc::new(image.template)),
            source: source.map(|source| ImageSource {
                revalidate: source.revalidate,
                reload: Box::new(move || (source.reload)().map(|image| image.template)),
            }),
        };
        Ok(TemplateLease {
            reference,
            owner,
            policy,
            grant,
            tier,
            image,
        })
    }

    pub(in crate::wasm_sandbox) fn revision(&self) -> &Revision {
        &self.revision
    }

    pub(in crate::wasm_sandbox) fn check(
        &self,
        runtime: &StoreRuntime,
        memory_limit: u64,
    ) -> Result<(), ActivationError> {
        // Check outside the mapping lock. This includes a prefetched
        // reservation, which can be activated long after it was acquired.
        if let Some(source) = &self.source {
            restore_read(&source.revalidate)
                .map_err(|error| ActivationError::classify(error.into()))?;
        }
        let template = self.backing.read();
        template.check_engine(runtime)?;
        if template.inner.image.len() as u64 > memory_limit {
            return Err(ActivationError::MemoryLimit);
        }
        Ok(())
    }

    pub(in crate::wasm_sandbox) fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.backing.read().warm_page_cache()
    }

    /// The write lock serializes recovery. A concurrent successful refresh
    /// satisfies every waiter on this publication.
    pub(in crate::wasm_sandbox) fn acquire(
        &self,
        runtime: &StoreRuntime,
    ) -> anyhow::Result<Arc<TemplateImage>> {
        let template = self.backing.read().clone();
        let Some(source) = self.source.as_ref().filter(|_| template.storage_failed()) else {
            return Ok(template);
        };
        let mut current = self.backing.write();
        if !current.storage_failed() {
            return Ok(current.clone());
        }
        let reloaded = Arc::new(restore_read(&source.reload)?);
        if reloaded.hash != current.hash || reloaded.inner.origin != current.inner.origin {
            return Err(ReloadedTemplateDiffers {
                module: self.revision.clone(),
            }
            .into());
        }
        reloaded.check_engine(runtime)?;
        if reloaded.storage_failed() {
            return Err(crate::wasm_sandbox::BackingFault.into());
        }
        tracing::info!(module = %self.revision, "template reloaded after its storage failed");
        *current = reloaded.clone();
        Ok(reloaded)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(in crate::wasm_sandbox) fn fixture(
        template: TemplateImage,
        revision: Revision,
        source: Option<ImageSource<TemplateImage>>,
    ) -> Self {
        Self {
            revision,
            backing: RwLock::new(Arc::new(template)),
            source,
        }
    }
}
