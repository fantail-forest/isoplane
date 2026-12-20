use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use async_trait::async_trait;

use isoplane_contracts::dispatch::Invocation;
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::identity::{CodeTier, InvocationTarget};
use isoplane_contracts::streams::{BodyReader, Disposition, Reply, ReplyReader};

pub struct FakeDispatcher {
    http_dispatches: AtomicU64,
}

impl Default for FakeDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDispatcher {
    pub fn new() -> Self {
        FakeDispatcher {
            http_dispatches: AtomicU64::new(0),
        }
    }

    pub fn http_dispatches(&self) -> u64 {
        self.http_dispatches.load(Relaxed)
    }
}

#[async_trait]
impl InvocationDispatcher for FakeDispatcher {
    async fn dispatch(
        &self,
        target: InvocationTarget,
        work: Invocation,
        deadline: isoplane_contracts::dispatch::MatchDeadline,
        cancel: isoplane_contracts::dispatch::Cancellation,
    ) -> Result<isoplane_contracts::dispatch::Accepted, isoplane_contracts::dispatch::Refusal> {
        if cancel.is_cancelled() {
            return Err(isoplane_contracts::dispatch::Refusal::Cancelled);
        }
        if deadline.expired() {
            return Err(isoplane_contracts::dispatch::Refusal::Expired);
        }
        let isoplane_contracts::dispatch::Payload::Http {
            head: req,
            mut upload,
        } = work.payload;
        let mut uploaded = Vec::new();
        while let Some(chunk) = upload
            .reader
            .read()
            .await
            .map_err(|_| isoplane_contracts::dispatch::Refusal::Cancelled)?
        {
            uploaded.extend(chunk);
        }
        self.http_dispatches.fetch_add(1, Relaxed);
        let target = target.into_local()?;
        let body = serde_json::json!({
            "app": target.revision().app,
            "version": target.revision().version,
            "tenant": target.tenant(),
            "tier": match target.tier() { CodeTier::Fast => "fast", CodeTier::Optimized => "optimized" },
            "method": req.method,
            "path": req.path,
            "query":req.query,
            "uri":req.uri,
            "headers": req.headers,
            "body": uploaded,
        });
        Ok(accepted(
            work.id,
            complete(
                200,
                vec![
                    ("content-type".into(), "application/json".into()),
                    (
                        "x-isoplane-version".into(),
                        target.revision().version.to_string(),
                    ),
                ],
                body.to_string().into_bytes(),
            ),
        ))
    }
}

fn complete(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Reply {
    Reply {
        head: isoplane_contracts::streams::ReplyHead { status, headers },
        body: Box::new(CompleteBody(Some(body))),
    }
}

/// A response body that was complete before the proxy saw its head.
struct CompleteBody(Option<Vec<u8>>);

#[async_trait]
impl BodyReader for CompleteBody {
    fn remaining_bytes(&self) -> Option<u64> {
        Some(self.0.as_ref().map_or(0, |body| body.len() as u64))
    }

    async fn read(&mut self) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
        Ok(self.0.take().filter(|body| !body.is_empty()))
    }
}

#[async_trait]
impl ReplyReader for CompleteBody {
    async fn finish(
        self: Box<Self>,
        _: Disposition,
    ) -> Result<(), isoplane_contracts::streams::StreamError> {
        Ok(())
    }
}

pub fn accepted(
    invocation: isoplane_contracts::identity::InvocationId,
    reply: Reply,
) -> isoplane_contracts::dispatch::Accepted {
    use isoplane_contracts::{
        dispatch::Accepted,
        outcome::{Outcome, TerminalReason},
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    tx.send(Outcome {
        invocation,
        reason: TerminalReason::Success,
        instance: None,
        budget: None,
        occupied_ns: Some(0),
        slices: 1,
    })
    .unwrap();
    Accepted::new(invocation, async move { Ok(reply) }, rx)
}
