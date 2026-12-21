//! Single-threaded turns for tests that need to pause between admissions,
//! reservations and wakes. Only scheduler tests inspect the queue itself.

use super::{queue::RunningTurn, SliceScheduler, Visit};
use crate::execution_engine::{
    completion::{InvocationCompletion, InvocationOwner},
    instances::{fixtures::ResidentInstance, Acquisition, PlacementTurn, PlacementWait},
    state::{PlacementError, StartLease, UnstartedCause, UnstartedInvocation},
};
use std::sync::{Arc, Weak};

impl SliceScheduler {
    /// Synchronous drivers have no workers. They still go through the same
    /// placement gate and reservation as the asynchronous scheduler.
    fn immediate_turn(&self, job: &UnstartedInvocation) -> Result<PlacementTurn, PlacementError> {
        use futures::FutureExt;
        let request = job.owner().placement()?;
        self.instances
            .begin(PlacementWait::new(request))
            .now_or_never()
            .expect("fixture has no pending selection")
    }

    pub(super) fn run_dispatch(self: &Arc<Self>, job: UnstartedInvocation) {
        let owner = job.owner().clone();
        owner.in_scope(|| match self.reserve_start(job) {
            Ok(start) => self.begin_dispatch(start),
            Err((job, cause)) => {
                InvocationCompletion::finish_unstarted(*job, UnstartedCause::Placement(cause))
            }
        });
    }

    pub(super) fn reserve_start(
        &self,
        job: UnstartedInvocation,
    ) -> Result<StartLease, (Box<UnstartedInvocation>, PlacementError)> {
        match self
            .immediate_turn(&job)
            .and_then(|turn| self.place(&job, turn))
        {
            Ok(Acquisition::Reserved(lease)) => Ok(lease.bind(job)),
            Ok(Acquisition::Pending(_)) => panic!("fixture expected a selected generation"),
            Err(error) => Err((Box::new(job), error)),
        }
    }

    pub(in crate::execution_engine) fn queued_count(&self) -> usize {
        self.ready.depth()
    }

    fn queued_dispatch(&self) -> (Box<UnstartedInvocation>, RunningTurn<'_>) {
        assert!(self.ready.depth() > 0, "expected a waiting dispatch");
        let (selection, turn) = self.ready.take_turn(0).expect("queued work");
        let Visit::Dispatch(job) = selection.release() else {
            panic!("expected a dispatch");
        };
        (job, turn)
    }

    pub(in crate::execution_engine) fn run_queued_dispatch(
        self: &Arc<Self>,
    ) -> Arc<InvocationOwner> {
        let (job, _turn) = self.queued_dispatch();
        let owner = job.owner().clone();
        self.run_dispatch(*job);
        owner
    }

    pub(in crate::execution_engine) fn reserve_queued_start(
        &self,
    ) -> Result<StartLease, (Box<UnstartedInvocation>, PlacementError)> {
        let (job, _turn) = self.queued_dispatch();
        self.reserve_start(*job)
    }

    pub(in crate::execution_engine) fn retry_queued_start(&self, before_return: impl FnOnce()) {
        let (job, turn) = self.queued_dispatch();
        drop(turn);
        before_return();
        self.return_unstarted(job);
    }

    pub(in crate::execution_engine) fn run_queued_wake(self: &Arc<Self>, slot: &ResidentInstance) {
        assert_eq!(self.ready.depth(), 1, "expected one queued notification");
        let (selection, _turn) = self.ready.take_turn(0).expect("queued work");
        let Visit::Wake(wake) = selection.release() else {
            panic!("expected a wake");
        };
        assert_eq!(wake.handle().id(), slot.id());
        self.run_reserved_wake(wake, &mut None);
    }

    pub(super) fn queue_wake(&self, slot: Arc<ResidentInstance>) {
        self.ready.push_wake(&slot.wake_handle());
    }

    /// Model a notification already in transit when its instance left.
    pub(in crate::execution_engine) fn deliver_late_wake(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
    ) {
        self.queue_wake(slot.clone());
        self.run_queued_wake(slot);
    }

    pub(in crate::execution_engine) fn finish_without_scheduler(&self) {
        self.close();
        Self::exec_loop(Weak::new(), self.ready.clone(), 0);
    }
}
