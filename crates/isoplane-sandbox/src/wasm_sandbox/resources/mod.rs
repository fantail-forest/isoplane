//! Instance-private handle identity, typed borrowing, readiness and teardown.
//! The table knows only the readiness contract of a live network resource.
mod access;
#[cfg(feature = "rust-guests")]
mod bodies;
mod limits;
mod portable;
mod timers;
#[cfg(feature = "rust-guests")]
pub(super) use bodies::{BodyClaim, BodyHandle};

pub(super) use access::{HandleAccess, Readiness};
pub use limits::{GuestResourceLimits, ResourceCount, ResourceLimits};
pub(super) use timers::reactor_now;
pub use timers::reactor_now_on;
use timers::{arm_timer, quantized, Timer};

use crate::wasm_sandbox::api::ResourceOwner;
use isoplane_contracts::guest::native_io::PreparedResources;
use isoplane_contracts::{
    guest::native_io::{DurationNanos, Error, ResourceHandle, ResourceKind, Response},
    identity::InstanceId,
};
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
use tokio::time::Instant;

/// Table errors are translated by the operation that requested the handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResourceError {
    InvalidHandle,
    WrongKind,
    Quota,
    Closed,
}

/// Nonblocking operations on an instance's resource table.
#[derive(Debug)]
pub enum HandleRequest {
    /// Acquire the instance's network capability handle.
    Network,
    /// Inspect the message on an owned stream failure.
    ErrorMessage(ResourceHandle),
    /// Inspect the network error code of an owned stream failure.
    ErrorCode(ResourceHandle),
    /// Subscribe to readiness of a socket or stream.
    Subscribe(ResourceHandle),
    /// Create a monotonic deadline pollable.
    Timer(DurationNanos),
    /// Inspect readiness without waiting on the guest stack.
    Ready(ResourceHandle),
    /// Return indexes of ready pollables, arranging a host wake for pending ones.
    Poll(Vec<ResourceHandle>),
    /// Release the resource and cancel work that it owns.
    Drop {
        /// Resource being released.
        handle: ResourceHandle,
        /// Type established by the canonical destructor.
        kind: ResourceKind,
    },
}

enum Resource {
    Network,
    Source {
        parent: Option<ResourceHandle>,
        source: Box<dyn Readiness>,
    },
    Error(StreamFailure),
    Subscription(ResourceHandle),
    Timer(Timer),
}

/// What a failed stream operation leaves behind for the guest to inspect.
struct StreamFailure {
    message: String,
    code: isoplane_contracts::guest::native_io::network_error::NetworkErrorCode,
}

/// A single instance's resources survive store eviction. Handle numbers are
/// monotonic within that instance and a revoked table can never reopen.
struct Generation {
    instance: InstanceId,
    revoked: bool,
    next: u32,
    /// When the guest's current slice began, on the reactor's clock.
    /// SECURITY: everything the guest observes of timers is judged against
    /// this, never the live clock; see [`Timer::ready_in`].
    slice: Option<tokio::time::Instant>,
    prepared: Option<isoplane_contracts::guest::native_io::PreparedResources>,
    limits: ResourceLimits,
    entries: BTreeMap<ResourceHandle, Resource>,
    #[cfg(feature = "rust-guests")]
    bodies: bodies::BodySlots,
    network: Option<ResourceHandle>,
    resolved: BTreeSet<std::net::IpAddr>,
}

/// What an idle instance that opted in to running timers between requests is
/// waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleTimers {
    /// The earliest deadline of a timer still pending, if one is.
    pub earliest_deadline: Option<tokio::time::Instant>,
}

/// Coordinates the lifetime of one instance's guest handles. Only the
/// table can borrow the current generation, synchronously and by owner.
pub struct GuestResourceTable {
    generation: Mutex<Generation>,
}

impl GuestResourceTable {
    pub fn new(instance: InstanceId, limits: ResourceLimits) -> Self {
        Self {
            generation: Mutex::new(Generation {
                instance,
                revoked: false,
                next: 1,
                slice: None,
                prepared: None,
                limits,
                entries: BTreeMap::new(),
                #[cfg(feature = "rust-guests")]
                bodies: bodies::BodySlots::default(),
                network: None,
                resolved: BTreeSet::new(),
            }),
        }
    }

    /// Fix the time observed by timers for this slice.
    pub fn begin_slice(&self, now: Instant) {
        self.generation.lock().slice = Some(now);
    }

    pub fn prepared(&self, now: Instant) -> Result<PreparedResources, Error> {
        self.generation.lock().prepared(now)
    }

    pub fn restore_prepared(
        &self,
        prepared: &PreparedResources,
        now: Instant,
    ) -> Result<(), Error> {
        self.generation.lock().restore_prepared(prepared, now)
    }

    pub fn revoke(&self) {
        self.generation.lock().revoke();
    }

