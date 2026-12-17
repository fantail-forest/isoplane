use isoplane_contracts::dispatch::{
    Accepted, Cancellation, Invocation, InvocationDispatcher, MatchDeadline, Refusal,
};
use isoplane_contracts::identity::InvocationTarget;
use isoplane_providers::application_metadata_source::{
    ApplicationMetadataSource, LookupError, RouteKey,
};
use std::sync::Arc;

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

    pub(crate) async fn resolve(&self, key: &RouteKey) -> Result<InvocationTarget, LookupError> {
        self.lookup.resolve(key).await
    }

    pub(crate) async fn dispatch(
        &self,
        target: InvocationTarget,
        work: Invocation,
        deadline: MatchDeadline,
        cancel: Cancellation,
    ) -> Result<Accepted, Refusal> {
        self.dispatcher
            .dispatch(target, work, deadline, cancel)
            .await
    }
}
