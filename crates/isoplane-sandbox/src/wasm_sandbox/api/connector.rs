//! Host-supplied connection and resolver policies. Native connection
//! establishment and quota accounting stay in the network implementation.
use isoplane_contracts::config::HostAllowlist;
use std::{net::SocketAddr, sync::Arc};
use tokio::net::TcpStream;

/// Host-established attribution for an outbound connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionOwner {
    tenant: Arc<str>,
    instance: isoplane_contracts::identity::InstanceId,
    open_limit: Option<u64>,
    allowlist: Option<HostAllowlist>,
    exceptions: Arc<[SocketAddr]>,
}

impl ConnectionOwner {
    /// Establish connection attribution, refusing an absent tenant identity.
    pub fn new(
        tenant: String,
        instance: isoplane_contracts::identity::InstanceId,
    ) -> std::io::Result<Self> {
        if tenant.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "outbound connection has no tenant identity",
            ));
        }
        Ok(Self {
            tenant: tenant.into(),
            instance,
            open_limit: None,
            allowlist: None,
            exceptions: Arc::new([]),
        })
    }

    pub(in crate::wasm_sandbox) fn open_limit(&self) -> Option<u64> {
        self.open_limit
    }

    /// Applies the application's connection cap in addition to the host network ceiling.
    pub fn with_application_limits(mut self, limits: &isoplane_contracts::config::Limits) -> Self {
        self.open_limit = Some(limits.instance_open_connections);
        self
    }

    pub(in crate::wasm_sandbox) fn with_allowlist(
        mut self,
        allowlist: Option<HostAllowlist>,
    ) -> Self {
        self.allowlist = allowlist;
        self
    }

    pub(in crate::wasm_sandbox) fn allowlist(&self) -> Option<&HostAllowlist> {
        self.allowlist.as_ref()
    }

    /// Lets this owner reach `exceptions` where the node's destination policy refuses them.
    pub(in crate::wasm_sandbox) fn with_exceptions(
        mut self,
        exceptions: Arc<[SocketAddr]>,
    ) -> Self {
        self.exceptions = exceptions;
        self
    }

    /// Exact peers this owner may reach where the node's destination policy refuses them.
    pub(in crate::wasm_sandbox) fn exceptions(&self) -> &[SocketAddr] {
        &self.exceptions
    }

    /// Tenant established by the host's dispatch routing.
    pub fn tenant(&self) -> &str {
        &self.tenant
    }

    /// Instance that owns this connection and its pending I/O.
    pub fn instance(&self) -> isoplane_contracts::identity::InstanceId {
        self.instance
    }
}

/// Opens a checked destination within the deployment's networking environment.
#[async_trait::async_trait]
pub trait Connector: Send + Sync + 'static {
    /// Open native TCP for this identity. Dropping the future cancels the attempt.
    /// The sandbox verifies the peer and attaches the instance permit before use.
    async fn connect(
        &self,
        owner: &ConnectionOwner,
        destination: SocketAddr,
    ) -> std::io::Result<TcpStream>;
}

/// DNS configuration or lookup failure.
#[derive(Debug, thiserror::Error)]
pub enum DnsError {
    /// The resolver returned no addresses for the name.
    #[error("host resolved to no addresses")]
    NoAddress,
    /// The node's resolver settings cannot be loaded.
    #[error("cannot initialize system DNS: {0}")]
    Configuration(String),
    /// The node's hosts records cannot be loaded.
    #[error("cannot load system hosts: {0}")]
    Hosts(#[source] std::io::Error),
    /// The configured DNS service could not resolve a name.
    #[error("DNS lookup for {host} failed ({kind:?}): {message}")]
    Lookup {
        /// Name requested by the caller.
        host: String,
        /// Portable classification supplied by the resolver implementation.
        kind: isoplane_contracts::guest::native_io::DnsFailure,
        /// Backend diagnostic retained without exposing its implementation through the resolver trait.
        message: String,
    },
}

impl DnsError {
    /// Resolver failure classification, independent of destination policy and DNS backend.
    pub fn kind(&self) -> isoplane_contracts::guest::native_io::DnsFailure {
        use isoplane_contracts::guest::native_io::DnsFailure;
        match self {
            Self::NoAddress => DnsFailure::NotFound,
            Self::Configuration(_) | Self::Hosts(_) => DnsFailure::Permanent,
            Self::Lookup { kind, .. } => *kind,
        }
    }
}

/// Resolves names without an operating-system blocking resolver call.
#[async_trait::async_trait]
pub trait Resolver: Send + Sync + 'static {
    /// Return the complete IP answer. The caller supplies the port independently.
    /// Dropping the future cancels all work owned by its lookup.
    async fn resolve(&self, host: &str) -> Result<Vec<std::net::IpAddr>, DnsError>;
}
