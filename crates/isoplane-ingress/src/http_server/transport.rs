mod peer;
use super::{HttpError, ListenerSettings};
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
pub(crate) struct PendingFlush(Arc<parking_lot::Mutex<Vec<OwnedSemaphorePermit>>>);

pub(crate) struct Delivery {
    pending: Option<PendingFlush>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Delivery {
    pub(crate) fn new(pending: Option<PendingFlush>, permit: OwnedSemaphorePermit) -> Self {
        Self {
            pending,
            permit: Some(permit),
        }
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        if let (Some(pending), Some(permit)) = (&self.pending, self.permit.take()) {
            pending.0.lock().push(permit);
        }
    }
}

// Hyper takes ownership of the transport on upgrade.
struct Admitted<S> {
    stream: S,
    accepted: Instant,
    keep_alive: bool,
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
            self.pending.0.lock().clear();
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

/// Owns one accepted socket, its admission place and transport limits.
pub struct Connection {
    admitted: Admitted<TcpStream>,
    limits: ListenerLimits,
    body_idle: Duration,
    deadline: isoplane_contracts::dispatch::MatchDeadline,
}

impl Connection {
    /// Stop after the first request, for an exclusive debug attachment.
    pub fn single_request(mut self, deadline: isoplane_contracts::dispatch::MatchDeadline) -> Self {
        self.deadline = deadline;
        self.admitted.keep_alive = false;
        self
    }

    pub(super) async fn serve<F, Fut>(
        self,
        stop: CancellationToken,
        respond: F,
    ) -> Result<(), HttpError>
    where
        F: Fn(Request<Incoming>) -> Fut,
        Fut: Future<Output = Result<Response<super::Body>, HttpError>>,
    {
        let Self {
            admitted,
            limits,
            body_idle,
            deadline,
        } = self;
        let (read, write) = admitted.stream.into_split();
        let reader = peer::Reader::new(read);
        let transport = Admitted {
            stream: tokio::io::join(reader.clone(), write),
            accepted: admitted.accepted,
            keep_alive: admitted.keep_alive,
            _slot: admitted._slot,
            pending: admitted.pending,
        };
        let serving = serve_connection(transport, limits, stop, |mut request, expired| {
            request.extensions_mut().insert(super::UploadDeadline {
                idle: body_idle,
                expired,
            });
            request.extensions_mut().insert(deadline);
            respond(request)
        });
        tokio::select! {
            biased;
            result=serving=>result,
            closed=reader.disconnected()=>Err(closed),
        }
    }
}

impl IncomingConnections {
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
            admitted: Admitted {
                stream,
                accepted: Instant::now(),
                keep_alive: true,
                _slot: slot,
                pending: PendingFlush::default(),
            },
            limits: self.settings.limits,
            deadline: Default::default(),
            body_idle: Duration::from_secs(self.settings.body_idle_secs.get().into()),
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
                ()=shutdown.cancelled()=>return,
                connection=self.accept()=>connection,
            };
            let task = serve(connection);
            connections.spawn(async move {
                if let Err(error) = task.await {
                    tracing::debug!(%error,"HTTP connection closed");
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
            serve_connection(
                connection.admitted,
                limits,
                shutdown.clone(),
                handle.clone(),
            )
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

async fn serve_connection<S, F, Fut, B, E>(
    stream: Admitted<S>,
    limits: ListenerLimits,
    shutdown: CancellationToken,
    handle: F,
) -> Result<(), HttpError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn(Request<Incoming>, CancellationToken) -> Fut,
    Fut: Future<Output = Result<Response<B>, E>>,
    B: Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let header_interval = Duration::from_secs(limits.timeouts.header_timeout_secs.get().into());
    let first_deadline = stream.accepted + header_interval;
    let received = Notify::new();
    let first_head = &received;
    let keep_alive = stream.keep_alive;
    let pending = stream.pending.clone();
    let mut writer = TimeoutWriter::new(stream);
    writer.set_timeout(Some(Duration::from_secs(
        limits.timeouts.write_idle_secs.get().into(),
    )));
    let expired = CancellationToken::new();
    let close = expired.clone();
    let service = hyper::service::service_fn(move |mut request: Request<Incoming>| {
        first_head.notify_one();
        request.extensions_mut().insert(pending.clone());
        handle(request, close.clone())
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .keep_alive(keep_alive)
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
