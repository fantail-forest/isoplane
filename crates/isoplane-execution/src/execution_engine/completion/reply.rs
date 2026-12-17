use crate::execution_engine::InvocationReply;
use isoplane_sandbox::wasm_sandbox::streams::ReplyStream;
pub(crate) fn deliver(
    stream: &ReplyStream,
    dispatch_id: u64,
    result: Result<InvocationReply, tokio::sync::oneshot::error::RecvError>,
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
            if stream.has_started() {
                if let Some(error) = result.trap {
                    stream.fail(error);
                } else {
                    stream.finish();
                }
            } else {
                if let Err(error) =
                    stream.start_buffered(result.status, result.headers, result.body)
                {
                    stream.fail(format!("buffered response: {error:?}"));
                }
            }
        }
        Err(error) => stream.fail(format!("dispatch failed: {error}")),
    }
    if !stream.has_owner() {
        stream.acknowledge_settlement();
    }
    stream.record_buffers(dispatch_id);
}
