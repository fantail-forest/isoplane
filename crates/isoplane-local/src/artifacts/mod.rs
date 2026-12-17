//! Leased application backing. Only the installation writer can seal settings.
mod receipt;
use crate::settings::SettingsCapture;
use isoplane_contracts::identity::Revision;
use isoplane_providers::application_secret_source::{SettingsError, SettingsSnapshot};
pub use receipt::{ArtifactLocator, DeploymentReceipt, ReceiptError};
use std::path::Path;

/// Authorized to write within the private staging directory held by a producer.
pub struct ArtifactWriter<'a> {
    directory: &'a Path,
    owner: &'a str,
}

impl<'a> ArtifactWriter<'a> {
    pub fn new(directory: &'a Path, owner: &'a str) -> Self {
        Self { directory, owner }
    }

    pub fn seal_settings(
        &self,
        receipt: &mut DeploymentReceipt,
        settings: &SettingsSnapshot,
    ) -> Result<(), SettingsError> {
        if self.directory.file_name() != Some(std::ffi::OsStr::new(receipt.artifact_key.as_str())) {
            return Err(SettingsError::WrongEpoch);
        }
        settings.authorize(
            self.owner,
            &Revision::new(&receipt.manifest.name, &receipt.version),
        )?;
        let digest = SettingsCapture::seal(self.directory, self.owner, receipt, settings)?;
        receipt.settings_digest = hex::encode(digest.0);
        Ok(())
    }
}

mod lease;
pub use lease::ArtifactLease;
#[cfg(unix)]
mod collection;
#[cfg(unix)]
pub use collection::ArtifactCollection;

mod store;
#[cfg(unix)]
pub use store::ExecutableLoader;
pub use store::LocalArtifactStore;

mod baseline;
pub use baseline::{BaselineLease, LocalBaselineCache};
