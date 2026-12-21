//! Service substitutes for focused guest tests and inspection tools.
use super::{BindingError, GuestImport, NativeRequest, ServingPlatform};
use isoplane_contracts::{
    guest::native_io::{Error, PreparedResources, Response},
    identity::OperationId,
};

/// The guest-facing adapter installed on a store. Serving and initialization
/// provide distinct implementations and capability sets.
pub trait PlatformServices: Send + 'static {
    /// Restore template resource identities before guest code runs, preserving already-owned
    /// resources when rebinding the same template after Store destruction.
    fn restore_prepared_resources(
        &mut self,
        resources: &isoplane_contracts::guest::native_io::PreparedResources,
    ) -> Result<(), BindingError> {
        if resources == &isoplane_contracts::guest::native_io::PreparedResources::default() {
            Ok(())
        } else {
            Err(BindingError::Unsupported("prepared native resources"))
        }
    }

    /// Per-instance linear-memory ceiling, bounded by the engine capacity.
    /// None uses the engine capacity.
    fn memory_limit_bytes(&self) -> Option<u64> {
        None
    }

    /// Perform a nonblocking native resource operation for this instance.
    /// Hosts without native readiness support refuse the operation explicitly.
    fn native_io(
        &mut self,
        _request: crate::wasm_sandbox::platform::NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        Err(isoplane_contracts::guest::native_io::Error::Unsupported(
            "native I/O host binding",
        ))
    }

    /// Launch without waiting. Only an accepted launch has a wake ID.
    fn call_future(&mut self, call: GuestImport<'_>) -> Option<OperationId>;

    /// A synchronous import. Returns the raw result, 0 for void. Runs inside
    /// the dispatch's CPU budget on the execution-pool thread.
    fn call_sync(&mut self, call: GuestImport<'_>) -> i64;

    /// An import whose `(ptr, cap)` pair is an out-buffer. The host writes
    /// into `out`, a host-side buffer the engine copies into linear memory
    /// afterwards, and returns the value's full length or a typed refusal.
    /// The default refuses unsupported fill operations.
    fn call_fill(&mut self, call: GuestImport<'_>, _out: &mut [u8]) -> Result<i64, BindingError> {
        Err(BindingError::Unsupported(call.import.name()))
    }

    /// The coarse clock sampled at slice entry and after future-returning imports.
    /// Serving bindings keep this value fixed throughout their slice.
    fn slice_clock_ms(&self) -> u64;

    /// The engine is entering the guest for a slice.
    ///
    /// The serving binding fixes exposed clock, timer and cancellation observations
    /// at this boundary. Native socket readiness and DNS results may change during
    /// the slice; this does not snapshot every I/O observation.
    fn begin_slice(&mut self);

    /// The guest has returned from a slice. Anything that changed while it ran
    /// and that it should learn of, such as its cancellation, is delivered from
    /// here, so it reaches the guest no sooner than its next slice.
    fn end_slice(&mut self);

    /// The dispatch crossed B. Called from the epoch deadline callback on the
    /// execution-pool thread with the guest suspended at a back-edge, once per
    /// slice. The host completes the dispatch's cancellation future and
    /// poisons its imports so every later call returns `Cancelled`. Must not
    /// re-enter the guest. The default offers no grace, so every over-budget
    /// dispatch takes the hard trap at B+G.
    fn enter_grace(&mut self) {}
}

/// Fallible initialization operations under explicit host capability policy.
pub trait InitializationBindings: Send + 'static {
    /// Whether this application initialization can obtain fresh host entropy.
    /// Shared runtime baselines refuse it because their captured state is reused by applications.
    fn permits_entropy(&self) -> bool {
        false
    }
    /// Whether this context admits asynchronous native capabilities.
    fn permits_io(&self) -> bool {
        false
    }
    /// Execute a nonblocking native operation under preparation's outbound policy.
    fn native_io(
        &mut self,
        _request: crate::wasm_sandbox::platform::NativeRequest,
    ) -> Result<
        isoplane_contracts::guest::native_io::Response,
        isoplane_contracts::guest::native_io::Error,
    > {
        Err(isoplane_contracts::guest::native_io::Error::Denied(
            "initialization I/O is disabled".into(),
        ))
    }
    /// Frozen preparation clock advanced at each returned slice.
    fn slice_clock_ms(&self) -> u64 {
        0
    }

    /// The engine is entering the guest for a slice; see
    /// [`PlatformServices::begin_slice`].
    fn begin_slice(&mut self);

    /// Application memory ceiling during initialization; None uses engine capacity.
    fn memory_limit_bytes(&self) -> Option<u64> {
        None
    }

    /// Answer an init-visible scalar operation or return a typed refusal.
    fn call_sync(&mut self, call: GuestImport<'_>) -> Result<i64, BindingError>;
    /// Fill an init-visible output buffer, returning its full logical length.
    fn call_fill(&mut self, call: GuestImport<'_>, out: &mut [u8]) -> Result<i64, BindingError>;
}

/// A fixture image can also run on the activation's real serving scope.
impl PlatformServices for ServingPlatform {
    fn restore_prepared_resources(
        &mut self,
        prepared: &PreparedResources,
    ) -> Result<(), BindingError> {
        self.restore_prepared_resources(prepared)
    }

    fn memory_limit_bytes(&self) -> Option<u64> {
        Some(self.memory_limit_bytes())
    }

    fn native_io(&mut self, request: NativeRequest) -> Result<Response, Error> {
        self.native_io(request)
    }

    fn call_future(&mut self, call: GuestImport<'_>) -> Option<OperationId> {
        self.call_future(call)
    }

    fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
        self.call_sync(call)
    }

    fn call_fill(&mut self, call: GuestImport<'_>, output: &mut [u8]) -> Result<i64, BindingError> {
        self.call_fill(call, output)
    }

    fn slice_clock_ms(&self) -> u64 {
        self.slice_clock_ms()
    }

    fn begin_slice(&mut self) {
        self.begin_slice();
    }

    fn end_slice(&mut self) {
        self.end_slice();
    }

    fn enter_grace(&mut self) {
        self.enter_grace();
    }
}
