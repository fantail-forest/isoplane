use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use isoplane_abi::host::RouteTarget;
use parking_lot::RwLock;

/// Resolves a request using host-owned application identity.
pub trait RouteResolver: Send + Sync + 'static {
    /// Returns the application selected for this request, or no route.
    fn resolve(&self, host: &str, path: &str) -> Option<Arc<PublishedRoute>>;
    /// Changes whenever the route selection changes.
    fn generation(&self) -> u64;
}

/// Invalid or ambiguous operator routing configuration.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RouteError {
    /// A configured host is not a hostname or bracketed IP address.
    #[error("invalid host `{0}`; supply a hostname without a scheme, path or port")]
    InvalidHost(String),
    /// Two applications cannot own the same expected Host.
    #[error("host `{host}` belongs to both `{first}` and `{second}`")]
    DuplicateHost {
        host: String,
        first: String,
        second: String,
    },
    /// Routing requires explicit application and owner attribution.
    #[error("a route requires nonempty application, owner and deployment identities and at least one host")]
    Identity,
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
    let authority: hyper::http::uri::Authority = value.parse().ok()?;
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

/// Validates a configured host and returns its normalized matching key.
pub fn configured_host(value: &str) -> Result<String, RouteError> {
    let normalized = hostname(value).ok_or_else(|| RouteError::InvalidHost(value.to_owned()))?;
    if normalized != value.to_ascii_lowercase() {
        return Err(RouteError::InvalidHost(value.to_owned()));
    }
    Ok(normalized)
}

/// A route and the registration retained by every request admitted to it.
pub struct PublishedRoute {
    target: RouteTarget,
    _registration: Option<Box<dyn Send + Sync>>,
    previous: std::sync::Weak<PublishedRoute>,
}

impl PublishedRoute {
    /// Previous selection while requests still hold it.
    pub fn draining(&self) -> Option<String> {
        self.previous.upgrade().map(|route| route.version.clone())
    }

    /// Pins the execution registration until the last routed exchange ends.
    pub fn registered(target: RouteTarget, registration: impl Send + Sync + 'static) -> Self {
        Self {
            target,
            _registration: Some(Box::new(registration)),
            previous: Default::default(),
        }
    }
}

impl From<RouteTarget> for PublishedRoute {
    fn from(target: RouteTarget) -> Self {
        Self {
            target,
            _registration: None,
            previous: Default::default(),
        }
    }
}

impl std::ops::Deref for PublishedRoute {
    type Target = RouteTarget;
    fn deref(&self) -> &RouteTarget {
        &self.target
    }
}

#[derive(Clone, Default)]
struct Table {
    hosts: HashMap<String, Arc<PublishedRoute>>,
}

/// An immutable routing snapshot replaced atomically when an application is installed.
#[derive(Default)]
pub struct LocalRouteTable {
    writer: parking_lot::Mutex<()>,
    table: RwLock<Arc<Table>>,
    generation: AtomicU64,
}

impl LocalRouteTable {
    /// Creates an empty table with no fallback application.
    pub fn new() -> Self {
        Self::default()
    }

    /// Releases the listener's registrations after admission has stopped.
    pub fn clear(&self) {
        let _writer = self.writer.lock();
        let previous = std::mem::take(&mut *self.table.write());
        drop(previous);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Installs one complete application route selection, replacing its previous selection.
    pub fn insert(&self, target: RouteTarget, hosts: &[String]) -> Result<(), RouteError> {
        self.publish(target.into(), hosts, || Ok(())).map(|_| ())
    }

    /// Validates the replacement before committing it. Readers keep using the
    /// previous snapshot while the publisher makes the selection durable.
    pub fn publish<E: From<RouteError>>(
        &self,
        mut target: PublishedRoute,
        hosts: &[String],
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        if target.app.trim().is_empty()
            || target.tenant.trim().is_empty()
            || target.version.trim().is_empty()
            || hosts.is_empty()
        {
            return Err(RouteError::Identity.into());
        }
        let hosts: Vec<_> = hosts
            .iter()
            .map(|host| configured_host(host))
            .collect::<Result<_, _>>()?;
        let _writer = self.writer.lock();
        let mut table = (**self.table.read()).clone();
        for host in &hosts {
            if let Some(other) = table
                .hosts
                .get(host)
                .filter(|other| other.app != target.app)
            {
                return Err(RouteError::DuplicateHost {
                    host: host.clone(),
                    first: other.app.clone(),
                    second: target.app.clone(),
                }
                .into());
            }
        }
        target.previous = table
            .hosts
            .values()
            .find(|old| old.app == target.app)
            .map(Arc::downgrade)
            .unwrap_or_default();
        let target = Arc::new(target);
        table.hosts.retain(|_, old| old.app != target.app);
        for host in hosts {
            table.hosts.insert(host, target.clone());
        }
        commit()?;
        let previous = std::mem::replace(&mut *self.table.write(), Arc::new(table));
        drop(previous);
        self.generation.fetch_add(1, Ordering::Release);
        Ok(target.draining())
    }
}

impl RouteResolver for LocalRouteTable {
    fn resolve(&self, host: &str, _path: &str) -> Option<Arc<PublishedRoute>> {
        self.table.read().hosts.get(&hostname(host)?).cloned()
    }
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

impl<T: RouteResolver + ?Sized> RouteResolver for Arc<T> {
    fn resolve(&self, host: &str, path: &str) -> Option<Arc<PublishedRoute>> {
        (**self).resolve(host, path)
    }
    fn generation(&self) -> u64 {
        (**self).generation()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_abi::host::CodeTier;

    fn target(app: &str, version: &str) -> RouteTarget {
        RouteTarget {
            app: app.into(),
            tenant: "owner".into(),
            version: version.into(),
            tier: CodeTier::Fast,
        }
    }

    #[test]
    fn exact_hosts_route_to_independent_apps_and_accept_optional_ports() {
        let table = LocalRouteTable::new();
        table
            .insert(target("one", "a"), &["ONE.example".into(), "[::1]".into()])
            .unwrap();
        table
            .insert(target("two", "b"), &["two.example".into()])
            .unwrap();
        assert_eq!(
            table.resolve("one.example:8080", "/any").unwrap().app,
            "one"
        );
        assert_eq!(table.resolve("[::1]:8080", "/").unwrap().app, "one");
        assert_eq!(table.resolve("two.example", "*").unwrap().app, "two");
        for host in [
            "",
            "other.example",
            "one.example:invalid",
            "user@one.example",
            "https://one.example",
        ] {
            assert!(
                table.resolve(host, "/").is_none(),
                "invalid or unknown host {host} must not route"
            );
        }
    }

    #[test]
    fn duplicate_host_refusal_preserves_the_complete_previous_table() {
        let table = LocalRouteTable::new();
        table
            .insert(target("one", "a"), &["one.example".into()])
            .unwrap();
        assert!(matches!(
            table.insert(target("two", "b"), &["ONE.example".into()]),
            Err(RouteError::DuplicateHost { .. })
        ));
        assert_eq!(table.resolve("one.example", "/").unwrap().app, "one");
        table
            .insert(target("one", "c"), &["new.example".into()])
            .unwrap();
        assert!(table.resolve("one.example", "/").is_none());
        assert_eq!(table.resolve("new.example", "/").unwrap().version, "c");
    }
}
