//! The PAL routes native operations for both serving and authorized
//! initialization. An operation borrows exactly one live table until its
//! synchronous phase ends. Reactor work never borrows that table.
use crate::wasm_sandbox::{
    api::NativeIo,
    network::{OutboundConnections, SocketOperation},
    resources::{GuestResourceTable, HandleRequest},
};
use isoplane_contracts::guest::native_io::{Error, Response};

/// The canonical decoder selects an owner. Payloads move directly to that
/// owner without a second copy of the operation vocabulary.
#[derive(Debug)]
pub enum NativeRequest {
    Handle(HandleRequest),
    Socket(SocketOperation),
}
use NativeRequest::{Handle, Socket};

pub(super) fn apply(
    resources: &GuestResourceTable,
    request: NativeRequest,
    bindings: NativeIo<'_>,
) -> Result<Response, Error> {
    let operation = match &request {
        Handle(HandleRequest::Network) => "network",
        Socket(SocketOperation::Resolve { .. }) => "resolve",
        Socket(SocketOperation::NextAddress(_)) => "next_address",
        Socket(SocketOperation::CreateTcp(_)) => "create_tcp",
        Socket(SocketOperation::Connect { .. }) => "connect",
        Socket(SocketOperation::FinishConnect(_)) => "finish_connect",
        Socket(SocketOperation::Read { .. }) => "read",
        Socket(SocketOperation::TrySend { .. }) => "send",
        Handle(HandleRequest::ErrorMessage(_)) => "error_message",
        Handle(HandleRequest::ErrorCode(_)) => "error_code",
        Socket(SocketOperation::SocketAddress { .. }) => "socket_address",
        Socket(SocketOperation::NoDelay { .. }) => "no_delay",
        Socket(SocketOperation::KeepAlive { .. }) => "keep_alive",
        Socket(SocketOperation::BufferSize { .. }) => "buffer_size",
        Socket(SocketOperation::Shutdown { .. }) => "shutdown",
        Handle(HandleRequest::Subscribe(_)) => "subscribe",
        Handle(HandleRequest::Timer(_)) => "timer",
        Handle(HandleRequest::Ready(_)) => "ready",
        Handle(HandleRequest::Poll(_)) => "poll",
        Handle(HandleRequest::Drop { .. }) => "drop",
    };
    let observes_completion = matches!(
        &request,
        Socket(SocketOperation::NextAddress(_) | SocketOperation::FinishConnect(_))
    );
    let span = tracing::info_span!("native_io", tenant = %bindings.connection.tenant(), instance = %bindings.connection.instance(), operation);
    let _entered = span.enter();
    let result = match request {
        Handle(request) => resources.apply(request, bindings),
        Socket(request) => OutboundConnections::operate(resources, request, bindings),
    };
    if let Err(error) = &result {
        let already_reported = observes_completion
            && matches!(
                error,
                Error::Dns { .. } | Error::Connection { .. } | Error::Denied(_)
            );
        if !already_reported && !matches!(error, Error::WouldBlock) {
            tracing::warn!(%error, "native I/O operation failed");
        }
    }
    result
}

#[cfg(feature = "test-util")]
mod fixture {
    use super::*;
    use crate::wasm_sandbox::{
        network::fixture::{ConnectedPeer, Input, Output},
        platform::ServingPlatform,
    };
    use isoplane_contracts::guest::native_io::{AddressFamily, ByteCount, ResourceHandle};

    impl Input {
        pub fn read(
            &mut self,
            length: ByteCount,
            owner: &ServingPlatform,
        ) -> Result<Response, Error> {
            owner.test_native_io(|scope| self.try_read(length, scope))
        }
    }

    impl Output {
        pub fn send(&mut self, bytes: &[u8], owner: &ServingPlatform) -> Result<Response, Error> {
            owner.test_native_io(|scope| self.try_send(bytes, scope))
        }
    }

    impl GuestResourceTable {
        pub fn native_io(
            &self,
            request: NativeRequest,
            owner: &ServingPlatform,
        ) -> Result<Response, Error> {
            owner.test_native_io(|scope| apply(self, request, scope))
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
