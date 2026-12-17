use crate::response_transport::ResponseTransport;
use crate::DispatchResult;
impl ResponseTransport {
    pub(crate) fn deliver(
        &self,
        dispatch_id: u64,
        result: Result<DispatchResult, tokio::sync::oneshot::error::RecvError>,
    ) {
        match result {
            Ok(mut result) => {
                // Only a completed guest dispatch owns its response body. A guest may
                // intentionally return any HTTP status, including a 5xx.
                if result.completion != isoplane_sandbox::wasm_sandbox::Completion::Done {
                    tracing::warn!(dispatch_id,
                            status = result.status, reason = ?result.trap,
                            "HTTP dispatch did not complete");
                    result.body = bytes::Bytes::new();
                    result
                        .headers
                        .retain(|(name, _)| name.eq_ignore_ascii_case("retry-after"));
                }
                if self.has_started() {
                    if let Some(error) = result.trap {
                        self.fail(error);
                    } else {
                        self.finish();
                    }
                } else {
                    if let Err(error) =
                        self.start_buffered(result.status, result.headers, result.body)
                    {
                        self.fail(format!("buffered response: {error:?}"));
                    }
                }
            }
            Err(error) => self.fail(format!("dispatch failed: {error}")),
        }
        if !self.has_owner() {
            self.acknowledge_settlement();
        }
        self.record_buffers(dispatch_id);
    }
}
