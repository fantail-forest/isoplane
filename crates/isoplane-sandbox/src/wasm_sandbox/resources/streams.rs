use super::*;
use isoplane_contracts::guest::native_io::ByteCount;
use std::future::Future;

pub struct Input {
    state: Arc<Mutex<SocketState>>,
    task: Option<ReactorWork>,
}

pub struct Output {
    state: Arc<Mutex<SocketState>>,
    task: Option<ReactorWork>,
}

pub(super) fn connection(state: &Mutex<SocketState>) -> Result<Arc<Connection>, Error> {
    match &*state.lock() {
        SocketState::Connected(connection) => Ok(connection.clone()),
        SocketState::Failed(error) => Err(error.clone()),
        SocketState::Created(_) | SocketState::Connecting => {
            Err(Error::InvalidState("stream is not connected"))
        }
    }
}

/// The stream's connection, or `None` once it has failed: a failed stream is
/// ready, since any operation on it now fails at once with the stream error.
fn live_connection(state: &Mutex<SocketState>) -> Result<Option<Arc<Connection>>, Error> {
    match &*state.lock() {
        SocketState::Connected(connection) => Ok(Some(connection.clone())),
        SocketState::Failed(_) => Ok(None),
        SocketState::Created(_) | SocketState::Connecting => {
            Err(Error::InvalidState("stream is not connected"))
        }
    }
}

/// Runs `operation` on the reactor as a bounded socket future and settles
/// it when the operation completes: the wake source for one stream's
/// readiness. `None` while the dispatch has no future to spare; the stream
/// stays unarmed and the guest's next poll asks again.
fn watch(
    bindings: &dyn ResourceOwner,
    operation: impl Future<Output = ()> + Send + 'static,
) -> Result<Option<ReactorWork>, Error> {
    let runtime = bindings
        .runtime()
        .ok_or(Error::Unsupported("stream operation without reactor"))?
        .clone();
    let Ok(ticket) = runtime.operations.register(
        OperationKind::Task,
        isoplane_contracts::guest::native_io::canonical::SOCKET_IMPORT,
    ) else {
        return Ok(None);
    };
    let completion = runtime.clone();
    let span = tracing::info_span!("native_readiness", tenant = %bindings.tenant(), instance = %bindings.instance());
    let task = runtime.spawn(tracing::Instrument::instrument(
        async move {
            operation.await;
            completion.operations.ready(
                ticket,
                crate::wasm_sandbox::api::OperationValue::from_record(ResultRecord::Ok(Vec::new())),
            );
        },
        span,
    ));
    Ok(Some(ReactorWork::attach(&runtime, ticket, task)))
}

impl Input {
    #[cfg(feature = "test-util")]
    pub fn watcher(&self) -> Option<tokio::task::AbortHandle> {
        self.task.as_ref().map(|work| work.task.clone())
    }

    pub(super) fn new(state: Arc<Mutex<SocketState>>) -> Self {
        Self { state, task: None }
    }

    pub(super) fn ready(&self) -> Result<bool, Error> {
        let Some(stream) = live_connection(&self.state)? else {
            return Ok(true);
        };
        match stream
            .stream
            .try_io(tokio::io::Interest::READABLE, || Ok(()))
        {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(Error::from(error)),
        }
    }

    pub fn read(
        &mut self,
        length: ByteCount,
        bindings: &dyn ResourceOwner,
    ) -> Result<Response, Error> {
        let length = usize::try_from(length.0)
            .unwrap_or(usize::MAX)
            .min(isoplane_contracts::guest::imports::MAX_OUT_BUFFER_BYTES);
        if length == 0 {
            return Ok(Response::Bytes(Vec::new()));
        }
        let stream = connection(&self.state)?;
        let mut bytes = vec![0; length];
        match stream.stream.try_read(&mut bytes) {
            Ok(0) => Ok(Response::Closed),
            Ok(count) => {
                bytes.truncate(count);
                Ok(Response::Bytes(bytes))
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                self.arm(bindings)?;
                Ok(Response::Bytes(Vec::new()))
            }
            Err(error) => Err(Error::from(error)),
        }
    }

    /// Arms the wake for the stream becoming readable, unless one is armed.
    pub(super) fn arm(&mut self, bindings: &dyn ResourceOwner) -> Result<(), Error> {
        if self.task.as_ref().is_some_and(ReactorWork::is_pending) {
            return Ok(());
        }
        let Some(stream) = live_connection(&self.state)? else {
            return Ok(());
        };
        self.task = watch(bindings, async move {
            if let Err(error) = stream.stream.readable().await {
                tracing::warn!(%error, "native input readiness failed");
            }
        })?;
        Ok(())
    }
}

impl Output {
    #[cfg(feature = "test-util")]
    pub fn watcher(&self) -> Option<tokio::task::AbortHandle> {
        self.task.as_ref().map(|work| work.task.clone())
    }

    pub(super) fn new(state: Arc<Mutex<SocketState>>) -> Self {
        Self { state, task: None }
    }

    pub(super) fn ready(&self) -> Result<bool, Error> {
        let Some(stream) = live_connection(&self.state)? else {
            return Ok(true);
        };
        match stream
            .stream
            .try_io(tokio::io::Interest::WRITABLE, || Ok(()))
        {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
            Err(error) => Err(Error::from(error)),
        }
    }

    pub fn send(&mut self, bytes: &[u8], bindings: &dyn ResourceOwner) -> Result<Response, Error> {
        let stream = connection(&self.state)?;
        match stream.stream.try_write(bytes) {
            Ok(count) => Ok(Response::Capacity(ByteCount(count as u64))),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                self.arm(bindings)?;
                Err(Error::WouldBlock)
            }
            Err(error) => Err(Error::from(error)),
        }
    }

    /// Arms the wake for the stream becoming writable, unless one is armed.
    pub(super) fn arm(&mut self, bindings: &dyn ResourceOwner) -> Result<(), Error> {
        if self.task.as_ref().is_some_and(ReactorWork::is_pending) {
            return Ok(());
        }
        let Some(stream) = live_connection(&self.state)? else {
            return Ok(());
        };
        self.task = watch(bindings, async move {
            if let Err(error) = stream.stream.writable().await {
                tracing::warn!(%error, "native output readiness failed");
            }
        })?;
        Ok(())
    }
}
