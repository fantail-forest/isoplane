//! Selection and rollback. No call to a registration or storage provider
//! needs the lookup lock while waiting for first use or a durable write.
use super::RouteError;
use isoplane_contracts::identity::{
    DeploymentId, InvocationTarget, RegistrationId, RegistrationTarget,
};
use isoplane_contracts::lifecycle::{ReuseHold, RevisionRegistration, SelectionDecision};
use isoplane_providers::application_metadata_source::{LookupError, RouteKey};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[cfg(unix)]
mod activation;
#[cfg(unix)]
mod startup;
#[cfg(unix)]
pub(in crate::catalog) use startup::RestoredSet;
#[cfg(unix)]
pub use startup::StartupGuard;
#[cfg(test)]
mod tests;

struct PublishedRoute {
    binding: Binding,
    previous: std::sync::Weak<PublishedRoute>,
}

enum Binding {
    #[cfg(unix)]
    Installed(Box<activation::RegisteredRoute>),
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

/// One registration backs every alias. The set owns one route pin, regardless
/// of its host count. Only a lookup can add another pin.
struct HostSet {
    names: Vec<Arc<str>>,
    route: Arc<PublishedRoute>,
}

impl HostSet {
    fn new(hosts: Vec<String>, route: PublishedRoute) -> Arc<Self> {
        Arc::new(Self {
            names: hosts.into_iter().map(Arc::from).collect(),
            route: Arc::new(route),
        })
    }

    fn draining(&self) -> Option<DeploymentId> {
        (Arc::strong_count(&self.route) > 1).then(|| self.route.revision().version.clone())
    }
}

/// Lookups use the host index. A change moves the complete set by application
/// without scanning unrelated applications or deriving state from alias counts.
#[derive(Default)]
struct RouteIndex {
    hosts: HashMap<Arc<str>, Arc<HostSet>>,
    applications: HashMap<String, Arc<HostSet>>,
}

impl RouteIndex {
    fn install(&mut self, set: Arc<HostSet>) {
        for name in &set.names {
            self.hosts.insert(name.clone(), set.clone());
        }
        self.applications
            .insert(set.route.revision().app.clone(), set);
    }

    fn remove(&mut self, app: &str) -> Option<Arc<HostSet>> {
        let set = self.applications.remove(app)?;
        for name in &set.names {
            self.hosts.remove(name);
        }
        Some(set)
    }

    #[cfg(unix)]
    fn retire(&self) {
        for set in self.applications.values() {
            set.route.retire();
        }
    }
}

#[derive(Default)]
struct Selections {
    live: RouteIndex,
    rollback: RouteIndex,
    // A first publication also needs a decision but has no predecessor to hold.
    pending: HashMap<String, Option<ReuseHold>>,
}

impl Selections {
    fn predecessor(&self, app: &str) -> Option<&Arc<HostSet>> {
        let confirmed = if self.pending.contains_key(app) {
            &self.rollback
        } else {
            &self.live
        };
        confirmed.applications.get(app)
    }

