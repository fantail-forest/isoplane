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
        let route = table.hosts.get(host).ok_or(LookupError::Unknown)?;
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
        *writer = Writer::Closed;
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
        *self.writer = Writer::Live;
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
