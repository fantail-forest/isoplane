//! The completion owner can collect a buffered result or observe that
//! streaming is still in progress. It never takes the guest handle table.
use super::{RequestStreams, ResponseHandle};
use bytes::Bytes;
use isoplane_contracts::streams::ReplyHead;

pub enum ReplyOutput {
    Empty,
    Buffered(ReplyHead, Bytes),
    /// A caller without a streaming transport receives the initial bytes.
    Streaming(Option<(ReplyHead, Bytes)>),
}

impl RequestStreams {
    /// The execution owner takes an available response while settling a slice.
    pub fn collect_reply(&self, handle: Option<ResponseHandle>, attached: bool) -> ReplyOutput {
        let Some(handle) = handle else {
            return ReplyOutput::Empty;
        };
        let mut replies = self.replies.lock();
        let Some(response) = replies.get(handle) else {
            return ReplyOutput::Empty;
        };
        if let Some(head) = response.streaming().filter(|_| !response.finished) {
            return ReplyOutput::Streaming((!attached).then(|| {
                (
                    ReplyHead {
                        status: head.status,
                        headers: head.headers.clone(),
                    },
                    head.body.clone().into(),
                )
            }));
        }
        let Some(body) = replies.take_body(handle) else {
            return ReplyOutput::Empty;
        };
        let Some(head) = replies.take(handle).and_then(|response| response.head) else {
            return ReplyOutput::Empty;
        };
        ReplyOutput::Buffered(
            ReplyHead {
                status: head.status,
                headers: head.headers,
            },
            body,
        )
    }
}
