mod peer;
use super::{admission::DeliveryPermit, HttpError, ListenerSettings};
use isoplane_contracts::dispatch::MatchDeadline;
use std::future::Future;
use std::io;
use std::num::{NonZeroU32, NonZeroUsize};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::body::{Body, Incoming};
use hyper::server::conn::http1;
use hyper::{Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep_until, Instant};
use tokio_io_timeout::TimeoutWriter;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// Resource limits for one plaintext HTTP listener.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ListenerLimits {
    /// Sockets admitted simultaneously, including upgraded connections.
    pub max_connections: NonZeroUsize,
    /// Transport deadlines for this listener.
    #[serde(flatten)]
    pub timeouts: HttpTimeouts,
}

/// Header and write deadlines for an inbound HTTP connection.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpTimeouts {
    /// Time to receive a complete request head, including idle keep-alive time.
    pub header_timeout_secs: NonZeroU32,
    /// Maximum time a pending transport write may stall.
    pub write_idle_secs: NonZeroU32,
}

impl Default for ListenerLimits {
    fn default() -> Self {
        Self {
            max_connections: NonZeroUsize::new(64).expect("64 is positive"),
            timeouts: HttpTimeouts::default(),
        }
    }
}

impl Default for HttpTimeouts {
    fn default() -> Self {
        Self {
            header_timeout_secs: NonZeroU32::new(15).expect("15 is positive"),
            write_idle_secs: NonZeroU32::new(30).expect("30 is positive"),
        }
    }
}

/// Hyper may finish polling a body before its last frame is written.
#[derive(Clone, Default)]
pub(super) struct PendingFlush(Arc<parking_lot::Mutex<Vec<DeliveryPermit>>>);

impl PendingFlush {
    pub(super) fn defer(&self, permit: DeliveryPermit) {
        self.0.lock().push(permit);
    }

    fn complete(&self) {
        self.0.lock().clear();
    }
}

// Hyper takes ownership of the transport on upgrade.
struct Admitted<S> {
    stream: S,
    _slot: OwnedSemaphorePermit,
    pending: PendingFlush,
}

impl<S: AsyncRead + Unpin> AsyncRead for Admitted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Admitted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        if result.is_ready() {
            self.pending.complete();
        }
        result
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Prebound listener and its connection places. The budget applies
/// before accept, including to connections supplied individually to the server.
pub struct IncomingConnections {
    settings: ListenerSettings,
    slots: Arc<Semaphore>,
}

/// The socket and its listener's admission travel together to the host.
pub struct Connection {
    stream: TcpStream,
    transport: Transport,
}

/// One accepted socket. The host can require an exclusive request but
/// cannot renew its timeouts or substitute a different connection slot.
struct Transport {
    slot: OwnedSemaphorePermit,
    accepted: Instant,
    timeouts: HttpTimeouts,
    body_idle: Duration,
    keep_alive: bool,
    deadline: MatchDeadline,
}

/// Hyper supplies the message. Connection policy and flush ownership
/// reach the listener directly, independently of the request headers.
pub(super) struct IncomingRequest {
    pub(super) request: Request<Incoming>,
    pub(super) expired: CancellationToken,
    pub(super) flush: PendingFlush,
    pub(super) body_idle: Duration,
    pub(super) deadline: MatchDeadline,
}

impl Connection {
    /// Stop after the first request, for an exclusive debug attachment.
    pub fn single_request(mut self, deadline: MatchDeadline) -> Self {
        self.transport.deadline = deadline;
        self.transport.keep_alive = false;
        self
    }

    pub(super) async fn serve<F, Fut>(
        self,
        stop: CancellationToken,
        respond: F,
    ) -> Result<(), HttpError>
    where
        F: Fn(IncomingRequest) -> Fut,
        Fut: Future<Output = Result<Response<super::Body>, HttpError>>,
    {
        let (read, write) = self.stream.into_split();
        let reader = peer::Reader::new(read);
        let stream = tokio::io::join(reader.clone(), write);
        tokio::select! {
            biased;
            result = self.transport.serve(stream, stop, respond) => result,
            closed = reader.disconnected() => Err(closed),
        }
    }
}

impl IncomingConnections {
    /// Create a shared pool of connection permits for the bound socket.
    pub fn new(settings: ListenerSettings) -> Self {
        let places = settings
            .limits
            .max_connections
            .get()
            .min(Semaphore::MAX_PERMITS);
        Self {
            settings,
            slots: Arc::new(Semaphore::new(places)),
        }
    }

    /// Dropping this future returns any reserved place, including during backoff.
    pub async fn accept(&self) -> Connection {
        let slot = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .expect("this listener owns the semaphore and never closes it");
        let (stream, _) = retry_accept("HTTP", || self.settings.socket.accept()).await;
        Connection {
            stream,
            transport: Transport::new(
                slot,
                self.settings.limits.timeouts,
                self.settings.body_idle_secs,
            ),
        }
    }

    pub(super) async fn listen<F, Fut>(
        self,
        shutdown: CancellationToken,
        connections: TaskTracker,
        serve: F,
    ) where
        F: Fn(Connection) -> Fut,
        Fut: Future<Output = Result<(), HttpError>> + Send + 'static,
    {
        loop {
            let connection = tokio::select! {
                biased;
                () = shutdown.cancelled() => return,
                connection = self.accept() => connection,
            };
            let task = serve(connection);
            connections.spawn(async move {
                if let Err(error) = task.await {
                    tracing::debug!(%error, "HTTP connection closed");
                }
            });
        }
    }
}

