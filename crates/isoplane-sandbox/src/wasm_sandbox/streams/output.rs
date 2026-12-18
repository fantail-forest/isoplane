//! The completion owner can collect a buffered result or observe that
//! streaming is still in progress. It never takes the guest handle table.
use super::handles::ReplyHandles;
use bytes::Bytes;
use isoplane_contracts::streams::ReplyHead;

pub enum ReplyOutput {
    Empty,
    Buffered(ReplyHead, Bytes),
    /// A caller without a streaming transport receives the initial bytes.
    Streaming(Option<(ReplyHead, Bytes)>),
}

impl ReplyHandles {
    pub(in crate::wasm_sandbox) fn collect(
        &mut self,
        handle: Option<u32>,
        attached: bool,
    ) -> ReplyOutput {
        let Some(handle) = handle else {
            return ReplyOutput::Empty;
        };
        let Some(response) = self.get(handle) else {
            return ReplyOutput::Empty;
        };
        if response.head.streaming && !response.finished {
            return ReplyOutput::Streaming((!attached).then(|| {
                (
                    ReplyHead {
                        status: response.head.status,
                        headers: response.head.headers.clone(),
                    },
                    response.body().into(),
                )
            }));
        }
        let Some(body) = self.take_body(handle) else {
            return ReplyOutput::Empty;
        };
        let Some(response) = self.take(handle) else {
            return ReplyOutput::Empty;
        };
        ReplyOutput::Buffered(
            ReplyHead {
                status: response.head.status,
                headers: response.head.headers,
            },
            body,
        )
    }
}
