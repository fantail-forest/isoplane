use isoplane_contracts::dispatch::{
    Accepted, Cancellation, Invocation, InvocationDispatcher, MatchDeadline, Refusal,
};
use isoplane_contracts::identity::InvocationTarget;
use isoplane_providers::application_metadata_source::{
    ApplicationMetadataSource, LookupError, RouteKey,
};
use std::sync::Arc;

/// Preserve the refusing boundary so only the HTTP source chooses a status.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RouteError {
    #[error(transparent)]
    Lookup(#[from] LookupError),
    #[error(transparent)]
    Refused(#[from] Refusal),
}

/// Resolves once before a source waits for capacity. Submission consumes that
/// exact right. The router neither owns the source's transport nor retries it.
pub(crate) struct ApplicationRouter {
    lookup: Arc<dyn ApplicationMetadataSource>,
    dispatcher: Arc<dyn InvocationDispatcher>,
}

impl ApplicationRouter {
    pub(crate) fn new(
        lookup: Arc<dyn ApplicationMetadataSource>,
        dispatcher: Arc<dyn InvocationDispatcher>,
    ) -> Self {
        Self { lookup, dispatcher }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.lookup.generation()
    }

    pub(crate) async fn resolve(&self, key: &RouteKey) -> Result<InvocationTarget, RouteError> {
        self.lookup.resolve(key).await.map_err(Into::into)
    }

    pub(crate) async fn dispatch(
        &self,
        target: InvocationTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, RouteError> {
        self.dispatcher
            .dispatch(target, work, deadline, cancel)
            .await
            .map_err(Into::into)
    }
}
