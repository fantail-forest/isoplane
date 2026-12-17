//! HTTP/1 ingress. All connections on the listener share one admission policy.
mod admission;
mod delivery;
mod headers;
mod listener;
mod reply;
mod trace;
mod transport;

pub use admission::AdmissionLimits;
pub use transport::{retry_accept, serve_http, HttpTimeouts, ListenerLimits};

use std::num::NonZeroU32;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::application_router::ApplicationRouter;
use crate::metrics::IngressMetrics;
use admission::RequestAdmission;
use bytes::Bytes;
use delivery::ResponseDelivery;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::observation::ExecutionObserver;
use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
use listener::RequestListener;
use reply::host_response;
use tokio::net::TcpListener;
use tracing::Instrument;

pub type Body = UnsyncBoxBody<Bytes, anyhow::Error>;

/// Default maximum wait for the next frame of an application upload.
pub const fn default_body_idle_secs() -> NonZeroU32 {
    NonZeroU32::new(30).expect("30 is positive")
}

#[derive(Clone)]
pub(crate) struct UploadDeadline {
    pub(crate) idle: Duration,
    pub(crate) expired: tokio_util::sync::CancellationToken,
}

/// HTTP entry point for a pre-bound listener or a host-supplied connection.
pub struct HTTPServer {
    listener: RequestListener,
    observer: Arc<dyn ExecutionObserver>,
    delivery: ResponseDelivery,
    metrics: Arc<IngressMetrics>,
}

struct ResponseMeasurement {
    metrics: Arc<IngressMetrics>,
    started: Instant,
}

impl Drop for ResponseMeasurement {
    fn drop(&mut self) {
        self.metrics.request_latency.record(self.started.elapsed());
    }
}

impl HTTPServer {
    /// Share one admission queue across all connections using this server.
    pub fn new(
        lookup: Arc<dyn ApplicationMetadataSource>,
        dispatcher: Arc<dyn InvocationDispatcher>,
        metrics: Arc<IngressMetrics>,
        limits: AdmissionLimits,
        observer: Arc<dyn ExecutionObserver>,
    ) -> Arc<Self> {
        let delivery = ResponseDelivery::new(
            ApplicationRouter::new(lookup, dispatcher),
            Arc::new(RequestAdmission::new(limits, metrics.clone())),
            metrics.clone(),
        );
        Arc::new(Self {
            listener: RequestListener::default(),
            observer,
            delivery,
            metrics,
        })
    }

    /// Stops HTTP admission and cancels accepted HTTP transports.
    /// This does not wait for guest activation or other host work to settle.
    pub fn shutdown(&self) {
        self.listener.shutdown.cancel();
    }

    /// Joins tracked transport cleanup after the listener's serve future has ended.
    pub async fn wait_for_shutdown(&self) {
        self.listener.transports.close();
        self.listener.transports.wait().await;
    }

    /// Serves until explicitly shut down; cancellation also stops accepted transports.
    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        limits: transport::ListenerLimits,
        body_idle_secs: NonZeroU32,
    ) -> anyhow::Result<()> {
        let _http_stop = self.listener.shutdown.clone().drop_guard();
        let local = listener.local_addr()?;
        tracing::info!(addr = %local, "serving HTTP");
        let server = self.clone();
        transport::serve_http(
            listener,
            limits,
            self.listener.shutdown.clone(),
            self.listener.transports.clone(),
            move |mut request, expired| {
                request.extensions_mut().insert(UploadDeadline {
                    idle: Duration::from_secs(body_idle_secs.get().into()),
                    expired,
                });
                server.clone().handle(request)
            },
        )
        .await;
        self.wait_for_shutdown().await;
        Ok(())
    }

    /// Handle one request on a connection supplied by the host.
    pub async fn handle(
        self: Arc<Self>,
        req: Request<Incoming>,
    ) -> Result<Response<Body>, hyper::Error> {
        let mut trace = trace::RequestTrace::new(&req, self.observer.clone());
        if self.listener.shutdown.is_cancelled() {
            trace.span().record("refusal", "shutting_down");
            return Ok(trace
                .response(host_response(StatusCode::SERVICE_UNAVAILABLE, &[]))
                .map(BodyExt::boxed_unsync));
        }
        let measurement = ResponseMeasurement {
            metrics: self.metrics.clone(),
            started: Instant::now(),
        };
        self.metrics.requests_total.fetch_add(1, Relaxed);
        self.metrics
            .route_generation
            .store(self.delivery.router.generation(), Relaxed);

        let Some(id) = isoplane_contracts::identity::InvocationId::issue() else {
            trace.span().record("refusal", "attempts_exhausted");
            return Ok(trace
                .response(host_response(StatusCode::SERVICE_UNAVAILABLE, &[]))
                .map(BodyExt::boxed_unsync));
        };
        trace.identify(id);
        let exchange = self.listener.receive(id, req);
        let span = trace.span();
        let resp = self
            .delivery
            .deliver(exchange, &mut trace)
            .instrument(span)
            .await;
        self.metrics.committed[usize::from(resp.status().as_u16() / 100).min(5)]
            .fetch_add(1, Relaxed);
        Ok(trace
            .response(resp)
            .map(|body| reply::hold_until_body_end(body.boxed_unsync(), measurement)))
    }
}
