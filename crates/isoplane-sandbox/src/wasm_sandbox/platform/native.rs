//! The PAL routes native operations for both serving and authorized
//! initialization. An operation borrows exactly one live table until its
//! synchronous phase ends. Reactor work never borrows that table.
use crate::wasm_sandbox::{
    api::ResourceOwner,
    network::{OutboundConnections, SocketOperation},
    resources::{GuestResourceTable, HandleRequest, IdleTimers, ResourceLimits},
};
use isoplane_contracts::{
    guest::native_io::{Error, PreparedResources, Request, Response},
    identity::InstanceId,
};
use parking_lot::Mutex;
use tokio::time::Instant;

pub struct NativeResources {
    table: Mutex<GuestResourceTable>,
}

impl NativeResources {
    pub fn new(instance: InstanceId, limits: ResourceLimits) -> Self {
        Self {
            table: Mutex::new(GuestResourceTable::new(instance, limits)),
        }
    }

    pub fn begin_slice(&self, now: Instant) {
        self.table.lock().begin_slice(now);
    }

    pub fn prepared(&self, now: Instant) -> Result<PreparedResources, Error> {
        self.table.lock().prepared(now)
    }

    pub fn restore_prepared(
        &self,
        prepared: &PreparedResources,
        now: Instant,
    ) -> Result<(), Error> {
        self.table.lock().restore_prepared(prepared, now)
    }

    pub fn revoke(&self) {
        self.table.lock().revoke();
    }

    pub fn idle_timers(&self) -> Option<IdleTimers> {
        self.table.lock().idle_timers()
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn has_bodies(&self) -> bool {
        self.table.lock().has_bodies()
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn http<'a>(
        &'a self,
        owner: &'a dyn ResourceOwner,
    ) -> crate::wasm_sandbox::outbound_http::OutboundHttp<'a> {
        crate::wasm_sandbox::outbound_http::OutboundHttp::new(owner, &self.table)
    }

    #[cfg(feature = "rust-guests")]
    pub(super) fn timer_start(
        &self,
        owner: &dyn ResourceOwner,
    ) -> Result<Instant, isoplane_contracts::guest::result::FutureError> {
        let resources = self.table.lock();
        // Includes the operation registered by the caller.
        if resources.timers(owner) > isoplane_contracts::guest::native_io::MAX_TIMERS {
            return Err(isoplane_contracts::guest::result::FutureError::Denied(
                format!(
                    "an instance holds at most {} timers",
                    isoplane_contracts::guest::native_io::MAX_TIMERS
                ),
            ));
        }
        Ok(resources.slice_start().unwrap_or_else(Instant::now))
    }

    pub fn apply(&self, request: Request, bindings: &dyn ResourceOwner) -> Result<Response, Error> {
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
        let result = self.dispatch(request, bindings);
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

    fn dispatch(&self, request: Request, owner: &dyn ResourceOwner) -> Result<Response, Error> {
        let mut resources = self.table.lock();
        let handles = resources
            .access(owner)
            .map_err(|_| inaccessible(&request))?;
        match request {
            Request::Network => resources.apply(HandleRequest::Network, owner),
            Request::Timer(duration) => resources.apply(HandleRequest::Timer(duration), owner),
            Request::ErrorMessage(id) => resources.apply(HandleRequest::ErrorMessage(id), owner),
            Request::ErrorCode(id) => resources.apply(HandleRequest::ErrorCode(id), owner),
            Request::Drop { handle, kind } => {
                resources.apply(HandleRequest::Drop { handle, kind }, owner)
            }
            Request::Subscribe(id) => resources.apply(HandleRequest::Subscribe(id), owner),
            Request::Ready(id) => resources.apply(HandleRequest::Ready(id), owner),
            Request::Poll(ids) => resources.apply(HandleRequest::Poll(ids), owner),
            Request::Resolve { network, name } => OutboundConnections::operate(
                handles,
                SocketOperation::Resolve { network, name },
                owner,
            ),
            Request::NextAddress(id) => {
                OutboundConnections::operate(handles, SocketOperation::NextAddress(id), owner)
            }
            Request::CreateTcp(family) => {
                OutboundConnections::operate(handles, SocketOperation::CreateTcp(family), owner)
            }
            Request::Connect {
                socket,
                network,
                destination,
            } => OutboundConnections::operate(
                handles,
                SocketOperation::Connect {
                    socket,
                    network,
                    destination,
                },
                owner,
            ),
            Request::FinishConnect(id) => {
                OutboundConnections::operate(handles, SocketOperation::FinishConnect(id), owner)
            }
            Request::Read { stream, length } => OutboundConnections::operate(
                handles,
                SocketOperation::Read { stream, length },
                owner,
            ),
            Request::TrySend { pollables, bytes } => OutboundConnections::operate(
                handles,
                SocketOperation::TrySend { pollables, bytes },
                owner,
            ),
            Request::NoDelay { socket, enabled } => OutboundConnections::operate(
                handles,
                SocketOperation::NoDelay { socket, enabled },
                owner,
            ),
            Request::KeepAlive { socket, change } => OutboundConnections::operate(
                handles,
                SocketOperation::KeepAlive { socket, change },
                owner,
            ),
            Request::BufferSize {
                socket,
                buffer,
                requested,
            } => OutboundConnections::operate(
                handles,
                SocketOperation::BufferSize {
                    socket,
                    buffer,
                    requested,
                },
                owner,
            ),
            Request::SocketAddress { socket, peer } => OutboundConnections::operate(
                handles,
                SocketOperation::SocketAddress { socket, peer },
                owner,
            ),
            Request::Shutdown { socket, how } => OutboundConnections::operate(
                handles,
                SocketOperation::Shutdown { socket, how },
                owner,
            ),
        }
    }
}

fn report_failure(error: &Error) {
    tracing::warn!(%error, "native I/O operation failed");
}

#[cfg(any(test, feature = "test-util"))]
fn count_denial(bindings: &dyn ResourceOwner, error: &Error) {
    if matches!(error, Error::Denied(_)) {
        if let Some(runtime) = bindings.runtime() {
            runtime.connections().record_denial();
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
mod fixture {
    use super::*;
    use crate::wasm_sandbox::network::fixture::ConnectedPeer;
    use isoplane_contracts::guest::native_io::{AddressFamily, ResourceHandle};

    impl ConnectedPeer {
        pub fn install_input(self, resources: &NativeResources) -> Result<ResourceHandle, Error> {
            resources.table.lock().fixture(self.input())
        }

        pub fn install_tcp(
            self,
            resources: &NativeResources,
            family: AddressFamily,
        ) -> Result<ResourceHandle, Error> {
            resources.table.lock().fixture(self.tcp(family))
        }
    }
}
