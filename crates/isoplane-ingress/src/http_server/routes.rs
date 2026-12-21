//! A listener binds lookup and dispatch together. Only a development host
//! receives a publisher. An application router never changes its generation.
use crate::{application_router::ApplicationRouter, IngressMetrics};
use isoplane_contracts::dispatch::InvocationDispatcher;
use isoplane_providers::application_metadata_source::RouteLookup;
use parking_lot::RwLock;
use std::sync::Arc;

type Current = Arc<RwLock<Option<Arc<ApplicationRouter>>>>;

/// Only the session that owns a reloadable listener can change this pair.
/// An in-flight request always uses the dispatcher that issued its target.
pub struct RoutePublisher {
    current: Current,
    metrics: Arc<IngressMetrics>,
}

impl RoutePublisher {
    /// Bind the local catalog to this listener's generation gauge.
    pub fn route_observer(&self) -> impl Fn(u64) + Send + Sync + 'static {
        self.metrics.route_observer()
    }

    /// Replace the lookup and dispatcher atomically for subsequent heads.
    pub fn publish(&mut self, lookup: RouteLookup, dispatcher: Arc<dyn InvocationDispatcher>) {
        let router = Arc::new(ApplicationRouter::new(lookup, dispatcher));
        let previous = self.current.write().replace(router);
        // Release provider ownership outside the selection lock.
        drop(previous);
    }

    /// While a prepared replacement starts, return unavailable for new heads.
    pub fn withdraw(&mut self) {
        let previous = self.current.write().take();
        drop(previous);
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
    pub(super) fn fixed(lookup: RouteLookup, dispatcher: Arc<dyn InvocationDispatcher>) -> Self {
        Self(Selection::Fixed(Arc::new(ApplicationRouter::new(
            lookup, dispatcher,
        ))))
    }

    pub(super) fn reloadable(metrics: Arc<IngressMetrics>) -> (Self, RoutePublisher) {
        let current = Current::default();
        (
            Self(Selection::Reloadable(current.clone())),
            RoutePublisher { current, metrics },
        )
    }

    pub(super) fn snapshot(&self) -> Option<Arc<ApplicationRouter>> {
        match &self.0 {
            Selection::Fixed(router) => Some(router.clone()),
            Selection::Reloadable(current) => current.read().clone(),
        }
    }
}
