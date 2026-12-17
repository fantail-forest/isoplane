//! Per-instance sockets, DNS jobs, readiness subscriptions and guest timers.
mod addresses;
#[cfg(feature = "rust-guests")]
mod bodies;
#[cfg(feature = "rust-guests")]
pub(super) use bodies::{BodyClaim, BodyHandle};

/// Table errors are translated by the operation that requested the handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResourceError {
    InvalidHandle,
    WrongKind,
    Quota,
    Closed,
}
mod buffer_sizes;
mod keep_alive;
mod streams;

use addresses::Addresses;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use streams::{Input, Output};

use isoplane_contracts::guest::native_io::{
    AddressFamily, ByteCount, Error, KeepAlive, KeepAliveChange, Request, ResourceHandle,
    ResourceKind, Response, SocketBuffer,
};
use isoplane_contracts::guest::result::ResultRecord;
use parking_lot::Mutex;
use tokio::net::TcpStream;

use crate::wasm_sandbox::api::{
    OperationCompletion, OperationContext, OperationKind, OperationTicket, ResourceOwner,
};
use crate::wasm_sandbox::network::ConnectionPermit;
use isoplane_contracts::identity::InstanceId;

fn report_failure(error: &Error) {
    tracing::warn!(%error, "native I/O operation failed");
}

#[cfg(any(test, feature = "test-util"))]
fn count_denial(bindings: &dyn ResourceOwner, error: &Error) {
    if matches!(error, Error::Denied(_)) {
        if let Some(runtime) = bindings.runtime() {
            runtime.record_denial();
        }
    }
}

/// Closing a handle revokes this ticket, including a ready but undelivered wake.
struct ReactorWork {
    ticket: OperationTicket,
    operations: Arc<dyn OperationCompletion>,
    task: tokio::task::AbortHandle,
}

impl ReactorWork {
    fn attach(
        runtime: &OperationContext,
        ticket: OperationTicket,
        task: tokio::task::JoinHandle<()>,
    ) -> Self {
        let task = task.abort_handle();
        runtime.operations.attach(ticket, task.clone());
        Self {
            ticket,
            operations: runtime.operations.clone(),
            task,
        }
    }
    fn is_pending(&self) -> bool {
        self.operations.pending(self.ticket)
    }
}

impl Drop for ReactorWork {
    fn drop(&mut self) {
        self.operations.discard(self.ticket);
        self.task.abort();
    }
}

/// Maximum simultaneously retained native handles for an instance.
#[derive(Debug, Clone, Copy)]
pub struct ResourceCount(pub usize);

/// Bounds the host records retained on behalf of one instance.
pub struct ResourceLimits {
    pub handles: ResourceCount,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            handles: ResourceCount(GuestResourceLimits::default().native_handles),
        }
    }
}

struct Connection {
    stream: Arc<TcpStream>,
    _permit: ConnectionPermit,
}

impl Connection {
    fn new(stream: Arc<TcpStream>, permit: ConnectionPermit) -> Self {
        Self {
            stream,
            _permit: permit,
        }
    }
}

enum SocketState {
    Created(AddressFamily),
    Connecting,
    Connected(Arc<Connection>),
    Failed(Error),
}

struct Socket {
    family: AddressFamily,
    no_delay: Arc<AtomicBool>,
    keep_alive: Arc<Mutex<keep_alive::Settings>>,
    buffer_sizes: Arc<Mutex<buffer_sizes::Settings>>,
    streams_taken: bool,
    state: Arc<Mutex<SocketState>>,
    /// An authorized connect the dispatch had no future for when it asked;
    /// it starts when the guest polls the socket and a future is free.
    deferred: Option<std::net::SocketAddr>,
    task: Option<ReactorWork>,
}

struct Timer {
    /// When the timer is due, on the reactor's clock; `None` for one created
    /// ready.
    deadline: Option<tokio::time::Instant>,
    /// Ends with the dispatch that armed it; the deadline does not.
    wake: Option<ReactorWork>,
}

impl Timer {
    /// Whether the guest sees the timer as ready in the slice that began at
    /// `slice`.
    ///
    /// SECURITY: side-channel mitigation. Judged against the slice's start,
    /// never the live clock, so a timer cannot become ready while the guest
    /// runs. Otherwise a guest could arm a timer, run the code it wants to
    /// time, and poll: the answer would say whether that code took longer than
    /// the timer, a clock as fine as one host call, which is what
    /// Spectre-class attacks need and the frozen slice clock denies them.
    fn ready_in(&self, slice: tokio::time::Instant) -> bool {
        self.deadline.is_none_or(|deadline| deadline <= slice)
    }

