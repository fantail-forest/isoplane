use std::num::{NonZeroU32, NonZeroUsize};

use isoplane_contracts::config::WorkerBudget;
use isoplane_ingress::{
    http_server::{ListenerLimits, ListenerSettings},
    AdmissionLimits,
};
use tokio::sync::Semaphore;

use crate::configuration::ValidatedConfiguration;

/// Effective admission budgets for the public HTTP listener.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PublicCapacity {
    pub(crate) requests: AdmissionLimits,
    listener: ListenerLimits,
    body_idle_secs: NonZeroU32,
    descriptor_limited: bool,
}

impl PublicCapacity {
    /// Apply the limits checked before binding to the host-owned socket.
    pub(crate) fn for_socket(self, socket: tokio::net::TcpListener) -> ListenerSettings {
        ListenerSettings {
            socket,
            limits: self.listener,
            body_idle_secs: self.body_idle_secs,
        }
    }
}

impl std::fmt::Display for PublicCapacity {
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

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum CapacityDerivationError {
    #[error("the public descriptor share must be between 1 and 100 percent")]
    InvalidShare,
    #[error("no public request capacity for {guest_slots} guest slots, open-file limit {descriptors:?} and {reserved} diagnostics sockets")]
    NoCapacity {
        guest_slots: u64,
        descriptors: Option<u64>,
        reserved: usize,
    },
}

pub(crate) struct IngressCapacityPolicy;

/// The daemon splits its asynchronous budget between the public listener
/// and guest I/O. A one-CPU host still needs a worker in each pool.
#[derive(Clone, Copy)]
pub(crate) struct ProcessWorkers {
    pub(crate) execution: usize,
    pub(crate) reactor: usize,
    pub(crate) listener: usize,
}

impl IngressCapacityPolicy {
    fn allocate(budget: WorkerBudget) -> ProcessWorkers {
        let listener = budget.asynchronous / 2;
        ProcessWorkers {
            execution: budget.execution,
            reactor: budget.asynchronous - listener,
            listener: listener.max(1),
        }
    }

    pub(crate) fn workers() -> ProcessWorkers {
        // One isoplaned command owns the process. Configuration decoding and
        // listener startup must use the same CPU count even if affinity changes.
        static WORKERS: std::sync::LazyLock<ProcessWorkers> =
            std::sync::LazyLock::new(|| IngressCapacityPolicy::allocate(WorkerBudget::available()));
        *WORKERS
    }

    pub(crate) fn derive(
        config: &ValidatedConfiguration,
        descriptors: Option<u64>,
    ) -> Result<PublicCapacity, CapacityDerivationError> {
        let (public, diagnostics) = config.listeners();
        let percent = public.descriptor_share_percent;
        if !(1..=100).contains(&percent) {
            return Err(CapacityDerivationError::InvalidShare);
        }
        let guest_slots = u64::from(config.profile().max_instances)
            * u64::from(config.execution().requests_per_instance.get());
        let reserved = diagnostics.limits.max_connections.get();
        let available =
            u128::from(descriptors.unwrap_or(u64::MAX)).saturating_sub(reserved as u128);
        let sockets =
            (available * u128::from(percent) / 100).min(Semaphore::MAX_PERMITS as u128) as usize;
        let limit = usize::try_from(guest_slots).unwrap_or(usize::MAX);
        let max_in_flight = limit.min(sockets / 2);
        let max_connections =
            NonZeroUsize::new(max_in_flight * 2).ok_or(CapacityDerivationError::NoCapacity {
                guest_slots,
                descriptors,
                reserved,
            })?;
        Ok(PublicCapacity {
            requests: AdmissionLimits {
                max_in_flight,
                max_queued: max_in_flight / 2,
            },
            listener: ListenerLimits {
                max_connections,
                timeouts: public.limits,
            },
            body_idle_secs: public.body_idle_secs,
            descriptor_limited: max_in_flight < limit,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::configuration::{CommandInputs, ServerConfiguration};

    #[test]
    fn production_shares_the_async_allocation_between_both_runtimes() {
        for (cpus, execution, reactor, listener) in
            [(1, 1, 1, 1), (8, 6, 1, 1), (12, 9, 2, 1), (16, 12, 2, 2)]
        {
            let allocated = IngressCapacityPolicy::allocate(WorkerBudget::for_cpus(cpus));
            assert_eq!(
                (allocated.execution, allocated.reactor, allocated.listener),
                (execution, reactor, listener),
                "production allocation for {cpus} CPUs must share the async budget"
            );
        }
    }

    #[test]
    fn the_host_and_descriptor_limits_bound_public_admission() {
        let cfg = CommandInputs::from_toml(
            "owner='test'\n[engine]\nmax_instances=1000\n[host]\nrequests_per_instance=11",
        )
        .unwrap();
        let config = ServerConfiguration::validate(cfg).unwrap();
        let capacity = IngressCapacityPolicy::derive(&config, None).unwrap();
        assert_eq!(capacity.requests.max_in_flight, 11_000);
        assert_eq!(capacity.requests.max_queued, 5_500);
        assert_eq!(capacity.listener.max_connections.get(), 22_000);
        let capacity = IngressCapacityPolicy::derive(&config, Some(256)).unwrap();
        assert_eq!(capacity.listener.max_connections.get(), 96);
        assert_eq!(capacity.requests.max_in_flight, 48);
        assert_eq!(capacity.requests.max_queued, 24);
        assert!(IngressCapacityPolicy::derive(&config, Some(64)).is_err());
    }

    #[test]
    fn descriptor_shares_round_down_and_do_not_overflow() {
        let mut input = CommandInputs::from_toml("owner='operator'").unwrap();
        input.proxy.descriptor_share_percent = 25;
        let config = ServerConfiguration::validate(input.clone()).unwrap();
        let capacity = IngressCapacityPolicy::derive(&config, Some(95)).unwrap();
        assert_eq!(capacity.listener.max_connections.get(), 6);
        assert_eq!(capacity.requests.max_queued, 1);
        assert!(IngressCapacityPolicy::derive(&config, Some(u64::MAX)).is_ok());
        assert!(matches!(
            IngressCapacityPolicy::derive(&config, Some(71)),
            Err(CapacityDerivationError::NoCapacity { .. })
        ));
        for percent in [0, 101, 255] {
            input.proxy.descriptor_share_percent = percent;
            let config = ServerConfiguration::validate(input.clone()).unwrap();
            assert_eq!(
                IngressCapacityPolicy::derive(&config, Some(0)).unwrap_err(),
                CapacityDerivationError::InvalidShare
            );
        }
    }
}
