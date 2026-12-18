use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use isoplane_contracts::identity::RegistrationTarget;
use parking_lot::RwLock;

use isoplane_contracts::identity::{DeploymentId, InvocationTarget, RegistrationId};
use isoplane_providers::application_metadata_source::{
    ApplicationMetadataSource, LookupError, RouteKey,
};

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
    #[error("stale route registration")]
    Stale,
    #[error("route publication closed")]
    Closed,
}

/// Normalize one host from an installation request or the server configuration.
fn configured_host(value: &str) -> Result<String, RouteError> {
    RouteKey::configured(value).ok_or_else(|| RouteError::InvalidHost(value.to_owned()))
}

use isoplane_contracts::lifecycle::{ReuseHold, RevisionRegistration, SelectionDecision};
#[cfg(unix)]
pub(super) mod publication;

struct PublishedRoute {
    binding: Binding,
    previous: std::sync::Weak<PublishedRoute>,
}

enum Binding {
    #[cfg(unix)]
    Installed(Box<publication::RegisteredRoute>),
    #[cfg(any(test, feature = "test-util"))]
    Fixture(Box<RegistrationTarget>),
}

#[cfg(any(test, feature = "test-util"))]
impl From<RegistrationTarget> for PublishedRoute {
    fn from(target: RegistrationTarget) -> Self {
        Self {
            binding: Binding::Fixture(Box::new(target)),
            previous: Default::default(),
        }
    }
}

impl PublishedRoute {
    fn target(&self) -> &RegistrationTarget {
        match &self.binding {
            #[cfg(unix)]
            Binding::Installed(route) => route.target(),
            #[cfg(any(test, feature = "test-util"))]
            Binding::Fixture(target) => target,
        }
    }

    fn revision(&self) -> &isoplane_contracts::identity::Revision {
        self.target().revision()
    }

    fn registration(&self) -> Option<&RevisionRegistration> {
        match &self.binding {
            #[cfg(unix)]
            Binding::Installed(route) => Some(route.registration()),
            #[cfg(any(test, feature = "test-util"))]
            Binding::Fixture(_) => None,
        }
    }

    fn retire(&self) {
        if let Some(registration) = self.registration() {
            registration.retire();
        }
    }
}

type HostSet = Vec<(String, Arc<PublishedRoute>)>;

/// Keep every confirmed hostname reserved for rollback. Only this
/// predecessor can have reuse suspended across multiple pending revisions.
struct Rollback {
    hosts: HostSet,
    hold: Option<ReuseHold>,
}

#[derive(Default)]
struct Selections {
    applications: usize,
    hosts: HashMap<String, Arc<PublishedRoute>>,
    previous: HashMap<String, Rollback>,
}

impl Selections {
    fn current(&self, app: &str) -> Option<&Arc<PublishedRoute>> {
        self.hosts
            .values()
            .find(|route| route.revision().app == app)
    }

    fn remove(&mut self, app: &str) -> HostSet {
        self.hosts
            .extract_if(|_, route| route.revision().app == app)
            .collect()
    }

    fn check(&self, hosts: &[String], app: &str, max: Option<usize>) -> Result<(), RouteError> {
        for host in hosts {
            let other = self.hosts.get(host).or_else(|| {
                self.previous
                    .values()
                    .flat_map(|previous| &previous.hosts)
                    .find(|(name, _)| name == host)
                    .map(|(_, route)| route)
            });
            if let Some(other) = other.filter(|other| other.revision().app != app) {
                return Err(RouteError::DuplicateHost {
                    host: host.clone(),
                    first: other.revision().app.clone(),
                    second: app.to_owned(),
                });
            }
        }
        if let Some(limit) = max {
            if self.applications >= limit && self.current(app).is_none() {
                return Err(RouteError::ApplicationLimit { limit });
            }
        }
        Ok(())
    }
}

/// Writers serialize control commands and durable decisions. Route lookup
/// takes only a short read lock, including acquisition of its dispatch pin.
#[derive(Default)]
pub(super) struct RouteTable {
    max_applications: Option<usize>,
    writer: parking_lot::Mutex<Writer>,
    table: RwLock<Selections>,
    generation: AtomicU64,
    #[cfg(unix)]
    installation: Option<publication::Installation>,
}

#[derive(Default)]
struct Writer {
    starting: bool,
    closed: bool,
}

fn normalized(hosts: &[String]) -> Result<Vec<String>, RouteError> {
    if hosts.is_empty() {
        return Err(RouteError::Identity);
    }
    let mut unique = std::collections::HashSet::with_capacity(hosts.len());
    hosts
        .iter()
        .map(|name| {
            let key = configured_host(name)?;
            if !unique.insert(key.clone()) {
                return Err(RouteError::InvalidHost(name.clone()));
            }
            Ok(key)
        })
        .collect()
}

