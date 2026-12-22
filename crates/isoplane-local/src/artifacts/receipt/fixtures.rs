use super::{DeploymentReceipt, Revision, SettingsEpoch, StoredInputs};
use isoplane_contracts::identity::RuntimeVersion;
use std::path::Path;

impl<Seal> DeploymentReceipt<Seal> {
    pub(crate) fn fixture(
        revision: Revision,
        directory: &Path,
        epoch: SettingsEpoch,
        sdk: &str,
        manifest_sha256: [u8; 32],
        settings_digest: Seal,
    ) -> Self {
        Self {
            inputs: StoredInputs::fixture(epoch),
            version: revision.version,
            artifact_key: directory
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
                .try_into()
                .unwrap(),
            manifest_sha256,
            settings_digest,
            runtime_profile: RuntimeVersion::SharedRuntime {
                sdk_version: sdk.into(),
            },
            manifest: serde_json::from_value(serde_json::json!({"name":revision.app})).unwrap(),
        }
    }
}

impl DeploymentReceipt {
    // Model a different on-disk selection while keeping the original publication.
    pub(crate) fn edited(&self, edit: impl FnOnce(&mut serde_json::Value)) -> Self {
        let mut wire = serde_json::to_value(self).unwrap();
        edit(&mut wire);
        serde_json::from_value(wire).unwrap()
    }
}