    fn check(&self, hosts: &[String], app: &str, max: Option<usize>) -> Result<(), RouteError> {
        for host in hosts {
            let key = host.as_str();
            if let Some(other) = self
                .live
                .hosts
                .get(key)
                .or_else(|| self.rollback.hosts.get(key))
            {
                let owner = &other.route.revision().app;
                if owner != app {
                    return Err(RouteError::DuplicateHost {
                        host: host.clone(),
                        first: owner.clone(),
                        second: app.to_owned(),
                    });
                }
            }
        }
        if let Some(limit) = max {
            if self.live.applications.len() >= limit && !self.live.applications.contains_key(app) {
                return Err(RouteError::ApplicationLimit { limit });
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
struct Installation {
    owner: String,
    records: crate::catalog::DeploymentRecords,
    decisions: tokio_util::task::TaskTracker,
}

/// Writers serialize control commands and durable decisions. Route lookup
/// takes only a short read lock, including acquisition of its dispatch pin.
#[derive(Default)]
pub(in crate::catalog) struct RouteTable {
    max_applications: Option<usize>,
    writer: parking_lot::Mutex<Writer>,
    table: RwLock<Selections>,
    generation: AtomicU64,
    #[cfg(unix)]
    installation: Option<Installation>,
}

/// Only the writer controls startup and closure. An empty successful
/// restoration has the same diagnostic generation as a fresh table.
#[derive(Default, PartialEq, Eq)]
enum Writer {
    #[default]
    Fresh,
    #[cfg(unix)]
    Restoring,
    Live,
    #[cfg(unix)]
    Closed,
}

impl Writer {
    fn can_assign(&self) -> bool {
        matches!(self, Self::Fresh | Self::Live)
    }
}

impl RouteTable {
    pub(in crate::catalog) fn resolve(
        &self,
        key: &RouteKey,
    ) -> Result<InvocationTarget, LookupError> {
        let table = self.table.read();
        let host = key.host().ok_or(LookupError::Unknown)?;
        let route = &table
            .live
            .hosts
            .get(host)
            .ok_or(LookupError::Unknown)?
            .route;
        route
            .target()
            .pin(route.clone())
            .ok_or(LookupError::Unavailable)
    }
    pub(in crate::catalog) fn generation(&self) -> u64 {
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
        if !writer.can_assign() {
            return Err(RouteError::Closed);
        }
        self.table
            .read()
            .check(&hosts, &target.revision().app, self.max_applications)?;
        Ok(Assignment {
            routes: self,
            writer,
            generation: target.id(),
            hosts,
        })
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn insert(
        &self,
        target: RegistrationTarget,
        hosts: Vec<String>,
    ) -> Result<(), RouteError> {
        self.replace(target.into(), hosts, false).map(drop)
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
        if *writer != Writer::Live
            || !table.pending.contains_key(app)
            || !table
                .live
                .applications
                .get(app)
                .is_some_and(|current| current.route.target().id() == id)
        {
            return None;
        }
        drop(table);
        let decision = commit();
        let mut table = self.table.write();
        let hold = table
            .pending
            .remove(app)
            .expect("staged under the writer lock");
        let mut previous = table.rollback.remove(app);
        let mut rejected = None;
        if decision == SelectionDecision::Rejected {
            rejected = table.live.remove(app);
            if let Some(confirmed) = previous.take() {
                table.live.install(confirmed);
            }
            self.generation.fetch_add(1, Ordering::Release);
        }
        drop(table);
        if let Some(hold) = hold {
            hold.resolve(decision);
        }
        if let Some(candidate) = rejected {
            candidate.route.retire();
        }
        acknowledge(decision);
        Some(decision)
    }

    #[cfg(unix)]
    fn close(&self) {
        let mut writer = self.writer.lock();
        *writer = Writer::Closed;
        let previous = std::mem::take(&mut *self.table.write());
        self.generation.fetch_add(1, Ordering::Release);
        drop(writer);
        previous.live.retire();
        previous.rollback.retire();
    }
}

struct Assignment<'a> {
    routes: &'a RouteTable,
    writer: parking_lot::MutexGuard<'a, Writer>,
    generation: RegistrationId,
    hosts: Vec<String>,
}

impl Assignment<'_> {
    fn install(
        mut self,
        mut candidate: PublishedRoute,
    ) -> Result<Option<DeploymentId>, RouteError> {
        if candidate.target().id() != self.generation {
            return Err(RouteError::Stale);
        }
        let table = self.routes.table.read();
        let app = candidate.revision().app.clone();
        let predecessor = table.predecessor(&app);
        let hold = predecessor
            .and_then(|set| set.route.registration())
            .map(|binding| binding.hold_reuse(self.generation))
            .transpose()
            .map_err(|_| RouteError::Stale)?;
        candidate.previous = predecessor
            .map(|set| Arc::downgrade(&set.route))
            .unwrap_or_default();
        drop(table);

        let replacement = HostSet::new(self.hosts, candidate);
        let mut table = self.routes.table.write();
        let draining = table.predecessor(&app).and_then(|set| set.draining());
        let mut old = table.live.remove(&app);
        if !table.pending.contains_key(&app) {
            if let Some(confirmed) = old.take() {
                table.rollback.install(confirmed);
            }
        }
        let superseded = table.pending.insert(app, hold);
        table.live.install(replacement);
        *self.writer = Writer::Live;
        self.routes.generation.fetch_add(1, Ordering::Release);
        drop(table);
        // Only an unconfirmed candidate can be superseded here. The
        // confirmed predecessor remains reserved until the decision.
        drop(superseded);
        if let Some(old) = old {
            old.route.retire();
        }
        Ok(draining)
    }
}