impl RouteTable {
    pub(super) fn resolve(&self, key: &RouteKey) -> Result<InvocationTarget, LookupError> {
        let table = self.table.read();
        let host = key.host().ok_or(LookupError::Unknown)?;
        let route = table.hosts.get(host).ok_or(LookupError::Unknown)?;
        route
            .target()
            .pin(route.clone())
            .ok_or(LookupError::Unavailable)
    }
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Serialize checks, publication encoding and the switch as one
    /// assignment. Lookups never wait for the writer to encode a receipt.
    fn assign(
        &self,
        target: &RegistrationTarget,
        hosts: Vec<String>,
    ) -> Result<Assignment<'_>, RouteError> {
        if target.revision().app.trim().is_empty()
            || target.tenant().trim().is_empty()
            || target.revision().version.as_str().trim().is_empty()
        {
            return Err(RouteError::Identity);
        }
        let writer = self.writer.lock();
        if writer.closed || writer.starting {
            return Err(RouteError::Closed);
        }
        self.table
            .read()
            .check(&hosts, &target.revision().app, self.max_applications)?;
        Ok(Assignment {
            routes: self,
            _writer: writer,
            generation: target.id(),
            hosts,
        })
    }

    #[cfg(any(test, feature = "test-util"))]
    fn replace(
        &self,
        candidate: PublishedRoute,
        hosts: Vec<String>,
        pending: bool,
    ) -> Result<Option<DeploymentId>, RouteError> {
        let app = candidate.revision().app.clone();
        let id = candidate.target().id();
        let draining = self.assign(candidate.target(), hosts)?.install(candidate)?;
        if !pending {
            self.finish(&app, id, || SelectionDecision::Selected)
                .ok_or(RouteError::Stale)?;
        }
        Ok(draining)
    }

    #[cfg(any(test, feature = "test-util"))]
    fn finish(
        &self,
        app: &str,
        id: RegistrationId,
        commit: impl FnOnce() -> SelectionDecision,
    ) -> Option<SelectionDecision> {
        self.decide(app, id, commit, |_| {})
    }

    /// No lock is held while awaiting first use. Only the current candidate
    /// can run the commit, and readers never wait on the disk flush.
    fn decide(
        &self,
        app: &str,
        id: RegistrationId,
        commit: impl FnOnce() -> SelectionDecision,
        acknowledge: impl FnOnce(SelectionDecision),
    ) -> Option<SelectionDecision> {
        let writer = self.writer.lock();
        let table = self.table.read();
        if writer.closed
            || !table.previous.contains_key(app)
            || !table
                .current(app)
                .is_some_and(|current| current.target().id() == id)
        {
            return None;
        }
        drop(table);
        let decision = commit();
        let mut table = self.table.write();
        let previous = table
            .previous
            .remove(app)
            .expect("staged under the writer lock");
        let mut rejected = None;
        if decision == SelectionDecision::Rejected {
            if previous.hosts.is_empty() {
                table.applications -= 1;
            }
            rejected = Some(table.remove(app));
            table.hosts.extend(previous.hosts);
            self.generation.fetch_add(1, Ordering::Release);
        }
        drop(table);
        if let Some(hold) = previous.hold {
            hold.resolve(decision);
        }
        if let Some((_, candidate)) = rejected.as_ref().and_then(|routes| routes.first()) {
            candidate.retire();
        }
        acknowledge(decision);
        Some(decision)
    }

    #[cfg(unix)]
    fn close(&self) {
        let mut writer = self.writer.lock();
        writer.closed = true;
        let previous = std::mem::take(&mut *self.table.write());
        self.generation.fetch_add(1, Ordering::Release);
        drop(writer);
        for route in previous.hosts.values() {
            route.retire();
        }
        for previous in previous.previous.values() {
            if let Some((_, route)) = previous.hosts.first() {
                route.retire();
            }
        }
    }
}

struct Assignment<'a> {
    routes: &'a RouteTable,
    _writer: parking_lot::MutexGuard<'a, Writer>,
    generation: RegistrationId,
    hosts: Vec<String>,
}

