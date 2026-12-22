//! One lane per application across its active and draining versions.
//! Only this policy assigns ready tickets, lends places and counts turns.
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::Arc,
};
use tokio::sync::OwnedSemaphorePermit;

use super::super::worker_turns::WaitingStart;
use super::{Grant, ScheduledInvocation, Selection, UnstartedInvocation, Waiting, WakeReservation};

struct QueuedStart {
    scheduled: ScheduledInvocation,
    place: OwnedSemaphorePermit,
}

struct QueuedWake {
    reservation: WakeReservation,
    _waiting: tracing::Span,
}

#[derive(Default)]
struct Application {
    wakes: VecDeque<QueuedWake>,
    dispatches: VecDeque<QueuedStart>,
    // An issued grant still belongs to this lane. Only the ordinary
    // dispatch backlog may lend a place to another application.
    granted_starts: VecDeque<(WaitingStart, Grant)>,
    granted_wakes: VecDeque<(WakeReservation, Grant)>,
    running: usize,
    last_was_wake: bool,
    ticket: u64,
}

impl Application {
    fn has_starts(&self) -> bool {
        !self.dispatches.is_empty() || !self.granted_starts.is_empty()
    }

    fn runnable(&self) -> bool {
        self.has_starts() || !self.wakes.is_empty() || !self.granted_wakes.is_empty()
    }

    fn take(&mut self) -> Option<Selection> {
        if !self.last_was_wake || !self.has_starts() {
            let wake = self
                .granted_wakes
                .pop_front()
                .map(|(wake, grant)| Selection::Resumed(Waiting::Wake(wake), grant))
                .or_else(|| {
                    self.wakes
                        .pop_front()
                        .map(|queued| Selection::wake(queued.reservation))
                });
            if wake.is_some() {
                self.last_was_wake = true;
                return wake;
            }
        }
        self.last_was_wake = false;
        self.granted_starts
            .pop_front()
            .map(|(start, grant)| Selection::Resumed(Waiting::Dispatch(start), grant))
            .or_else(|| {
                self.dispatches
                    .pop_front()
                    .map(|queued| Selection::dispatch(queued.scheduled.job, queued.place))
            })
    }
}

struct Turn {
    app: Arc<str>,
    started_ns: u64,
}

/// A lane gets one new ticket when it first has work or its number of
/// workers changes. More arrivals at the same load keep its position.
#[derive(Default)]
struct ReadyOrder {
    by_load: BTreeMap<(usize, u64), Arc<str>>,
    next_ticket: u64,
}

impl ReadyOrder {
    fn list(&mut self, name: Arc<str>, lane: &mut Application) {
        lane.ticket = self.next_ticket;
        self.next_ticket += 1;
        self.by_load.insert((lane.running, lane.ticket), name);
    }

    fn remove(&mut self, lane: &Application) {
        self.by_load.remove(&(lane.running, lane.ticket));
    }
}

#[derive(Default)]
pub(super) struct ApplicationTurns {
    apps: HashMap<Arc<str>, Application>,
    ready: ReadyOrder,
    occupied: usize,
    turns: Vec<Option<Turn>>,
}

impl ApplicationTurns {
    pub(super) fn new(workers: usize) -> Self {
        Self {
            turns: (0..workers).map(|_| None).collect(),
            ..Self::default()
        }
    }

