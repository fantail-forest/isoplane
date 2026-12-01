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
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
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
pub(crate) struct PendingFlush(Arc<parking_lot::Mutex<Vec<crate::shed::Permits>>>);

pub(crate) struct Delivery {
    pending: Option<PendingFlush>,
    permit: Option<crate::shed::Permits>,
}

impl Delivery {
    pub(crate) fn new(pending: Option<PendingFlush>, permit: crate::shed::Permits) -> Self {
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
    let slots = Arc::new(Semaphore::new(
        limits.max_connections.get().min(Semaphore::MAX_PERMITS),
    ));
    loop {
        let accepting = async {
            let slot = slots
                .clone()
                .acquire_owned()
                .await
                .expect("this listener owns the semaphore and never closes it");
            let (stream, _) = retry_accept("HTTP", || listener.accept()).await;
            Admitted {
                stream,
                _slot: slot,
                pending: PendingFlush::default(),
            }
        };
        let transport = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            transport = accepting => transport,
        };
        connections.spawn(serve_connection(
            transport,
            limits,
            shutdown.clone(),
            handle.clone(),
        ));
    }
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
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: Fn(Request<Incoming>, CancellationToken) -> Fut,
    Fut: Future<Output = Result<Response<B>, E>>,
    B: Body + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    E: Into<Box<dyn std::error::Error + Send + Sync>> + 'static,
{
    let pending = stream.pending.clone();
    let mut writer = TimeoutWriter::new(stream);
    writer.set_timeout(Some(Duration::from_secs(
        limits.timeouts.write_idle_secs.get().into(),
    )));
    let expired = CancellationToken::new();
    let close = expired.clone();
    let service = hyper::service::service_fn(move |mut request: Request<Incoming>| {
        request.extensions_mut().insert(pending.clone());
        handle(request, close.clone())
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(
            limits.timeouts.header_timeout_secs.get().into(),
        ))
        .serve_connection(TokioIo::new(Box::pin(writer)), service)
        .with_upgrades();
    tokio::select! {
        biased;
        () = shutdown.cancelled() => {},
        () = expired.cancelled() => tracing::debug!("HTTP upload timed out"),
        result = connection => if let Err(error) = result {
            tracing::debug!(%error, "HTTP connection closed");
        },
    }
}

#[cfg(test)]
mod tests;