    /// Arms a wake in the current dispatch for a timer not yet due, if it has
    /// none, so a guest that waits on a timer created in an earlier dispatch is
    /// still woken by it.
    fn refresh(
        &mut self,
        slice: tokio::time::Instant,
        bindings: &dyn ResourceOwner,
    ) -> Result<(), Error> {
        let Some(deadline) = self.deadline.filter(|_| !self.ready_in(slice)) else {
            return Ok(());
        };
        if !self.wake.as_ref().is_some_and(ReactorWork::is_pending) {
            let runtime = bindings
                .runtime()
                .ok_or(Error::Unsupported("native timer without reactor"))?;
            self.wake = arm_timer(deadline, &runtime)?;
        }
        Ok(())
    }
}

/// The import that makes a timer a host future rather than a native resource;
/// its timers count toward the same limit.
#[cfg(feature = "rust-guests")]
pub const DEADLINE_IMPORT: &str = "clock_deadline_in";

/// `duration` rounded up to the guest clock's quantum.
///
/// SECURITY: side-channel mitigation. No timer is finer than the clock the
/// guest reads, or comparing timers would measure below the clock's quantum.
fn quantized(duration: isoplane_contracts::guest::native_io::DurationNanos) -> std::time::Duration {
    let quantum_ns = isoplane_contracts::guest::pal::CLOCK_QUANTUM_NS as u64;
    std::time::Duration::from_nanos(duration.0.div_ceil(quantum_ns).saturating_mul(quantum_ns))
}

pub fn reactor_now(runtime: &OperationContext) -> tokio::time::Instant {
    reactor_now_on(&runtime.reactor)
}

/// Now, on the reactor's clock, which tests pause and advance.
pub fn reactor_now_on(reactor: &tokio::runtime::Handle) -> tokio::time::Instant {
    let _reactor = reactor.enter();
    tokio::time::Instant::now()
}

/// The wake for a timer's deadline, or `None` while the dispatch has no
/// future to spare: the timer keeps its deadline and the next poll arms it.
fn arm_timer(
    deadline: tokio::time::Instant,
    runtime: &OperationContext,
) -> Result<Option<ReactorWork>, Error> {
    let Ok(ticket) = runtime.operations.register(
        OperationKind::RearmablePoll,
        isoplane_contracts::guest::native_io::canonical::POLL_IMPORT,
    ) else {
        return Ok(None);
    };
    let completion = runtime.clone();
    let task = runtime.spawn(async move {
        tokio::time::sleep_until(deadline).await;
        completion.operations.ready(
            ticket,
            crate::wasm_sandbox::api::OperationValue::from_record(ResultRecord::Ok(Vec::new())),
        );
    });
    Ok(Some(ReactorWork::attach(runtime, ticket, task)))
}

enum Resource {
    Network,
    Addresses(Addresses),
    Socket(Socket),
    Input(Input),
    Output(Output),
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
pub struct GuestResourceTable {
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

impl GuestResourceTable {
    #[cfg(feature = "rust-guests")]
    pub fn slice_start(&self) -> Option<tokio::time::Instant> {
        self.slice
    }

    /// The timers the instance holds against
    /// [`isoplane_contracts::guest::native_io::MAX_TIMERS`]: its native timers and, for a
    /// Rust guest, its pending `clock_deadline_in` futures.
    #[cfg_attr(
        not(feature = "rust-guests"),
        expect(unused_variables, reason = "only a Rust guest holds deadline futures")
    )]
    pub fn timers(&self, bindings: &dyn ResourceOwner) -> usize {
        let timers = self
            .entries
            .values()
            .filter(|resource| matches!(resource, Resource::Timer(_)))
            .count();
        #[cfg(feature = "rust-guests")]
        let timers = timers
            + bindings.runtime().map_or(0, |runtime| {
                runtime.operations.pending_for_import(DEADLINE_IMPORT)
            });
        timers
    }

    /// Fixes what the guest observes of timers for the slice beginning `now`.
    pub fn begin_slice(&mut self, now: tokio::time::Instant) {
        self.slice = Some(now);
    }

    /// The current slice's start. A caller that never began one, such as a
    /// test driving resources directly, gets a slice that begins now.
    fn slice(&mut self, bindings: &dyn ResourceOwner) -> tokio::time::Instant {
        *self.slice.get_or_insert_with(|| match bindings.runtime() {
            Some(runtime) => reactor_now(&runtime),
            None => tokio::time::Instant::now(),
        })
    }

