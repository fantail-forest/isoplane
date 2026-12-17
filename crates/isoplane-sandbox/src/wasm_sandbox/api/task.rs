//! Propagate the caller's accounting scope to a resolver or HTTP driver.
use std::{future::Future, pin::Pin, sync::Arc};

/// One owned reactor job. Its caller retains cancellation authority.
pub type ReactorTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// Execution supplies accounting and any background allowance checks.
pub trait OperationScope: Send + Sync + 'static {
    fn measured(&self, job: ReactorTask) -> ReactorTask;
}

tokio::task_local! {
    static CURRENT:Arc<dyn OperationScope>;
}

/// Install the scope only while the job is being polled.
pub async fn scoped(owner: Arc<dyn OperationScope>, job: impl Future<Output = ()>) {
    CURRENT.scope(owner, job).await
}

/// Capture before spawning. Reading the scope on the new task would lose it.
pub fn inherit(job: impl Future<Output = ()> + Send + 'static) -> impl Future<Output = ()> + Send {
    let parent = CURRENT.try_with(Clone::clone).ok();
    async move {
        if let Some(owner) = parent {
            owner.measured(Box::pin(job)).await
        } else {
            job.await
        }
    }
}
