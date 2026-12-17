use isoplane_host::bindings::{PreparationIo, PreparationIoConfig};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use {
    isoplane_sandbox::wasm_sandbox::network::AdditionalDestinations,
    isoplane_sandbox::wasm_sandbox::network::ConnectionCeilings,
    isoplane_sandbox::wasm_sandbox::network::ConnectionLimits,
    isoplane_sandbox::wasm_sandbox::network::ConnectionOwner,
    isoplane_sandbox::wasm_sandbox::network::DestinationPolicy,
    isoplane_sandbox::wasm_sandbox::network::LocalDevelopmentDestinations,
    isoplane_sandbox::wasm_sandbox::network::OutboundConnections,
    isoplane_sandbox::wasm_sandbox::network::PublicDestinations,
};

/// Application outbound policy copied from its execution configuration.
#[derive(Clone, Serialize, Deserialize)]
pub struct InitializationNetwork {
    /// Established tenant identity for egress attribution.
    pub tenant: String,
    /// Application restrictions intersected with platform destination policy.
    pub allowlist: Option<Vec<String>>,
    /// The destinations initialization may reach, as execution will.
    pub destinations: InitializationDestinations,
    /// Connection and byte limits shared with application execution.
    pub limits: isoplane_sandbox::wasm_sandbox::network::NetworkLimits,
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
pub enum InitializationDestinations {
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

impl InitializationDestinations {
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

impl InitializationNetwork {
    pub(crate) fn start(
        &self,
        reactor: tokio::runtime::Handle,
    ) -> Result<PreparationIo, crate::PrepareError> {
        let owner = ConnectionOwner::new(self.tenant.clone(), isoplane_host::InstanceId(1))
            .map_err(|error| crate::PrepareError::State(error.into()))?;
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
        .map_err(|error| crate::PrepareError::State(error.into()))?;
        let egress = OutboundConnections::system(limits)
            .map_err(|error| crate::PrepareError::State(error.into()))?
            .with_destinations(self.destinations.policy());
        Ok(PreparationIo::new(
            PreparationIoConfig {
                owner,
                egress: Arc::new(egress),
                allowlist: self.allowlist.clone(),
                pending_futures: self.pending_futures,
                native_handles: self.native_handles,
                buffered_bytes: self.buffered_bytes,
            },
            reactor,
        ))
    }
}
