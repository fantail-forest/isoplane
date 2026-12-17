//! Common identities for prepared applications and their lifecycle.
use crate::identity::{Revision, RuntimeVersion, SettingsIdentity};

/// Digest of a protected settings envelope. This is a binding to the
/// published artifact. The settings epoch is independent of publication.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SettingsDigest(pub [u8; 32]);

impl std::fmt::Debug for SettingsDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SettingsDigest(..)")
    }
}

/// Session-only backing can never be a restart selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TemplateScope {
    Installation,
    Session,
}

/// Content identity only. The sandbox-verified manifest covers the ABI,
/// engine fingerprint, baseline, initialization inputs and payload digests.
/// This reference confers neither read access nor permission to publish.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TemplateReference {
    pub revision: Revision,
    pub runtime: RuntimeVersion,
    pub manifest_sha256: [u8; 32],
    pub settings: SettingsDigest,
    pub scope: TemplateScope,
}

/// Frozen immediately before preparation. The writer compares every field
/// when binding a capture, even if the initiating waiter has departed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PublicationCondition {
    pub revision: Revision,
    pub runtime: RuntimeVersion,
    pub bundle: [u8; 32],
    pub baseline: Option<[u8; 32]>,
    pub initialization: [u8; 32],
    pub settings: SettingsIdentity,
    pub record_version: u64,
}