impl Assignment<'_> {
    fn install(self, mut candidate: PublishedRoute) -> Result<Option<DeploymentId>, RouteError> {
        if candidate.target().id() != self.generation {
            return Err(RouteError::Stale);
        }
        let table = self.routes.table.read();
        let app = candidate.revision().app.clone();
        let is_new = table.current(&app).is_none();
        let predecessor = match table.previous.get(&app) {
            Some(rollback) => rollback.hosts.first().map(|(_, previous)| previous),
            None => table.current(&app),
        };
        let hold = predecessor
            .and_then(|old| old.registration())
            .map(|binding| binding.hold_reuse(self.generation))
            .transpose()
            .map_err(|_| RouteError::Stale)?;
        candidate.previous = predecessor.map(Arc::downgrade).unwrap_or_default();
        drop(table);

        let mut table = self.routes.table.write();
        let mut old = table.remove(&app);
        let retained = table.previous.get(&app).map_or(&old, |r| &r.hosts);
        let draining = retained.first().and_then(|(_, route)| {
            (Arc::strong_count(route) > retained.len()).then(|| route.revision().version.clone())
        });
        if let Some(previous) = table.previous.get_mut(&app) {
            previous.hold = hold;
        } else {
            table.previous.insert(
                app,
                Rollback {
                    hosts: std::mem::take(&mut old),
                    hold,
                },
            );
        }
        let route = Arc::new(candidate);
        for host in self.hosts {
            table.hosts.insert(host, route.clone());
        }
        if is_new {
            table.applications += 1;
        }
        self.routes.generation.fetch_add(1, Ordering::Release);
        drop(table);
        // Only an unconfirmed candidate can be superseded here. The
        // confirmed predecessor remains reserved until the decision.
        if let Some((_, old)) = old.first() {
            old.retire();
        }
        Ok(draining)
    }
}

/// Control capability. Ingress receives only the read catalog.
#[cfg_attr(any(test, feature = "test-util"), derive(Default))]
pub struct RoutePublication {
    routes: Arc<RouteTable>,
}

impl RoutePublication {
    #[cfg(any(test, feature = "test-util"))]
    pub fn new() -> Self {
        Self::default()
    }
    #[cfg(test)]
    pub fn with_application_limit(limit: usize) -> Self {
        Self {
            routes: Arc::new(RouteTable {
                max_applications: Some(limit),
                ..Default::default()
            }),
        }
    }
    pub fn catalog(&self) -> Arc<dyn ApplicationMetadataSource> {
        Arc::new(super::LocalApplicationCatalog::installed(
            self.routes.clone(),
        ))
    }

    /// Bind an already available target in a test listener.
    #[cfg(any(test, feature = "test-util"))]
    pub fn insert(&self, target: RegistrationTarget, hosts: &[String]) -> Result<(), RouteError> {
        self.routes
            .replace(target.into(), normalized(hosts)?, false)
            .map(drop)
    }

