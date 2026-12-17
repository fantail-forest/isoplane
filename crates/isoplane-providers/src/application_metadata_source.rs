//! Authority to resolve a selector in the caller's routing scope.
use isoplane_contracts::identity::InvocationTarget;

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

/// A scoped source of application metadata. Ingress receives lookup authority only.
pub trait ApplicationMetadataSource: Send + Sync + 'static {
    /// Pin a single revision before waiting for capacity. No settings are returned.
    fn resolve(&self, key: &RouteKey) -> Result<InvocationTarget, LookupError>;
    /// The latest observed change in routing. This value is for diagnostics only.
    fn generation(&self) -> u64;
}

/// Owner identity supplied by the local host.
#[derive(Debug, Clone)]
pub struct PreparationScope {
    /// Opaque identity of this preparation, independent of application routing.
    pub version: isoplane_contracts::identity::DeploymentId,
    /// Established owner associated with application settings and network policy.
    pub tenant: String,
}