    pub fn idle_timers(&self) -> Option<IdleTimers> {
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
                    Resource::Socket(_) | Resource::Input(_) | Resource::Output(_)
                )
            })
        {
            return None;
        }
        Some(IdleTimers { earliest_deadline })
    }

    /// Revoke authority before dropping any operation registrations or backing.
    pub fn revoke(&mut self) {
        self.revoked = true;
        #[cfg(feature = "rust-guests")]
        self.bodies.revoke();
        self.entries.clear();
        self.slice = None;
        self.prepared = None;
        self.network = None;
        self.resolved.clear();
    }

    pub fn new(instance: InstanceId, limits: ResourceLimits) -> Self {
        Self {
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
        }
    }

    /// The resources initialization leaves for the template, at `now` on the
    /// reactor's clock.
    pub fn prepared(
        &self,
        now: tokio::time::Instant,
    ) -> Result<isoplane_contracts::guest::native_io::PreparedResources, Error> {
        if self.revoked {
            return Err(Error::InvalidState("resource owner closed"));
        }
        #[cfg(feature = "rust-guests")]
        if self.has_bodies() {
            return Err(Error::InvalidState(
                "a live HTTP response cannot be captured",
            ));
        }
        let mut retained = BTreeMap::<&'static str, usize>::new();
        let mut ready_pollables = Vec::new();
        let mut pending_timers = Vec::new();
        for (&handle, resource) in &self.entries {
            let kind = match resource {
                Resource::Network => continue,
                Resource::Timer(timer) => {
                    match timer.deadline.filter(|&deadline| deadline > now) {
                        Some(deadline) => pending_timers.push(
                            isoplane_contracts::guest::native_io::PreparedTimer {
                                handle,
                                remaining_ms: u64::try_from(
                                    (deadline - now).as_nanos().div_ceil(1_000_000),
                                )
                                .unwrap_or(u64::MAX),
                            },
                        ),
                        None => ready_pollables.push(handle),
                    }
                    continue;
                }
                Resource::Addresses(_) => {
                    "initialization retains a DNS result; dispose it before capture"
                }
                Resource::Socket(_) => {
                    "initialization retains a TCP socket; dispose it before capture"
                }
                Resource::Input(_) => {
                    "initialization retains an input stream; dispose it before capture"
                }
                Resource::Output(_) => {
                    "initialization retains an output stream; dispose it before capture"
                }
                Resource::Error(_) => {
                    "initialization retains a stream error; dispose it before capture"
                }
                Resource::Subscription(_) => {
                    "initialization retains a readiness subscription; dispose it before capture"
                }
            };
            *retained.entry(kind).or_default() += 1;
        }
        if let Some((&kind, _)) = retained.first_key_value() {
            tracing::warn!(
                ?retained,
                "initialization capture refused retained native resources"
            );
            return Err(Error::InvalidState(kind));
        }
        Ok(isoplane_contracts::guest::native_io::PreparedResources {
            next_handle: self.next,
            network: self.network,
            ready_pollables,
            pending_timers,
        })
    }

    /// Restores the template's resources in an instance activated at `now` on
    /// the reactor's clock.
    pub fn restore_prepared(
        &mut self,
        prepared: &isoplane_contracts::guest::native_io::PreparedResources,
        now: tokio::time::Instant,
    ) -> Result<(), Error> {
        if self.revoked {
            return Err(Error::InvalidState("resource owner closed"));
        }
        if let Some(previous) = &self.prepared {
            return if previous == prepared {
                Ok(())
            } else {
                Err(Error::InvalidState(
                    "retained native resources belong to a different template",
                ))
            };
        }
        #[cfg(feature = "rust-guests")]
        if self.bodies.used() {
            return Err(Error::InvalidState("resources must be restored before use"));
        }
        if !self.entries.is_empty() || self.next != 1 {
            return Err(Error::InvalidState(
                "native resources must be restored before use",
            ));
        }
        let timers = prepared
            .ready_pollables
            .len()
            .saturating_add(prepared.pending_timers.len());
        if timers > isoplane_contracts::guest::native_io::MAX_TIMERS {
            return Err(Error::ResourceLimit);
        }
        let count = timers.saturating_add(usize::from(prepared.network.is_some()));
        self.reserve(ResourceCount(count))?;
        let handles: BTreeSet<_> = prepared
            .network
            .iter()
            .chain(&prepared.ready_pollables)
            .chain(prepared.pending_timers.iter().map(|timer| &timer.handle))
            .copied()
            .collect();
        if prepared.next_handle == 0
            || handles.len() != count
            || handles
                .iter()
                .any(|handle| handle.0 == 0 || handle.0 >= prepared.next_handle)
        {
            return Err(Error::InvalidState(
                "invalid prepared native handle sequence",
            ));
        }
        // A native duration is an unsigned nanosecond count. Convert and check
        // every deadline before committing even the network record.
        let deadlines = prepared
            .pending_timers
            .iter()
            .map(|timer| {
                if timer.remaining_ms == 0 || timer.remaining_ms > u64::MAX.div_ceil(1_000_000) {
                    return Err(Error::InvalidState("invalid prepared timer duration"));
                }
                now.checked_add(std::time::Duration::from_millis(timer.remaining_ms))
                    .map(|deadline| (timer.handle, deadline))
                    .ok_or(Error::InvalidState("prepared timer overflow"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(handle) = prepared.network {
            self.entries.insert(handle, Resource::Network);
        }
        for &handle in &prepared.ready_pollables {
            self.entries.insert(
                handle,
                Resource::Timer(Timer {
                    deadline: None,
                    wake: None,
                }),
            );
        }
        for (handle, deadline) in deadlines {
            self.entries.insert(
                handle,
                Resource::Timer(Timer {
                    deadline: Some(deadline),
                    wake: None,
                }),
            );
        }
        self.next = prepared.next_handle;
        self.network = prepared.network;
        self.prepared = Some(prepared.clone());
        Ok(())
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

    fn socket(&self, handle: ResourceHandle) -> Result<Arc<Mutex<SocketState>>, Error> {
        self.tcp(handle).map(|socket| socket.state.clone())
    }

    fn tcp(&self, handle: ResourceHandle) -> Result<&Socket, Error> {
        match self.entries.get(&handle) {
            Some(Resource::Socket(socket)) => Ok(socket),
            Some(
                Resource::Network
                | Resource::Addresses(_)
                | Resource::Error(_)
                | Resource::Input(_)
                | Resource::Output(_)
                | Resource::Subscription(_)
                | Resource::Timer(_),
            )
            | None => Err(Error::InvalidHandle(handle)),
        }
    }

    pub fn call(
        &mut self,
        request: Request,
        bindings: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        if self.check_owner(bindings.instance()).is_err() {
            return Err(inaccessible(&request));
        }
        let operation = match &request {
            Request::Network => "network",
            Request::Resolve { .. } => "resolve",
            Request::NextAddress(_) => "next_address",
            Request::CreateTcp(_) => "create_tcp",
            Request::Connect { .. } => "connect",
            Request::FinishConnect(_) => "finish_connect",
            Request::Read { .. } => "read",
            Request::TrySend { .. } => "send",
            Request::ErrorMessage(_) => "error_message",
            Request::ErrorCode(_) => "error_code",
            Request::SocketAddress { .. } => "socket_address",
            Request::NoDelay { .. } => "no_delay",
            Request::KeepAlive { .. } => "keep_alive",
            Request::BufferSize { .. } => "buffer_size",
            Request::Shutdown { .. } => "shutdown",
            Request::Subscribe(_) => "subscribe",
            Request::Timer(_) => "timer",
            Request::Ready(_) => "ready",
            Request::Poll(_) => "poll",
            Request::Drop { .. } => "drop",
        };
        let observes_completion = matches!(
            &request,
            Request::NextAddress(_) | Request::FinishConnect(_)
        );
        let span = tracing::info_span!("native_io", tenant = %bindings.tenant(), instance = %bindings.instance(), operation);
        let _entered = span.enter();
        let result = self.execute(request, bindings);
        if let Err(error) = &result {
            let already_reported = observes_completion
                && matches!(
                    error,
                    Error::Dns { .. } | Error::Connection { .. } | Error::Denied(_)
                );
            if !already_reported && !matches!(error, Error::WouldBlock) {
                #[cfg(any(test, feature = "test-util"))]
                count_denial(bindings, error);
                report_failure(error);
            }
        }
        result
    }

    fn execute(
        &mut self,
        request: Request,
        bindings: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        match request {
            Request::NoDelay { socket, enabled } => {
                self.no_delay(socket, enabled).map(Response::NoDelay)
            }
            Request::KeepAlive { socket, change } => {
                self.keep_alive(socket, change).map(Response::KeepAlive)
            }
            Request::BufferSize {
                socket,
                buffer,
                requested,
            } => self
                .buffer_size(socket, buffer, requested)
                .map(Response::BufferSize),
            Request::Network => {
                if let Some(handle) = self.network {
                    return Ok(Response::Handle(handle));
                }
                let handle = self.insert(Resource::Network)?;
                self.network = Some(handle);
                Ok(Response::Handle(handle))
            }
            Request::Resolve { network, name } => {
                if !matches!(self.entries.get(&network), Some(Resource::Network)) {
                    return Err(Error::InvalidHandle(network));
                }
                self.reserve(ResourceCount(1))?;
                let mut addresses = Addresses::new(name, self.limits.handles);
                addresses.arm(bindings)?;
                self.insert(Resource::Addresses(addresses))
                    .map(Response::Handle)
            }
            Request::NextAddress(handle) => {
                let address = match self.entries.get_mut(&handle) {
                    Some(Resource::Addresses(addresses)) => addresses.next()?,
                    // New resource kinds cannot carry DNS answer authority.
                    _ => return Err(Error::InvalidHandle(handle)),
                };
                if let Some(address) = address {
                    if !self.resolved.contains(&address) {
                        self.reserve(ResourceCount(1))?;
                    }
                    self.resolved.insert(address);
                }
                Ok(Response::Address(address))
            }
            Request::CreateTcp(family) => self
                .insert(Resource::Socket(Socket {
                    family,
                    no_delay: Arc::new(AtomicBool::new(false)),
                    keep_alive: Arc::default(),
                    buffer_sizes: Arc::default(),
                    streams_taken: false,
                    state: Arc::new(Mutex::new(SocketState::Created(family))),
                    deferred: None,
                    task: None,
                }))
                .map(Response::Handle),
            Request::Connect {
                socket,
                network,
                destination,
            } => self.connect(bindings, socket, network, destination),
            Request::FinishConnect(handle) => {
                let state = self.socket(handle)?;
                match &*state.lock() {
                    SocketState::Connected(_) => {}
                    SocketState::Connecting => return Err(Error::WouldBlock),
                    SocketState::Created(_) => {
                        return Err(Error::InvalidState("connect has not started"))
                    }
                    SocketState::Failed(error) => return Err(error.clone()),
                }
                if let Some(Resource::Socket(socket)) = self.entries.get(&handle) {
                    if socket.streams_taken {
                        return Err(Error::InvalidState("connected streams already acquired"));
                    }
                }
                self.reserve(ResourceCount(2))?;
                let input = self.insert(Resource::Input(Input::new(state.clone())))?;
                let output = self.insert(Resource::Output(Output::new(state)))?;
                if let Some(Resource::Socket(socket)) = self.entries.get_mut(&handle) {
                    socket.streams_taken = true;
                }
                Ok(Response::Streams { input, output })
            }
            Request::Read { stream, length } => {
                let result = match self.entries.get_mut(&stream) {
                    Some(Resource::Input(input)) => input.read(length, bindings),
                    _ => return Err(Error::InvalidHandle(stream)),
                };
                if let Err(error) = &result {
                    #[cfg(any(test, feature = "test-util"))]
                    count_denial(bindings, error);
                    report_failure(error);
                }
                self.stream_result(result)
            }
            Request::TrySend { pollables, bytes } => {
                let target = pollables
                    .into_iter()
                    .find_map(|handle| match self.entries.get(&handle) {
                        Some(Resource::Subscription(target))
                            if matches!(self.entries.get(target), Some(Resource::Output(_))) =>
                        {
                            Some(*target)
                        }
                        // Only output pollables authorize native sends; other resource kinds add no authority.
                        _ => None,
                    })
                    .ok_or(Error::InvalidState("native send has no output pollable"))?;
                self.output(target)?.send(&bytes, bindings)
            }
            Request::ErrorMessage(handle) => match self.entries.get(&handle) {
                Some(Resource::Error(failure)) => {
                    Ok(Response::Bytes(failure.message.as_bytes().to_vec()))
                }
                _ => Err(Error::InvalidHandle(handle)),
            },
            Request::ErrorCode(handle) => match self.entries.get(&handle) {
                Some(Resource::Error(failure)) => Ok(Response::ErrorCode(failure.code)),
                _ => Err(Error::InvalidHandle(handle)),
            },
            Request::SocketAddress { socket, peer } => {
                let socket = self.tcp(socket)?;
                let connection = streams::connection(&socket.state)?;
                let address = if peer {
                    connection.stream.peer_addr()
                } else {
                    connection.stream.local_addr()
                }
                .map_err(Error::from)?;
                let address = match (socket.family, address) {
                    (AddressFamily::V6, std::net::SocketAddr::V4(address)) => {
                        std::net::SocketAddr::new(
                            address.ip().to_ipv6_mapped().into(),
                            address.port(),
                        )
                    }
                    (AddressFamily::V4, _) | (AddressFamily::V6, std::net::SocketAddr::V6(_)) => {
                        address
                    }
                };
                Ok(Response::SocketAddress(address))
            }
            Request::Shutdown { socket, how } => {
                let state = self.socket(socket)?;
                let connection = streams::connection(&state)?;
                socket2::SockRef::from(connection.stream.as_ref())
                    .shutdown(how)
                    .map_err(Error::from)?;
                Ok(Response::Done)
            }
            Request::Subscribe(handle) => {
                match self.entries.get(&handle) {
                    Some(
                        Resource::Socket(_)
                        | Resource::Input(_)
                        | Resource::Output(_)
                        | Resource::Addresses(_),
                    ) => {}
                    Some(
                        Resource::Network
                        | Resource::Error(_)
                        | Resource::Subscription(_)
                        | Resource::Timer(_),
                    )
                    | None => return Err(Error::InvalidHandle(handle)),
                }
                self.insert(Resource::Subscription(handle))
                    .map(Response::Handle)
            }
            Request::Timer(duration) => {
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
                    let deadline = self.slice(bindings) + quantized(duration);
                    let wake = arm_timer(deadline, &runtime)?;
                    Timer {
                        deadline: Some(deadline),
                        wake,
                    }
                };
                self.insert(Resource::Timer(timer)).map(Response::Handle)
            }
            Request::Ready(handle) => {
                let slice = self.slice(bindings);
                self.refresh_timer(handle, slice, bindings)?;
                self.ready(handle, slice).map(Response::Ready)
            }
            Request::Poll(handles) => {
                let slice = self.slice(bindings);
                let mut indexes = Vec::new();
                for (index, handle) in handles.into_iter().enumerate() {
                    self.refresh_timer(handle, slice, bindings)?;
                    if self.ready(handle, slice)? {
                        indexes.push(u32::try_from(index).map_err(|_| Error::ResourceLimit)?);
                    } else {
                        self.arm(handle, bindings)?;
                    }
                }
                if indexes.is_empty() {
                    return Err(Error::Unsupported(
                        "blocking poll on an empty guest stack boundary",
                    ));
                }
                Ok(Response::ReadyIndexes(indexes))
            }
            Request::Drop { handle, kind } => self
                .release(handle, kind)
                .map(|()| Response::Done)
                .map_err(|_| Error::InvalidHandle(handle)),
        }
    }

    fn release(&mut self, handle: ResourceHandle, kind: ResourceKind) -> Result<(), ResourceError> {
        let resource = self
            .entries
            .get(&handle)
            .ok_or(ResourceError::InvalidHandle)?;
        let valid = matches!(
            (kind, resource),
            (ResourceKind::Tcp, Resource::Socket(_))
                | (ResourceKind::Addresses, Resource::Addresses(_))
                | (ResourceKind::Error, Resource::Error(_))
                | (ResourceKind::Input, Resource::Input(_))
                | (ResourceKind::Output, Resource::Output(_))
                | (
                    ResourceKind::Pollable,
                    Resource::Timer(_) | Resource::Subscription(_)
                )
        );
        if !valid {
            return Err(ResourceError::WrongKind);
        }
        if let Some(Resource::Socket(socket)) = self.entries.remove(&handle) {
            *socket.state.lock() = SocketState::Failed(Error::InvalidState("socket disposed"));
        }
        Ok(())
    }

    fn refresh_timer(
        &mut self,
        handle: ResourceHandle,
        slice: tokio::time::Instant,
        bindings: &dyn ResourceOwner,
    ) -> Result<(), Error> {
        match self.entries.get_mut(&handle) {
            Some(Resource::Timer(timer)) => timer.refresh(slice, bindings),
            _ => Ok(()),
        }
    }

    /// A pollable the guest polled and found not ready is one it waits on:
    /// arms the readiness wake a blocked read or send would, so a guest that
    /// checks readiness instead of attempting the operation (a zero-byte
    /// read, `Socket.Poll`) has a wake to park on, and starts a connect or
    /// lookup the dispatch had no future for when it asked. A pollable that
    /// stays unarmed because the dispatch's cap is full is armed by a later
    /// poll, after one of the dispatch's futures completes: the guest's poll
    /// list is the queue, and the host holds no more than the cap.
    fn arm(&mut self, handle: ResourceHandle, bindings: &dyn ResourceOwner) -> Result<(), Error> {
        let Some(Resource::Subscription(target)) = self.entries.get(&handle) else {
            return Ok(());
        };
        let target = *target;
        match self.entries.get_mut(&target) {
            Some(Resource::Input(input)) => input.arm(bindings),
            Some(Resource::Output(output)) => output.arm(bindings),
            Some(Resource::Addresses(addresses)) => addresses.arm(bindings),
            Some(Resource::Socket(socket)) => match socket.deferred.take() {
                Some(destination) => self.start_connect(bindings, target, destination),
                None => Ok(()),
            },
            Some(
                Resource::Network
                | Resource::Error(_)
                | Resource::Subscription(_)
                | Resource::Timer(_),
            )
            | None => Ok(()),
        }
    }

    fn ready(&self, handle: ResourceHandle, slice: tokio::time::Instant) -> Result<bool, Error> {
        match self.entries.get(&handle) {
            Some(Resource::Timer(timer)) => Ok(timer.ready_in(slice)),
            Some(Resource::Subscription(target)) => match self.entries.get(target) {
                Some(Resource::Addresses(addresses)) => Ok(addresses.ready()),
                Some(Resource::Socket(socket)) => match &*socket.state.lock() {
                    SocketState::Created(_) | SocketState::Connecting => Ok(false),
                    SocketState::Connected(_) | SocketState::Failed(_) => Ok(true),
                },
                Some(Resource::Input(input)) => input.ready(),
                Some(Resource::Output(output)) => output.ready(),
                Some(
                    Resource::Network
                    | Resource::Error(_)
                    | Resource::Subscription(_)
                    | Resource::Timer(_),
                )
                | None => Err(Error::InvalidHandle(*target)),
            },
            Some(
                Resource::Network
                | Resource::Addresses(_)
                | Resource::Error(_)
                | Resource::Socket(_)
                | Resource::Input(_)
                | Resource::Output(_),
            )
            | None => Err(Error::InvalidHandle(handle)),
        }
    }

    fn output(&mut self, handle: ResourceHandle) -> Result<&mut Output, Error> {
        match self.entries.get_mut(&handle) {
            Some(Resource::Output(output)) => Ok(output),
            _ => Err(Error::InvalidHandle(handle)),
        }
    }

    fn stream_result(&mut self, result: Result<Response, Error>) -> Result<Response, Error> {
        match result {
            Ok(response) => Ok(response),
            Err(error) => self
                .insert(Resource::Error(StreamFailure {
                    message: error.to_string(),
                    code: error.network_error_code(),
                }))
                .map(Response::StreamError),
        }
    }

    fn no_delay(&self, handle: ResourceHandle, enabled: Option<bool>) -> Result<bool, Error> {
        let socket = self.tcp(handle)?;
        let state = socket.state.lock();
        match &*state {
            SocketState::Connected(connection) => {
                if let Some(enabled) = enabled {
                    connection
                        .stream
                        .set_nodelay(enabled)
                        .map_err(Error::from)?;
                }
                connection.stream.nodelay().map_err(Error::from)
            }
            SocketState::Created(_) | SocketState::Connecting | SocketState::Failed(_) => {
                if let Some(enabled) = enabled {
                    socket.no_delay.store(enabled, Ordering::Relaxed);
                }
                Ok(socket.no_delay.load(Ordering::Relaxed))
            }
        }
    }

    fn keep_alive(
        &self,
        handle: ResourceHandle,
        change: Option<KeepAliveChange>,
    ) -> Result<KeepAlive, Error> {
        let socket = self.tcp(handle)?;
        let state = socket.state.lock();
        let mut settings = socket.keep_alive.lock();
        if let Some(change) = change {
            let changed = settings.with(change)?;
            match &*state {
                SocketState::Connected(connection) => {
                    changed.apply(&connection.stream).map_err(Error::from)?;
                }
                // No host socket exists; the connection takes the record when it completes.
                SocketState::Created(_) | SocketState::Connecting | SocketState::Failed(_) => {}
            }
            *settings = changed;
        }
        Ok(settings.effective())
    }

    fn buffer_size(
        &self,
        handle: ResourceHandle,
        buffer: SocketBuffer,
        requested: Option<ByteCount>,
    ) -> Result<ByteCount, Error> {
        let socket = self.tcp(handle)?;
        let state = socket.state.lock();
        let mut settings = socket.buffer_sizes.lock();
        if let Some(requested) = requested {
            let changed = settings.with(buffer, requested)?;
            match &*state {
                SocketState::Connected(connection) => {
                    changed.apply(&connection.stream).map_err(Error::from)?;
                }
                // No host socket exists; the connection takes the record when it completes.
                SocketState::Created(_) | SocketState::Connecting | SocketState::Failed(_) => {}
            }
            *settings = changed;
        }
        Ok(settings.effective(buffer))
    }

    fn has_resolved_address(&self, address: std::net::IpAddr) -> bool {
        if self.resolved.contains(&address) {
            return true;
        }
        match address {
            std::net::IpAddr::V4(address) => self
                .resolved
                .contains(&std::net::IpAddr::V6(address.to_ipv6_mapped())),
            std::net::IpAddr::V6(address) => address
                .to_ipv4_mapped()
                .is_some_and(|address| self.resolved.contains(&std::net::IpAddr::V4(address))),
        }
    }

    fn connect(
        &mut self,
        bindings: &dyn ResourceOwner,
        handle: ResourceHandle,
        network: ResourceHandle,
        destination: std::net::SocketAddr,
    ) -> Result<Response, Error> {
        if !matches!(self.entries.get(&network), Some(Resource::Network)) {
            return Err(Error::InvalidHandle(network));
        }
        let state = self.tcp(handle)?.state.clone();
        {
            let current = state.lock();
            match &*current {
                SocketState::Created(family)
                    if matches!(
                        (family, destination),
                        (AddressFamily::V4, std::net::SocketAddr::V4(_))
                            | (AddressFamily::V6, std::net::SocketAddr::V6(_))
                    ) => {}
                SocketState::Created(_) => {
                    return Err(Error::InvalidState(
                        "address family differs from socket family",
                    ))
                }
                SocketState::Connecting | SocketState::Connected(_) | SocketState::Failed(_) => {
                    return Err(Error::InvalidState("connect already started"))
                }
            }
        }
        let policy = bindings
            .runtime()
            .ok_or(Error::Unsupported("outbound connect without reactor"))?
            .egress
            .clone();
        let reach = bindings.reach();
        policy
            .check_socket(
                destination,
                crate::wasm_sandbox::network::Reach {
                    allowlist: if self.has_resolved_address(destination.ip()) {
                        None
                    } else {
                        reach.allowlist
                    },
                    exceptions: reach.exceptions,
                },
            )
            .map_err(|reason| Error::Denied(reason.to_string()))?;
        *state.lock() = SocketState::Connecting;
        self.start_connect(bindings, handle, destination)?;
        Ok(Response::Done)
    }

    /// Begins an authorized connect on the reactor, or defers it until the
    /// guest polls the socket while the dispatch has a future to spare.
    fn start_connect(
        &mut self,
        bindings: &dyn ResourceOwner,
        handle: ResourceHandle,
        destination: std::net::SocketAddr,
    ) -> Result<(), Error> {
        let runtime = bindings
            .runtime()
            .ok_or(Error::Unsupported("outbound connect without reactor"))?
            .clone();
        let policy = runtime.egress.clone();
        let owner = bindings.connection_owner().map_err(Error::from)?;
        let socket = self.tcp(handle)?;
        let state = socket.state.clone();
        let no_delay = socket.no_delay.clone();
        let keep_alive = socket.keep_alive.clone();
        let buffer_sizes = socket.buffer_sizes.clone();
        let Ok(ticket) = runtime
            .operations
            .register(OperationKind::Task, "socket_call")
        else {
            if let Some(Resource::Socket(socket)) = self.entries.get_mut(&handle) {
                socket.deferred = Some(destination);
            }
            return Ok(());
        };

        let completion = runtime.clone();
        let tenant = bindings.tenant().to_owned();
        let instance = bindings.instance();
        let task = runtime.spawn(async move {
            let result = async {
                // In progress, behind the instance's earlier attempts, until the
                // connection is established or fails.
                let attempt = policy.begin_connect(owner).await.map_err(Error::from)?;
                let stream = attempt.connect(destination).await.map_err(Error::from)?;
                Ok(Connection::new(
                    Arc::new(stream),
                    attempt.established(),
                ))
            }
            .await;
            {
                let mut current = state.lock();
                if !matches!(*current, SocketState::Connecting) {
                    return;
                }
                *current = match result {
                    Ok(connection) => match connection
                        .stream
                        .set_nodelay(no_delay.load(Ordering::Relaxed))
                        .and_then(|()| keep_alive.lock().apply(&connection.stream))
                        .and_then(|()| buffer_sizes.lock().apply(&connection.stream))
                    {
                        Ok(()) => SocketState::Connected(Arc::new(connection)),
                        Err(error) => SocketState::Failed(Error::from(error)),
                    },
                    Err(error) => SocketState::Failed(error),
                };
                if let SocketState::Failed(error) = &*current {
                    #[cfg(any(test, feature = "test-util"))]
                    if matches!(error, Error::Denied(_)) {
                        completion.record_denial();
                    }
                    tracing::warn!(%tenant, %instance, %destination, %error, "outbound TCP connect failed");
                }
            }
            completion.operations.ready(ticket, crate::wasm_sandbox::api::OperationValue::from_record(ResultRecord::Ok(Vec::new())));
        });
        if let Some(Resource::Socket(socket)) = self.entries.get_mut(&handle) {
            socket.task = Some(ReactorWork::attach(&runtime, ticket, task));
        }
        Ok(())
    }
}

/// Host-side budgets for each guest instance. Zero denies the corresponding resource.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuestResourceLimits {
    /// Simultaneously retained native socket, timer and stream handles.
    pub native_handles: usize,
    /// Maximum incoming guest log payload bytes accepted per dispatch.
    pub log_bytes_per_dispatch: u32,
    /// Maximum guest trace spans retained in one instance.
    #[cfg(feature = "rust-guests")]
    pub trace_spans: usize,
    /// Maximum UTF-8 name bytes retained by the instance's guest trace spans.
    #[cfg(feature = "rust-guests")]
    pub trace_name_bytes: usize,
    /// Maximum responses retained in one instance.
    pub response_handles: usize,
}

impl Default for GuestResourceLimits {
    fn default() -> Self {
        Self {
            native_handles: 1024,
            log_bytes_per_dispatch: 256 * 1024,
            #[cfg(feature = "rust-guests")]
            trace_spans: 1024,
            #[cfg(feature = "rust-guests")]
            trace_name_bytes: 256 * 1024,
            response_handles: 1024,
        }
    }
}

/// Preserve the handle supplied by the caller without inspecting another
/// instance's table, including whether a particular number exists.
fn inaccessible(request: &Request) -> Error {
    let handle = match request {
        Request::NoDelay { socket, .. }
        | Request::KeepAlive { socket, .. }
        | Request::BufferSize { socket, .. }
        | Request::Connect { socket, .. }
        | Request::SocketAddress { socket, .. }
        | Request::Shutdown { socket, .. } => Some(*socket),
        Request::Network | Request::Timer(_) | Request::CreateTcp(_) => None,
        Request::Resolve { network, .. } => Some(*network),
        Request::Read { stream, .. } => Some(*stream),
        Request::Poll(handles)
        | Request::TrySend {
            pollables: handles, ..
        } => handles.first().copied(),
        Request::NextAddress(handle)
        | Request::FinishConnect(handle)
        | Request::ErrorMessage(handle)
        | Request::ErrorCode(handle)
        | Request::Subscribe(handle)
        | Request::Ready(handle)
        | Request::Drop { handle, .. } => Some(*handle),
    };
    handle.map_or(
        Error::InvalidState("no live resource owner"),
        Error::InvalidHandle,
    )
}

#[cfg(feature = "test-util")]
pub mod testing;
