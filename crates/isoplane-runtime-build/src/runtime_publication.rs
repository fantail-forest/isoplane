//! A trusted offline build has one signing authority. The signer cannot
//! choose a different release or pass an application to preparation.
use crate::{
    baseline::{BaselineBuildError, BaselinePreparation},
    compilation_cache::{CacheError, CodeLease, CompilationCache, NativeStorage},
    runtime_validation::{BuildProfile, RuntimeInput, RuntimeValidation, ValidationError},
};
use isoplane_contracts::identity::BaselineId;
use isoplane_providers::artifact_manager::{ArtifactError, BaselinePublisher, ReleaseAuthority};
use isoplane_sandbox::wasm_sandbox::{BaselineRequest, CaptureOutput, RuntimeImage};
use ring::signature::{Ed25519KeyPair, KeyPair};

/// First failing phase of an offline release. An unverifiable
/// acknowledgement is always an uncertain installation.
#[derive(Debug, thiserror::Error)]
pub enum PublicationError {
    /// The key or requested runtime does not match the approved target.
    #[error("release signer, runtime or target not authorized")]
    Denied,
    /// The portable input failed admission before compilation.
    #[error("runtime validation failed: {0}")]
    Validation(#[from] ValidationError),
    /// The compiler could not provide a compatible code lease.
    #[error("runtime compilation failed: {0}")]
    Cache(#[from] CacheError),
    /// Initialization or verification failed before signing.
    #[error("runtime preparation failed: {0}")]
    Preparation(#[from] BaselineBuildError),
    /// The key could not be decoded or the signed binding failed its own verification.
    #[error("signing the runtime release failed")]
    SigningFailed,
    /// The provider declined installation or could not confirm the published identity.
    #[error("runtime installation failed: {0}")]
    Install(#[from] ArtifactError),
}

/// The only component holding a private signing key.
pub struct RuntimePublication {
    authority: ReleaseAuthority,
    profile: BuildProfile,
    signer: Ed25519KeyPair,
}

impl RuntimePublication {
    /// Read a binary Ed25519 PKCS#8 key. Version 1 has no embedded public
    /// key, so check the derived key against the operator pin in both cases.
    pub fn authorize(
        authority: ReleaseAuthority,
        profile: BuildProfile,
        pkcs8: &[u8],
    ) -> Result<Self, PublicationError> {
        let signer = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
            .map_err(|_| PublicationError::SigningFailed)?;
        if signer.public_key().as_ref() != authority.signer() {
            return Err(PublicationError::Denied);
        }
        Ok(Self {
            authority,
            profile,
            signer,
        })
    }

    async fn compile(
        &self,
        request: &BaselineRequest,
        storage: &NativeStorage,
    ) -> Result<CodeLease, PublicationError> {
        let source = &request.source;
        if source.policy != self.profile.module
            || source.policy.runtime.shared_runtime_sdk_version().is_none()
            || source.baseline_profile(&self.profile.engine).as_ref().ok()
                != Some(self.authority.profile())
        {
            return Err(PublicationError::Denied);
        }
        let input = RuntimeInput(source.module.clone());
        let profile = self.profile.clone();
        let cache = CompilationCache::native(storage);
        tokio::task::spawn_blocking(move || {
            let validated = RuntimeValidation::for_profile(&profile).validate(input, &profile)?;
            Ok(cache.get_or_compile(&validated)?)
        })
        .await
        .map_err(|error| PublicationError::Cache(CacheError::Compile(error.into())))?
    }

    /// Build, sign and install the exact authorized runtime. Reconcile one
    /// uncertain installation with the identical image and signature. No
    /// retry may invoke the compiler or initializer a second time.
    pub async fn publish(
        &self,
        request: BaselineRequest,
        storage: &NativeStorage,
        destination: &dyn BaselinePublisher<RuntimeImage, CaptureOutput>,
    ) -> Result<BaselineId, PublicationError> {
        let lease = self.compile(&request, storage).await?;
        let image = BaselinePreparation::new(storage)
            .initialize(&lease, request)
            .await?;
        let output = image.product.manifest_sha256();
        let message = self
            .authority
            .message(output)
            .map_err(|_| PublicationError::SigningFailed)?;
        let signature = self.signer.sign(&message);
        let manifest = self
            .authority
            .authenticate(output, signature.as_ref())
            .map_err(|_| PublicationError::SigningFailed)?;
        let expected = manifest
            .verify(&self.authority)
            .map_err(|_| PublicationError::SigningFailed)?;
        drop(lease);
        let installed = match destination
            .publish_baseline(manifest.clone(), image.clone())
            .await
        {
            Err(ArtifactError::Unconfirmed) => {
                match destination.publish_baseline(manifest, image).await {
                    Ok(confirmed) => confirmed,
                    Err(ArtifactError::Conflict) => return Err(ArtifactError::Conflict.into()),
                    Err(_) => return Err(ArtifactError::Unconfirmed.into()),
                }
            }
            other => other?,
        };
        if installed != expected {
            return Err(ArtifactError::Unconfirmed.into());
        }
        Ok(installed)
    }
}

#[cfg(test)]
mod tests;
