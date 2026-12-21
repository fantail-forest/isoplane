use super::*;
use crate::{
    artifacts::{
        offline,
        release::{InstalledRelease, SIGNED_BINDING},
        RuntimeProvision,
    },
    catalog::DeploymentRecords,
};
use isoplane_providers::artifact_manager::{BaselinePublisher, Manifest, ReleaseAuthority};
use isoplane_runtime_build::{
    runtime_publication::{PublicationError, RuntimePublication},
    runtime_validation::BuildProfile,
};
use isoplane_sandbox::wasm_sandbox::BaselineImage;
use ring::signature::{Ed25519KeyPair, KeyPair};

struct Installation {
    records: DeploymentRecords,
    request: BaselineRequest,
    profile: BuildProfile,
    key: ring::pkcs8::Document,
    authority: ReleaseAuthority,
    cache: NativeStorage,
    directory: tempfile::TempDir,
}

impl Installation {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let records = DeploymentRecords::open(&directory.path().join("node")).unwrap();
        let request = request();
        let profile = BuildProfile {
            module: request.source.policy.clone(),
            engine: Arc::new(WasmSandbox::new(request.source.engine.clone()).unwrap()),
        };
        let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let signer = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
        let authority = ReleaseAuthority::new(
            "first",
            signer.public_key().as_ref().try_into().unwrap(),
            request.source.baseline_profile(&profile.engine).unwrap(),
        )
        .unwrap();
        // SAFETY: private test-only directory populated by this compiler.
        let cache = unsafe {
            NativeStorage::from_trusted_directory(directory.path().join("compiler")).unwrap()
        };
        Self {
            records,
            profile,
            request,
            key,
            authority,
            cache,
            directory,
        }
    }

    fn publisher(
        &self,
        policy: &ReleaseAuthority,
    ) -> impl BaselinePublisher<RuntimeImage, isoplane_sandbox::wasm_sandbox::CaptureOutput> {
        // SAFETY: these private test installations have independent signers.
        unsafe { offline(&self.directory.path().join("node"), policy.clone()).unwrap() }
            .into_publisher()
    }

    fn source(&self) -> LocalBaselineCache {
        // SAFETY: no external writer. The fresh engine exercises readback
        // without any retained in-memory build state.
        unsafe {
            LocalBaselineCache::installed(
                Arc::new(WasmSandbox::new(self.request.source.engine.clone()).unwrap()),
                self.records.artifacts().path(),
                RuntimeProvision::Released(Arc::new(self.authority.clone())),
            )
            .unwrap()
        }
    }

    fn slot(&self) -> InstalledRelease {
        InstalledRelease::at(self.records.artifacts().path(), self.authority.clone())
    }

    async fn capture(&self) -> (Manifest, BaselineImage) {
        let image = BaselinePreparation::new(&self.cache)
            .build(self.request.clone())
            .await
            .unwrap();
        let key = Ed25519KeyPair::from_pkcs8(self.key.as_ref()).unwrap();
        let digest = image.product.manifest_sha256();
        let signature = key.sign(&self.authority.message(digest).unwrap());
        let (manifest, _) = self
            .authority
            .authenticate(digest, signature.as_ref())
            .unwrap();
        (manifest, image)
    }
}

#[tokio::test]
async fn retrying_a_release_verifies_the_winner_and_does_not_recompile_or_overwrite_it() {
    let install = Installation::new();
    let publisher = install.publisher(&install.authority);
    let release = install.slot();
    let (manifest, image) = install.capture().await;
    let expected = manifest.verify(&install.authority).unwrap();
    let first = publisher.publish_baseline(manifest.clone(), image.clone());
    let second = publisher.publish_baseline(manifest.clone(), image.clone());
    let (one, two) = tokio::join!(first, second);
    assert_eq!(one, Ok(expected));
    assert_eq!(two, Ok(expected));
    let path = release.path().join("prepared").join("manifest.bin");
    let original = std::fs::read(&path).unwrap();
    let (acquired, stored) = install
        .source()
        .acquire(install.request.clone())
        .await
        .unwrap();
    assert!(!acquired.compiled);
    assert!(acquired
        .image
        .restored()
        .fixture()
        .memory_image_arc()
        .page_eq(0, &[0, 0, 0, 0, 17]));
    let stored = stored.unwrap();
    assert_eq!(stored.image, acquired.image.restored().identity().0);
    assert_eq!(stored.release, Some(expected));
    drop(acquired);
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, b"damaged").unwrap();
    assert!(matches!(
        install.source().acquire(install.request.clone()).await,
        Err(ArtifactError::Corrupt)
    ));
    assert_eq!(
        publisher.publish_baseline(manifest, image).await,
        Err(ArtifactError::Corrupt)
    );
    assert_eq!(std::fs::read(path).unwrap(), b"damaged");
    assert_ne!(original, b"damaged");
}

