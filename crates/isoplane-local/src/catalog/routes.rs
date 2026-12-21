//! The publication capability validates command input. Only its private table
//! can mutate a selection or issue a lookup pin.
#[cfg(any(test, feature = "test-util"))]
use isoplane_contracts::identity::RegistrationTarget;
use isoplane_providers::application_metadata_source::RouteLookup;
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

#[cfg(any(test, feature = "test-util"))]
fn normalized(names: &[String]) -> Result<Vec<String>, RouteError> {
    let hosts =
        isoplane_providers::application_metadata_source::ConfiguredHosts::from(names.to_vec());
    hosts.checked().map(<[String]>::to_vec).ok_or_else(|| {
        hosts
            .entries()
            .find_map(Result::err)
            .map_or(RouteError::Identity, |host| {
                RouteError::InvalidHost(host.into())
            })
    })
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
    /// Report the generation of each selected snapshot outside the table lock.
    pub fn catalog(&self, observe: impl Fn(u64) + Send + Sync + 'static) -> RouteLookup {
        RouteLookup::bind(super::LocalApplicationCatalog::installed(
            self.routes.clone(),
            observe,
        ))
    }

    /// Bind an already available target in a test listener.
    #[cfg(any(test, feature = "test-util"))]
    pub fn insert(&self, target: RegistrationTarget, hosts: &[String]) -> Result<(), RouteError> {
        self.routes.insert(target, normalized(hosts)?)
    }
}
