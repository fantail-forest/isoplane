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
    cancelled: impl FnOnce() -> bool,
) -> Result<Response, Error> {
    // Cancellation leaves immediate queries and cleanup available. A
    // completion can also carry a failure already reported by its producer.
    enum Work {
        Immediate,
        Start,
        Completion,
    }
    let (operation, work) = match &request {
        Handle(HandleRequest::Network) => ("network", Work::Start),
        Socket(SocketOperation::Resolve { .. }) => ("resolve", Work::Start),
        Socket(SocketOperation::NextAddress(_)) => ("next_address", Work::Completion),
        Socket(SocketOperation::CreateTcp(_)) => ("create_tcp", Work::Start),
        Socket(SocketOperation::Connect { .. }) => ("connect", Work::Start),
        Socket(SocketOperation::FinishConnect(_)) => ("finish_connect", Work::Completion),
        Socket(SocketOperation::Read { .. }) => ("read", Work::Start),
        Socket(SocketOperation::TrySend { .. }) => ("send", Work::Start),
        Handle(HandleRequest::ErrorMessage(_)) => ("error_message", Work::Immediate),
        Handle(HandleRequest::ErrorCode(_)) => ("error_code", Work::Immediate),
        Socket(SocketOperation::SocketAddress { .. }) => ("socket_address", Work::Immediate),
        Socket(SocketOperation::NoDelay { .. }) => ("no_delay", Work::Immediate),
        Socket(SocketOperation::KeepAlive { .. }) => ("keep_alive", Work::Immediate),
        Socket(SocketOperation::BufferSize { .. }) => ("buffer_size", Work::Immediate),
        Socket(SocketOperation::Shutdown { .. }) => ("shutdown", Work::Immediate),
        Handle(HandleRequest::Subscribe(_)) => ("subscribe", Work::Start),
        Handle(HandleRequest::Timer(duration)) => (
            "timer",
            if duration.0 == 0 {
                Work::Immediate
            } else {
                Work::Start
            },
        ),
        Handle(HandleRequest::Ready(_)) => ("ready", Work::Immediate),
        Handle(HandleRequest::Poll(_)) => ("poll", Work::Immediate),
        Handle(HandleRequest::Drop { .. }) => ("drop", Work::Immediate),
    };
    if !matches!(work, Work::Immediate) && cancelled() {
        return Err(Error::Denied("dispatch is cancelled".into()));
    }
    let span = tracing::info_span!("native_io", tenant = %bindings.connection.tenant(), instance = %bindings.connection.instance(), operation);
    let _entered = span.enter();
    let result = match request {
        Handle(request) => resources.apply(request, bindings),
        Socket(request) => OutboundConnections::operate(resources, request, bindings),
    };
    if let Err(error) = &result {
        let already_reported = matches!(work, Work::Completion)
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
            owner.test_native_io(|scope| apply(self, request, scope, || false))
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