    pub fn idle_timers(&self) -> Option<IdleTimers> {
        self.generation.lock().idle_timers()
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn timer_start(
        &self,
        owner: &dyn ResourceOwner,
    ) -> Result<Instant, crate::wasm_sandbox::api::OperationError> {
        let resources = self.generation.lock();
        // Includes the operation registered by the caller.
        if resources.timers(owner) > isoplane_contracts::guest::native_io::MAX_TIMERS {
            return Err(crate::wasm_sandbox::api::OperationError::Denied(format!(
                "an instance holds at most {} timers",
                isoplane_contracts::guest::native_io::MAX_TIMERS
            )));
        }
        Ok(resources.slice.unwrap_or_else(Instant::now))
    }

    pub(super) fn apply(
        &self,
        request: HandleRequest,
        owner: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        self.with_handles(owner.instance(), request.target(), |access| {
            access.0.apply(request, owner)
        })
    }

    /// Check the generation before exposing any socket backing. No table
    /// borrow can escape in a response or on a reactor task.
    pub(super) fn with_handles(
        &self,
        owner: InstanceId,
        target: Option<ResourceHandle>,
        operation: impl FnOnce(HandleAccess<'_>) -> Result<Response, Error>,
    ) -> Result<Response, Error> {
        let mut live = self.generation.lock();
        live.check_owner(owner).map_err(|_| {
            target.map_or(
                Error::InvalidState("no live resource owner"),
                Error::InvalidHandle,
            )
        })?;
        operation(HandleAccess(&mut live))
    }
}

impl HandleRequest {
    fn target(&self) -> Option<ResourceHandle> {
        match self {
            Self::Network | Self::Timer(_) => None,
            Self::Poll(handles) => handles.first().copied(),
            Self::ErrorMessage(handle)
            | Self::ErrorCode(handle)
            | Self::Subscribe(handle)
            | Self::Ready(handle)
            | Self::Drop { handle, .. } => Some(*handle),
        }
    }
}

impl Generation {
    /// The timers the instance holds against
    /// [`isoplane_contracts::guest::native_io::MAX_TIMERS`]: its native timers and, for a
    /// Rust guest, its pending `clock_deadline_in` futures.
    #[cfg_attr(
        not(feature = "rust-guests"),
        expect(unused_variables, reason = "only a Rust guest holds deadline futures")
    )]
    fn timers(&self, bindings: &dyn ResourceOwner) -> usize {
        let timers = self
            .entries
            .values()
            .filter(|resource| matches!(resource, Resource::Timer(_)))
            .count();
        #[cfg(feature = "rust-guests")]
        let timers = timers
            + bindings
                .runtime()
                .map_or(0, |runtime| runtime.pending_deadlines());
        timers
    }

    /// The current slice's start. A caller that never began one, such as a
    /// test driving resources directly, gets a slice that begins now.
    fn slice(&mut self, bindings: &dyn ResourceOwner) -> tokio::time::Instant {
        *self.slice.get_or_insert_with(|| match bindings.runtime() {
            Some(runtime) => reactor_now(&runtime),
            None => tokio::time::Instant::now(),
        })
    }

    fn idle_timers(&self) -> Option<IdleTimers> {
        // A timer the guest already saw as ready has been handled or ignored.
        let earliest_deadline = self
            .entries
            .values()
            .filter_map(|resource| match resource {
                Resource::Timer(timer) => timer
                    .deadline
                    .filter(|_| self.slice.is_none_or(|slice| !timer.ready_in(slice))),
                _ => None,
            })
            .min();
        if earliest_deadline.is_none()
            && !self.entries.values().any(|resource| {
                matches!(
                    resource,
                    Resource::Source { source, .. } if matches!(source.kind(), ResourceKind::Tcp | ResourceKind::Input | ResourceKind::Output)
                )
            })
        {
            return None;
        }
        Some(IdleTimers { earliest_deadline })
    }

    /// Revoke authority before dropping any operation registrations or backing.
    fn revoke(&mut self) {
        self.revoked = true;
        #[cfg(feature = "rust-guests")]
        self.bodies.revoke();
        self.entries.clear();
        self.slice = None;
        self.prepared = None;
        self.network = None;
        self.resolved.clear();
    }

    fn check_owner(&self, instance: InstanceId) -> Result<(), ResourceError> {
        if instance != self.instance {
            Err(ResourceError::InvalidHandle)
        } else if self.revoked {
            Err(ResourceError::Closed)
        } else {
            Ok(())
        }
    }

    fn check_quota(&self, count: ResourceCount) -> Result<(), ResourceError> {
        let held = self.entries.len().saturating_add(self.resolved.len());
        #[cfg(feature = "rust-guests")]
        let held = held.saturating_add(self.bodies.len());
        if held.saturating_add(count.0) > self.limits.handles.0 {
            return Err(ResourceError::Quota);
        }
        Ok(())
    }

