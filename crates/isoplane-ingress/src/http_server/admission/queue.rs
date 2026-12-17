//! The release rank is sampled while the returning request still counts.
//! Each change reindexes just the affected application.
use super::{AdmissionLimits, Cancellation, Grant, HttpAdmissionError, Interest, InvocationTarget};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use tokio::{sync::oneshot, time::Instant};

/// A new revision competes for the same places as its draining predecessor.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Application {
    owner: Arc<str>,
    name: Arc<str>,
}

type Order = u64;
type Sender = oneshot::Sender<Grant>;

pub(super) struct Reservation {
    app: Application,
    order: Order,
}

pub(super) enum Entry {
    Running(Application),
    Waiting {
        reservation: Reservation,
        grant: oneshot::Receiver<Grant>,
        displaced: Option<Refused>,
        started: Instant,
    },
}

pub(super) struct Refused(Sender, HttpAdmissionError);

impl Refused {
    pub(super) fn send(self) {
        if self.0.send(Err(self.1)).is_err() {
            tracing::trace!("HTTP waiter already departed");
        }
    }
}

#[derive(Default)]
pub(super) struct Transfer {
    pub(super) next: Option<(Application, Sender)>,
    pub(super) refused: Vec<Refused>,
}

struct Waiting {
    interest: Interest,
    send: Sender,
}

#[derive(Default)]
struct Demand {
    running: usize,
    fifo: BTreeMap<Order, Waiting>,
}

impl Demand {
    fn rank(&self) -> Option<(usize, Order)> {
        Some((self.running, *self.fifo.first_key_value()?.0))
    }
}

pub(super) struct Backlog {
    limits: AdmissionLimits,
    occupancy: usize,
    waiting: usize,
    serial: Order,
    demand: HashMap<Application, Demand>,
    release_order: BTreeMap<(usize, Order), Application>,
    displacement_order: BTreeMap<(usize, usize, Order), Application>,
}

impl Backlog {
    pub(super) fn new(limits: AdmissionLimits) -> Self {
        Self {
            limits,
            occupancy: 0,
            waiting: 0,
            serial: 0,
            demand: HashMap::new(),
            release_order: BTreeMap::new(),
            displacement_order: BTreeMap::new(),
        }
    }

    fn change<T>(&mut self, app: &Application, change: impl FnOnce(&mut Demand) -> T) -> T {
        let demand = self.demand.entry(app.clone()).or_default();
        if let Some(rank) = demand.rank() {
            self.release_order.remove(&rank);
            self.displacement_order
                .remove(&(demand.fifo.len(), rank.0, rank.1));
        }
        let result = change(demand);
        if let Some(rank) = demand.rank() {
            self.release_order.insert(rank, app.clone());
            self.displacement_order
                .insert((demand.fifo.len(), rank.0, rank.1), app.clone());
        } else if demand.running == 0 {
            self.demand.remove(app);
        }
        result
    }

    fn displace(
        &mut self,
        incoming: &Application,
        stop: &Cancellation,
    ) -> Result<Refused, HttpAdmissionError> {
        let Some((&(queued, active, _), donor)) = self.displacement_order.last_key_value() else {
            return Err(HttpAdmissionError::Overloaded);
        };
        let (depth, running) = self
            .demand
            .get(incoming)
            .map_or((0, 0), |app| (app.fifo.len(), app.running));
        match queued.saturating_sub(depth) {
            0 => return Err(HttpAdmissionError::Overloaded),
            1 if active <= running => return Err(HttpAdmissionError::Overloaded),
            _ => {}
        }
        let donor = donor.clone();
        let (_, removed) = self
            .change(&donor, |app| app.fifo.pop_last())
            .ok_or(HttpAdmissionError::Overloaded)?;
        self.waiting -= 1;
        let reason = removed
            .interest
            .check(stop)
            .err()
            .unwrap_or(HttpAdmissionError::Overloaded);
        Ok(Refused(removed.send, reason))
    }

    pub(super) fn enter(
        &mut self,
        target: &InvocationTarget,
        interest: &Interest,
        stop: &Cancellation,
    ) -> Result<Entry, HttpAdmissionError> {
        interest.check(stop)?;
        let app = Application {
            owner: Arc::from(target.tenant()),
            name: Arc::from(target.app()),
        };
        if self.occupancy < self.limits.max_in_flight {
            self.change(&app, |app| app.running += 1);
            self.occupancy += 1;
            return Ok(Entry::Running(app));
        }
        if self.limits.max_in_flight == 0 {
            return Err(HttpAdmissionError::Overloaded);
        }
        let order = self
            .serial
            .checked_add(1)
            .ok_or(HttpAdmissionError::Overloaded)?;
        let displaced = (self.waiting >= self.limits.max_queued)
            .then(|| self.displace(&app, stop))
            .transpose()?;
        self.serial = order;
        let (send, grant) = oneshot::channel();
        let pending = Waiting {
            interest: interest.clone(),
            send,
        };
        self.change(&app, |app| app.fifo.insert(order, pending));
        self.waiting += 1;
        Ok(Entry::Waiting {
            reservation: Reservation { app, order },
            grant,
            displaced,
            started: Instant::now(),
        })
    }

    pub(super) fn withdraw(&mut self, id: &Reservation) -> Option<Sender> {
        if !self.demand.get(&id.app)?.fifo.contains_key(&id.order) {
            return None;
        }
        let removed = self.change(&id.app, |app| app.fifo.remove(&id.order))?;
        self.waiting -= 1;
        Some(removed.send)
    }

    pub(super) fn release(&mut self, from: &Application, stop: &Cancellation) -> Transfer {
        let mut transfer = Transfer::default();
        while let Some((_, next)) = self.release_order.first_key_value() {
            let next = next.clone();
            let Some((_, waiter)) = self.change(&next, |app| app.fifo.pop_first()) else {
                break;
            };
            self.waiting -= 1;
            if let Err(error) = waiter.interest.check(stop) {
                transfer.refused.push(Refused(waiter.send, error));
                continue;
            }
            self.change(&next, |app| app.running += 1);
            transfer.next = Some((next, waiter.send));
            break;
        }
        self.change(from, |app| app.running -= 1);
        if transfer.next.is_none() {
            self.occupancy -= 1;
        }
        transfer
    }

    pub(super) fn drain(&mut self) -> Vec<Refused> {
        let mut refused = Vec::with_capacity(self.waiting);
        self.demand.retain(|_, app| {
            refused.extend(
                std::mem::take(&mut app.fifo)
                    .into_values()
                    .map(|wait| Refused(wait.send, HttpAdmissionError::Shutdown)),
            );
            app.running != 0
        });
        self.displacement_order.clear();
        self.release_order.clear();
        self.waiting = 0;
        refused
    }
}
