//! One synchronization point orders stop, debug exclusion, replacement
//! and publication. No build, guest call or native callback runs under it.
use super::{
    activation::{ActiveRevision, EntryPolicy},
    project::Build,
    Failure,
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

pub(super) struct Change {
    pub(super) build: Build,
    pub(super) fallback: Option<Build>,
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

pub(super) enum Action {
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
    pub(super) fn cancellation(&self) -> &CancellationToken {
        &self.stop
    }
    pub(super) fn notification(&self) -> Arc<Notify> {
        self.changed.clone()
    }
    pub(super) fn endpoint(&self) -> Option<SocketAddr> {
        self.state.lock().policy.endpoint()
    }

    pub(super) fn offer(&self, build: Build) -> Result<(), Failure> {
        let mut state = self.state.lock();
        if self.stop.is_cancelled() {
            return Err(Failure::Stopped);
        }
        state.policy.pause();
        let previous = state.pending.take();
        state.pending = Some(Change::new(build, previous));
        self.changed.notify_one();
        Ok(())
    }

    pub(super) fn failed(&self, fallback: Option<Build>, prepared: bool) {
        let mut state = self.state.lock();
        if self.stop.is_cancelled() {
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
        if self.stop.is_cancelled() {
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

    pub(super) async fn next(&self, prepared: bool) -> Action {
        loop {
            if let Some(action) = self.ready(prepared) {
                return action;
            }
            self.changed.notified().await;
        }
    }

    pub(super) fn publish(&self, revision: &ActiveRevision, routes: &mut RoutePublisher) -> bool {
        let mut state = self.state.lock();
        if self.stop.is_cancelled() {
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