    fn reserve(&self, count: ResourceCount) -> Result<(), Error> {
        self.check_quota(count).map_err(|_| Error::ResourceLimit)?;
        self.next
            .checked_add(u32::try_from(count.0).map_err(|_| Error::ResourceLimit)?)
            .ok_or(Error::ResourceLimit)?;
        Ok(())
    }

    fn insert(&mut self, resource: Resource) -> Result<ResourceHandle, Error> {
        self.reserve(ResourceCount(1))?;
        let handle = ResourceHandle(self.next);
        self.next += 1;
        self.entries.insert(handle, resource);
        Ok(handle)
    }

    fn apply(
        &mut self,
        request: HandleRequest,
        bindings: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        match request {
            HandleRequest::Network => {
                if let Some(handle) = self.network {
                    return Ok(Response::Handle(handle));
                }
                let handle = self.insert(Resource::Network)?;
                self.network = Some(handle);
                Ok(Response::Handle(handle))
            }
            HandleRequest::ErrorMessage(handle) => match self.entries.get(&handle) {
                Some(Resource::Error(failure)) => {
                    Ok(Response::Bytes(failure.message.as_bytes().to_vec()))
                }
                _ => Err(Error::InvalidHandle(handle)),
            },
            HandleRequest::ErrorCode(handle) => match self.entries.get(&handle) {
                Some(Resource::Error(failure)) => Ok(Response::ErrorCode(failure.code)),
                _ => Err(Error::InvalidHandle(handle)),
            },
            HandleRequest::Subscribe(handle) => {
                self.source(handle)?;
                self.insert(Resource::Subscription(handle))
                    .map(Response::Handle)
            }
            HandleRequest::Timer(duration) => {
                self.reserve(ResourceCount(1))?;
                if self.timers(bindings) >= isoplane_contracts::guest::native_io::MAX_TIMERS {
                    return Err(Error::ResourceLimit);
                }
                let timer = if duration.0 == 0 {
                    Timer {
                        deadline: None,
                        wake: None,
                    }
                } else {
                    let runtime = bindings
                        .runtime()
                        .ok_or(Error::Unsupported("native timer without reactor"))?;
                    // SECURITY: side-channel mitigation. Counted from the
                    // slice's start, not from when the guest asked: two timers
                    // armed at different points in one slice would otherwise
                    // fire in an order that reveals the time between them.
                    let deadline = self
                        .slice(bindings)
                        .checked_add(quantized(duration))
                        .ok_or(Error::InvalidArgument("timer deadline overflow"))?;
                    let wake = arm_timer(deadline, &runtime)?;
                    Timer {
                        deadline: Some(deadline),
                        wake,
                    }
                };
                self.insert(Resource::Timer(timer)).map(Response::Handle)
            }
            HandleRequest::Ready(handle) => {
                let slice = self.slice(bindings);
                let ready = self.ready(handle, slice)?;
                if !ready && matches!(self.entries.get(&handle), Some(Resource::Timer(_))) {
                    self.arm(handle, slice, bindings)?;
                }
                Ok(Response::Ready(ready))
            }
            HandleRequest::Poll(handles) => {
                let slice = self.slice(bindings);
                // Validate all handles before arming a single readiness source.
                let mut indexes = Vec::new();
                let mut waiting = Vec::new();
                for (index, handle) in handles.into_iter().enumerate() {
                    if self.ready(handle, slice)? {
                        indexes.push(u32::try_from(index).map_err(|_| Error::ResourceLimit)?);
                    } else {
                        waiting.push(handle);
                    }
                }
                for handle in waiting {
                    self.arm(handle, slice, bindings)?;
                }
                if indexes.is_empty() {
                    return Err(Error::Unsupported(
                        "blocking poll on an empty guest stack boundary",
                    ));
                }
                Ok(Response::ReadyIndexes(indexes))
            }
            HandleRequest::Drop { handle, kind } => self
                .release(handle, kind)
                .map(|()| Response::Done)
                .map_err(|_| Error::InvalidHandle(handle)),
        }
    }

    fn arm(
        &mut self,
        handle: ResourceHandle,
        slice: tokio::time::Instant,
        owner: &dyn ResourceOwner,
    ) -> Result<(), Error> {
        match self.entries.get_mut(&handle) {
            Some(Resource::Timer(timer)) => timer.refresh(slice, owner),
            Some(Resource::Subscription(target)) => {
                let source = *target;
                self.source(source)?.arm(owner)
            }
            _ => Err(Error::InvalidHandle(handle)),
        }
    }

    fn ready(
        &mut self,
        handle: ResourceHandle,
        slice: tokio::time::Instant,
    ) -> Result<bool, Error> {
        match self.entries.get(&handle) {
            Some(Resource::Timer(timer)) => Ok(timer.ready_in(slice)),
            Some(Resource::Subscription(target)) => self.source(*target)?.ready(),
            _ => Err(Error::InvalidHandle(handle)),
        }
    }
}
