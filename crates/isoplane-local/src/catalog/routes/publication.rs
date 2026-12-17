//! Live publication keeps the confirmed predecessor and the decision task
//! alive independently of the command socket and the triggering HTTP client.
use super::*;
use crate::artifacts::DeploymentReceipt;
use crate::catalog::{DeploymentRecords, RecordError};
use isoplane_contracts::lifecycle::LifecycleError;
use tokio_util::task::TaskTracker;

pub(in crate::catalog::routes) struct Installation {
    owner: String,
    records: DeploymentRecords,
    decisions: TaskTracker,
}

/// Verified command data. Registration generations are never caller inputs.
#[derive(Clone)]
pub struct PublicationIntent {
    pub owner: String,
    pub hosts: Vec<String>,
    pub receipt: DeploymentReceipt,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RouteStatus {
    pub pending: bool,
    pub draining: Option<String>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PublicationLimit {
    #[error("host application limit {0} reached")]
    Applications(usize),
    #[error("installed application record exceeds one MiB")]
    SelectionSize,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PublicationError {
    #[error("route publication denied")]
    Denied,
    #[error("invalid or repeated deployment hosts")]
    InvalidHosts,
    #[error("deployment has no active registration")]
    Missing,
    #[error("registration or publication no longer current")]
    Stale,
    #[error("a deployment host belongs to another application")]
    HostConflict,
    #[error(transparent)]
    Limit(PublicationLimit),
    #[error("route publication unavailable")]
    Unavailable,
    #[error("could not confirm selection durability")]
    Unconfirmed,
}

impl From<RouteError> for PublicationError {
    fn from(error: RouteError) -> Self {
        match error {
            RouteError::InvalidHost(_) | RouteError::Identity => Self::InvalidHosts,
            RouteError::DuplicateHost { .. } => Self::HostConflict,
            RouteError::ApplicationLimit { limit } => {
                Self::Limit(PublicationLimit::Applications(limit))
            }
            RouteError::Stale => Self::Stale,
            RouteError::Closed => Self::Unavailable,
        }
    }
}
impl From<RecordError> for PublicationError {
    fn from(error: RecordError) -> Self {
        match error {
            RecordError::Identity(_) => Self::Stale,
            RecordError::Missing(_) => Self::Missing,
            RecordError::TooLarge(_) => Self::Limit(PublicationLimit::SelectionSize),
            RecordError::Durability { .. } => Self::Unconfirmed,
            _ => Self::Unavailable,
        }
    }
}

impl RoutePublication {
    /// Bind a server's writer to the installation which issued startup proofs.
    pub fn installed(records: DeploymentRecords, owner: &str, limit: usize) -> Self {
        Self {
            routes: Arc::new(RouteTable {
                installation: Some(Installation {
                    owner: owner.into(),
                    records,
                    decisions: TaskTracker::new(),
                }),
                max_applications: Some(limit),
                ..Default::default()
            }),
        }
    }

    pub fn repeated(
        &self,
        intent: &PublicationIntent,
    ) -> Result<Option<RouteStatus>, PublicationError> {
        self.routes.repeated(intent)
    }

    pub fn stage(
        &self,
        intent: PublicationIntent,
        registration: RevisionRegistration,
    ) -> Result<RouteStatus, PublicationError> {
        self.routes.stage(intent, registration)
    }

    /// Restore the complete startup set with a single publication. Validate
    /// the entire inventory before any admission or removal of omitted records.
    pub fn startup(
        &self,
        deployments: Vec<(PublicationIntent, RevisionRegistration)>,
    ) -> Result<(), PublicationError> {
        let writer = self.routes.writer.lock();
        if writer.closed || self.routes.table.read().applications != 0 {
            return Err(PublicationError::Unavailable);
        }
        let mut table = Selections::default();
        for (intent, registration) in deployments {
            let (_, hosts) = self.routes.validate(&intent)?;
            Self::check(&intent, &registration)?;
            if !registration.selected() || table.current(&intent.receipt.manifest.name).is_some() {
                return Err(PublicationError::Stale);
            }
            table.check(
                &hosts,
                &intent.receipt.manifest.name,
                self.routes.max_applications,
            )?;
            let route = Arc::new(PublishedRoute::bound(registration, intent.receipt));
            for host in hosts {
                table.hosts.insert(host, route.clone());
            }
            table.applications += 1;
        }
        *self.routes.table.write() = table;
        self.routes.generation.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn check(
        intent: &PublicationIntent,
        registration: &RevisionRegistration,
    ) -> Result<(), PublicationError> {
        let target = registration.target();
        let _active = target.pin(Arc::new(())).ok_or(PublicationError::Missing)?;
        let template = intent
            .receipt
            .template()
            .map_err(|_| PublicationError::Stale)?;
        if target.tenant != intent.owner
            || target.app != template.revision.app
            || target.version != template.revision.version
            || registration.template() != &template
            || !registration.matches_policy(&intent.receipt.manifest)
        {
            return Err(PublicationError::Stale);
        }
        Ok(())
    }

    /// Stop issuing pins before joining outstanding durable writes. No task
    /// waiting for a first request survives withdrawal.
    pub async fn shutdown(&self) {
        self.routes.close();
        if let Some(installation) = &self.routes.installation {
            installation.decisions.close();
            installation.decisions.wait().await;
        }
    }
}

impl PublishedRoute {
    fn bound(registration: RevisionRegistration, receipt: DeploymentReceipt) -> Self {
        Self {
            target: registration.target().clone(),
            binding: Some(registration),
            receipt: Some(receipt),
            previous: Default::default(),
        }
    }
}

impl RouteTable {
    fn validate(
        &self,
        intent: &PublicationIntent,
    ) -> Result<(&Installation, Vec<String>), PublicationError> {
        let installation = self
            .installation
            .as_ref()
            .filter(|s| !s.owner.trim().is_empty() && s.owner == intent.owner)
            .ok_or(PublicationError::Denied)?;
        let hosts = normalized(&intent.hosts)?;
        Ok((installation, hosts))
    }

    fn repeated(
        &self,
        intent: &PublicationIntent,
    ) -> Result<Option<RouteStatus>, PublicationError> {
        let (installation, hosts) = self.validate(intent)?;
        let writer = self.writer.lock();
        if writer.closed {
            return Err(PublicationError::Unavailable);
        }
        let table = self.table.read();
        let receipt = &intent.receipt;
        let Some(route) = table
            .hosts
            .get(&hosts[0])
            .filter(|route| route.app == receipt.manifest.name && route.version == receipt.version)
        else {
            return Ok(None);
        };
        if route.tenant != intent.owner
            || route.receipt.as_ref() != Some(receipt)
            || !hosts.iter().all(|host| {
                table
                    .hosts
                    .get(host)
                    .is_some_and(|other| Arc::ptr_eq(route, other))
            })
            || table
                .hosts
                .values()
                .filter(|other| Arc::ptr_eq(route, other))
                .count()
                != hosts.len()
        {
            return Err(PublicationError::Stale);
        }
        let pending = table.previous.contains_key(&route.app);
        let draining = route.previous.upgrade().and_then(|old| {
            let reserved = table
                .previous
                .get(&route.app)
                .map_or(0, |previous| previous.hosts.len());
            (Arc::strong_count(&old) > reserved + 1).then(|| old.version.clone())
        });
        drop(table);
        if !pending {
            installation
                .records
                .confirm_selection(&intent.owner, receipt)
                .map_err(|error| match error {
                    RecordError::Io { .. } => PublicationError::Unconfirmed,
                    other => other.into(),
                })?;
        }
        Ok(Some(RouteStatus { pending, draining }))
    }

    fn stage(
        self: &Arc<Self>,
        intent: PublicationIntent,
        mut registration: RevisionRegistration,
    ) -> Result<RouteStatus, PublicationError> {
        let (installation, hosts) = self.validate(&intent)?;
        RoutePublication::check(&intent, &registration)?;
        if !registration.can_decide() {
            return Err(PublicationError::Stale);
        }
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| PublicationError::Unavailable)?;
        let select = installation
            .records
            .prepare_selection(&intent.owner, &intent.receipt)?;
        let app = intent.receipt.manifest.name.clone();
        let version = intent.receipt.version.clone();
        let token = installation.decisions.token();
        let route = PublishedRoute::bound(registration.pin(), intent.receipt);
        let draining = self.replace(route, hosts, true)?;
        let weak = Arc::downgrade(self);
        runtime.spawn(async move {
            let restored = registration.first_use().await;
            // A lost socket or cancelled HTTP request cannot undo a visible selection.
            // The commit task owns both the decision and its shutdown token.
            let joined = tokio::task::spawn_blocking(move || {
                let _token = token;
                let committed = weak.upgrade().and_then(|routes| {
                    routes.finish(&app, registration.id(), || {
                        Self::commit(&app, &version, restored, select)
                    })
                });
                if restored.is_ok() {
                    let decision = committed.unwrap_or(SelectionDecision::Rejected);
                    if let Err(error) = registration.confirm(decision) {
                        tracing::error!(%app,%version,%error,"first-use confirmation failed");
                    }
                }
            })
            .await;
            if let Err(error) = joined {
                tracing::error!(%error,"route selection task failed");
            }
        });
        Ok(RouteStatus {
            pending: true,
            draining,
        })
    }

    fn commit(
        app: &str,
        version: &str,
        restored: Result<(), LifecycleError>,
        select: impl FnOnce() -> Result<(), RecordError>,
    ) -> SelectionDecision {
        if let Err(error) = restored {
            tracing::error!(%app,%version,%error,"first restore failed, rolling back deployment");
            return SelectionDecision::Rejected;
        }
        match select() {
            Ok(()) => {
                tracing::info!(%app,%version,"first activation succeeded, selected deployment");
                SelectionDecision::Selected
            }
            Err(error @ RecordError::Durability { .. }) => {
                tracing::error!(%app,%version,%error,"could not confirm selection durability");
                SelectionDecision::VisibleUnconfirmed
            }
            Err(error) => {
                tracing::error!(%app,%version,%error,"selection failed, rolling back deployment");
                SelectionDecision::Rejected
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_visible_selection_is_kept_on_directory_flush_failure() {
        let decision = RouteTable::commit("app", "1", Ok(()), || {
            Err(RecordError::Durability {
                app: "app".into(),
                source: std::io::Error::other("flush failed"),
            })
        });
        assert_eq!(decision, SelectionDecision::VisibleUnconfirmed);
        assert_eq!(
            RouteTable::commit("app", "2", Err(LifecycleError::Verification), || panic!(
                "failed restore cannot select"
            )),
            SelectionDecision::Rejected
        );
    }
}
