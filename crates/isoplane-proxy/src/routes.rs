use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use isoplane_abi::host::RouteTarget;
use parking_lot::RwLock;

/// Resolves a request using host-owned application identity.
pub trait RouteResolver: Send + Sync + 'static {
    /// Returns the application selected for this request, or no route.
    fn resolve(&self, host: &str, path: &str) -> Option<Arc<PublishedRoute>>;
    /// Number of distinct applications currently routed.
    fn application_count(&self) -> usize;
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
    /// Publishing a new application would exceed the host limit.
    #[error("host application limit {limit} reached")]
    ApplicationLimit { limit: usize },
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

#[derive(Default)]
struct Table {
    hosts: HashMap<String, Arc<PublishedRoute>>,
    // Hostnames held for rollback until the first instance activates.
    previous: HashMap<String, Vec<(String, Arc<PublishedRoute>)>>,
}

/// Host routing updated atomically when an application is installed or rolled back.
#[derive(Default)]
pub struct LocalRouteTable {
    applications: AtomicUsize,
    max_applications: Option<usize>,
    writer: parking_lot::Mutex<()>,
    table: RwLock<Table>,
    generation: AtomicU64,
}

impl LocalRouteTable {
    /// Creates an empty table with no fallback application.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates the daemon's route table with a shared limit across live deployments.
    pub fn with_application_limit(max_applications: usize) -> Self {
        Self {
            max_applications: Some(max_applications),
            ..Self::default()
        }
    }

    /// Releases the listener's registrations after admission has stopped.
    pub fn clear(&self) {
        let _writer = self.writer.lock();
        let previous = std::mem::take(&mut *self.table.write());
        self.applications.store(0, Ordering::Release);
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
        target: PublishedRoute,
        hosts: &[String],
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        self.replace(target, hosts, false, |_| commit())
    }

    /// Routes new requests to a candidate while retaining its predecessor for rollback.
    pub fn stage<E: From<RouteError>>(
        &self,
        target: PublishedRoute,
        hosts: &[String],
        drain: impl FnOnce(Option<&PublishedRoute>) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        self.replace(target, hosts, true, drain)
    }

    fn replace<E: From<RouteError>>(
        &self,
        mut target: PublishedRoute,
        hosts: &[String],
        pending: bool,
        prepare: impl FnOnce(Option<&PublishedRoute>) -> Result<(), E>,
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
        let table = self.table.read();
        for host in &hosts {
            if let Some(other) = table
                .hosts
                .get(host)
                .or_else(|| {
                    table
                        .previous
                        .values()
                        .flatten()
                        .find(|(name, _)| name == host)
                        .map(|(_, route)| route)
                })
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
        let current = table.hosts.values().find(|route| route.app == target.app);
        let is_new = current.is_none();
        if let Some(limit) = self.max_applications {
            if is_new && self.application_count() >= limit {
                return Err(RouteError::ApplicationLimit { limit }.into());
            }
        }
        prepare(current.map(Arc::as_ref))?;
        drop(table);
        let mut table = self.table.write();
        let old: Vec<_> = table
            .hosts
            .extract_if(|_, route| route.app == target.app)
            .collect();
        let draining = old.first().and_then(|(_, route)| {
            (Arc::strong_count(route) > old.len()).then(|| route.version.clone())
        });
        target.previous = old
            .first()
            .map(|(_, route)| Arc::downgrade(route))
            .unwrap_or_default();
        if pending {
            table.previous.entry(target.app.clone()).or_insert(old);
        } else {
            table.previous.remove(&target.app);
        }
        let target = Arc::new(target);
        for host in hosts {
            table.hosts.insert(host, target.clone());
        }
        self.generation.fetch_add(1, Ordering::Release);
        if is_new {
            self.applications.fetch_add(1, Ordering::Release);
        }
        Ok(draining)
    }

    /// Confirms a staged version or restores its predecessor, including its exact hostnames.
    /// A superseded candidate cannot select itself or roll back a newer deployment.
    pub fn finish<E>(
        &self,
        app: &str,
        version: &str,
        commit: impl FnOnce() -> Result<(), E>,
        resume: impl FnOnce(&PublishedRoute),
    ) -> Option<Result<(), E>> {
        let _writer = self.writer.lock();
        let table = self.table.read();
        if !table.previous.contains_key(app)
            || !table
                .hosts
                .values()
                .any(|route| route.app == app && route.version == version)
        {
            return None;
        }
        drop(table);
        let result = commit();
        let mut table = self.table.write();
        let previous = table
            .previous
            .remove(app)
            .expect("staged under writer lock");
        if result.is_err() {
            if let Some((_, old)) = previous.first() {
                resume(old);
            } else {
                self.applications.fetch_sub(1, Ordering::Release);
            }
            table.hosts.retain(|_, route| route.app != app);
            table.hosts.extend(previous);
            self.generation.fetch_add(1, Ordering::Release);
        }
        Some(result)
    }

    /// Whether this application's first activation is still pending.
    pub fn is_pending(&self, app: &str) -> bool {
        self.table.read().previous.contains_key(app)
    }
}

impl RouteResolver for LocalRouteTable {
    fn resolve(&self, host: &str, _path: &str) -> Option<Arc<PublishedRoute>> {
        self.table.read().hosts.get(&hostname(host)?).cloned()
    }
    fn application_count(&self) -> usize {
        self.applications.load(Ordering::Acquire)
    }
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

impl<T: RouteResolver + ?Sized> RouteResolver for Arc<T> {
    fn resolve(&self, host: &str, path: &str) -> Option<Arc<PublishedRoute>> {
        (**self).resolve(host, path)
    }
    fn application_count(&self) -> usize {
        (**self).application_count()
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
    fn staged_applications_count_once_until_their_last_route_is_rolled_back() {
        let table = LocalRouteTable::with_application_limit(1);
        let hosts = vec!["a.example".into(), "other.example".into()];
        table
            .stage(target("a", "1").into(), &hosts, |_| Ok::<_, RouteError>(()))
            .unwrap();
        assert_eq!(
            table.insert(target("b", "1"), &["b.example".into()]),
            Err(RouteError::ApplicationLimit { limit: 1 })
        );
        table
            .stage(target("a", "2").into(), &hosts, |_| Ok::<_, RouteError>(()))
            .unwrap();
        assert_eq!(table.finish("a", "2", || Err(()), |_| {}), Some(Err(())));
        table
            .insert(target("b", "1"), &["b.example".into()])
            .unwrap();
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
    fn failed_first_activation_restores_the_last_selected_routes() {
        let table = LocalRouteTable::new();
        table
            .insert(target("app", "old"), &["old.example".into()])
            .unwrap();
        for candidate in ["first", "second"] {
            table
                .stage(
                    target("app", candidate).into(),
                    &["new.example".into()],
                    |_| Ok::<_, RouteError>(()),
                )
                .unwrap();
        }
        assert!(table
            .insert(target("other", "v1"), &["old.example".into()])
            .is_err());
        assert!(table
            .finish("app", "first", || Ok::<_, ()>(()), |_| {})
            .is_none());
        let result = table.finish(
            "app",
            "second",
            || Err("activation failed"),
            |old| assert_eq!(old.version, "old"),
        );
        assert_eq!(result, Some(Err("activation failed")));
        assert_eq!(table.resolve("old.example", "/").unwrap().version, "old");
        assert!(table.resolve("new.example", "/").is_none());
        assert!(!table.is_pending("app"));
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
