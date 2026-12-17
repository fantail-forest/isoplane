use super::{GuestResourceTable, Resource, ResourceCount, ResourceError, StreamFailure};
use crate::wasm_sandbox::api::ResourceOwner;
use isoplane_contracts::guest::native_io::{Error, ResourceHandle, ResourceKind, Response};
use std::any::Any;
use std::net::IpAddr;

/// Backing behind a subscribable handle. Both readiness operations are
/// nonblocking. No source or guest reference survives an exclusive borrow.
pub(in crate::wasm_sandbox) trait Readiness: Any + Send {
    fn kind(&self) -> ResourceKind;
    fn ready(&self) -> Result<bool, Error>;
    fn arm(&mut self, owner: &dyn ResourceOwner) -> Result<(), Error>;
}

impl Resource {
    fn parent(&self) -> Option<ResourceHandle> {
        match self {
            Self::Source { parent, .. } => *parent,
            Self::Subscription(target) => Some(*target),
            _ => None,
        }
    }

    fn kind(&self) -> Option<ResourceKind> {
        match self {
            Self::Network => None,
            Self::Source { source, .. } => Some(source.kind()),
            Self::Timer(_) | Self::Subscription(_) => Some(ResourceKind::Pollable),
            Self::Error(_) => Some(ResourceKind::Error),
        }
    }
}

impl GuestResourceTable {
    /// Issue a borrow for this owner and generation only. Revocation or
    /// restoration cannot interleave with the caller's nonblocking operation.
    pub(in crate::wasm_sandbox) fn access(
        &mut self,
        owner: &dyn ResourceOwner,
    ) -> Result<HandleAccess<'_>, ResourceError> {
        self.check_owner(owner.instance())?;
        Ok(HandleAccess(self))
    }

    pub(super) fn release(
        &mut self,
        handle: ResourceHandle,
        kind: ResourceKind,
    ) -> Result<(), ResourceError> {
        let item = self
            .entries
            .get(&handle)
            .ok_or(ResourceError::InvalidHandle)?;
        if item.kind() != Some(kind) {
            return Err(ResourceError::WrongKind);
        }
        // Descendants can only be newer: socket -> streams -> subscriptions.
        // Retire the whole set before dropping a single backing or wake.
        let mut revoked = std::collections::BTreeSet::from([handle]);
        if !matches!(kind, ResourceKind::Pollable | ResourceKind::Error) {
            for (&id, entry) in self.entries.range(handle..) {
                if entry
                    .parent()
                    .is_some_and(|parent| revoked.contains(&parent))
                {
                    revoked.insert(id);
                }
            }
        }
        let retired: Vec<_> = revoked
            .into_iter()
            .filter_map(|id| self.entries.remove(&id))
            .collect();
        drop(retired);
        Ok(())
    }

    pub(super) fn source(&mut self, handle: ResourceHandle) -> Result<&mut dyn Readiness, Error> {
        match self.entries.get_mut(&handle) {
            Some(Resource::Source { source, .. }) => Ok(source.as_mut()),
            _ => Err(Error::InvalidHandle(handle)),
        }
    }
}

/// Only outbound operations can borrow live sources. Handle ancestry,
/// provenance, counters and the allocation frontier stay in the table.
pub(in crate::wasm_sandbox) struct HandleAccess<'a>(pub(super) &'a mut GuestResourceTable);
impl HandleAccess<'_> {
    pub(in crate::wasm_sandbox) fn require_network(&self, id: ResourceHandle) -> Result<(), Error> {
        if self.0.network == Some(id) {
            Ok(())
        } else {
            Err(Error::InvalidHandle(id))
        }
    }

    pub(in crate::wasm_sandbox) fn limit(&self) -> ResourceCount {
        self.0.limits.handles
    }

    /// Check both budget and frontier before starting reactor work.
    pub(in crate::wasm_sandbox) fn launch<T: Readiness>(
        &mut self,
        start: impl FnOnce(ResourceCount) -> Result<T, Error>,
    ) -> Result<ResourceHandle, Error> {
        self.0.reserve(ResourceCount(1))?;
        let source = start(self.limit())?;
        self.insert(source)
    }

    pub(in crate::wasm_sandbox) fn insert(
        &mut self,
        source: impl Readiness,
    ) -> Result<ResourceHandle, Error> {
        self.0.insert(Resource::Source {
            source: Box::new(source),
            parent: None,
        })
    }

    pub(in crate::wasm_sandbox) fn borrow<T: Readiness>(
        &mut self,
        id: ResourceHandle,
    ) -> Result<&mut T, Error> {
        let source: &mut dyn Any = self.0.source(id)?;
        source.downcast_mut::<T>().ok_or(Error::InvalidHandle(id))
    }

    pub(in crate::wasm_sandbox) fn streams(
        &mut self,
        socket: ResourceHandle,
        input: impl Readiness,
        output: impl Readiness,
    ) -> Result<Response, Error> {
        if self.0.entries.get(&socket).and_then(Resource::kind) != Some(ResourceKind::Tcp) {
            return Err(Error::InvalidHandle(socket));
        }
        self.0.reserve(ResourceCount(2))?;
        let parent = Some(socket);
        let input = self.0.insert(Resource::Source {
            source: Box::new(input),
            parent,
        })?;
        let output = self.0.insert(Resource::Source {
            source: Box::new(output),
            parent,
        })?;
        Ok(Response::Streams { input, output })
    }

    pub(in crate::wasm_sandbox) fn output<T: Readiness>(
        &mut self,
        pollables: &[ResourceHandle],
    ) -> Result<&mut T, Error> {
        let target = pollables
            .iter()
            .find_map(|id| {
                let Resource::Subscription(target) = self.0.entries.get(id)? else {
                    return None;
                };
                (self.0.entries.get(target)?.kind() == Some(ResourceKind::Output))
                    .then_some(*target)
            })
            .ok_or(Error::InvalidState("native send has no output pollable"))?;
        self.borrow(target)
    }

    pub(in crate::wasm_sandbox) fn stream_error(
        &mut self,
        error: Error,
    ) -> Result<Response, Error> {
        self.0
            .insert(Resource::Error(StreamFailure {
                message: error.to_string(),
                code: error.network_error_code(),
            }))
            .map(Response::StreamError)
    }

    /// Only a successfully yielded address grants provenance. A quota
    /// refusal leaves the lookup's next item in place for a later attempt.
    pub(in crate::wasm_sandbox) fn remember(&mut self, address: IpAddr) -> Result<(), Error> {
        if !self.0.resolved.contains(&address) {
            self.0
                .check_quota(ResourceCount(1))
                .map_err(|_| Error::ResourceLimit)?;
            self.0.resolved.insert(address);
        }
        Ok(())
    }

    pub(in crate::wasm_sandbox) fn was_yielded(&self, address: IpAddr) -> bool {
        let resolved = &self.0.resolved;
        if resolved.contains(&address) {
            return true;
        }
        match address {
            IpAddr::V4(ip) => resolved.contains(&IpAddr::V6(ip.to_ipv6_mapped())),
            IpAddr::V6(ip) => ip
                .to_ipv4_mapped()
                .is_some_and(|ip| resolved.contains(&IpAddr::V4(ip))),
        }
    }
}

#[cfg(feature = "test-util")]
impl GuestResourceTable {
    pub(in crate::wasm_sandbox) fn fixture(
        &mut self,
        source: impl Readiness,
    ) -> Result<ResourceHandle, Error> {
        self.check_owner(self.instance)
            .map_err(|_| Error::InvalidState("resource owner closed"))?;
        HandleAccess(self).insert(source)
    }
}
