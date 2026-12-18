//! The publication capability validates command input. Only its private table
//! can mutate a selection or issue a lookup pin.
#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::RegistrationTarget;
use isoplane_providers::application_metadata_source::{RouteKey, RouteLookup};
use std::sync::Arc;

#[cfg(unix)]
pub(super) mod publication;
mod table;
#[cfg(unix)]
pub(super) use table::RestoredSet;
pub(super) use table::RouteTable;
#[cfg(unix)]
pub use table::StartupGuard;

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
    /// The registration can no longer authorize this change.
    #[error("stale route registration")]
    Stale,
    /// Route publication has stopped accepting changes.
    #[error("route publication closed")]
    Closed,
}

/// Normalize one host from an installation request or the server configuration.
fn configured_host(value: &str) -> Result<String, RouteError> {
    RouteKey::configured(value).ok_or_else(|| RouteError::InvalidHost(value.to_owned()))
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
    /// Resolve the currently published hosts without holding the writer.
    pub fn catalog(&self) -> RouteLookup {
        RouteLookup::bind(super::LocalApplicationCatalog::installed(
            self.routes.clone(),
        ))
    }

    /// Bind an already available target in a test listener.
    #[cfg(any(test, feature = "test-util"))]
    pub fn insert(&self, target: RegistrationTarget, hosts: &[String]) -> Result<(), RouteError> {
        self.routes.insert(target, normalized(hosts)?)
    }
}
