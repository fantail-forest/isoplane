//! Cooperative handoff for the current worker. A positive observation
//! stays latched until this turn ends, even when contention goes away.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

#[derive(Default)]
pub(super) struct WorkerSignal(AtomicU64);

impl WorkerSignal {
    pub(super) fn attach(self: &Arc<Self>) {
        HANDOFF.with_borrow_mut(|local| *local = Some(self.clone()));
    }

    pub(super) fn request(&self, started_ns: u64) -> bool {
        let Some(now) = crate::execution_engine::accounting::try_read_mono_ns() else {
            return false;
        };
        let earliest = now.max(started_ns.saturating_add(8_000_000));
        let jitter_ns = rand::random_range(1_000_000..=8_000_000);
        self.0
            .store(earliest.saturating_add(jitter_ns), Ordering::Relaxed);
        true
    }

    pub(super) fn clear(&self) {
        self.0.store(0, Ordering::Relaxed);
    }

    pub(super) fn deadline(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

pub(super) fn clear_observation() {
    OBSERVED.set(false);
}

thread_local! {
    static OBSERVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HANDOFF: std::cell::RefCell<Option<Arc<WorkerSignal>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-util")]
thread_local! {
    static TEST_HANDOFF: std::cell::RefCell<Option<Box<dyn Fn() -> bool>>> = const { std::cell::RefCell::new(None) };
}

pub(in crate::execution_engine) fn handoff_requested() -> bool {
    #[cfg(feature = "test-util")]
    if TEST_HANDOFF.with_borrow(|probe| probe.as_ref().is_some_and(|probe| probe())) {
        return true;
    }
    if OBSERVED.get() {
        return true;
    }
    let requested = HANDOFF.with_borrow(|signal| {
        let deadline = signal.as_ref().map_or(0, |signal| signal.deadline());
        deadline != 0
            && crate::execution_engine::accounting::try_read_mono_ns()
                .is_some_and(|now| now >= deadline)
    });
    OBSERVED.set(requested);
    requested
}

/// Supplies a contention signal during a synchronous guest entry.
#[cfg(feature = "test-util")]
pub fn with_requested_handoff<R>(probe: impl Fn() -> bool + 'static, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<Box<dyn Fn() -> bool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_HANDOFF.set(self.0.take());
        }
    }
    let _restore = Restore(TEST_HANDOFF.replace(Some(Box::new(probe))));
    run()
}
