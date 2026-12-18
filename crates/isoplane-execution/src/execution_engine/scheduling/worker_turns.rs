//! A visit has two owners in succession. The scheduler retains the work
//! while the reactor waits on the capacity authority. Only a granted visit
//! can run, and returning from the turn releases its CPU lease.
use futures::FutureExt;
use isoplane_contracts::{
    capacity::{CapacityLease, CapacityRequest, ReservationPolicy, WorkClass},
    identity::Revision,
};

use super::{Arc, HashMap, ReadyQueue, RunnableSet, SliceScheduler, Turn, VecDeque, Visit};
use crate::execution_engine::{
    completion::{InvocationCompletion, TurnRecovery},
    first_activation::RestorePermit,
    state::{PlacementError, UnstartedCause, UnstartedInvocation},
};

struct TurnGrant {
    _worker: CapacityLease,
    restore: Option<RestorePermit>,
}

type Grant = Result<TurnGrant, PlacementError>;

pub(super) struct Selection {
    pub(super) visit: Visit,
    grant: Option<Grant>,
    // A start retains the place through the first poll and any reactor
    // wait. Wakes are bounded separately by their store reservation.
    place: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl Selection {
    pub(super) fn dispatch(
        job: Box<UnstartedInvocation>,
        place: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        Self {
            visit: Visit::Dispatch(job),
            grant: None,
            place: Some(place),
        }
    }

    pub(super) fn wake(reservation: super::WakeReservation) -> Self {
        Self {
            visit: Visit::Wake(reservation),
            grant: None,
            place: None,
        }
    }
}

#[derive(Default)]
pub(super) struct PendingTurns {
    next: u64,
    pending: HashMap<u64, Selection>,
    granted: VecDeque<Selection>,
}

impl PendingTurns {
    pub(super) fn drain_into(self, stopped: &mut Vec<UnstartedInvocation>) {
        for selected in self.pending.into_values().chain(self.granted) {
            if let Visit::Dispatch(job) = selected.visit {
                stopped.push(*job);
            }
        }
    }
}

impl Visit {
    fn revision(&self) -> &Revision {
        match self {
            Self::Dispatch(job) => job.revision(),
            Self::Wake(wake) => wake.slot.revision(),
        }
    }

    fn refuse(self, scheduler: &Arc<SliceScheduler>, cause: PlacementError) {
        match self {
            Self::Dispatch(job) => {
                InvocationCompletion::finish_unstarted(*job, UnstartedCause::Placement(cause))
            }
            Self::Wake(wake) => {
                // A wake has no start expiry. A failed authority may have
                // interrupted several owners. No guest is responsible.
                let slot = wake.slot.clone();
                let queue = scheduler.ready.clone();
                if let Some(_guard) = slot.claim_wake(move || queue.push_reserved(wake)) {
                    scheduler.completion.refuse_wake(&slot, cause);
                };
            }
        }
    }
}

impl RunnableSet {
    pub(super) fn select(&mut self, worker: usize) -> Option<Selection> {
        // Grants were ordered at the original fair selection. Account the
        // running turn only while a worker is actually assigned to it.
        let (app, selected) = if let Some(ready) = self.grants.granted.pop_front() {
            let app: Arc<str> = Arc::from(ready.visit.revision().app.as_str());
            let queue = self.apps.entry(app.clone()).or_default();
            if queue.runnable() {
                self.ready.remove(&(queue.running, queue.ticket));
            }
            (app, ready)
        } else {
            // Every waiting start already owns a returning queue place.
            // Wakes have an independent bound of one reservation per store.
            // Applying the start cap to both can strand a runnable instance.
            let (_, app) = self.ready.pop_first()?;
            let selected = self.apps.get_mut(&app)?.take()?;
            (app, selected)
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
    pub(super) fn run_turn(
        self: &Arc<Self>,
        mut selected: Selection,
        recovery: &mut Option<TurnRecovery>,
    ) {
        if self.tasks.stopped() {
            if let Visit::Dispatch(job) = selected.visit {
                InvocationCompletion::finish_unstarted(
                    *job,
                    UnstartedCause::Placement(PlacementError::Stopped),
                );
            }
            return;
        }
        let grant = match selected.grant.take() {
            Some(grant) => grant,
            None => {
                let (work, expires, cancel, gate) = match &selected.visit {
                    Visit::Dispatch(job) => {
                        let request = match job.completion.placement() {
                            Ok(request) => request,
                            Err(cause) => return selected.visit.refuse(self, cause),
                        };
                        (
                            WorkClass::Start(request.invocation),
                            request.expires(),
                            Some(request.cancel.clone()),
                            Some(request),
                        )
                    }
                    Visit::Wake(wake) => (WorkClass::Wake(wake.slot.id()), None, None, None),
                };
                let request = CapacityRequest::WorkerTurn {
                    revision: selected.visit.revision().clone(),
                    work,
                };
                let provider = self.capacity.clone();
                let instances = self.instances.clone();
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
                    let _reactor = self.tasks.reactor().enter();
                    pending.as_mut().now_or_never()
                };
                match first {
                    Some(result) => result.unwrap_or(Err(PlacementError::HostPanic)),
                    None => {
                        let ticket = match self.ready.defer(selected) {
                            Ok(ticket) => ticket,
                            Err(visit) => return visit.refuse(self, PlacementError::Stopped),
                        };
                        let queue = Arc::downgrade(&self.ready);
                        self.tasks.spawn(async move {
                            let grant = pending.await.unwrap_or(Err(PlacementError::HostPanic));
                            if let Some(queue) = queue.upgrade() {
                                queue.resume(ticket, grant);
                            }
                        });
                        return;
                    }
                }
            }
        };
        let Selection { visit, place, .. } = selected;
        drop(place);
        let TurnGrant { _worker, restore } = match grant {
            Ok(grant) => grant,
            Err(error) => return visit.refuse(self, error),
        };
        match visit {
            Visit::Dispatch(job) => match restore {
                Some(permit) => self.restore_candidate(*job, permit),
                None => self.run_dispatch(*job),
            },
            Visit::Wake(wake) => self.run_reserved_wake(wake, recovery),
        }
    }
}

impl ReadyQueue {
    /// Transfer the whole selection without releasing its backlog place.
    fn defer(&self, selected: Selection) -> Result<u64, Visit> {
        let mut state = self.state.lock();
        let ticket = state.grants.next;
        let Some(next) = ticket.checked_add(1).filter(|_| !state.closed) else {
            return Err(selected.visit);
        };
        state.grants.next = next;
        state.grants.pending.insert(ticket, selected);
        Ok(ticket)
    }

    fn resume(&self, ticket: u64, grant: Grant) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        if let Some(mut selected) = state.grants.pending.remove(&ticket) {
            selected.grant = Some(grant);
            state.grants.granted.push_back(selected);
            drop(state);
            self.available.notify_one();
        }
    }
}
