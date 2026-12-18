use crate::wasm_sandbox::api::{OperationContext, OperationKind, ReactorWork, ResourceOwner};
use isoplane_contracts::guest::native_io::Error;

pub(super) struct Timer {
    /// When the timer is due, on the reactor's clock; `None` for one created
    /// ready.
    pub(super) deadline: Option<tokio::time::Instant>,
    /// Ends with the dispatch that armed it; the deadline does not.
    pub(super) wake: Option<ReactorWork>,
}

impl Timer {
    /// Whether the guest sees the timer as ready in the slice that began at
    /// `slice`.
    ///
    /// SECURITY: side-channel mitigation. Judged against the slice's start,
    /// never the live clock, so a timer cannot become ready while the guest
    /// runs. Otherwise a guest could arm a timer, run the code it wants to
    /// time, and poll: the answer would say whether that code took longer than
    /// the timer, a clock as fine as one host call, which is what
    /// Spectre-class attacks need and the frozen slice clock denies them.
    pub(super) fn ready_in(&self, slice: tokio::time::Instant) -> bool {
        self.deadline.is_none_or(|deadline| deadline <= slice)
    }

    /// Arms a wake in the current dispatch for a timer not yet due, if it has
    /// none, so a guest that waits on a timer created in an earlier dispatch is
    /// still woken by it.
    pub(super) fn refresh(
        &mut self,
        slice: tokio::time::Instant,
        bindings: &dyn ResourceOwner,
    ) -> Result<(), Error> {
        let Some(deadline) = self.deadline.filter(|_| !self.ready_in(slice)) else {
            return Ok(());
        };
        if !self.wake.as_ref().is_some_and(ReactorWork::is_pending) {
            let runtime = bindings
                .runtime()
                .ok_or(Error::Unsupported("native timer without reactor"))?;
            self.wake = arm_timer(deadline, &runtime)?;
        }
        Ok(())
    }
}

/// The import that makes a timer a host future rather than a native resource;
/// its timers count toward the same limit.
#[cfg(feature = "rust-guests")]
pub const DEADLINE_IMPORT: &str = "clock_deadline_in";

/// `duration` rounded up to the guest clock's quantum.
///
/// SECURITY: side-channel mitigation. No timer is finer than the clock the
/// guest reads, or comparing timers would measure below the clock's quantum.
pub(super) fn quantized(
    duration: isoplane_contracts::guest::native_io::DurationNanos,
) -> std::time::Duration {
    let quantum_ns = isoplane_contracts::guest::pal::CLOCK_QUANTUM_NS as u64;
    std::time::Duration::from_nanos(duration.0.div_ceil(quantum_ns).saturating_mul(quantum_ns))
}

pub(in crate::wasm_sandbox) fn reactor_now(runtime: &OperationContext) -> tokio::time::Instant {
    runtime.reactor_now()
}

/// Now, on the reactor's clock, which tests pause and advance.
pub fn reactor_now_on(reactor: &tokio::runtime::Handle) -> tokio::time::Instant {
    let _reactor = reactor.enter();
    tokio::time::Instant::now()
}

/// The wake for a timer's deadline, or `None` while the dispatch has no
/// future to spare: the timer keeps its deadline and the next poll arms it.
pub(super) fn arm_timer(
    deadline: tokio::time::Instant,
    runtime: &OperationContext,
) -> Result<Option<ReactorWork>, Error> {
    ReactorWork::launch(
        runtime,
        OperationKind::RearmablePoll,
        isoplane_contracts::guest::native_io::canonical::POLL_IMPORT,
        async move {
            tokio::time::sleep_until(deadline).await;
            true
        },
    )
}