    fn queue_for(&mut self, app: &str) -> &mut Application {
        let name = self
            .apps
            .get_key_value(app)
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| Arc::from(app));
        let queue = self.apps.entry(name.clone()).or_default();
        if !queue.runnable() {
            self.ready.list(name, queue);
        }
        queue
    }

    /// A free place or the newest waiting start of an eligible donor
    /// changes hands in the same critical section as the admission.
    pub(super) fn admit(
        &mut self,
        scheduled: ScheduledInvocation,
        available: Option<OwnedSemaphorePermit>,
    ) -> Result<Option<ScheduledInvocation>, ScheduledInvocation> {
        let application = &scheduled.job.revision().app;
        let (place, displaced) = match available {
            Some(place) => (place, None),
            None => {
                let Some(donor) = self.lend(application) else {
                    return Err(scheduled);
                };
                (donor.place, Some(donor.scheduled))
            }
        };
        self.queue_for(application)
            .dispatches
            .push_back(QueuedStart { scheduled, place });
        Ok(displaced)
    }

    fn lend(&mut self, newcomer: &str) -> Option<QueuedStart> {
        let (held, running) = self
            .apps
            .get(newcomer)
            .map_or((0, 0), |lane| (lane.dispatches.len(), lane.running));
        let name = self
            .ready
            .by_load
            .values()
            .filter(|name| name.as_ref() != newcomer)
            .max_by_key(|name| {
                let lane = &self.apps[*name];
                (lane.dispatches.len(), lane.running, lane.ticket)
            })?
            .clone();
        let donor = self.apps.get_mut(&name)?;
        let lead = donor.dispatches.len().saturating_sub(held);
        if lead == 0 || (lead == 1 && donor.running <= running) {
            return None;
        }
        let displaced = donor.dispatches.pop_back()?;
        if !donor.runnable() {
            self.ready.remove(donor);
            if donor.running == 0 {
                self.apps.remove(&name);
            }
        }
        Some(displaced)
    }

    /// Reclamation reserves places for the whole batch first. Restore
    /// its original order without displacing any other accepted start.
    pub(super) fn return_start(
        &mut self,
        scheduled: ScheduledInvocation,
        place: OwnedSemaphorePermit,
    ) {
        let dispatches = &mut self.queue_for(&scheduled.job.revision().app).dispatches;
        let arrival = scheduled.job.owner().arrival_order();
        let index = dispatches
            .iter()
            .position(|other| other.scheduled.job.owner().arrival_order() > arrival)
            .unwrap_or(dispatches.len());
        dispatches.insert(index, QueuedStart { scheduled, place });
    }

    pub(super) fn wake(&mut self, reservation: WakeReservation, waiting: tracing::Span) {
        self.queue_for(&reservation.handle().revision().app)
            .wakes
            .push_back(QueuedWake {
                reservation,
                _waiting: waiting,
            });
    }

    /// Becoming runnable again changes the fairness decision. Preserve
    /// the existing capacity lease without bypassing a less represented peer.
    pub(super) fn resume(&mut self, work: Waiting, grant: Grant) {
        let lane = self.queue_for(&work.revision().app);
        match work {
            Waiting::Dispatch(start) => lane.granted_starts.push_back((start, grant)),
            Waiting::Wake(wake) => lane.granted_wakes.push_back((wake, grant)),
        }
    }

    pub(super) fn select(&mut self, worker: usize) -> Option<Selection> {
        let (_, app) = self.ready.by_load.pop_first()?;
        let queue = self.apps.get_mut(&app)?;
        let selected = queue.take()?;
        queue.running += 1;
        if queue.runnable() {
            self.ready.list(app.clone(), queue);
        }
        self.occupied += 1;
        self.turns[worker] = Some(Turn {
            app,
            started_ns: crate::execution_engine::accounting::try_read_mono_ns().unwrap_or_default(),
        });
        Some(selected)
    }

    pub(super) fn finish(&mut self, worker: usize) {
        let Some(turn) = self.turns[worker].take() else {
            return;
        };
        self.occupied -= 1;
        if let Some(queue) = self.apps.get_mut(&turn.app) {
            let waiting = queue.runnable();
            if waiting {
                self.ready.remove(queue);
            }
            queue.running -= 1;
            if waiting {
                self.ready.list(turn.app, queue);
            } else if queue.running == 0 {
                self.apps.remove(&turn.app);
            }
        }
    }

    /// With all workers busy, choose the oldest turn that can yield
    /// to a less represented waiting application.
    pub(super) fn handoff(&self) -> Option<(usize, u64)> {
        if self.apps.len() < 2 || self.occupied < self.turns.len() {
            return None;
        }
        let (&(running, _), _) = self.ready.by_load.first_key_value()?;
        self.turns
            .iter()
            .enumerate()
            .filter_map(|(worker, turn)| {
                let turn = turn.as_ref()?;
                (self.apps[&turn.app].running > running).then_some((turn.started_ns, worker))
            })
            .min()
            .map(|(start, worker)| (worker, start))
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = UnstartedInvocation> + use<> {
        self.ready.by_load.clear();
        std::mem::take(&mut self.apps)
            .into_values()
            .flat_map(|lane| {
                let starts = lane
                    .dispatches
                    .into_iter()
                    .map(|queued| *queued.scheduled.job);
                let granted = lane
                    .granted_starts
                    .into_iter()
                    .map(|(start, _)| *start.release());
                starts.chain(granted)
            })
    }

    #[cfg(test)]
    pub(super) fn depth(&self) -> usize {
        self.apps
            .values()
            .map(|a| {
                a.wakes.len() + a.dispatches.len() + a.granted_wakes.len() + a.granted_starts.len()
            })
            .sum()
    }
}
