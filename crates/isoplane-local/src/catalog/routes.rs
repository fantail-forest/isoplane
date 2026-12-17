use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use isoplane_contracts::identity::LocalTarget;
use parking_lot::RwLock;

use isoplane_contracts::identity::{InvocationTarget, RegistrationId};
use isoplane_providers::application_metadata_source::RouteKey;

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

/// Normalize one host from an installation request or the server configuration.
pub fn configured_host(value: &str) -> Result<String, RouteError> {
    RouteKey::configured(value).ok_or_else(|| RouteError::InvalidHost(value.to_owned()))
}

/// A route and the registration retained by every request admitted to it.
pub struct PublishedRoute {
    target: LocalTarget,
    _registration: Option<Box<dyn Send + Sync>>,
    previous: std::sync::Weak<PublishedRoute>,
}

impl PublishedRoute {
    /// Previous selection while requests still hold it.
    pub fn draining(&self) -> Option<String> {
        self.previous.upgrade().map(|route| route.version.clone())
    }

    /// Pins the execution registration until the last routed exchange ends.
    pub fn registered(target: LocalTarget, registration: impl Send + Sync + 'static) -> Self {
        Self {
            target,
            _registration: Some(Box::new(registration)),
            previous: Default::default(),
        }
    }
}

impl From<LocalTarget> for PublishedRoute {
    fn from(target: LocalTarget) -> Self {
        Self {
            target,
            _registration: None,
            previous: Default::default(),
        }
    }
}

impl std::ops::Deref for PublishedRoute {
    type Target = LocalTarget;
    fn deref(&self) -> &LocalTarget {
        &self.target
    }
}

#[derive(Default)]
struct Selections {
    applications: usize,
    hosts: HashMap<String, Arc<PublishedRoute>>,
    // Reserve the complete confirmed host set until first activation settles.
    previous: HashMap<String, Vec<(String, Arc<PublishedRoute>)>>,
}

/// Only this owner decides which registrations may issue new dispatch rights.
#[derive(Default)]
pub(super) struct RouteTable {
    max_applications: Option<usize>,
    writer: parking_lot::Mutex<()>,
    table: RwLock<Selections>,
    generation: AtomicU64,
}

impl RouteTable {
    pub(super) fn lookup(&self, key: &RouteKey) -> Option<InvocationTarget> {
        let table = self.table.read();
        let route = table.hosts.get(key.host()?)?;
        route.target.pin(route.clone())
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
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
            if is_new && table.applications >= limit {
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
            table.applications += 1;
        }
        Ok(draining)
    }

    /// Confirms a staged version or restores its predecessor, including its exact hostnames.
    /// A superseded candidate cannot select itself or roll back a newer deployment.
    pub fn finish<E>(
        &self,
        app: &str,
        id: RegistrationId,
        commit: impl FnOnce() -> Result<(), E>,
        resume: impl FnOnce(&PublishedRoute),
    ) -> Option<Result<(), E>> {
        let _writer = self.writer.lock();
        let table = self.table.read();
        if !table.previous.contains_key(app)
            || !table
                .hosts
                .values()
                .any(|route| route.app == app && route.registration == id)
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
                table.applications -= 1;
            }
            table.hosts.retain(|_, route| route.app != app);
            table.hosts.extend(previous);
            self.generation.fetch_add(1, Ordering::Release);
        }
        Some(result)
    }
}

/// Control capability for staging a selection. This handle never crosses into ingress.
#[derive(Default)]
pub struct RoutePublication {
    routes: Arc<RouteTable>,
}

impl RoutePublication {
    pub fn new() -> Self {
        Self::default()
    }

    /// Share the configured limit across confirmed and provisional selections.
    pub fn with_application_limit(limit: usize) -> Self {
        Self {
            routes: Arc::new(RouteTable {
                max_applications: Some(limit),
                ..Default::default()
            }),
        }
    }

    /// Give ingress the ability to issue a pin, with no publication authority.
    pub fn catalog(&self) -> Arc<super::LocalApplicationCatalog> {
        Arc::new(super::LocalApplicationCatalog::installed(
            self.routes.clone(),
        ))
    }

    /// Release registrations after stopping ingress. Already issued pins own their backing.
    pub fn clear(&self) {
        let _writer = self.routes.writer.lock();
        let previous = std::mem::take(&mut *self.routes.table.write());
        self.routes.generation.fetch_add(1, Ordering::Release);
        drop(previous);
    }

    /// Establish a complete selection, for a host with no first-use decision.
    pub fn insert(&self, target: LocalTarget, hosts: &[String]) -> Result<(), RouteError> {
        self.publish(target.into(), hosts, || Ok(())).map(drop)
    }

    /// Install an already confirmed revision during startup.
    pub fn publish<E: From<RouteError>>(
        &self,
        target: PublishedRoute,
        hosts: &[String],
        commit: impl FnOnce() -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        self.routes.replace(target, hosts, false, |_| commit())
    }

    /// Stage all hosts together and acquire the previous registration's reuse hold.
    pub fn stage<E: From<RouteError>>(
        &self,
        target: PublishedRoute,
        hosts: &[String],
        drain: impl FnOnce(Option<&PublishedRoute>) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        self.routes.replace(target, hosts, true, drain)
    }

    /// Confirm the exact staged registration, or roll back to its predecessor.
    pub fn finish<E>(
        &self,
        app: &str,
        id: RegistrationId,
        commit: impl FnOnce() -> Result<(), E>,
        resume: impl FnOnce(&PublishedRoute),
    ) -> Option<Result<(), E>> {
        self.routes.finish(app, id, commit, resume)
    }

