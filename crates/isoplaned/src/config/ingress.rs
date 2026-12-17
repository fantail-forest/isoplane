use std::num::NonZeroUsize;

use isoplane_ingress::{http_server::ListenerLimits, AdmissionLimits};
use tokio::sync::Semaphore;

use super::NodeConfig;

/// Effective admission budgets for the public HTTP listener.
#[derive(Clone, Copy, Debug)]
pub struct IngressCapacity {
    pub(crate) requests: AdmissionLimits,
    pub(crate) listener: ListenerLimits,
    descriptor_limited: bool,
}

impl std::fmt::Display for IngressCapacity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} in flight, {} queued, {} sockets ({} limited)",
            self.requests.max_in_flight,
            self.requests.max_queued,
            self.listener.max_connections,
            if self.descriptor_limited {
                "descriptor"
            } else {
                "guest capacity"
            }
        )
    }
}

impl NodeConfig {
    /// Calculates public listener capacity from guest limits and the process open-file limit.
    pub fn ingress_capacity(&self, nofile: Option<u64>) -> anyhow::Result<IngressCapacity> {
        let guest_slots = u64::from(self.engine.max_instances)
            * u64::from(self.host.execution.requests_per_instance.get());
        let descriptors = usize::try_from(nofile.unwrap_or(u64::MAX)).unwrap_or(usize::MAX);
        // Reserve diagnostics first, then leave half the remaining descriptors for the host and guest I/O.
        let public_sockets = (descriptors.saturating_sub(self.admin.limits.max_connections.get())
            / 2)
        .min(Semaphore::MAX_PERMITS);
        let max_in_flight = usize::try_from(guest_slots)
            .unwrap_or(usize::MAX)
            .min(public_sockets / 2);
        let max_connections = NonZeroUsize::new(max_in_flight * 2).ok_or_else(|| anyhow::anyhow!(
            "no public request capacity for {} guest slots, open-file limit {:?} and {} diagnostics sockets",
            guest_slots, nofile, self.admin.limits.max_connections))?;
        Ok(IngressCapacity {
            requests: AdmissionLimits {
                max_in_flight,
                max_queued: max_in_flight / 2,
            },
            listener: ListenerLimits {
                max_connections,
                timeouts: self.proxy.limits,
            },
            descriptor_limited: (max_in_flight as u64) < guest_slots,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_and_descriptor_limits_bound_public_admission() {
        let cfg = NodeConfig::from_toml(
            "owner='test'\n[engine]\nmax_instances=1000\n[host]\nrequests_per_instance=11",
        )
        .unwrap();
        let capacity = cfg.ingress_capacity(None).unwrap();
        assert_eq!(capacity.requests.max_in_flight, 11_000);
        assert_eq!(capacity.requests.max_queued, 5_500);
        assert_eq!(capacity.listener.max_connections.get(), 22_000);
        let capacity = cfg.ingress_capacity(Some(256)).unwrap();
        assert_eq!(capacity.listener.max_connections.get(), 96);
        assert_eq!(capacity.requests.max_in_flight, 48);
        assert_eq!(capacity.requests.max_queued, 24);
        assert!(cfg.ingress_capacity(Some(64)).is_err());
    }
}
