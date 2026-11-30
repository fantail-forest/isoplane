use std::num::NonZeroU32;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{HeaderValue, RETRY_AFTER};
use hyper::{Request, Response, StatusCode};
use isoplane_abi::host::Dispatcher;
use tokio::net::TcpListener;
use tracing::Instrument;

use crate::metrics::ProxyMetrics;
use crate::response::host_response;
use crate::routes::RouteResolver;
use crate::shed::{AdmissionControl, Admit, ShedConfig};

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

pub struct Proxy {
    pub routes: Arc<dyn RouteResolver>,
    pub dispatcher: Arc<dyn Dispatcher>,
    pub metrics: Arc<ProxyMetrics>,
    admission: Arc<AdmissionControl>,
    shutdown: tokio_util::sync::CancellationToken,
    pub(crate) transports: tokio_util::task::TaskTracker,
}

struct ResponseMeasurement {
    metrics: Arc<ProxyMetrics>,
    started: Instant,
}

impl Drop for ResponseMeasurement {
    fn drop(&mut self) {
        self.metrics.request_latency.record(self.started.elapsed());
    }
}

impl Proxy {
    pub fn new(
        routes: Arc<dyn RouteResolver>,
        dispatcher: Arc<dyn Dispatcher>,
        metrics: Arc<ProxyMetrics>,
        shed: ShedConfig,
    ) -> Arc<Self> {
        Arc::new(Proxy {
            admission: Arc::new(AdmissionControl::new(shed, metrics.clone())),
            routes,
            dispatcher,
            metrics,
            shutdown: tokio_util::sync::CancellationToken::new(),
            transports: tokio_util::task::TaskTracker::new(),
        })
    }

    /// Stops HTTP admission and cancels accepted HTTP transports.
    /// This does not wait for guest activation or other host work to settle.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Joins tracked transport cleanup after the listener's serve future has ended.
    pub async fn wait_for_shutdown(&self) {
        self.transports.close();
        self.transports.wait().await;
    }

    /// Serves until explicitly shut down; cancellation also stops accepted transports.
    pub async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        limits: crate::listener::ListenerLimits,
        body_idle_secs: NonZeroU32,
    ) -> anyhow::Result<()> {
        let _http_stop = self.shutdown.clone().drop_guard();
        let local = listener.local_addr()?;
        tracing::info!(addr = %local, "proxy listening (plaintext)");
        let proxy = self.clone();
        crate::listener::serve_http(
            listener,
            limits,
            self.shutdown.clone(),
            self.transports.clone(),
            move |mut request, expired| {
                request.extensions_mut().insert(UploadDeadline {
                    idle: Duration::from_secs(body_idle_secs.get().into()),
                    expired,
                });
                proxy.clone().handle(request)
            },
        )
        .await;
        self.wait_for_shutdown().await;
        Ok(())
    }

    pub async fn handle(
        self: Arc<Self>,
        req: Request<Incoming>,
    ) -> Result<Response<Body>, hyper::Error> {
        let trace = crate::request_trace::RequestTrace::new(&req);
        if self.shutdown.is_cancelled() {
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
            .store(self.routes.generation(), Relaxed);

        let resp = self.route_and_dispatch(req).instrument(trace.span()).await;
        Ok(trace
            .response(resp)
            .map(|body| crate::response::hold_until_body_end(body.boxed_unsync(), measurement)))
    }

    async fn route_and_dispatch(self: &Arc<Self>, req: Request<Incoming>) -> Response<Body> {
        let host = match req.headers().get(hyper::header::HOST) {
            Some(host) => host.to_str().ok(),
            None => req.uri().host(),
        }
        .unwrap_or_default();
        let path = req.uri().path().to_string();

        // Before route resolution: an overloaded node should spend as little
        // as possible on a request it is about to refuse.
        let permit = match self.admission.admit().await {
            Admit::Granted { _permit } => _permit,
            Admit::Shed => {
                tracing::Span::current().record("refusal", "overloaded");
                return host_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &[(RETRY_AFTER, HeaderValue::from_static("1"))],
                );
            }
        };

        let Some(target) = self.routes.resolve(host, &path) else {
            tracing::Span::current().record("refusal", "no_route");
            self.metrics.requests_404.fetch_add(1, Relaxed);
            return host_response(StatusCode::NOT_FOUND, &[]);
        };
        let span = tracing::Span::current();
        span.record("app", &target.app);
        span.record("version", &target.version);
        span.record("tier", tracing::field::debug(target.tier));
        self.metrics.note_tier(target.tier);

        let response = self.dispatch_http(req, &target).await;
        response.map(|body| crate::response::hold_until_body_end(body, (permit, target)))
    }
}
