//! A visit has two owners in succession. The scheduler retains the work
//! while the reactor waits on the capacity authority. Only a granted visit
//! can run, and returning from the turn releases its CPU lease.
use super::{Arc, HashMap, RunnableSet, SliceScheduler, Turn, VecDeque, Visit};
use crate::execution_engine::{
    ExecutionEngine, InvocationCompletion, PlacementError, TerminalReason, UnstartedCause,
    UnstartedInvocation,
};
use futures::FutureExt;
use isoplane_contracts::capacity::{CapacityLease, CapacityRequest, ReservationPolicy, WorkClass};
use isoplane_contracts::identity::Revision;
use std::sync::atomic::Ordering;

use crate::execution_engine::first_activation::RestorePermit;

struct TurnGrant {
    _worker: CapacityLease,
    restore: Option<RestorePermit>,
}

type Grant = Result<TurnGrant, PlacementError>;

pub(super) struct Selection {
    pub(super) visit: Visit,
    grant: Option<Grant>,
}

#[derive(Default)]
pub(super) struct PendingTurns {
    next: u64,
    pending: HashMap<u64, Visit>,
    granted: VecDeque<Selection>,
}

impl PendingTurns {
    pub(super) fn drain_into(self, stopped: &mut Vec<UnstartedInvocation>) {
        for visit in self
            .pending
            .into_values()
            .chain(self.granted.into_iter().map(|grant| grant.visit))
        {
            if let Visit::Dispatch(job) = visit {
                stopped.push(*job);
            }
        }
    }
}

impl Visit {
    fn revision(&self) -> &Revision {
        match self {
            Self::Dispatch(job) => job.revision(),
            Self::Wake(wake) => &wake.slot.ctx.platform.module,
        }
    }

    fn refuse(self, engine: &Arc<ExecutionEngine>, cause: PlacementError) {
        match self {
            Self::Dispatch(job) => {
                InvocationCompletion::finish_unstarted(*job, UnstartedCause::Placement(cause))
            }
            Self::Wake(wake) => {
                // A wake has no start expiry. A failed authority may have
                // interrupted several owners. No guest is responsible.
                let slot = wake.slot.clone();
                let queue = engine.scheduler.clone();
                if let Some(_guard) = slot.claim_wake(move || queue.push_reserved(wake)) {
                    engine.completion.end_instance(
                        &slot,
                        TerminalReason::Stopped,
                        503,
                        "cell_stopped",
                    );
                };
            }
        }
    }
}

impl RunnableSet {
    pub(super) fn select(&mut self, worker: usize, capacity: usize) -> Option<Selection> {
        // Grants were ordered at the original fair selection. Account the
        // running turn only while a worker is actually assigned to it.
        let (app, selected) = if let Some(ready) = self.grants.granted.pop_front() {
            self.returning -= usize::from(matches!(ready.visit, Visit::Dispatch(_)));
            let app: Arc<str> = Arc::from(ready.visit.revision().app.as_str());
            let queue = self.apps.entry(app.clone()).or_default();
            if queue.runnable() {
                self.ready.remove(&(queue.running, queue.ticket));
            }
            (app, ready)
        } else {
            // Waiting starts retain their queue place. Allow another
            // application to acquire even on a single execution thread.
            if self.grants.pending.len() >= capacity && !self.closed {
                return None;
            }
            let (_, app) = self.ready.pop_first()?;
            let visit = self.apps.get_mut(&app)?.take()?;
            self.queued -= usize::from(matches!(visit, Visit::Dispatch(_)));
            (app, Selection { visit, grant: None })
        };
        let queue = self.apps.get_mut(&app)?;
        queue.running += 1;
        if queue.runnable() {
            queue.ticket = self.next_ticket;
            self.next_ticket += 1;
            self.ready
                .insert((queue.running, queue.ticket), app.clone());
        }
        self.occupied += 1;
        self.turns[worker] = Some(Turn {
            app,
            started_ns: crate::execution_engine::mono_ns().unwrap_or_default(),
        });
        Some(selected)
    }
}

