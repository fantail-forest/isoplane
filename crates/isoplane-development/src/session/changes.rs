//! One synchronization point orders stop, debug exclusion, replacement
//! and publication. No build, guest call or native callback runs under it.
use super::{
    activation::ActiveRevision,
    project::{Build, PreparedRevision, Project},
    Events, Failure, SessionEvent,
};
use isoplane_ingress::http_server::RoutePublisher;
use parking_lot::Mutex;
use std::{net::SocketAddr, sync::Arc};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct Changes {
    state: Mutex<State>,
    changed: Arc<Notify>,
    stop: CancellationToken,
}

#[derive(Default)]
struct State {
    started: bool,
    policy: EntryPolicy,
    pending: Option<Change>,
}

#[derive(Default)]
pub(super) enum EntryPolicy {
    #[default]
    Ordinary,
    #[cfg(feature = "local-debug")]
    Debug(crate::debug::DebugControl),
}

impl EntryPolicy {
    fn endpoint(&self) -> Option<SocketAddr> {
        match self {
            Self::Ordinary => None,
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => Some(debug.endpoint()),
        }
    }
    fn busy(&self) -> bool {
        match self {
            Self::Ordinary => false,
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => debug.active(),
        }
    }
    fn pause(&self) {
        #[cfg(feature = "local-debug")]
        if let Self::Debug(debug) = self {
            debug.pause()
        }
    }
    fn resume(&self) {
        #[cfg(feature = "local-debug")]
        if let Self::Debug(debug) = self {
            debug.resume()
        }
    }
    fn stop(&self) {
        #[cfg(feature = "local-debug")]
        if let Self::Debug(debug) = self {
            debug.stop()
        }
    }
}

struct Change {
    build: Build,
    fallback: Option<Build>,
}

impl Change {
    fn new(build: Build, previous: Option<Self>) -> Self {
        let fallback = if build.options.debug_endpoint.is_none() {
            previous.and_then(|prior| {
                if prior.build.options.debug_endpoint.is_some() {
                    Some(prior.build)
                } else {
                    prior.fallback
                }
            })
        } else {
            None
        };
        Self { build, fallback }
    }
}

enum Action {
    Prepare(Box<Change>),
    Replace,
    Stop,
}

impl Changes {
    pub(super) fn begin(&self) -> Result<(), Failure> {
        let mut state = self.state.lock();
        if state.started {
            return Err(Failure::AlreadyStarted);
        }
        state.started = true;
        Ok(())
    }

    pub(super) fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    /// A listener or builder may stop its own work, never the session.
    pub(super) fn stop_signal(&self) -> CancellationToken {
        self.stop.child_token()
    }

    pub(super) fn on_idle(&self) -> impl Fn() + Send + Sync + 'static {
        let changed = self.changed.clone();
        move || changed.notify_one()
    }

    pub(super) fn attached(&self) -> bool {
        self.endpoint().is_some()
    }

    fn endpoint(&self) -> Option<SocketAddr> {
        self.state.lock().policy.endpoint()
    }

    pub(super) fn offer(&self, build: Build) -> Result<(), Failure> {
        let mut state = self.state.lock();
        if self.stopped() {
            return Err(Failure::Stopped);
        }
        state.policy.pause();
        let previous = state.pending.take();
        state.pending = Some(Change::new(build, previous));
        self.changed.notify_one();
        Ok(())
    }

    fn failed(&self, fallback: Option<Build>, prepared: bool) {
        let mut state = self.state.lock();
        if self.stopped() {
            return;
        }
        if state.pending.is_none() && state.policy.endpoint().is_some() {
            state.pending = fallback.map(|build| Change::new(build, None));
        }
        if !prepared && state.pending.is_none() {
            state.policy.resume();
        }
    }

    fn ready(&self, prepared: bool) -> Option<Action> {
        let mut state = self.state.lock();
        if self.stopped() {
            return Some(Action::Stop);
        }
        let busy = state.policy.busy();
        if let Some(change) = &state.pending {
            // Detach prepares in parallel with the last debugger turn.
            if busy && change.build.options.debug_endpoint.is_some() {
                return None;
            }
            return state
                .pending
                .take()
                .map(|change| Action::Prepare(Box::new(change)));
        }
        (prepared && !busy).then_some(Action::Replace)
    }

    async fn next(&self, prepared: bool) -> Action {
        loop {
            if let Some(action) = self.ready(prepared) {
                return action;
            }
            self.changed.notified().await;
        }
    }

    /// Prepare only the latest pending change. A failed build can restore
    /// a queued debug fallback, or leave the current revision serving.
    pub(super) async fn replacement(
        &self,
        project: &mut Project,
        events: &Events,
    ) -> Option<PreparedRevision> {
        let mut prepared = None;
        loop {
            let action = self.next(prepared.is_some()).await;
            let Change { build, fallback } = match action {
                Action::Stop => return None,
                Action::Replace => return prepared,
                Action::Prepare(change) => *change,
            };
            let endpoint = self.endpoint();
            let detaching = endpoint.is_some() && build.options.debug_endpoint.is_none();
            let result = project.prepare(build, endpoint, self.stop_signal()).await;
            if self.stopped() {
                return None;
            }
            match result {
                Ok(next) => {
                    prepared = Some(next);
                    if detaching {
                        events.emit(SessionEvent::DebuggerDetachPrepared)
                    }
                }
                Err(error) => {
                    self.failed(fallback, prepared.is_some());
                    let detail = error.to_string();
                    events.emit(if detaching {
                        SessionEvent::DebuggerDetachFailed { detail }
                    } else {
                        SessionEvent::ReloadFailed { detail }
                    });
                }
            }
        }
    }

    pub(super) fn publish(&self, revision: &ActiveRevision, routes: &mut RoutePublisher) -> bool {
        let mut state = self.state.lock();
        if self.stopped() {
            return false;
        }
        state.policy = revision.policy();
        if state.pending.is_some() {
            state.policy.pause()
        }
        revision.publish(routes);
        true
    }

    pub(super) fn stop(&self) {
        let policy = {
            let mut state = self.state.lock();
            self.stop.cancel();
            state.pending = None;
            std::mem::take(&mut state.policy)
        };
        policy.stop();
        self.changed.notify_one();
    }
}

#[cfg(test)]
mod tests;
