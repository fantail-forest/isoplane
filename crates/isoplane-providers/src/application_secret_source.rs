//! Revision-scoped private preparation and serving capabilities.
pub use isoplane_contracts::identity::{
    valid_destination, GuestSettings, InvalidSettings, SettingsError, SettingsSnapshot,
};
use isoplane_contracts::{
    identity::{HostGrant, Revision},
    lifecycle::TemplateReference,
};

/// A reader bound by the provider to one revision. Serving readers can
/// supply a verified grant only. They have no preparation authority.
#[async_trait::async_trait]
pub trait ApplicationSecretSource: Send + Sync {
    /// Read one complete snapshot for preparation, including the settings epoch used in
    /// publication.
    async fn snapshot(&self, _revision: &Revision) -> Result<SettingsSnapshot, SettingsError> {
        Err(SettingsError::Denied)
    }
    /// Recover the grant for this receipt. Activation and guest configuration use the same
    /// frozen snapshot.
    async fn host_grant(
        &self,
        _revision: &Revision,
        _receipt: &TemplateReference,
    ) -> Result<HostGrant, SettingsError> {
        Err(SettingsError::Denied)
    }
}
