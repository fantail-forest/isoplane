//! Network policy supplied by the application host. It is part of the
//! preparation identity and independent of a particular reactor attempt.
use crate::wasm_sandbox::network::{
    ConnectionCeilings, ConnectionLimits, ConnectionSettings, OutboundConnections,
};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

mod additional_destinations;
mod limits;
mod public_destinations;
pub use additional_destinations::AdditionalDestinations;
pub use limits::NetworkLimits;
pub use public_destinations::PublicDestinations;

/// What one application may reach through the node's egress policy.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reach<'a> {
    /// Hosts the application restricts itself to; `None` leaves the node's policy to decide.
    pub allowlist: Option<&'a [String]>,
    /// Exact peers an operator lets this application reach where the node's policy refuses.
    pub exceptions: &'a [SocketAddr],
}

/// Authorizes concrete peers after name resolution and before any application data.
pub trait DestinationPolicy: Send + Sync + 'static {
    /// Refuse addresses outside the node's supported outbound capability.
    fn authorize(&self, address: SocketAddr) -> Result<(), DenyReason>;

    /// Authorize a DNS answer before the guest chooses a destination port.
    fn authorize_resolution(&self, address: IpAddr) -> Result<(), DenyReason> {
        self.authorize(SocketAddr::new(address, 0))
    }
}

/// A local development session's policy: every destination, because the
/// machine and its network are the developer's own. The node never selects it.
pub struct LocalDevelopmentDestinations;

impl DestinationPolicy for LocalDevelopmentDestinations {
    fn authorize(&self, _address: SocketAddr) -> Result<(), DenyReason> {
        Ok(())
    }

    fn authorize_resolution(&self, _address: IpAddr) -> Result<(), DenyReason> {
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyReason {
    /// HTTP fetch accepts only HTTP and HTTPS URLs.
    #[cfg(feature = "rust-guests")]
    Scheme(String),
    /// The fetch URL does not parse, or carries credentials.
    #[cfg(feature = "rust-guests")]
    Malformed(String),
    /// The destination policy refused this address for the requested operation.
    AddressDeniedByPolicy(IpAddr),
    /// An allowlist is configured and this host is not on it.
    NotAllowlisted(String),
    /// The instance already holds its limit of open connections.
    OpenConnectionLimit {
        /// Tenant of the refused instance.
        tenant: String,
        /// Instance that attempted the refused connection.
        instance: isoplane_contracts::identity::InstanceId,
        /// The instance's open connection limit.
        limit: u64,
    },
}

impl std::error::Error for DenyReason {}

impl std::fmt::Display for DenyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(feature = "rust-guests")]
            DenyReason::Scheme(s) => write!(f, "scheme `{s}` is not http(s)"),
            #[cfg(feature = "rust-guests")]
            DenyReason::Malformed(s) => write!(f, "malformed url: {s}"),
            DenyReason::AddressDeniedByPolicy(ip) => {
                write!(f, "target {ip} is denied by the node egress policy")
            }
            DenyReason::NotAllowlisted(h) => {
                write!(f, "host `{h}` is not on the app's fetch allowlist")
            }
            DenyReason::OpenConnectionLimit {
                tenant,
                instance,
                limit,
            } => write!(
                f,
                "instance {instance} of tenant `{tenant}` already holds its limit of {limit} \
                 open outbound connections and was refused another"
            ),
        }
    }
}

/// Application outbound policy copied from its execution configuration.
#[derive(Clone, Serialize, Deserialize)]
pub struct PreparationNetwork {
    /// Established tenant identity for egress attribution.
    pub tenant: String,
    /// Application restrictions intersected with platform destination policy.
    pub allowlist: Option<Vec<String>>,
    /// The destinations initialization may reach, as execution will.
    pub destinations: NetworkAuthority,
    /// Connection and byte limits shared with application execution.
    pub limits: NetworkLimits,
    /// Maximum retained native handles.
    pub native_handles: usize,
    /// Maximum pending native futures.
    pub pending_futures: u32,
    /// Application connection cap, also enforced during initialization.
    pub open_connections: u64,
    /// Maximum buffered future-result bytes.
    pub buffered_bytes: usize,
}

/// The destination policy initialization shares with the application's execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NetworkAuthority {
    /// The node's public egress, with exact operator-approved exceptions.
    Public {
        /// Node-wide rules applied outside the approved endpoints.
        baseline: PublicDestinations,
        /// Exact operator-approved endpoints for this application.
        exceptions: Vec<SocketAddr>,
    },
    /// A local development session, which restricts no destination.
    LocalDevelopment,
}

impl NetworkAuthority {
    fn policy(&self) -> Arc<dyn DestinationPolicy> {
        match self {
            Self::Public {
                baseline,
                exceptions,
            } => Arc::new(AdditionalDestinations {
                endpoints: exceptions.clone(),
                baseline: Arc::new(baseline.clone()),
            }),
            Self::LocalDevelopment => Arc::new(LocalDevelopmentDestinations),
        }
    }
}

impl PreparationNetwork {
    /// Intersect host and application limits before opening an operation
    /// scope. Never borrow the credentials of a serving dispatch.
    pub(super) fn connections(&self) -> Result<Arc<OutboundConnections>, super::CaptureError> {
        let limits = ConnectionLimits::new(ConnectionCeilings {
            in_progress: self
                .limits
                .instance_pending_connections
                .min(self.open_connections),
            open: self
                .limits
                .instance_open_connections
                .min(self.open_connections),
        })
        .map_err(|error| super::CaptureError::State(error.into()))?;
        let network = ConnectionSettings::system(limits)
            .map_err(|error| super::CaptureError::State(error.into()))?
            .with_destinations(self.destinations.policy());
        Ok(Arc::new(network.bind()))
    }
}
