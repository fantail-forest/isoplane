use super::*;
use isoplane_contracts::{
    identity::{GuestSettings, RuntimeVersion, SettingsSnapshot},
    lifecycle::{SettingsDigest, TemplateScope},
};

#[test]
fn activation_binds_guest_bytes_and_host_exceptions_to_the_same_reference() {
    let revision = Revision::new("one", "v1");
    let owner = "owner";
    let json = br#"{ "b": "value", "a": "first" }"#;
    let endpoint = "10.0.0.22:443".parse().unwrap();
    let settings = SettingsSnapshot::freeze(
        owner,
        revision.clone(),
        GuestSettings::from_json(json).unwrap(),
        vec![endpoint],
    )
    .unwrap();
    let template = TemplateReference {
        revision: revision.clone(),
        runtime: RuntimeVersion::SharedRuntime {
            sdk_version: "1.0".into(),
        },
        manifest_sha256: [3; 32],
        settings: SettingsDigest([5; 32]),
        scope: TemplateScope::Installation,
    };
    let grant = settings.authorize_installed(owner, &template).unwrap();
    let activate = |tenant: &str, module, reference| {
        InstancePlatform::activate(
            InstanceId::fixture(1),
            ApplicationPolicy {
                tenant: tenant.to_owned(),
                module,
                limits: Default::default(),
                allowlist: None,
            },
            GuestResourceLimits::default(),
            grant.clone(),
            reference,
        )
    };
    let platform = activate(owner, revision.clone(), &template).unwrap();
    let mut buffer = [0u8; 64];
    let length = platform.runtime_config_get(&mut buffer);
    assert_eq!(length, json.len() as i64);
    assert_eq!(&buffer[..json.len()], json);
    assert_eq!(platform.connection_owner().exceptions(), &[endpoint]);
    let operation = platform.connection_owner().clone();
    drop(platform);
    assert_eq!(operation.exceptions(), &[endpoint]);
    assert!(matches!(
        activate("sibling", revision.clone(), &template),
        Err(SettingsError::Denied)
    ));
    assert!(matches!(
        activate(owner, Revision::new("one", "v2"), &template),
        Err(SettingsError::WrongEpoch)
    ));
    let mut changed = template.clone();
    changed.manifest_sha256[0] ^= 1;
    assert!(matches!(
        activate(owner, revision, &changed),
        Err(SettingsError::WrongEpoch)
    ));
}