/// Serves within the socket budget until shutdown. The handler may cancel its connection's
/// token to terminate the transport when an upload stalls.
pub async fn serve_http<F, Fut, B, E>(
    listener: TcpListener,
    limits: ListenerLimits,
    shutdown: CancellationToken,
    connections: TaskTracker,
    handle: F,
) where
    F: Fn(Request<Incoming>, CancellationToken) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<Response<B>, E>> + Send + 'static,
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let transport = IncomingConnections::new(ListenerSettings {
        socket: listener,
        limits,
        body_idle_secs: super::default_body_idle_secs(),
    });
    transport
        .listen(shutdown.clone(), connections, move |connection| {
            let handle = handle.clone();
            connection
                .transport
                .serve(connection.stream, shutdown.clone(), move |incoming| {
                    handle(incoming.request, incoming.expired)
                })
        })
        .await;
}

/// Retries failed accepts with bounded backoff. Dropping the future cancels the wait.
pub async fn retry_accept<T, Fut: Future<Output = io::Result<T>>>(
    listener: &'static str,
    mut accept: impl FnMut() -> Fut,
) -> T {
    let mut delay = Duration::from_millis(100);
    loop {
        match accept().await {
            Ok(connection) => return connection,
            Err(error) => {
                tracing::warn!(listener, %error, ?delay, "accept failed; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(5));
            }
        }
    }
}

impl Transport {
    fn new(slot: OwnedSemaphorePermit, timeouts: HttpTimeouts, body_idle_secs: NonZeroU32) -> Self {
        Self {
            slot,
            accepted: Instant::now(),
            timeouts,
            body_idle: Duration::from_secs(body_idle_secs.get().into()),
            keep_alive: true,
            deadline: MatchDeadline::None,
        }
    }

    async fn serve<S, F, Fut, B, E>(
        self,
        stream: S,
        shutdown: CancellationToken,
        handle: F,
    ) -> Result<(), HttpError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: Fn(IncomingRequest) -> Fut,
        Fut: Future<Output = Result<Response<B>, E>>,
        B: Body + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
    {
        let header_interval = Duration::from_secs(self.timeouts.header_timeout_secs.get().into());
        let first_deadline = self.accepted + header_interval;
        let received = Notify::new();
        let first_head = &received;
        let pending = PendingFlush::default();
        let mut writer = TimeoutWriter::new(Admitted {
            stream,
            _slot: self.slot,
            pending: pending.clone(),
        });
        writer.set_timeout(Some(Duration::from_secs(
            self.timeouts.write_idle_secs.get().into(),
        )));
        let expired = CancellationToken::new();
        let close = expired.clone();
        let service = hyper::service::service_fn(move |request| {
            first_head.notify_one();
            handle(IncomingRequest {
                request,
                expired: close.clone(),
                flush: pending.clone(),
                body_idle: self.body_idle,
                deadline: self.deadline,
            })
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .keep_alive(self.keep_alive)
            .header_read_timeout(header_interval)
            .serve_connection(TokioIo::new(Box::pin(writer)), service)
            .with_upgrades();
        tokio::select! {
            biased;
            () = shutdown.cancelled() => Err(HttpError::Shutdown),
            () = expired.cancelled() => Err(HttpError::UploadTimeout),
            () = first_header_timeout(first_deadline, &received) => {
                Err(HttpError::Io(io::Error::new(io::ErrorKind::TimedOut, "HTTP request head timed out")))
            }
            result = connection => {
                // A service can signal timeout or stop and complete on the same poll.
                if shutdown.is_cancelled() {
                    Err(HttpError::Shutdown)
                } else if expired.is_cancelled() {
                    Err(HttpError::UploadTimeout)
                } else {
                    result.map_err(classify)
                }
            }
        }
    }
}

/// Hyper starts its per-head clock when polled. Include time spent in the
/// host's hands for the first head only. Disarm on entry to the service so
/// this deadline never covers an upload, response or keep-alive interval.
async fn first_header_timeout(deadline: Instant, received: &Notify) {
    tokio::select! {
        biased;
        () = received.notified() => {}
        () = sleep_until(deadline) => return,
    }
    std::future::pending().await
}

fn classify(error: hyper::Error) -> HttpError {
    use std::error::Error;
    if error.is_parse() {
        return HttpError::Malformed;
    }
    if error.is_closed() || error.is_canceled() || error.is_incomplete_message() {
        return HttpError::Disconnected;
    }
    let mut inner = error.source();
    while let Some(cause) = inner {
        match cause.downcast_ref::<HttpError>() {
            Some(HttpError::Shutdown) => return HttpError::Shutdown,
            Some(HttpError::Disconnected) => return HttpError::Disconnected,
            Some(HttpError::UploadTimeout) => return HttpError::UploadTimeout,
            Some(HttpError::Malformed) => return HttpError::Malformed,
            _ => {}
        }
        if let Some(io) = cause.downcast_ref::<io::Error>() {
            if matches!(
                io.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
            ) {
                return HttpError::Disconnected;
            }
        }
        inner = cause.source();
    }
    HttpError::Io(io::Error::other(error))
}

#[cfg(test)]
mod tests;
