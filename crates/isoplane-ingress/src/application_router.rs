use isoplane_contracts::dispatch::{
    Accepted, Cancellation, Invocation, InvocationDispatcher, MatchDeadline, Refusal,
};
use isoplane_contracts::identity::InvocationTarget;
use isoplane_providers::application_metadata_source::{
    ApplicationMetadataSource, LookupError, RouteKey,
};
use parking_lot::RwLock;
use std::sync::Arc;

type Current = Arc<RwLock<Option<Arc<ApplicationRouter>>>>;

/// Only the session that owns a reloadable listener can change this pair.
/// An in-flight request always uses the dispatcher that issued its target.
pub struct RoutePublisher(Current);

impl RoutePublisher {
    pub fn publish(
        &mut self,
        lookup: Arc<dyn ApplicationMetadataSource>,
        dispatcher: Arc<dyn InvocationDispatcher>,
    ) {
        *self.0.write() = Some(Arc::new(ApplicationRouter::new(lookup, dispatcher)));
    }

    /// While a prepared replacement starts, return unavailable for new heads.
    pub fn withdraw(&mut self) {
        self.0.write().take();
    }
}

impl Drop for RoutePublisher {
    fn drop(&mut self) {
        self.withdraw()
    }
}

pub(crate) enum Routing {
    Fixed(Arc<ApplicationRouter>),
    Reloadable(Current),
}

impl Routing {
    pub(crate) fn reloadable() -> (Self, RoutePublisher) {
        let current = Current::default();
        (Self::Reloadable(current.clone()), RoutePublisher(current))
    }
    pub(crate) fn snapshot(&self) -> Option<Arc<ApplicationRouter>> {
        match self {
            Self::Fixed(router) => Some(router.clone()),
            Self::Reloadable(current) => current.read().clone(),
        }
    }
}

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
