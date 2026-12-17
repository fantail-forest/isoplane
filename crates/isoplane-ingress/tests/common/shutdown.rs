use async_trait::async_trait;
use isoplane_contracts::dispatch::Invocation;
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_contracts::identity::InvocationTarget;
use isoplane_contracts::streams::{HttpBody, HttpResponseBody, Reply, ResponseDisposition};
use tokio_util::sync::CancellationToken;

pub struct BlockedResponse {
    pub polled: CancellationToken,
    pub dropped: CancellationToken,
}

struct PendingBody {
    polled: CancellationToken,
    dropped: CancellationToken,
}

impl Drop for PendingBody {
    fn drop(&mut self) {
        self.dropped.cancel();
    }
}

#[async_trait]
impl HttpBody for PendingBody {
    async fn read(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.polled.cancel();
        std::future::pending().await
    }
}

#[async_trait]
impl HttpResponseBody for PendingBody {
    async fn finish(self: Box<Self>, _: ResponseDisposition) -> anyhow::Result<()> {
        Ok(())
    }
}

#[async_trait]
impl InvocationDispatcher for BlockedResponse {
    async fn dispatch(
        &self,
        target: InvocationTarget,
        upload: Invocation,
        deadline: isoplane_contracts::dispatch::MatchDeadline,
        cancel: isoplane_contracts::dispatch::Cancellation,
    ) -> Result<isoplane_contracts::dispatch::Accepted, isoplane_contracts::dispatch::Refusal> {
        if target.app() == "news" {
            return super::common::fake::FakeDispatcher::new()
                .dispatch(target, upload, deadline, cancel)
                .await;
        }
        Ok(super::common::fake::accepted(Reply {
            status: 200,
            headers: vec![],
            body: Box::new(PendingBody {
                polled: self.polled.clone(),
                dropped: self.dropped.clone(),
            }),
        }))
    }
}