impl SliceScheduler {
    pub(super) fn run_turn(self: &Arc<Self>, engine: &Arc<ExecutionEngine>, selected: Selection) {
        let Selection { visit, grant } = selected;
        if engine.shutdown.load(Ordering::Acquire) {
            if let Visit::Dispatch(job) = visit {
                InvocationCompletion::finish_unstarted(
                    *job,
                    UnstartedCause::Placement(PlacementError::Stopped),
                );
            }
            return;
        }
        let grant = match grant {
            Some(grant) => grant,
            None => {
                let (work, expires, cancel, gate) = match &visit {
                    Visit::Dispatch(job) => {
                        let request = match job.completion.placement() {
                            Ok(request) => request,
                            Err(cause) => return visit.refuse(engine, cause),
                        };
                        (
                            WorkClass::Start(request.invocation),
                            request.expires(),
                            Some(request.cancel.clone()),
                            Some(request),
                        )
                    }
                    Visit::Wake(wake) => (WorkClass::Wake(wake.slot.id), None, None, None),
                };
                let request = CapacityRequest::WorkerTurn {
                    revision: visit.revision().clone(),
                    work,
                };
                let provider = engine.capacity.clone();
                let instances = engine.instances.clone();
                let reserve = async move {
                    let acquire = async {
                        let restore = match gate {
                            Some(request) => instances.begin(&request).await?,
                            None => None,
                        };
                        let worker = provider
                            .reserve(request, ReservationPolicy::Wait(expires))
                            .await?;
                        Ok(TurnGrant {
                            _worker: worker,
                            restore,
                        })
                    };
                    let bounded = async {
                        match expires {
                            Some(at) => tokio::time::timeout_at(at, acquire)
                                .await
                                .unwrap_or(Err(PlacementError::Expired)),
                            None => acquire.await,
                        }
                    };
                    match cancel {
                        Some(cancel) => tokio::select! {
                            biased;
                            () = cancel.cancelled() => Err(PlacementError::Cancelled),
                            result = bounded => result,
                        },
                        None => bounded.await,
                    }
                };
                let mut pending = Box::pin(std::panic::AssertUnwindSafe(reserve).catch_unwind());
                // First poll handles uncontested grants without a reactor hop.
                let first = {
                    let _reactor = engine.rt.reactor.enter();
                    pending.as_mut().now_or_never()
                };
                match first {
                    Some(result) => result.unwrap_or(Err(PlacementError::HostPanic)),
                    None => {
                        let ticket = {
                            let mut state = self.state.lock();
                            let ticket = state.grants.next;
                            let Some(next) = ticket.checked_add(1).filter(|_| !state.closed) else {
                                drop(state);
                                return visit.refuse(engine, PlacementError::Stopped);
                            };
                            state.grants.next = next;
                            state.returning += usize::from(matches!(visit, Visit::Dispatch(_)));
                            state.grants.pending.insert(ticket, visit);
                            ticket
                        };
                        let queue = Arc::downgrade(self);
                        let stop = self.stopping.clone();
                        engine.cleanup.spawn_on(async move {
                            let grant = tokio::select! {
                                () = stop.cancelled() => return,
                                result = pending => result.unwrap_or(Err(PlacementError::HostPanic)),
                            };
                            if let Some(queue) = queue.upgrade() {
                                queue.resume(ticket,grant);
                            }
                        }, &engine.rt.reactor);
                        return;
                    }
                }
            }
        };
        let TurnGrant { _worker, restore } = match grant {
            Ok(grant) => grant,
            Err(error) => return visit.refuse(engine, error),
        };
        match visit {
            Visit::Dispatch(job) => match restore {
                Some(permit) => engine.restore_candidate(*job, permit),
                None => engine.run_dispatch(*job),
            },
            Visit::Wake(wake) => engine.run_reserved_wake(wake),
        }
    }

    fn resume(&self, ticket: u64, grant: Grant) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        if let Some(visit) = state.grants.pending.remove(&ticket) {
            state.grants.granted.push_back(Selection {
                visit,
                grant: Some(grant),
            });
            drop(state);
            self.available.notify_one();
        }
    }
}
