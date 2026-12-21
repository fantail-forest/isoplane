//! The PAL routes native operations for both serving and authorized
//! initialization. An operation borrows exactly one live table until its
//! synchronous phase ends. Reactor work never borrows that table.
use crate::wasm_sandbox::{
    api::ResourceOwner,
    network::{OutboundConnections, SocketOperation},
    resources::{GuestResourceTable, HandleRequest},
};
use isoplane_contracts::guest::native_io::{Error, Request, Response};
pub(super) fn apply(
    resources: &GuestResourceTable,
    request: Request,
    bindings: &dyn ResourceOwner,
) -> Result<Response, Error> {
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
    let result = dispatch(resources, request, bindings);
    if let Err(error) = &result {
        let already_reported = observes_completion
            && matches!(
                error,
                Error::Dns { .. } | Error::Connection { .. } | Error::Denied(_)
            );
        if !already_reported && !matches!(error, Error::WouldBlock) {
            report_failure(error);
        }
    }
    result
}

fn dispatch(
    resources: &GuestResourceTable,
    request: Request,
    owner: &dyn ResourceOwner,
) -> Result<Response, Error> {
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
            resources,
            SocketOperation::Resolve { network, name },
            owner,
        ),
        Request::NextAddress(id) => {
            OutboundConnections::operate(resources, SocketOperation::NextAddress(id), owner)
        }
        Request::CreateTcp(family) => {
            OutboundConnections::operate(resources, SocketOperation::CreateTcp(family), owner)
        }
        Request::Connect {
            socket,
            network,
            destination,
        } => OutboundConnections::operate(
            resources,
            SocketOperation::Connect {
                socket,
                network,
                destination,
            },
            owner,
        ),
        Request::FinishConnect(id) => {
            OutboundConnections::operate(resources, SocketOperation::FinishConnect(id), owner)
        }
        Request::Read { stream, length } => {
            OutboundConnections::operate(resources, SocketOperation::Read { stream, length }, owner)
        }
        Request::TrySend { pollables, bytes } => OutboundConnections::operate(
            resources,
            SocketOperation::TrySend { pollables, bytes },
            owner,
        ),
        Request::NoDelay { socket, enabled } => OutboundConnections::operate(
            resources,
            SocketOperation::NoDelay { socket, enabled },
            owner,
        ),
        Request::KeepAlive { socket, change } => OutboundConnections::operate(
            resources,
            SocketOperation::KeepAlive { socket, change },
            owner,
        ),
        Request::BufferSize {
            socket,
            buffer,
            requested,
        } => OutboundConnections::operate(
            resources,
            SocketOperation::BufferSize {
                socket,
                buffer,
                requested,
            },
            owner,
        ),
        Request::SocketAddress { socket, peer } => OutboundConnections::operate(
            resources,
            SocketOperation::SocketAddress { socket, peer },
            owner,
        ),
        Request::Shutdown { socket, how } => OutboundConnections::operate(
            resources,
            SocketOperation::Shutdown { socket, how },
            owner,
        ),
    }
}

fn report_failure(error: &Error) {
    tracing::warn!(%error, "native I/O operation failed");
}

#[cfg(feature = "test-util")]
mod fixture {
    use super::*;
    use crate::wasm_sandbox::network::fixture::ConnectedPeer;
    use isoplane_contracts::guest::native_io::{AddressFamily, ResourceHandle};

    impl GuestResourceTable {
        pub fn native_io(
            &self,
            request: Request,
            owner: &dyn ResourceOwner,
        ) -> Result<Response, Error> {
            apply(self, request, owner)
        }
    }

    impl ConnectedPeer {
        pub fn install_input(
            self,
            resources: &GuestResourceTable,
        ) -> Result<ResourceHandle, Error> {
            resources.fixture(self.input())
        }

        pub fn install_tcp(
            self,
            resources: &GuestResourceTable,
            family: AddressFamily,
        ) -> Result<ResourceHandle, Error> {
            resources.fixture(self.tcp(family))
        }
    }
}
