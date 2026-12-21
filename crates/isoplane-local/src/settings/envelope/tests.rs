use super::*;
use crate::artifacts::{ArtifactLease, StagedReceipt};
use crate::catalog::DeploymentInstallation;
fn bytes(settings: &GuestSettings) -> Vec<u8> {
    let mut bytes = vec![];
    settings.write_json(&mut bytes).unwrap();
    bytes
}
#[tokio::test]
async fn restored_artifacts_keep_their_private_settings_until_a_new_preparation_selects_the_source()
{
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let registry = root.path().join("registry");
    protected::directory(&registry).unwrap();
    let source_path = root.path().join("application.json");
    protected::write_new(&source_path, br#"{"key":"private-first"}"#).unwrap();
    let source = DeploymentInstallation::configured(
        crate::settings::ValidatedSources::new(
            "owner",
            &[ApplicationSettings {
                application: "app".into(),
                configuration_file: Some(source_path.clone()),
                allowed_destinations: vec!["127.0.0.1:5432".parse().unwrap()],
            }],
        )
        .unwrap(),
    );
    let revision = Revision::new("app", "v1");
    let frozen = source.freeze(&revision).unwrap();
    let initial = frozen.snapshot(&revision).await.unwrap();
    assert!(matches!(
        frozen.snapshot(&Revision::new("app", "v2")).await,
        Err(SettingsError::WrongEpoch)
    ));
    assert!(matches!(
        frozen.snapshot(&Revision::new("other", "v1")).await,
        Err(SettingsError::Denied)
    ));
    let artifact = registry.join("artifact-first");
    protected::directory(&artifact).unwrap();
    let mut receipt = StagedReceipt {
        inputs: crate::artifacts::StoredInputs::fixture(initial.epoch()),
        version: "v1".into(),
        artifact_key: "artifact-first".to_string().try_into().unwrap(),
        manifest_sha256: [0xaa; 32],
        settings_digest: None,
        runtime_profile: isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
            sdk_version: "1.0".into(),
        },
        manifest: serde_json::from_value(serde_json::json!({"name":"app"})).unwrap(),
    };
    let lease = ArtifactLease::create(&artifact).unwrap();
    let mut unrelated = receipt.clone();
    unrelated.artifact_key = "artifact-other".to_owned().try_into().unwrap();
    assert!(matches!(
        SettingsCapture::seal(&initial, SealTarget::new("owner", &lease, &mut unrelated)),
        Err(SettingsError::WrongEpoch)
    ));
    assert!(matches!(
        SettingsCapture::seal(&initial, SealTarget::new("other", &lease, &mut receipt)),
        Err(SettingsError::Denied)
    ));
    assert!(!artifact.join(FILE).exists());
    let mut duplicate = receipt.clone();
    let digest =
        SettingsCapture::seal(&initial, SealTarget::new("owner", &lease, &mut receipt)).unwrap();
    let receipt = receipt.finish(digest).unwrap();
    assert_eq!(digest, receipt.template().settings);
    assert!(
        SettingsCapture::seal(&initial, SealTarget::new("owner", &lease, &mut duplicate)).is_err(),
        "never overwrite an existing envelope"
    );
    drop(lease);
    let reference = receipt.template();
    assert!(matches!(
        frozen.host_grant(&revision, &reference).await,
        Err(SettingsError::Denied)
    ));
    let captured = protected::read(&artifact.join(FILE), MAX_BYTES + 1)
        .expect("captured settings remain private");
    let captured_snapshot: Envelope = serde_json::from_slice(&captured).unwrap();
    assert_eq!(
        captured_snapshot.configuration,
        br#"{"key":"private-first"}"#
    );
    std::fs::write(&source_path, br#"{"key":"private-second"}"#).unwrap();
    let second = Revision::new("app", "v2");
    let next = source
        .freeze(&second)
        .unwrap()
        .snapshot(&second)
        .await
        .unwrap();
    assert_eq!(bytes(next.configuration()), br#"{"key":"private-second"}"#);
    assert_eq!(
        bytes(frozen.snapshot(&revision).await.unwrap().configuration()),
        br#"{"key":"private-first"}"#
    );
    let (serving, _) = LocalSecretStore::readback("owner", &registry, &receipt).unwrap();
    assert!(matches!(
        serving.snapshot(&revision).await,
        Err(SettingsError::Denied)
    ));
    let restored = serving.host_grant(&revision, &reference).await.unwrap();
    assert_eq!(guest_bytes(&restored), br#"{"key":"private-first"}"#);
    assert_eq!(restored.destinations().as_ref(), initial.destinations());
    std::fs::remove_file(source_path).unwrap();
    let (restarted, _) = LocalSecretStore::readback("owner", &registry, &receipt).unwrap();
    let restored = restarted.host_grant(&revision, &reference).await.unwrap();
    assert_eq!(guest_bytes(&restored), br#"{"key":"private-first"}"#);
    assert_eq!(restored.epoch(), initial.epoch());
    assert!(matches!(
        LocalSecretStore::readback("another-owner", &registry, &receipt)
            .unwrap()
            .0
            .host_grant(&revision, &reference)
            .await,
        Err(SettingsError::Denied)
    ));
    for mutate in 0..6 {
        let mut other = receipt.clone();
        match mutate {
            0 => other.manifest.name = "other-app".into(),
            1 => other.version = "v2".into(),
            2 => other.manifest_sha256 = [0xbb; 32],
            3 => other.settings_digest = [0xaa; 32],
            4 => other.inputs = crate::artifacts::StoredInputs::fixture(next.epoch()),
            _ => other.manifest.bindings.fetch_allowlist = Some(vec!["other".into()].into()),
        }
        let wrong = other.template();
        assert!(LocalSecretStore::readback("owner", &registry, &other)
            .unwrap()
            .0
            .host_grant(&wrong.revision, &wrong)
            .await
            .is_err());
    }
    let mut damaged = captured;
    damaged[12] ^= 1;
    std::fs::write(artifact.join(FILE), damaged).unwrap();
    assert!(restarted.host_grant(&revision, &reference).await.is_err());
    std::fs::remove_file(artifact.join(FILE)).unwrap();
    assert!(matches!(
        restarted.host_grant(&revision, &reference).await,
        Err(SettingsError::Missing)
    ));
}

fn guest_bytes(grant: &isoplane_contracts::identity::HostGrant) -> Vec<u8> {
    let length = grant.runtime_config_get(&mut []);
    let mut out = vec![0; usize::try_from(length).unwrap()];
    assert_eq!(grant.runtime_config_get(&mut out), length);
    out
}
