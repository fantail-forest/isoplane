use super::super::*;
use crate::execution_engine::state::ReturnError;
use isoplane_contracts::{capacity::*, identity::RegistrationAuthority};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct Gate(AtomicBool);

#[async_trait::async_trait]
impl ExecutionCapacity for Gate {
    fn starts_paused(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    async fn reserve(
        &self,
        _: CapacityRequest,
        _: ReservationPolicy,
    ) -> Result<CapacityLease, CapacityError> {
        panic!("speculative mapping must not reserve a serving instance")
    }
}

fn scope(stopping: bool) -> TaskScope {
    TaskScope::new(
        Default::default(),
        Arc::new(AtomicBool::new(stopping)),
        Default::default(),
        tokio::runtime::Handle::current(),
    )
}

fn pressure() -> MemoryReclamation<u32> {
    MemoryReclamation::new(Box::new(|_| {
        panic!("a pool or residency refusal cannot reserve queue places")
    }))
}

fn offer(pressure: &MemoryReclamation<u32>, id: u32) -> MappingSlot<u32> {
    let slot = pressure.mapping_slot();
    slot.prefetch(&Gate::default(), || Ok::<_, ()>(Some((id, 32))))
        .unwrap();
    slot
}

#[tokio::test]
async fn pressure_releases_only_the_oldest_mapping_before_sampling_residents() {
    let pressure = pressure();
    let oldest = offer(&pressure, 5);
    let newer = offer(&pressure, 1);
    let report = pressure.reclaim(
        || panic!("no need to load the directory"),
        0,
        &scope(false),
        Shortage::Host,
    );
    assert_eq!(
        (report.released, report.bytes, report.shortfall),
        (1, 32, 0)
    );
    assert_eq!(oldest.take(), None);
    assert_eq!(newer.take(), Some(1));
    assert_eq!(newer.take(), None);
    let retired = offer(&pressure, 3);
    drop(retired);
    let result = pressure.reclaim(Vec::new, 64, &scope(false), Shortage::StorePool);
    assert_eq!(
        (result.released, result.bytes, result.shortfall),
        (0, 0, 64)
    );
}

#[tokio::test]
async fn only_pool_or_host_pressure_can_reclaim_mappings_and_neither_can_pass_stop() {
    let pressure = pressure();
    let saved = offer(&pressure, 12);
    let stopped = scope(true);
    for cause in [Shortage::Host, Shortage::StorePool] {
        let report = pressure.reclaim(|| panic!("no victims after stop"), 0, &stopped, cause);
        assert_eq!(report.progress(&stopped), ReclaimProgress::Stopped);
    }
    let report = pressure.reclaim(Vec::new, 0, &scope(false), Shortage::Residency);
    assert_eq!(report.released, 0);
    let report = pressure.reclaim(Vec::new, 128, &scope(false), Shortage::StorePool);
    assert_eq!(
        (report.released, report.bytes, report.shortfall),
        (1, 32, 96)
    );
    assert_eq!(saved.take(), None);
}

#[test]
fn a_pause_before_or_during_mapping_cannot_retain_speculative_capacity() {
    let gate = Gate(AtomicBool::new(true));
    let pressure = pressure();
    let before = pressure.mapping_slot();
    before
        .prefetch::<()>(&gate, || panic!("mapping while paused"))
        .unwrap();
    assert_eq!(before.take(), None);
    gate.0.store(false, Ordering::Release);
    let during = pressure.mapping_slot();
    during
        .prefetch(&gate, || {
            gate.0.store(true, Ordering::Release);
            Ok::<_, ()>(Some((42, 32)))
        })
        .unwrap();
    assert_eq!(during.take(), None);
    gate.0.store(false, Ordering::Release);
    let live = offer(&pressure, 1);
    live.prefetch::<()>(&gate, || panic!("only one offer per generation"))
        .unwrap();
    assert_eq!(live.take(), Some(1));
    live.prefetch::<()>(&gate, || panic!("a consumed mapping is never replenished"))
        .unwrap();
}

struct Stale {
    holding: Arc<AtomicUsize>,
    attempts: AtomicUsize,
}
struct Places(Arc<AtomicUsize>);
impl Drop for Places {
    fn drop(&mut self) {
        self.0.fetch_sub(2, Ordering::AcqRel);
    }
}

impl ReleaseResident for Stale {
    fn release(
        &self,
        sample: ReclaimSample,
        places: Option<ReturnReservation>,
        _: &'static str,
    ) -> Option<u64> {
        let ReclaimKind::Queued { waiting, .. } = sample.kind else {
            panic!("only queued work requires a reservation")
        };
        assert_eq!(self.holding.load(Ordering::Acquire), waiting.get());
        assert!(places.is_some());
        self.attempts.fetch_add(1, Ordering::AcqRel);
        None
    }
}

#[tokio::test]
async fn a_stale_backlog_returns_every_reserved_place_and_an_ineligible_one_is_never_detached() {
    let holding = Arc::new(AtomicUsize::new(0));
    let owner = Stale {
        holding: holding.clone(),
        attempts: AtomicUsize::new(0),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let access = calls.clone();
    let pressure = MemoryReclamation::<u32>::new(Box::new(move |count| {
        assert_eq!(count, 2);
        match access.fetch_add(1, Ordering::AcqRel) {
            0 => Err(ReturnError::Full),
            1 => Err(ReturnError::Closed),
            _ => {
                assert_eq!(holding.fetch_add(count, Ordering::AcqRel), 0);
                let places = Places(holding.clone());
                Ok(ReturnReservation::new(move |_| {
                    drop(places);
                    panic!("the sample is stale")
                }))
            }
        }
    }));
    let backlog = || {
        vec![pressure.candidate(
            ReclaimSample {
                generation: RegistrationAuthority::issue(
                    "tenant".into(),
                    isoplane_contracts::identity::Revision::new("app", "queued"),
                )
                .unwrap()
                .id(),
                instance: InstanceId::issue().unwrap(),
                last_used_ms: 111,
                parks: 1,
                kind: ReclaimKind::Queued {
                    first_request: DispatchToken::issue().unwrap(),
                    waiting: std::num::NonZeroUsize::new(2).unwrap(),
                },
            },
            &owner,
        )]
    };
    for reason in [Shortage::StorePool, Shortage::Residency] {
        assert_eq!(
            pressure.reclaim(backlog, 0, &scope(false), reason).released,
            0
        );
    }
    assert_eq!(calls.load(Ordering::Acquire), 0);
    for n in 1..=3 {
        let report = pressure.reclaim(backlog, 0, &scope(false), Shortage::Host);
        assert_eq!((report.released, report.skipped), (0, 1));
        assert_eq!(calls.load(Ordering::Acquire), n);
        assert_eq!(owner.holding.load(Ordering::Acquire), 0);
    }
    assert_eq!(owner.attempts.load(Ordering::Acquire), 1);
}
