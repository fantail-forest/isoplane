use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use super::{DenyReason, DestinationPolicy};

/// Supplements the host policy with exact operator-approved endpoints.
pub struct AdditionalDestinations {
    baseline: Arc<dyn DestinationPolicy>,
    endpoints: Vec<SocketAddr>,
}

impl AdditionalDestinations {
    /// Bind an owned set of exceptions for a host-supplied policy.
    pub fn new(baseline: Arc<dyn DestinationPolicy>, endpoints: Vec<SocketAddr>) -> Self {
        Self {
            baseline,
            endpoints,
        }
    }
}

impl DestinationPolicy for AdditionalDestinations {
    fn authorize(&self, address: SocketAddr) -> Result<(), DenyReason> {
        self.baseline.check_peer(address, &self.endpoints)
    }

    fn authorize_resolution(&self, address: IpAddr) -> Result<(), DenyReason> {
        self.baseline.check_answer(address, &self.endpoints)
    }
}

// Preparation binds its grants at construction. Serving borrows the same
// rules per application without copying grants into the shared policy.
impl dyn DestinationPolicy {
    pub(in crate::wasm_sandbox) fn check_peer(
        &self,
        address: SocketAddr,
        exceptions: &[SocketAddr],
    ) -> Result<(), DenyReason> {
        if exceptions.contains(&address) {
            Ok(())
        } else {
            self.authorize(address)
        }
    }

    pub(in crate::wasm_sandbox) fn check_answer(
        &self,
        address: IpAddr,
        exceptions: &[SocketAddr],
    ) -> Result<(), DenyReason> {
        if exceptions.iter().any(|endpoint| endpoint.ip() == address) {
            Ok(())
        } else {
            self.authorize_resolution(address)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_exceptions_preserve_a_custom_baseline_and_do_not_allow_neighboring_ports() {
        let database: SocketAddr = "127.0.0.1:5432".parse().unwrap();
        let debugger: SocketAddr = "127.0.0.2:5000".parse().unwrap();
        let baseline = AdditionalDestinations::new(
            Arc::new(super::super::PublicDestinations::default()),
            vec![debugger],
        );
        let policy = AdditionalDestinations::new(Arc::new(baseline), vec![database]);
        for allowed in [database, debugger, "1.1.1.1:443".parse().unwrap()] {
            assert!(
                policy.authorize(allowed).is_ok(),
                "composed authority must retain {allowed}"
            );
            assert!(
                policy.authorize_resolution(allowed.ip()).is_ok(),
                "resolution must preserve the composed authority for {allowed}"
            );
        }
        for denied in ["127.0.0.1:5433", "127.0.0.2:5001", "127.0.0.3:5000"] {
            assert!(
                policy.authorize(denied.parse().unwrap()).is_err(),
                "an endpoint exception must not authorize {denied}"
            );
        }
        assert!(
            policy
                .authorize_resolution("127.0.0.3".parse().unwrap())
                .is_err(),
            "unapproved private IP addresses must remain hidden during resolution"
        );
    }
}
