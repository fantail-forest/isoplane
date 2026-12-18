//! A listener binds lookup and dispatch together. Only a development host
//! receives a publisher. An application router never changes its generation.
use crate::application_router::ApplicationRouter;
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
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

/// Response delivery can take a snapshot but cannot publish or withdraw.
pub(super) struct Routing(Selection);

enum Selection {
    Fixed(Arc<ApplicationRouter>),
    Reloadable(Current),
}

impl Routing {
    pub(super) fn fixed(
        lookup: Arc<dyn ApplicationMetadataSource>,
        dispatcher: Arc<dyn InvocationDispatcher>,
    ) -> Self {
        Self(Selection::Fixed(Arc::new(ApplicationRouter::new(
            lookup, dispatcher,
        ))))
    }

    pub(super) fn reloadable() -> (Self, RoutePublisher) {
        let current = Current::default();
        (
            Self(Selection::Reloadable(current.clone())),
            RoutePublisher(current),
        )
    }

    pub(super) fn snapshot(&self) -> Option<Arc<ApplicationRouter>> {
        match &self.0 {
            Selection::Fixed(router) => Some(router.clone()),
            Selection::Reloadable(current) => current.read().clone(),
        }
    }
}
