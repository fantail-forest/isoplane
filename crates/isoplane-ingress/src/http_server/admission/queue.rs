//! The release rank is sampled while the returning request still counts.
//! Each change reindexes just the affected application.
use super::{AdmissionLimits, HttpAdmissionError, Interest, InvocationTarget, WorkPermit};
use isoplane_contracts::identity::ApplicationId;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::{sync::Arc, time::Duration};
use tokio::{sync::oneshot, time::Instant};

type Grant = Result<WorkCharge, HttpAdmissionError>;

pub(super) struct WorkQueue {
    backlog: Mutex<Backlog>,
}

/// The channel carries the place itself. A receiver dropped after grant
/// returns it exactly like a dispatcher that refused the invocation.
struct WorkCharge {
    capacity: Arc<WorkQueue>,
    app: Option<ApplicationId>,
}

impl Drop for WorkCharge {
    fn drop(&mut self) {
        if let Some(app) = self.app.take() {
            self.capacity.release(app);
        }
    }
}

struct Pending {
    reservation: Reservation,
    capacity: Arc<WorkQueue>,
    grant: oneshot::Receiver<Grant>,
}

impl Pending {
    async fn receive(mut self, interest: &Interest) -> Grant {
        tokio::select! {
            biased;
            () = interest.stop.cancelled() => Err(HttpAdmissionError::Shutdown),
            () = interest.cancel.cancelled() => Err(HttpAdmissionError::Cancelled),
            () = interest.expiry() => Err(HttpAdmissionError::Expired),
            result = &mut self.grant => result.unwrap_or(Err(HttpAdmissionError::Shutdown)),
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // A grant or displacement has already removed this reservation.
        let withdrawn = self.capacity.backlog.lock().withdraw(&self.reservation);
        drop(withdrawn);
    }
}

impl WorkQueue {
    pub(super) fn new(limits: AdmissionLimits) -> Arc<Self> {
        Arc::new(Self {
            backlog: Mutex::new(Backlog {
                limits,
                ..Default::default()
            }),
        })
    }

    pub(super) fn drain(&self) {
        let waiting = self.backlog.lock().drain();
        for refused in waiting {
            refused.send();
        }
    }

    /// Only a live grant leaves this queue. Both sides of the transfer
    /// keep their cancellation cleanup here, outside the backlog lock.
    pub(super) async fn acquire(
        self: &Arc<Self>,
        target: &InvocationTarget,
        interest: &Interest,
    ) -> Result<(WorkPermit, Option<Duration>), HttpAdmissionError> {
        let app = target.identity().application().clone();
        let entry = self.backlog.lock().enter(app, interest)?;
        let (charge, queued) = match entry {
            Entry::Running(app) => (self.permit(app), None),
            Entry::Waiting {
                reservation,
                grant,
                displaced,
                started,
            } => {
                if let Some(refused) = displaced {
                    refused.send();
                }
                let waiter = Pending {
                    capacity: self.clone(),
                    reservation,
                    grant,
                };
                (waiter.receive(interest).await?, Some(started))
            }
        };
        interest.check()?;
        let wait = queued.and_then(|started| Instant::now().checked_duration_since(started));
        Ok((WorkPermit::hold(target, Box::new(charge)), wait))
    }

    fn permit(self: &Arc<Self>, app: ApplicationId) -> WorkCharge {
        WorkCharge {
            capacity: self.clone(),
            app: Some(app),
        }
    }

    fn release(self: &Arc<Self>, mut app: ApplicationId) {
        // Wake outside the lock. If a receiver closes concurrently, carry
        // its unclaimed place forward iteratively, even for a long queue.
        loop {
            let transfer = self.backlog.lock().release(&app);
            for refusal in transfer.refused {
                refusal.send();
            }
            let Some((recipient, send)) = transfer.next else {
                return;
            };
            let Err(Ok(mut missed)) = send.send(Ok(self.permit(recipient))) else {
                return;
            };
            let Some(returned) = missed.app.take() else {
                return;
            };
            app = returned;
        }
    }
}

type Order = u64;
type Sender = oneshot::Sender<Grant>;

struct Reservation {
    app: ApplicationId,
    order: Order,
}

enum Entry {
    Running(ApplicationId),
    Waiting {
        reservation: Reservation,
        grant: oneshot::Receiver<Grant>,
        displaced: Option<Refused>,
        started: Instant,
    },
}

struct Refused(Sender, HttpAdmissionError);

impl Refused {
    fn send(self) {
        if self.0.send(Err(self.1)).is_err() {
            tracing::trace!("HTTP waiter already departed");
        }
    }
}

#[derive(Default)]
struct Transfer {
    next: Option<(ApplicationId, Sender)>,
    refused: Vec<Refused>,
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

#[derive(Default)]
struct Backlog {
    limits: AdmissionLimits,
    occupancy: usize,
    waiting: usize,
    serial: Order,
    demand: HashMap<ApplicationId, Demand>,
    release_order: BTreeMap<(usize, Order), ApplicationId>,
    displacement_order: BTreeMap<(usize, usize, Order), ApplicationId>,
}

impl Backlog {
    fn change<T>(&mut self, app: &ApplicationId, change: impl FnOnce(&mut Demand) -> T) -> T {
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

    fn displace(&mut self, incoming: &ApplicationId) -> Result<Refused, HttpAdmissionError> {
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
            .check()
            .err()
            .unwrap_or(HttpAdmissionError::Overloaded);
        Ok(Refused(removed.send, reason))
    }

    fn enter(
        &mut self,
        app: ApplicationId,
        interest: &Interest,
    ) -> Result<Entry, HttpAdmissionError> {
        interest.check()?;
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
            .then(|| self.displace(&app))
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

    fn withdraw(&mut self, id: &Reservation) -> Option<Sender> {
        if !self.demand.get(&id.app)?.fifo.contains_key(&id.order) {
            return None;
        }
        let removed = self.change(&id.app, |app| app.fifo.remove(&id.order))?;
        self.waiting -= 1;
        Some(removed.send)
    }

    fn release(&mut self, from: &ApplicationId) -> Transfer {
        let mut transfer = Transfer::default();
        while let Some((_, next)) = self.release_order.first_key_value() {
            let next = next.clone();
            let Some((_, waiter)) = self.change(&next, |app| app.fifo.pop_first()) else {
                break;
            };
            self.waiting -= 1;
            if let Err(error) = waiter.interest.check() {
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

    fn drain(&mut self) -> Vec<Refused> {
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
