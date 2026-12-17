use crate::settings::{ApplicationSettings, SettingsCapture, SourceError};
use isoplane_contracts::identity::Revision;
use isoplane_providers::application_secret_source::ApplicationSecretSource;

/// The producer freezes only the deployment being installed, before initialization.
pub struct DeploymentInstallation {
    capture: SettingsCapture,
}
impl DeploymentInstallation {
    pub fn configured(owner: &str, entries: Vec<ApplicationSettings>) -> Result<Self, SourceError> {
        Ok(Self {
            capture: SettingsCapture::new(owner, entries)?,
        })
    }

    /// Every new deployment gets an independent, revision-scoped reader.
    pub fn freeze(&self, revision: &Revision) -> Result<impl ApplicationSecretSource, SourceError> {
        self.capture.freeze(revision)
    }
}
