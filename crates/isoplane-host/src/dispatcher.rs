use async_trait::async_trait;
use isoplane_contracts::dispatch::{Dispatcher, RouteTarget};
use isoplane_contracts::guest::invocation::HttpRequest;
use isoplane_contracts::streams::{HttpExchange, HttpUpload};
use tracing::instrument::WithSubscriber;
use tracing::Instrument;

use crate::cell::{Cell, Target};
use crate::Revision;

impl Cell {
    async fn run_http_exchange(
        &self,
        target: &RouteTarget,
        req: HttpRequest,
        dispatch_permit: Box<dyn Send + Sync>,
        upload: std::sync::Arc<crate::bindings::request_body::RequestBodyScope>,
    ) -> anyhow::Result<HttpExchange> {
        let module = self.module_for(target)?;
        let route = req.path.clone();
        let record = self.http_record(&module, req);
        let dispatch_id = record.dispatch_id;
        let cell = self
            .me()
            .ok_or_else(|| anyhow::anyhow!("cell is shutting down"))?;
        let transport =
            crate::response_transport::ResponseTransport::new(self.cfg.response_queue_bytes);
        let output = transport.clone();
        let exchange_task = async move {
            let stream = output.clone();
            let result = cell
                .dispatch_http_async(
                    &module,
                    Target::Handler { route },
                    record,
                    Some(crate::cell::HttpDispatch {
                        dispatch_permit,
                        response: stream,
                        upload: Some(upload),
                    }),
                )
                .await;
            match result {
                Ok(mut result) => {
                    // Only a completed guest dispatch owns its response body. A guest may
                    // intentionally return any HTTP status, including a 5xx.
                    if result.completion != isoplane_engine::Completion::Done {
                        tracing::warn!(dispatch_id, app = %module.app, version = %module.version,
                            status = result.status, reason = ?result.trap,
                            "HTTP dispatch did not complete");
                        result.body = bytes::Bytes::new();
                        result
                            .headers
                            .retain(|(name, _)| name.eq_ignore_ascii_case("retry-after"));
                    }
                    if output.has_started() {
                        if let Some(error) = result.trap {
                            output.fail(error);
                        } else {
                            output.finish();
                        }
                    } else {
                        if let Err(error) =
                            output.start_buffered(result.status, result.headers, result.body)
                        {
                            output.fail(format!("buffered response: {error:?}"));
                        }
                    }
                }
                Err(error) => output.fail(format!("dispatch failed: {error}")),
            }
            if !output.has_owner() {
                output.acknowledge_settlement();
            }
            output.record_buffers(dispatch_id);
        };
        self.reactor().spawn(
            exchange_task
                .instrument(tracing::Span::current())
                .with_current_subscriber(),
        );
        transport.exchange().await
    }

    fn module_for(&self, target: &RouteTarget) -> anyhow::Result<Revision> {
        let module = Revision::new(&target.app, &target.version);
        let tenant = self.module_tenant(&module).ok_or_else(|| {
            anyhow::anyhow!(
                "cell `{}` has no template for {module}; \
                 the version was never registered here",
                self.cfg.name
            )
        })?;
        // The other half of `Cell::admits`: a route to the right module and
        // the wrong tenant is not served.
        anyhow::ensure!(
            tenant == target.tenant,
            "{module} on cell `{}` belongs to tenant `{tenant}`, not `{}`",
            self.cfg.name,
            target.tenant
        );
        Ok(module)
    }
}

#[async_trait]
impl Dispatcher for Cell {
    async fn dispatch_http_upload(
        &self,
        target: &RouteTarget,
        upload: HttpUpload,
    ) -> anyhow::Result<HttpExchange> {
        let body = if !upload.can_have_body || upload.body.remaining_bytes() == Some(0) {
            None
        } else {
            Some(upload.body)
        };
        let source =
            crate::bindings::request_body::RequestBodyScope::new(body, upload.can_have_body);
        self.run_http_exchange(target, upload.request, upload.dispatch_permit, source)
            .await
    }
}