    #[cfg(test)]
    fn published(&self, host: &str) -> Option<Arc<PublishedRoute>> {
        self.routes
            .table
            .read()
            .hosts
            .get(RouteKey::authority(host).host()?)
            .cloned()
    }
    #[cfg(test)]
    fn is_pending(&self, app: &str) -> bool {
        self.routes.table.read().previous.contains_key(app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isoplane_contracts::identity::CodeTier;

    fn target(app: &str, version: &str) -> RegistrationTarget {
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
            .routes
            .replace(target("a", "1").into(), normalized(&hosts).unwrap(), true)
            .unwrap();
        assert_eq!(
            table.insert(target("b", "1"), &["b.example".into()]),
            Err(RouteError::ApplicationLimit { limit: 1 })
        );
        table
            .routes
            .replace(target("a", "2").into(), normalized(&hosts).unwrap(), true)
            .unwrap();
        assert_eq!(
            table.routes.finish(
                "a",
                table.published("a.example").unwrap().target().id(),
                || SelectionDecision::Rejected
            ),
            Some(SelectionDecision::Rejected)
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
        assert_eq!(
            table.published("one.example:8080").unwrap().revision().app,
            "one"
        );
        assert_eq!(table.published("[::1]:8080").unwrap().revision().app, "one");
        assert_eq!(
            table.published("two.example").unwrap().revision().app,
            "two"
        );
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
            staged.push(revision.id());
            table
                .routes
                .replace(
                    revision.into(),
                    normalized(&["new.example".into()]).unwrap(),
                    true,
                )
                .unwrap();
        }
        assert!(table
            .insert(target("other", "v1"), &["old.example".into()])
            .is_err());
        assert!(table
            .routes
            .finish("app", staged[0], || panic!("late commit"))
            .is_none());
        let result = table
            .routes
            .finish("app", staged[1], || SelectionDecision::Rejected);
        assert_eq!(result, Some(SelectionDecision::Rejected));
        assert_eq!(
            table
                .published("old.example")
                .unwrap()
                .revision()
                .version
                .as_str(),
            "old"
        );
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
        assert_eq!(
            table.published("one.example").unwrap().revision().app,
            "one"
        );
        table
            .insert(target("one", "c"), &["new.example".into()])
            .unwrap();
        assert!(table.published("one.example").is_none());
        assert_eq!(
            table
                .published("new.example")
                .unwrap()
                .revision()
                .version
                .as_str(),
            "c"
        );
    }

    #[test]
    fn selection_and_acknowledgement_exclude_writers_without_blocking_lookup() {
        let routes = RoutePublication::new();
        let key = RouteKey::authority("app.local");
        routes
            .insert(target("app", "one"), &["app.local".into()])
            .unwrap();
        let candidate = target("app", "two");
        let generation = candidate.id();
        let table = &routes.routes;
        table
            .replace(candidate.into(), vec!["app.local".into()], true)
            .unwrap();
        let check = || {
            assert!(table.writer.try_lock().is_none());
            assert!(table.table.try_read().is_some());
        };
        let decision = table.decide(
            "app",
            generation,
            || {
                check();
                assert_eq!(
                    table.resolve(&key).unwrap().revision().version.as_str(),
                    "two"
                );
                SelectionDecision::Rejected
            },
            |decision| {
                check();
                assert_eq!(decision, SelectionDecision::Rejected);
                assert_eq!(
                    table.resolve(&key).unwrap().revision().version.as_str(),
                    "one"
                );
            },
        );
        assert_eq!(decision, Some(SelectionDecision::Rejected));
        assert!(table.writer.try_lock().is_some());
    }

    #[test]
    fn a_late_decision_cannot_select_another_registration_of_the_same_version() {
        let routes = RoutePublication::new();
        let mut staged = vec![];
        for version in ["one", "two", "one"] {
            let candidate = target("a", version);
            staged.push(candidate.id());
            routes
                .routes
                .replace(
                    candidate.into(),
                    normalized(&["a.test".into()]).unwrap(),
                    true,
                )
                .unwrap();
        }
        assert_eq!(
            routes
                .routes
                .finish("a", staged[0], || panic!("late commit")),
            None
        );
        assert!(routes.is_pending("a"));
        assert_eq!(
            routes
                .routes
                .finish("a", staged[2], || SelectionDecision::Selected),
            Some(SelectionDecision::Selected)
        );
        assert!(!routes.is_pending("a"));
    }

    #[tokio::test]
    async fn an_existing_route_without_a_registration_pin_is_unavailable() {
        let publication = RoutePublication::new();
        let unavailable = isoplane_contracts::identity::RegistrationAuthority::issue()
            .unwrap()
            .publish(
                "owner".into(),
                isoplane_contracts::identity::Revision::new("app", "lost"),
                CodeTier::Fast,
                || None,
            );
        publication
            .insert(unavailable, &["app.local".into()])
            .unwrap();
        let catalog = publication.catalog();
        assert!(matches!(
            catalog.resolve(&RouteKey::authority("unknown.local")).await,
            Err(LookupError::Unknown)
        ));
        assert!(matches!(
            catalog.resolve(&RouteKey::authority("app.local")).await,
            Err(LookupError::Unavailable)
        ));
    }

    #[tokio::test]
    async fn replacement_allows_dispatched_work_and_delivery_to_release_the_old_selection_independently(
    ) {
        let routes = RoutePublication::new();
        let catalog = routes.catalog();
        let key = RouteKey::authority("a.test");
        let hosts = ["a.test".to_string()];
        let lease = Arc::new(());
        let old = isoplane_contracts::identity::RegistrationAuthority::issue()
            .unwrap()
            .publish(
                "owner".into(),
                isoplane_contracts::identity::Revision::new("a", "old"),
                CodeTier::Fast,
                {
                    let lease = Arc::downgrade(&lease);
                    move || Some(lease.upgrade()?)
                },
            );
        routes.insert(old, &hosts).unwrap();
        let pending = catalog.resolve(&key).await.unwrap();
        routes.insert(target("a", "new"), &hosts).unwrap();
        let delivery = pending.retain();
        assert_eq!(pending.revision().version.as_str(), "old");
        assert_eq!(
            catalog
                .resolve(&key)
                .await
                .unwrap()
                .revision()
                .version
                .as_str(),
            "new"
        );
        drop(pending);
        assert_eq!(Arc::strong_count(&lease), 2);
        drop(delivery);
        assert_eq!(Arc::strong_count(&lease), 1);
    }
}
