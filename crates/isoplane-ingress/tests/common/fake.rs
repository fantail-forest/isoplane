use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use async_trait::async_trait;

use isoplane_contracts::dispatch::Invocation;
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::identity::{CodeTier, InvocationTarget};
use isoplane_contracts::streams::{HttpBody, HttpResponseBody, Reply, ResponseDisposition};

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
        mut upload: Invocation,
        deadline: isoplane_contracts::dispatch::MatchDeadline,
        cancel: isoplane_contracts::dispatch::Cancellation,
    ) -> Result<isoplane_contracts::dispatch::Accepted, isoplane_contracts::dispatch::Refusal> {
        if cancel.is_cancelled() {
            return Err(isoplane_contracts::dispatch::Refusal::Cancelled);
        }
        if deadline.expired() {
            return Err(isoplane_contracts::dispatch::Refusal::Expired);
        }
        let req = upload.request;
        let mut uploaded = Vec::new();
        while let Some(chunk) = upload
            .body
            .read()
            .await
            .map_err(|_| isoplane_contracts::dispatch::Refusal::Cancelled)?
        {
            uploaded.extend(chunk);
        }
        self.http_dispatches.fetch_add(1, Relaxed);
        let body = serde_json::json!({
            "app": target.app(),
            "version": target.version(),
            "tenant": target.tenant(),
            "tier": match target.tier() { CodeTier::Fast => "fast", CodeTier::Optimized => "optimized" },
            "method": req.method,
            "path": req.path,
            "headers": req.headers,
            "body": uploaded,
        });
        Ok(accepted(complete(
            200,
            vec![
                ("content-type".into(), "application/json".into()),
                ("x-isoplane-version".into(), target.version().to_owned()),
            ],
            body.to_string().into_bytes(),
        )))
    }
}

fn complete(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Reply {
    Reply {
        status,
        headers,
        body: Box::new(CompleteBody(Some(body))),
    }
}

/// A response body that was complete before the proxy saw its head.
struct CompleteBody(Option<Vec<u8>>);

#[async_trait]
impl HttpBody for CompleteBody {
    fn remaining_bytes(&self) -> Option<u64> {
        Some(self.0.as_ref().map_or(0, |body| body.len() as u64))
    }

    async fn read(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.0.take().filter(|body| !body.is_empty()))
    }
}

#[async_trait]
impl HttpResponseBody for CompleteBody {
    async fn finish(self: Box<Self>, _: ResponseDisposition) -> anyhow::Result<()> {
        Ok(())
    }
}

pub fn accepted(reply: Reply) -> isoplane_contracts::dispatch::Accepted {
    use isoplane_contracts::{
        dispatch::Accepted,
        identity::InvocationId,
        outcome::{Outcome, TerminalReason},
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let invocation = InvocationId(1);
    tx.send(Outcome {
        invocation,
        reason: TerminalReason::Success,
        instance: None,
        occupied_ns: Some(0),
        slices: 1,
    })
    .unwrap();
    Accepted::new(invocation, async move { Ok(reply) }, rx)
}
