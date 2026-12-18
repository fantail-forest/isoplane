//! Authority to resolve a selector in the caller's routing scope.
use crate::application_secret_source::{SettingsError, SettingsSnapshot};
use isoplane_contracts::identity::HostGrant;
use isoplane_contracts::{
    config::AppManifest,
    identity::{InvocationTarget, Revision, RuntimeVersion},
    lifecycle::{PublicationCondition, SelectionProof, TemplateReference},
};

/// An application selector with the optional port removed. Only a development
/// project bound to the entire listener may serve a request with no valid host.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RouteKey(Option<String>);

impl RouteKey {
    /// Select by request authority. Never treat arbitrary forwarding headers as trusted.
    pub fn authority(value: &str) -> Self {
        Self(hostname(value))
    }

    /// A configured selector has no port, user info, scheme or path.
    pub fn configured(value: &str) -> Option<String> {
        hostname(value).filter(|name| name.eq_ignore_ascii_case(value))
    }

    /// Return the canonical hostname, including brackets for IPv6.
    pub fn host(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

/// Parses request authority without confusing an IPv6 colon for a port separator.
fn hostname(value: &str) -> Option<String> {
    if value.is_empty()
        || value
            .bytes()
            .any(|b| b.is_ascii_whitespace() || matches!(b, b'@' | b'/' | b'?' | b'#'))
    {
        return None;
    }
    let authority: http::uri::Authority = value.parse().ok()?;
    let suffix = value.strip_prefix(authority.host())?;
    if !suffix.is_empty()
        && suffix
            .strip_prefix(':')
            .filter(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|port| port.parse::<u16>().ok())
            .is_none()
    {
        return None;
    }
    Some(authority.host().to_ascii_lowercase())
}

/// Providers keep missing, inaccessible and unavailable records distinct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LookupError {
    #[error("unknown application")]
    Unknown,
    #[error("application lookup denied")]
    Denied,
    #[error("application metadata unavailable")]
    Unavailable,
}

/// The only metadata interface given to ingress. The provider stays
/// private even when the same implementation supports other operations.
/// The listener shares the lookup with its dispatcher as one routing snapshot.
pub struct RouteLookup(Box<dyn ApplicationMetadataSource>);

impl RouteLookup {
    /// Give a source adapter just the route methods of this provider.
    pub fn bind(source: impl ApplicationMetadataSource) -> Self {
        Self(Box::new(source))
    }

    /// Pin the selected registration or preserve the provider's refusal.
    pub async fn resolve(&self, key: &RouteKey) -> Result<InvocationTarget, LookupError> {
        self.0.resolve(key).await
    }

    /// Latest route change observed by this provider, for diagnostics only.
    pub fn generation(&self) -> u64 {
        self.0.generation()
    }
}

/// A startup selection holds its own backing until registration takes it.
pub struct SelectedRevision<Pin> {
    pub revision: Revision,
    pub policy: AppManifest,
    pub runtime: RuntimeVersion,
    pub template: TemplateReference,
    pub proof: SelectionProof,
    pub backing: Pin,
}

/// Byte identities and policy contain no private configuration values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub owner: String,
    pub policy: AppManifest,
    pub condition: PublicationCondition,
    pub template: Option<TemplateReference>,
}

/// The condition and the snapshot are read in the same transaction.
pub struct PreparationRecord {
    pub descriptor: Descriptor,
    pub settings: SettingsSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    #[error("metadata operation outside this authority")]
    Denied,
    #[error("required revision is missing")]
    Missing,
    #[error("invalid deployment record")]
    Corrupt,
    #[error("input or publication no longer current")]
    Stale,
    #[error("deployment metadata unavailable")]
    Unavailable,
    #[error("metadata write may be visible")]
    Unconfirmed,
}

impl From<SettingsError> for RecordError {
    fn from(error: SettingsError) -> Self {
        match error {
            SettingsError::Denied | SettingsError::UnsafePermissions => Self::Denied,
            SettingsError::Missing => Self::Missing,
            SettingsError::Malformed => Self::Corrupt,
            SettingsError::WrongEpoch => Self::Stale,
            SettingsError::Unavailable => Self::Unavailable,
        }
    }
}

/// Host providers implement operations for a single role. Unsupported
/// reads and writes default to denial. Bind a [RouteLookup] before
/// passing a catalog to ingress.
#[async_trait::async_trait]
pub trait ApplicationMetadataSource<
    Pin: Send + 'static = (),
    SelectionError: From<LookupError> + Send + 'static = LookupError,
>: Send + Sync + 'static
{
    async fn resolve(&self, _key: &RouteKey) -> Result<InvocationTarget, LookupError> {
        Err(LookupError::Denied)
    }
    /// The latest observed change in routing. This value is for diagnostics only.
    fn generation(&self) -> u64 {
        0
    }

    /// Read the configured set atomically. An installation may carry its
    /// local diagnostic with the failure without exposing it to route lookup.
    async fn selected(&self) -> Result<Vec<SelectedRevision<Pin>>, SelectionError> {
        Err(LookupError::Denied.into())
    }
    async fn describe(&self, _revision: &Revision) -> Result<Descriptor, RecordError> {
        Err(RecordError::Denied)
    }
    async fn preparation(&self, _revision: &Revision) -> Result<PreparationRecord, RecordError> {
        Err(RecordError::Denied)
    }
    async fn host_grant(
        &self,
        _revision: &Revision,
        _receipt: &TemplateReference,
    ) -> Result<HostGrant, RecordError> {
        Err(RecordError::Denied)
    }
    async fn commit_template(
        &self,
        _expected: PublicationCondition,
        _reference: TemplateReference,
    ) -> Result<(), RecordError> {
        Err(RecordError::Denied)
    }
}
