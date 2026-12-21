use crate::wasm_sandbox::api::{NativeIo, NativeReactor, OperationKind, ReactorWork};
use isoplane_contracts::guest::native_io::{DurationNanos, Error};

#[cfg(feature = "rust-guests")]
use crate::wasm_sandbox::api::{Operation, OperationError, OperationValue};

#[cfg(feature = "rust-guests")]
impl super::GuestResourceTable {
    /// Registration precedes admission, so this deadline already counts.
    /// Release the table before starting work or delivering a refusal.
    pub(in crate::wasm_sandbox) fn arm_deadline(
        &self,
        operation: Operation<'_>,
        delay: std::time::Duration,
    ) {
        let pending = operation.pending_deadlines();
        let deadline = self.generation.lock().deadline(pending, delay);
        match deadline {
            Ok(deadline) => {
                operation.spawn(move |completion| async move {
                    tokio::time::sleep_until(deadline).await;
                    completion.settle(Ok(OperationValue::default()));
                });
            }
            Err(error) => operation.settle(Err(error)),
        }
    }
}

impl super::Generation {
    /// Both native timers and pending Rust deadline operations draw from
    /// the same instance limit. Include the operation being admitted once.
    fn over_timer_limit(&self, pending: usize) -> bool {
        self.entries
            .values()
            .filter(|resource| matches!(resource, super::Resource::Timer(_)))
            .count()
            .saturating_add(pending)
            > isoplane_contracts::guest::native_io::MAX_TIMERS
    }

    #[cfg(feature = "rust-guests")]
    fn deadline(
        &self,
        pending: usize,
        delay: std::time::Duration,
    ) -> Result<tokio::time::Instant, OperationError> {
        if self.over_timer_limit(pending) {
            return Err(OperationError::Denied(format!(
                "an instance holds at most {} timers",
                isoplane_contracts::guest::native_io::MAX_TIMERS
            )));
        }
        self.slice
            .unwrap_or_else(tokio::time::Instant::now)
            .checked_add(delay)
            .ok_or_else(|| OperationError::Denied("invalid deadline".into()))
    }

    pub(super) fn start_timer(
        &mut self,
        duration: DurationNanos,
        bindings: NativeIo<'_>,
    ) -> Result<Timer, Error> {
        #[cfg(feature = "rust-guests")]
        let deadlines = bindings.reactor.map_or(0, |r| r.pending_deadlines());
        #[cfg(not(feature = "rust-guests"))]
        let deadlines = 0_usize;
        if self.over_timer_limit(deadlines.saturating_add(1)) {
            return Err(Error::ResourceLimit);
        }
        let timer = if duration.0 == 0 {
            Timer {
                deadline: None,
                wake: None,
            }
        } else {
            let runtime = bindings
                .reactor
                .ok_or(Error::Unsupported("native timer without reactor"))?;
            // SECURITY: side-channel mitigation. Counted from the
            // slice's start, not from when the guest asked: two timers
            // armed at different points in one slice would otherwise
            // fire in an order that reveals the time between them.
            let deadline = self
                .slice(bindings)
                .checked_add(quantized(duration))
                .ok_or(Error::InvalidArgument("timer deadline overflow"))?;
            let wake = arm_timer(deadline, runtime)?;
            Timer {
                deadline: Some(deadline),
                wake,
            }
        };
        Ok(timer)
    }
}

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
        bindings: NativeIo<'_>,
    ) -> Result<(), Error> {
        let Some(deadline) = self.deadline.filter(|_| !self.ready_in(slice)) else {
            return Ok(());
        };
        if !self.wake.as_ref().is_some_and(ReactorWork::is_pending) {
            let runtime = bindings
                .reactor
                .ok_or(Error::Unsupported("native timer without reactor"))?;
            self.wake = arm_timer(deadline, runtime)?;
        }
        Ok(())
    }
}

/// `duration` rounded up to the guest clock's quantum.
///
/// SECURITY: side-channel mitigation. No timer is finer than the clock the
/// guest reads, or comparing timers would measure below the clock's quantum.
fn quantized(duration: DurationNanos) -> std::time::Duration {
    let quantum_ns = isoplane_contracts::guest::pal::CLOCK_QUANTUM_NS as u64;
    std::time::Duration::from_nanos(duration.0.div_ceil(quantum_ns).saturating_mul(quantum_ns))
}

/// Now, on the reactor's clock, which tests pause and advance.
pub fn reactor_now_on(reactor: &tokio::runtime::Handle) -> tokio::time::Instant {
    let _reactor = reactor.enter();
    tokio::time::Instant::now()
}

/// The wake for a timer's deadline, or `None` while the dispatch has no
/// future to spare: the timer keeps its deadline and the next poll arms it.
fn arm_timer(
    deadline: tokio::time::Instant,
    runtime: NativeReactor<'_>,
) -> Result<Option<ReactorWork>, Error> {
    ReactorWork::launch(runtime, OperationKind::TimerPoll, async move {
        tokio::time::sleep_until(deadline).await;
        true
    })
}
