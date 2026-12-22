//! The publication capability exposes only control operations. Its intent
//! checks the owner, ordered host names and registration before a route change.
use super::{HostRoutes, RouteError, RoutePublication, RouteTable, StartupGuard, StartupRoutes};
use crate::artifacts::{DeploymentReceipt, RegistrationPin};
use crate::catalog::RecordError;
use isoplane_contracts::identity::DeploymentId;
use isoplane_contracts::lifecycle::RevisionRegistration;
use isoplane_providers::application_metadata_source::ConfiguredHosts;
use std::sync::Arc;

/// Verified command data. Registration generations are never caller inputs.
#[derive(Clone)]
pub struct PublicationIntent {
    /// Installation owner named by the deployment command.
    pub owner: String,
    /// Complete host list from the application policy, in configuration order.
    pub hosts: ConfiguredHosts,
    /// Exact publication offered for activation.
    pub receipt: DeploymentReceipt,
}

/// The current route and any unfinished handoff to it.
#[derive(Debug, PartialEq, Eq)]
pub struct RouteStatus {
    /// True while first use can still commit or roll back this route.
    pub pending: bool,
    /// Previous deployment still retained by existing requests.
    pub draining: Option<DeploymentId>,
}

/// A configured or storage limit prevents installing the change.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PublicationLimit {
    /// The routing table already holds this many applications.
    #[error("host application limit {0} reached")]
    Applications(usize),
    /// The encoded selection would exceed one MiB.
    #[error("installed application record exceeds one MiB")]
    SelectionSize,
}

/// Why the writer refused a route change or could not confirm a selection.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PublicationError {
    /// The writer cannot publish for this owner.
    #[error("route publication denied")]
    Denied,
    /// The requested host set is empty, malformed or contains a duplicate.
    #[error("invalid or repeated deployment hosts")]
    InvalidHosts,
    /// The registration or a selection required for confirmation is absent.
    #[error("missing deployment registration or selection")]
    Missing,
    /// The offered receipt, registration or pin is no longer current.
    #[error("registration or publication no longer current")]
    Stale,
    /// A different application already holds one of the requested hosts.
    #[error("a deployment host belongs to another application")]
    HostConflict,
    /// The change exceeds an installation limit.
    #[error(transparent)]
    Limit(PublicationLimit),
    /// The writer has stopped or a required resource is unavailable.
    #[error("route publication unavailable")]
    Unavailable,
    /// The visible selection may be durable. Repeat the exact request to confirm it.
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

impl PublicationIntent {
    pub(super) fn hosts_for(&self, owner: &str) -> Result<&[String], PublicationError> {
        if owner.trim().is_empty() || owner != self.owner {
            return Err(PublicationError::Denied);
        }
        self.hosts.checked().ok_or(PublicationError::InvalidHosts)
    }

    pub(super) fn registered_hosts(
        &self,
        owner: &str,
        registration: &RevisionRegistration,
    ) -> Result<&[String], PublicationError> {
        let hosts = self.hosts_for(owner)?;
        let target = registration.target();
        let _active = target.pin(Arc::new(())).ok_or(PublicationError::Missing)?;
        let template = self.receipt.template();
        if target.tenant() != self.owner
            || target.revision() != &template.revision
            || registration.template() != &template
            || !registration.matches_policy(self.receipt.policy())
        {
            return Err(PublicationError::Stale);
        }
        Ok(hosts)
    }
}

impl<Role> RoutePublication<Role> {
    fn new_role(routes: Arc<RouteTable>) -> Self {
        Self {
            routes,
            role: std::marker::PhantomData,
        }
    }
}

impl RoutePublication<HostRoutes> {
    /// Issue the host's writer together with the read side of a new table.
    /// A reader of an existing table cannot turn it into a publication handle.
    pub(in crate::catalog) fn installed(
        records: crate::catalog::DeploymentRecords,
        owner: &str,
        limit: usize,
    ) -> (Self, Arc<RouteTable>) {
        let table = RouteTable::installed(records, owner, limit);
        (Self::new_role(table.clone()), table)
    }

    /// Give startup reconciliation only the guarded operations.
    pub fn restoration(&self) -> RoutePublication<StartupRoutes> {
        RoutePublication::new_role(self.routes.clone())
    }

    /// Give the live control channel only repeat detection and staging.
    pub fn commands(&self) -> RoutePublication {
        RoutePublication::new_role(self.routes.clone())
    }

    /// Exclude deployments before taking daemon ownership. The guard
    /// owns provisional registrations and the installation lock through
    /// listener readiness, even after the table has been committed.
    pub fn begin_startup(&self) -> Result<StartupGuard, PublicationError> {
        self.routes.begin_startup()
    }

    /// Stop issuing pins before joining outstanding durable writes. No task
    /// waiting for a first request survives withdrawal.
    pub async fn shutdown(&self) {
        self.routes.shutdown().await;
    }
}

impl RoutePublication<StartupRoutes> {
    /// Add an already selected registration to this startup transaction. A failed check
    /// retires that registration. The set remains private until startup commits.
    pub fn restore(
        &self,
        guard: &mut StartupGuard,
        intent: PublicationIntent,
        registration: RevisionRegistration,
    ) -> Result<(), PublicationError> {
        self.routes.restore(guard, intent, registration)
    }

    /// No route becomes visible before the complete set has been
    /// validated and omitted selections have been durably retired.
    pub fn finish_startup(
        &self,
        guard: &mut StartupGuard,
        configured: &[&str],
    ) -> Result<(), PublicationError> {
        self.routes.finish_startup(guard, configured)
    }
}

impl RoutePublication {
    /// Check for an exact repeat before registering a candidate. A new route has no
    /// matching status. For a selected route, confirm the durable record before replying.
    pub fn repeated(
        &self,
        intent: &PublicationIntent,
    ) -> Result<Option<RouteStatus>, PublicationError> {
        self.routes.repeated(intent)
    }

    /// Transfer a candidate registration to the route table under the matching publication
    /// pin. A pending reply leaves the first-use decision with the table even if the
    /// caller disconnects.
    pub fn stage(
        &self,
        intent: PublicationIntent,
        registration: RevisionRegistration,
        pin: &RegistrationPin,
    ) -> Result<RouteStatus, PublicationError> {
        self.routes.stage(intent, registration, pin)
    }
}
