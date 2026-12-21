use isoplane_contracts::identity::InstanceId;
use isoplane_harness::Reactor;

use crate::no_dns::NoDns;

/// A reactor whose guest reaches neither the network nor a resolver.
pub fn reactor_without_egress(owner: u64) -> Reactor {
    Reactor::with_network(
        InstanceId::fixture(owner),
        isoplane_harness::Network::with_resolver(Box::new(NoDns)),
    )
}
