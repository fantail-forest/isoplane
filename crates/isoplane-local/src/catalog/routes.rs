use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use isoplane_contracts::identity::RegistrationTarget;
use parking_lot::RwLock;

use isoplane_contracts::identity::{InvocationTarget, RegistrationId};
use isoplane_providers::application_metadata_source::{LookupError, RouteKey};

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
    target: RegistrationTarget,
    binding: Option<RevisionRegistration>,
    #[cfg(unix)]
    receipt: Option<crate::artifacts::DeploymentReceipt>,
    previous: std::sync::Weak<PublishedRoute>,
}

impl From<RegistrationTarget> for PublishedRoute {
    fn from(target: RegistrationTarget) -> Self {
        Self {
            target,
            binding: None,
            previous: Default::default(),
            #[cfg(unix)]
            receipt: None,
        }
    }
}

impl std::ops::Deref for PublishedRoute {
    type Target = RegistrationTarget;
    fn deref(&self) -> &RegistrationTarget {
        &self.target
    }
}

impl PublishedRoute {
    fn retire(&self) {
        if let Some(registration) = &self.binding {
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
        self.hosts.values().find(|route| route.app == app)
    }

    fn remove(&mut self, app: &str) -> HostSet {
        self.hosts.extract_if(|_, route| route.app == app).collect()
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
            if let Some(other) = other.filter(|other| other.app != app) {
                return Err(RouteError::DuplicateHost {
                    host: host.clone(),
                    first: other.app.clone(),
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
            .target
            .pin(route.clone())
            .ok_or(LookupError::Unavailable)
    }
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Validate all hosts and take the reuse hold before any reader can
    /// observe the candidate. Supersession transfers the existing hold.
    fn replace(
        &self,
        mut target: PublishedRoute,
        hosts: Vec<String>,
        pending: bool,
    ) -> Result<Option<String>, RouteError> {
        if target.app.trim().is_empty()
            || target.tenant.trim().is_empty()
            || target.version.trim().is_empty()
        {
            return Err(RouteError::Identity);
        }
        let writer = self.writer.lock();
        if writer.closed || writer.starting {
            return Err(RouteError::Closed);
        }
        let table = self.table.read();
        table.check(&hosts, &target.app, self.max_applications)?;
        let is_new = table.current(&target.app).is_none();
        let predecessor = match table.previous.get(&target.app) {
            Some(rollback) => rollback.hosts.first().map(|(_, previous)| previous),
            None => table.current(&target.app),
        };
        let hold = if pending {
            predecessor
                .and_then(|old| old.binding.as_ref())
                .map(|binding| binding.hold_reuse(target.registration))
                .transpose()
                .map_err(|_| RouteError::Stale)?
        } else {
            None
        };
        target.previous = predecessor.map(Arc::downgrade).unwrap_or_default();
        drop(table);
        let mut table = self.table.write();
        let mut old = table.remove(&target.app);
        let retained = table.previous.get(&target.app).map_or(&old, |r| &r.hosts);
        let draining = retained.first().and_then(|(_, route)| {
            (Arc::strong_count(route) > retained.len()).then(|| route.version.clone())
        });
        let mut displaced = None;
        if pending {
            if let Some(previous) = table.previous.get_mut(&target.app) {
                previous.hold = hold;
            } else {
                table.previous.insert(
                    target.app.clone(),
                    Rollback {
                        hosts: std::mem::take(&mut old),
                        hold,
                    },
                );
            }
        } else {
            displaced = table.previous.remove(&target.app);
        }
        let route = Arc::new(target);
        for host in hosts {
            table.hosts.insert(host, route.clone());
        }
        if is_new {
            table.applications += 1;
        }
        self.generation.fetch_add(1, Ordering::Release);
        drop(table);
        // Superseded unconfirmed candidates stop immediately, even while
        // queued requests retain the route. Confirmed pins stay dispatchable.
        if let Some((_, old)) = old.first() {
            old.retire();
        }
        if let Some(displaced) = displaced {
            if let Some((_, route)) = displaced.hosts.first() {
                route.retire();
            }
        }
        Ok(draining)
    }

    /// No lock is held while awaiting first use. Only the current candidate
    /// can run the commit, and readers never wait on the disk flush.
    #[cfg(any(unix, test))]
    fn finish(
        &self,
        app: &str,
        id: RegistrationId,
        commit: impl FnOnce() -> SelectionDecision,
    ) -> Option<SelectionDecision> {
        let writer = self.writer.lock();
        let table = self.table.read();
        if writer.closed
            || !table.previous.contains_key(app)
            || !table
                .current(app)
                .is_some_and(|current| current.registration == id)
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
        Some(decision)
    }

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

/// Control capability. Ingress receives only the read catalog.
#[derive(Default)]
pub struct RoutePublication {
    routes: Arc<RouteTable>,
}

impl RoutePublication {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_application_limit(limit: usize) -> Self {
        Self {
            routes: Arc::new(RouteTable {
                max_applications: Some(limit),
                ..Default::default()
            }),
        }
    }
    pub fn catalog(&self) -> Arc<super::LocalApplicationCatalog> {
        Arc::new(super::LocalApplicationCatalog::installed(
            self.routes.clone(),
        ))
    }
    pub fn clear(&self) {
        self.routes.close();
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
                table.published("a.example").unwrap().registration,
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
        use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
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
        use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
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
        assert_eq!(pending.version(), "old");
        assert_eq!(catalog.resolve(&key).await.unwrap().version(), "new");
        drop(pending);
        assert_eq!(Arc::strong_count(&lease), 2);
        drop(delivery);
        assert_eq!(Arc::strong_count(&lease), 1);
    }
}
