//! Verify publication requests before handing the table an exact registration
//! and the complete, ordered, normalized host set.
use super::{RouteError, RoutePublication, RouteTable, StartupGuard};
use crate::artifacts::{DeploymentReceipt, RegistrationPin};
use crate::catalog::{DeploymentRecords, RecordError};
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
    /// The requested deployment is unavailable for registration.
    #[error("deployment has no active registration")]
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

pub(super) struct VerifiedChange {
    pub(super) intent: PublicationIntent,
    pub(super) hosts: Vec<String>,
    pub(super) registration: RevisionRegistration,
}

impl RoutePublication {
    /// Bind a server's writer to the installation which issued startup proofs.
    pub(in crate::catalog) fn installed(
        records: DeploymentRecords,
        owner: &str,
        limit: usize,
    ) -> Self {
        Self {
            routes: RouteTable::installed(records, owner, limit),
        }
    }

    fn hosts<'a>(&self, intent: &'a PublicationIntent) -> Result<&'a [String], PublicationError> {
        let owner = self.routes.owner()?;
        if owner.trim().is_empty() || owner != intent.owner {
            return Err(PublicationError::Denied);
        }
        intent.hosts.checked().ok_or(PublicationError::InvalidHosts)
    }

    /// Check for an exact repeat before registering a candidate. A new route has no
    /// matching status. For a selected route, confirm the durable record before replying.
    pub fn repeated(
        &self,
        intent: &PublicationIntent,
    ) -> Result<Option<RouteStatus>, PublicationError> {
        let hosts = self.hosts(intent)?;
        self.routes.repeated(intent, hosts)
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
        let hosts = self.check(&intent, &registration)?;
        if !registration.can_decide() {
            return Err(PublicationError::Stale);
        }
        let change = VerifiedChange {
            intent,
            hosts,
            registration,
        };
        self.routes.stage(change, pin)
    }

    /// Exclude deployments before taking daemon ownership. The guard
    /// owns provisional registrations and the installation lock through
    /// listener readiness, even after the table has been committed.
    pub fn begin_startup(&self) -> Result<StartupGuard, PublicationError> {
        self.routes.begin_startup()
    }

    /// Add an already selected registration to this startup transaction. A failed check
    /// retires that registration. The set remains private until startup commits.
    pub fn restore(
        &self,
        guard: &mut StartupGuard,
        intent: PublicationIntent,
        registration: RevisionRegistration,
    ) -> Result<(), PublicationError> {
        let (set, hosts) = self
            .routes
            .restoring(guard)
            .and_then(|set| {
                let hosts = self.check(&intent, &registration)?;
                if !registration.selected() {
                    return Err(PublicationError::Stale);
                }
                Ok((set, hosts))
            })
            .inspect_err(|_| registration.retire())?;
        let change = VerifiedChange {
            intent,
            hosts,
            registration,
        };
        self.routes.restore(set, change)
    }

    /// No route becomes visible before the complete set has been
    /// validated and omitted selections have been durably retired.
    pub fn finish_startup(
        &self,
        guard: &mut StartupGuard,
        configured: &[&str],
    ) -> Result<(), PublicationError> {
        self.routes.finish_startup(guard, configured)?;
        guard.collect();
        Ok(())
    }

    fn check(
        &self,
        intent: &PublicationIntent,
        registration: &RevisionRegistration,
    ) -> Result<Vec<String>, PublicationError> {
        let hosts = self.hosts(intent)?;
        let target = registration.target();
        let _active = target.pin(Arc::new(())).ok_or(PublicationError::Missing)?;
        let template = intent.receipt.template();
        if target.tenant() != intent.owner
            || target.revision() != &template.revision
            || registration.template() != &template
            || !registration.matches_policy(&intent.receipt.manifest)
        {
            return Err(PublicationError::Stale);
        }
        Ok(hosts.to_vec())
    }

    /// Stop issuing pins before joining outstanding durable writes. No task
    /// waiting for a first request survives withdrawal.
    pub async fn shutdown(&self) {
        self.routes.shutdown().await;
    }
}
