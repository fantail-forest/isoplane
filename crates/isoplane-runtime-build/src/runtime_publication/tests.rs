use super::*;
use crate::test_runtime::{baseline, portable};
use isoplane_providers::artifact_manager::Manifest;
use isoplane_sandbox::wasm_sandbox::{BaselineImage, ModuleInput, RuntimeSource};
use parking_lot::Mutex;

fn request(profile: &BuildProfile, code: &str) -> BaselineRequest {
    BaselineRequest {
        source: RuntimeSource {
            module: portable(code),
            policy: profile.module.clone(),
            engine: profile.engine.configuration(),
        },
        limits: Default::default(),
    }
}

fn key() -> Vec<u8> {
    Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .unwrap()
        .as_ref()
        .to_vec()
}

fn approve(profile: &BuildProfile, request: &BaselineRequest, pkcs8: &[u8]) -> ReleaseAuthority {
    let signer = Ed25519KeyPair::from_pkcs8(pkcs8).unwrap();
    ReleaseAuthority::new(
        "approved",
        signer.public_key().as_ref().try_into().unwrap(),
        request.source.baseline_profile(&profile.engine).unwrap(),
    )
    .unwrap()
}

enum Reply {
    Unknown,
    Conflict,
    Different,
    Confirm,
}

struct Installer {
    authority: ReleaseAuthority,
    replies: Mutex<std::vec::IntoIter<Reply>>,
    received: Mutex<Vec<(Manifest, BaselineImage)>>,
}

impl Installer {
    fn new(authority: &ReleaseAuthority, replies: Vec<Reply>) -> Self {
        Self {
            authority: authority.clone(),
            replies: Mutex::new(replies.into_iter()),
            received: Mutex::default(),
        }
    }
}

#[async_trait::async_trait]
impl BaselinePublisher<RuntimeImage, CaptureOutput> for Installer {
    async fn publish_baseline(
        &self,
        manifest: Manifest,
        image: BaselineImage,
    ) -> Result<BaselineId, ArtifactError> {
        let id = manifest.verify(&self.authority)?;
        assert_eq!(manifest.output(), image.product.manifest_sha256());
        self.received.lock().push((manifest, image));
        match self.replies.lock().next().expect("unexpected submission") {
            Reply::Unknown => Err(ArtifactError::Unconfirmed),
            Reply::Conflict => Err(ArtifactError::Conflict),
            Reply::Different => Ok(BaselineId::from_release_digest([0; 32])),
            Reply::Confirm => Ok(id),
        }
    }
}

#[tokio::test]
async fn the_offline_signer_refuses_substitutions_before_validation_or_cache_access() {
    let profile = baseline();
    let mut request = request(&profile, "");
    let pkcs8 = key();
    let policy = approve(&profile, &request, &pkcs8);
    let store = Installer::new(&policy, vec![]);
    assert!(matches!(
        RuntimePublication::authorize(policy.clone(), profile.clone(), &key()),
        Err(PublicationError::Denied)
    ));
    assert!(matches!(
        RuntimePublication::authorize(policy.clone(), profile.clone(), b"invalid"),
        Err(PublicationError::SigningFailed)
    ));
    let publication = RuntimePublication::authorize(policy, profile.clone(), &pkcs8).unwrap();
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: no other process has access to this fresh compilation root.
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("code")) }.unwrap();
    request.source.module = ModuleInput::new(b"invalid");
    assert!(matches!(
        publication
            .publish(request.clone(), &compiler, &store)
            .await,
        Err(PublicationError::Denied)
    ));
    let permitted = approve(&profile, &request, &pkcs8);
    let publisher = RuntimePublication::authorize(permitted, profile, &pkcs8).unwrap();
    assert!(matches!(
        publisher.publish(request, &compiler, &store).await,
        Err(PublicationError::Validation(_))
    ));
    assert_eq!(std::fs::read_dir(compiler.directory()).unwrap().count(), 0);
    assert!(store.received.lock().is_empty());
}

#[tokio::test]
async fn publication_preserves_the_first_failed_phase_and_never_installs_a_partial_capture() {
    let profile = baseline();
    let request = request(&profile, "unreachable");
    let pkcs8 = key();
    let policy = approve(&profile, &request, &pkcs8);
    let store = Installer::new(&policy, vec![]);
    let publisher = RuntimePublication::authorize(policy, profile, &pkcs8).unwrap();
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: this test is the sole writer to this private compilation directory.
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("code")) }.unwrap();
    assert!(matches!(
        publisher.publish(request.clone(), &compiler, &store).await,
        Err(PublicationError::Preparation(
            BaselineBuildError::Initialization(_)
        ))
    ));
    std::fs::remove_dir_all(compiler.directory()).unwrap();
    std::fs::write(compiler.directory(), b"foreign").unwrap();
    assert!(matches!(
        publisher.publish(request, &compiler, &store).await,
        Err(PublicationError::Cache(_))
    ));
    assert!(store.received.lock().is_empty());
}

#[tokio::test]
async fn an_uncertain_installation_reuses_the_identical_signed_image_and_checks_the_acknowledgement(
) {
    use Reply::*;
    let profile = baseline();
    let request = request(&profile, "");
    let pkcs8 = key();
    let policy = approve(&profile, &request, &pkcs8);
    let publisher = RuntimePublication::authorize(policy.clone(), profile, &pkcs8).unwrap();
    let directory = tempfile::tempdir().unwrap();
    // SAFETY: this private directory receives only this compiler's output.
    let compiler =
        unsafe { NativeStorage::from_trusted_directory(directory.path().join("code")) }.unwrap();
    let store = Installer::new(&policy, vec![Unknown, Confirm]);
    let id = publisher
        .publish(request.clone(), &compiler, &store)
        .await
        .unwrap();
    {
        let calls = store.received.lock();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, calls[1].0);
        assert_eq!(calls[0].0.verify(&policy), Ok(id));
        assert!(std::ptr::eq(
            calls[0].1.product.prepared_bytes().unwrap(),
            calls[1].1.product.prepared_bytes().unwrap()
        ));
    }
    for (replies, expected) in [
        (vec![Unknown, Unknown], ArtifactError::Unconfirmed),
        (vec![Different], ArtifactError::Unconfirmed),
        (vec![Conflict], ArtifactError::Conflict),
        (vec![Unknown, Conflict], ArtifactError::Conflict),
    ] {
        let installer = Installer::new(&policy, replies);
        assert!(
            matches!(publisher.publish(request.clone(), &compiler, &installer).await,
            Err(PublicationError::Install(error)) if error == expected)
        );
        assert_eq!(installer.replies.lock().len(), 0);
    }
}
