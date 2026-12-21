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

/// Host names decoded from the operator configuration or an activation frame.
/// Preserve order and defer the first diagnostic until the caller has checked
/// the installation owner and the preceding policy fields.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(from = "Vec<String>")]
pub struct ConfiguredHosts {
    names: Vec<String>,
    invalid: Option<usize>,
    repeated: bool,
}

impl From<Vec<String>> for ConfiguredHosts {
    fn from(mut names: Vec<String>) -> Self {
        let mut unique = std::collections::HashSet::with_capacity(names.len());
        let mut invalid = None;
        let mut repeated = false;
        for (i, name) in names.iter_mut().enumerate() {
            let Some(key) = RouteKey::configured(name) else {
                invalid = Some(i);
                break;
            };
            *name = key;
            if !unique.insert(name.as_str()) {
                repeated = true;
            }
        }
        Self {
            names,
            invalid,
            repeated,
        }
    }
}

impl serde::Serialize for ConfiguredHosts {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.names.serialize(serializer)
    }
}

impl ConfiguredHosts {
    /// Visit the configured names in order for cross-application conflict checks.
    /// An invalid entry carries the rejected text for the configuration diagnostic.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = Result<&str, &str>> {
        let len = self.invalid.map_or(self.names.len(), |last| last + 1);
        self.names[..len].iter().enumerate().map(|(i, name)| {
            if self.invalid == Some(i) {
                Err(name.as_str())
            } else {
                Ok(name.as_str())
            }
        })
    }

    /// The complete normalized list is available only for a nonempty,
    /// syntactically valid set with no duplicate names.
    pub fn checked(&self) -> Option<&[String]> {
        (!self.names.is_empty() && self.invalid.is_none() && !self.repeated).then_some(&self.names)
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
    /// No route or configured selection exists within this scope.
    #[error("unknown application")]
    Unknown,
    /// The caller cannot inspect this scope. Check authority before disclosing existence.
    #[error("application lookup denied")]
    Denied,
    /// The provider could not return a consistent result. Startup receives no partial
    /// list.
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

/// Grant startup one read of the configured set, without access to route
/// lookup, unpublished settings or template publication.
pub struct SelectionLookup<Pin, Error = LookupError>(
    Box<dyn ApplicationMetadataSource<Pin, Error>>,
);

impl<Pin: Send + 'static, Error: From<LookupError> + Send + 'static> SelectionLookup<Pin, Error> {
    /// Bind the provider already scoped to the owner and application list.
    pub fn bind(source: impl ApplicationMetadataSource<Pin, Error>) -> Self {
        Self(Box::new(source))
    }

    /// Consume this read authority. A failed read returns no provisional pins.
    pub async fn selected(self) -> Result<Vec<SelectedRevision<Pin>>, Error> {
        self.0.selected().await
    }
}

/// A startup selection holds its own backing until registration takes it.
pub struct SelectedRevision<Pin> {
    /// The exact revision selected before this startup.
    pub revision: Revision,
    /// Manifest to compare in full with the configured application.
    pub policy: AppManifest,
    /// Runtime version required to register the selected image.
    pub runtime: RuntimeVersion,
    /// Durable reference for this selection, independent of the live route table.
    pub template: TemplateReference,
    /// Evidence accepted by the installed reader for this exact selection.
    pub proof: SelectionProof,
    /// Provider lease that keeps the selected files available across registration.
    pub backing: Pin,
}

/// Byte identities and policy contain no private configuration values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    /// Owner of the deployment and its settings epoch.
    pub owner: String,
    /// Manifest frozen at deployment.
    pub policy: AppManifest,
    /// Immutable input identities and version to compare at publication.
    pub condition: PublicationCondition,
    /// Published template, if any. A missing file behind a reference is a failed read.
    pub template: Option<TemplateReference>,
}

/// The descriptor and snapshot describe one immutable preparation attempt.
pub struct PreparationRecord {
    /// Descriptor validated before and after obtaining the snapshot.
    pub descriptor: Descriptor,
    /// Private settings authorized for this descriptor and its epoch.
    pub settings: SettingsSnapshot,
}

/// Outcomes of a scoped metadata read or conditional template commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// The requested action is outside the bound role or owner.
    #[error("metadata operation outside this authority")]
    Denied,
    /// An authorized revision or one of its required inputs is absent.
    #[error("required revision is missing")]
    Missing,
    /// A present record could not be decoded or verified.
    #[error("invalid deployment record")]
    Corrupt,
    /// The settings epoch, frozen inputs or committed reference changed. Re-read the
    /// record.
    #[error("input or publication no longer current")]
    Stale,
    /// A dependency failed before the operation could commit.
    #[error("deployment metadata unavailable")]
    Unavailable,
    /// The reference may already be visible. Read back the same identity before retrying.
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
    /// Pin the current registration for one request. The result contains no private
    /// settings.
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
    /// Return the public descriptor for the authorized revision.
    async fn describe(&self, _revision: &Revision) -> Result<Descriptor, RecordError> {
        Err(RecordError::Denied)
    }
    /// Obtain the descriptor and its matching private snapshot while still unpublished.
    async fn preparation(&self, _revision: &Revision) -> Result<PreparationRecord, RecordError> {
        Err(RecordError::Denied)
    }
    /// Recover the host policy sealed for the exact revision and receipt.
    async fn host_grant(
        &self,
        _revision: &Revision,
        _receipt: &TemplateReference,
    ) -> Result<HostGrant, RecordError> {
        Err(RecordError::Denied)
    }
    /// Bind a verified image to unchanged inputs. An identical repeat succeeds. A
    /// different winner is stale. This operation never selects traffic.
    async fn commit_template(
        &self,
        _expected: PublicationCondition,
        _reference: TemplateReference,
    ) -> Result<(), RecordError> {
        Err(RecordError::Denied)
    }
}