#[tokio::test]
async fn a_release_pin_never_falls_back_to_an_unsigned_local_baseline() {
    let install = Installation::new();
    let local = unsafe {
        // SAFETY: this installation has no writers outside the test.
        LocalBaselineCache::installed(
            install.profile.engine.clone(),
            install.records.artifacts().path(),
            RuntimeProvision::Local(install.cache.clone()),
        )
        .unwrap()
    };
    local.acquire(install.request.clone()).await.unwrap();
    let source = install.source();
    assert!(matches!(
        source.acquire(install.request.clone()).await,
        Err(ArtifactError::Missing)
    ));
    let publisher = install.publisher(&install.authority);
    let signer = RuntimePublication::authorize(
        install.authority.clone(),
        install.profile.clone(),
        install.key.as_ref(),
    )
    .unwrap();
    let id = signer
        .publish(install.request.clone(), &install.cache, &publisher)
        .await
        .unwrap();
    let slot = install.slot();
    let (binding, installed) = slot.binding().unwrap();
    assert_eq!(binding.verify(&install.authority), Ok(id));
    assert_eq!(installed, id);
    let mut different = install.request.clone();
    different.source.policy.memory_limit = GuestMemoryBytes::new(2 << 20).unwrap();
    assert!(matches!(
        source.acquire(different).await,
        Err(ArtifactError::Incompatible)
    ));
    let file = slot.path().join(SIGNED_BINDING);
    let mut bytes = std::fs::read(&file).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(file, bytes).unwrap();
    assert!(matches!(
        source.acquire(install.request.clone()).await,
        Err(ArtifactError::Denied)
    ));
}

#[tokio::test]
async fn a_bad_signer_or_mismatched_output_cannot_claim_a_release_name() {
    let install = Installation::new();
    let foreign = Installation::new();
    let (manifest, image) = install.capture().await;
    let wrong = install.publisher(&foreign.authority);
    assert_eq!(
        wrong
            .publish_baseline(manifest.clone(), image.clone())
            .await,
        Err(ArtifactError::Denied)
    );
    let publisher = install.publisher(&install.authority);
    let key = Ed25519KeyPair::from_pkcs8(install.key.as_ref()).unwrap();
    let signature = key.sign(&install.authority.message([9; 32]).unwrap());
    let (changed, _) = install
        .authority
        .authenticate([9; 32], signature.as_ref())
        .unwrap();
    assert_eq!(
        publisher.publish_baseline(changed, image.clone()).await,
        Err(ArtifactError::Corrupt)
    );
    assert!(!install.slot().path().exists());
    publisher
        .publish_baseline(manifest.clone(), image)
        .await
        .unwrap();
    let mut profile = install.profile.clone();
    profile.module.runtime = RuntimeVersion::SharedRuntime {
        sdk_version: "second".into(),
    };
    let mut candidate = install.request.clone();
    candidate.source.policy = profile.module.clone();
    let another = ReleaseAuthority::new(
        "first",
        *install.authority.signer(),
        candidate.source.baseline_profile(&profile.engine).unwrap(),
    )
    .unwrap();
    let signer =
        RuntimePublication::authorize(another.clone(), profile, install.key.as_ref()).unwrap();
    let conflict = install.publisher(&another);
    assert!(matches!(
        signer.publish(candidate, &install.cache, &conflict).await,
        Err(PublicationError::Install(ArtifactError::Conflict))
    ));
    assert_eq!(install.slot().binding().unwrap().0, manifest);
    install
        .source()
        .acquire(install.request.clone())
        .await
        .unwrap();
}