    /// Inspect the selected registration while handling a repeated command.
    pub fn published(&self, host: &str) -> Option<Arc<PublishedRoute>> {
        self.routes
            .table
            .read()
            .hosts
            .get(RouteKey::authority(host).host()?)
            .cloned()
    }

    /// A staged registration can receive traffic before the durable write.
    pub fn is_pending(&self, app: &str) -> bool {
        self.routes.table.read().previous.contains_key(app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_contracts::identity::CodeTier;

    fn target(app: &str, version: &str) -> LocalTarget {
        isoplane_contracts::identity::RegistrationAuthority::issue()
            .unwrap()
            .publish(
                "owner".into(),
                isoplane_contracts::identity::Revision::new(app, version),
                CodeTier::Fast,
                || Some(std::sync::Arc::new(())),
            )
    }

    #[test]
    fn staged_applications_count_once_until_their_last_route_is_rolled_back() {
        let table = RoutePublication::with_application_limit(1);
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
        assert_eq!(
            table.finish(
                "a",
                table.published("a.example").unwrap().registration,
                || Err(()),
                |_| {}
            ),
            Some(Err(()))
        );
        table
            .insert(target("b", "1"), &["b.example".into()])
            .unwrap();
    }

    #[test]
    fn exact_hosts_route_to_independent_apps_and_accept_optional_ports() {
        let table = RoutePublication::new();
        table
            .insert(target("one", "a"), &["ONE.example".into(), "[::1]".into()])
            .unwrap();
        table
            .insert(target("two", "b"), &["two.example".into()])
            .unwrap();
        assert_eq!(table.published("one.example:8080").unwrap().app, "one");
        assert_eq!(table.published("[::1]:8080").unwrap().app, "one");
        assert_eq!(table.published("two.example").unwrap().app, "two");
        for host in [
            "",
            "other.example",
            "one.example:invalid",
            "user@one.example",
            "https://one.example",
        ] {
            assert!(
                table.published(host).is_none(),
                "invalid or unknown host {host} must not route"
            );
        }
    }

    #[test]
    fn failed_first_activation_restores_the_last_selected_routes() {
        let table = RoutePublication::new();
        table
            .insert(target("app", "old"), &["old.example".into()])
            .unwrap();
        let mut staged = vec![];
        for candidate in ["first", "second"] {
            let revision = target("app", candidate);
            staged.push(revision.registration);
            table
                .stage(revision.into(), &["new.example".into()], |_| {
                    Ok::<_, RouteError>(())
                })
                .unwrap();
        }
        assert!(table
            .insert(target("other", "v1"), &["old.example".into()])
            .is_err());
        assert!(table
            .finish("app", staged[0], || Ok::<_, ()>(()), |_| {})
            .is_none());
        let result = table.finish(
            "app",
            staged[1],
            || Err("activation failed"),
            |old| assert_eq!(old.version, "old"),
        );
        assert_eq!(result, Some(Err("activation failed")));
        assert_eq!(table.published("old.example").unwrap().version, "old");
        assert!(table.published("new.example").is_none());
        assert!(!table.is_pending("app"));
    }

    #[test]
    fn duplicate_host_refusal_preserves_the_complete_previous_table() {
        let table = RoutePublication::new();
        table
            .insert(target("one", "a"), &["one.example".into()])
            .unwrap();
        assert!(matches!(
            table.insert(target("two", "b"), &["ONE.example".into()]),
            Err(RouteError::DuplicateHost { .. })
        ));
        assert_eq!(table.published("one.example").unwrap().app, "one");
        table
            .insert(target("one", "c"), &["new.example".into()])
            .unwrap();
        assert!(table.published("one.example").is_none());
        assert_eq!(table.published("new.example").unwrap().version, "c");
    }

    #[test]
    fn a_late_decision_cannot_select_another_registration_of_the_same_version() {
        let routes = RoutePublication::new();
        let mut staged = vec![];
        for version in ["one", "two", "one"] {
            let candidate = target("a", version);
            staged.push(candidate.registration);
            routes
                .stage(candidate.into(), &["a.test".into()], |_| {
                    Ok::<_, RouteError>(())
                })
                .unwrap();
        }
        assert_eq!(
            routes.finish("a", staged[0], || Ok::<_, ()>(()), |_| {}),
            None
        );
        assert!(routes.is_pending("a"));
        assert_eq!(
            routes.finish("a", staged[2], || Ok::<_, ()>(()), |_| {}),
            Some(Ok(()))
        );
        assert!(!routes.is_pending("a"));
    }

    #[test]
    fn replacement_allows_dispatched_work_and_delivery_to_release_the_old_selection_independently()
    {
        use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
        let routes = RoutePublication::new();
        let catalog = routes.catalog();
        let key = RouteKey::authority("a.test");
        let hosts = ["a.test".to_string()];
        let lease = Arc::new(());
        let old = PublishedRoute::registered(target("a", "old"), lease.clone());
        routes
            .publish(old, &hosts, || Ok::<_, RouteError>(()))
            .unwrap();
        let pending = catalog.resolve(&key).unwrap();
        routes.insert(target("a", "new"), &hosts).unwrap();
        let delivery = pending.retain();
        assert_eq!(pending.version(), "old");
        assert_eq!(catalog.resolve(&key).unwrap().version(), "new");
        drop(pending);
        assert_eq!(Arc::strong_count(&lease), 2);
        drop(delivery);
        assert_eq!(Arc::strong_count(&lease), 1);
    }
}
