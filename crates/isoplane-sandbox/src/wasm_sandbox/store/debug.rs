//! A raw store belongs to exactly one debug dispatch. Neither its
//! initialization nor its suspended debugger state can be snapshotted.
use crate::wasm_sandbox::{
    api::DebugFault, runtime::StoreRuntime, Completion, GuestImport, MappedState, Metering,
    PlatformServices, RemainingBudget, SliceReport, TemplateImage,
};
use crate::wasm_sandbox::{
    api::SliceEntry,
    entry::{Entry, SliceExecutor},
};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{image::InstanceSource, CapturedState, StoreBackend, WasmSandbox};
use isoplane_contracts::{
    guest::{
        invocation::DispatchRecord,
        native_io::{Error, Request, Response},
        result::ResultRecord,
    },
    identity::Revision,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const READINESS_INTERVAL: Duration = Duration::from_millis(1);

/// The session can interrupt suspended readiness waits without acquiring
/// a store permit or exposing the debugger's native handles.
pub struct DebugStop(Arc<AtomicBool>);

impl DebugStop {
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
}

pub struct DebugProgram {
    runtime: Arc<StoreRuntime>,
    revision: Revision,
    code: TemplateImage,
    stopped: Arc<AtomicBool>,
}

impl DebugProgram {
    pub(in crate::wasm_sandbox) fn raw(
        runtime: Arc<StoreRuntime>,
        revision: Revision,
        code: TemplateImage,
    ) -> Result<Self, DebugFault> {
        if !code.has_initialize() {
            return Err(DebugFault::MissingInitialize);
        }
        Ok(Self {
            runtime,
            revision,
            code,
            stopped: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(in crate::wasm_sandbox) fn interrupt(&self) -> DebugStop {
        DebugStop(self.stopped.clone())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn fixture(
        engine: Arc<WasmSandbox>,
        revision: Revision,
        code: TemplateImage,
    ) -> Result<Self, DebugFault> {
        Self::raw(engine.stores().clone(), revision, code)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn stop(&self) {
        self.interrupt().stop()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl InstanceSource for DebugProgram {
    fn requires_debug_session(&self) -> bool {
        true
    }
    fn module(&self) -> &Revision {
        &self.revision
    }
    fn activate(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
        Ok(self.open(bindings)?)
    }
}

impl DebugProgram {
    pub(in crate::wasm_sandbox) fn revision(&self) -> &Revision {
        &self.revision
    }

    pub(in crate::wasm_sandbox) fn open(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<DebugStore>> {
        anyhow::ensure!(
            !self.stopped.load(Ordering::Acquire),
            "debug session closed"
        );
        let bindings = DebugBindings(bindings, self.stopped.clone());
        let instance = self.code.map(
            &self.runtime,
            crate::wasm_sandbox::image::MapAccess::Serving(Box::new(bindings)),
        )?;
        Ok(Box::new(DebugStore {
            instance,
            dispatch: DebugDispatch::Fresh,
        }))
    }
}

struct DebugBindings(Box<dyn PlatformServices>, Arc<AtomicBool>);
impl PlatformServices for DebugBindings {
    fn memory_limit_bytes(&self) -> Option<u64> {
        self.0.memory_limit_bytes()
    }

    fn native_io(&mut self, request: Request) -> Result<Response, Error> {
        let Request::Poll(handles) = request else {
            return self.0.native_io(request);
        };
        if handles.is_empty() {
            return Err(Error::Unsupported(
                "local debugger cannot wait on an empty poll set",
            ));
        }
        // The Wasm epoch watchdog cannot interrupt a synchronous host
        // wait. The debug session has an independent finite backstop.
        let started = std::time::Instant::now();
        let limit = Duration::from_millis(u64::from(crate::wasm_sandbox::api::DEBUG_BUDGET_MS));
        let mut waited = false;
        loop {
            if started.elapsed() >= limit {
                return Err(Error::Unsupported("local debugger readiness timed out"));
            }
            if self.1.load(Ordering::Acquire) {
                return Err(Error::Unsupported("local debugger session stopped"));
            }
            // A pass after a wait is a slice of its own, or a timer could
            // never become ready while the debugger holds the slice open. This
            // loosens the per-slice freeze that denies guests a clock (see
            // `PlatformServices::begin_slice`), which is acceptable only because a
            // debugger session is local development, never a shared host. The
            // first pass stays in the current slice: the guest's clock moves
            // only between slices, so a timer that became ready here would be
            // one the guest finds not yet due, re-arms and polls again, forever.
            if waited {
                self.0.begin_slice();
            }
            let mut ready = Vec::new();
            for (index, handle) in handles.iter().enumerate() {
                match self.0.native_io(Request::Ready(*handle))? {
                    Response::Ready(true) => {
                        ready.push(u32::try_from(index).map_err(|_| Error::ResourceLimit)?)
                    }
                    Response::Ready(false) => {}
                    _ => {
                        return Err(Error::Unsupported(
                            "invalid local debugger readiness response",
                        ))
                    }
                }
            }
            if !ready.is_empty() {
                return Ok(Response::ReadyIndexes(ready));
            }
            // Native readiness is reactor-owned; this development-only wait keeps the slice running.
            std::thread::park_timeout(READINESS_INTERVAL);
            waited = true;
        }
    }
    fn call_future(&mut self, call: GuestImport<'_>) -> u64 {
        self.0.call_future(call)
    }
    fn call_sync(&mut self, call: GuestImport<'_>) -> i64 {
        self.0.call_sync(call)
    }
    fn call_fill(
        &mut self,
        call: GuestImport<'_>,
        output: &mut [u8],
    ) -> Result<i64, crate::wasm_sandbox::api::BindingError> {
        self.0.call_fill(call, output)
    }
    fn slice_clock_ms(&self) -> u64 {
        self.0.slice_clock_ms()
    }
    fn begin_slice(&mut self) {
        self.0.begin_slice();
    }
    fn end_slice(&mut self) {
        self.0.end_slice();
    }
    fn enter_grace(&mut self) {
        self.0.enter_grace();
    }
}

pub(in crate::wasm_sandbox) struct DebugStore {
    instance: MappedState,
    dispatch: DebugDispatch,
}

/// The original dispatch owns all initialization wakes. Finishing or
/// failing that dispatch permanently closes the store to guest entry.
enum DebugDispatch {
    Fresh,
    Initializing(DispatchRecord),
    Parked(u64),
    Finished,
}

impl DebugStore {
    fn dispatch_initialized(
        &mut self,
        record: &DispatchRecord,
        budget: RemainingBudget,
        initialize: SliceReport,
    ) -> SliceReport {
        // Initialization and the handler are two calls even when the
        // initializer finishes synchronously. Carry its measured spend.
        let mut result = SliceExecutor::private(
            &mut self.instance,
            Entry::Handle(record),
            budget.after(budget.spent_ns.saturating_add(initialize.occupancy_ns)),
        );
        result.memory_high_water_bytes = result
            .memory_high_water_bytes
            .max(initialize.memory_high_water_bytes);
        result.occupancy_ns = result.occupancy_ns.saturating_add(initialize.occupancy_ns);
        result.wall_ns = result.wall_ns.saturating_add(initialize.wall_ns);
        result.occupancy_measurement = match (
            initialize.occupancy_measurement,
            result.occupancy_measurement,
        ) {
            (Metering::Incomplete, _) | (_, Metering::Incomplete) => Metering::Incomplete,
            (Metering::NotExecuted, Metering::NotExecuted) => Metering::NotExecuted,
            _ => Metering::Complete,
        };
        if result.completion == Completion::Parked {
            self.dispatch = DebugDispatch::Parked(record.dispatch_id);
        }
        result
    }

    fn start(
        &mut self,
        record: &DispatchRecord,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        if !matches!(self.dispatch, DebugDispatch::Fresh) {
            return unsupported("a local debugger instance accepts one dispatch");
        }
        self.dispatch = DebugDispatch::Finished;
        let initialize = tracing::info_span!("initialize").in_scope(|| {
            SliceExecutor::execute(&mut self.instance, Entry::Initialize, budget, started_ns)
        });
        match initialize.completion {
            Completion::Done => self.dispatch_initialized(record, budget, initialize),
            Completion::Parked => {
                self.dispatch = DebugDispatch::Initializing(record.clone());
                initialize
            }
            _ => initialize,
        }
    }

    fn resume(
        &mut self,
        dispatch: u64,
        future: u64,
        result: &ResultRecord,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        let suspended = std::mem::replace(&mut self.dispatch, DebugDispatch::Finished);
        match &suspended {
            DebugDispatch::Initializing(record) if record.dispatch_id == dispatch => {}
            DebugDispatch::Parked(owner) if *owner == dispatch => {}
            _ => return unsupported("a debug wake must resume the original dispatch"),
        }
        let report = SliceExecutor::execute(
            &mut self.instance,
            Entry::Wake(dispatch, future, result),
            budget,
            started_ns,
        );
        match (report.completion, suspended) {
            (Completion::Parked, previous) => {
                self.dispatch = previous;
                report
            }
            (Completion::Done, DebugDispatch::Initializing(record)) => {
                self.dispatch_initialized(&record, budget, report)
            }
            _ => report,
        }
    }
}

impl DebugStore {
    pub(super) fn memory_len(&self) -> usize {
        self.instance.memory_len()
    }

    pub(super) fn enter(
        &mut self,
        call: SliceEntry<'_>,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        match call {
            SliceEntry::Start(record) => self.start(record, budget, started_ns),
            SliceEntry::Resume {
                dispatch,
                operation,
                result,
            } => self.resume(dispatch, operation, result, budget, started_ns),
            SliceEntry::Background { .. } => {
                unsupported("a debug wake must resume the original dispatch")
            }
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
impl StoreBackend for DebugStore {
    fn enter(
        &mut self,
        call: SliceEntry<'_>,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        self.enter(call, budget, started_ns)
    }
    fn gc_hint(&mut self, _: u8) -> SliceReport {
        unsupported("local debugger maintenance execution is unsupported")
    }
    fn is_parked(&self) -> bool {
        self.instance.is_parked()
    }
    fn is_capture_eligible(&self) -> bool {
        false
    }
    fn memory(&mut self) -> &mut [u8] {
        self.instance.memory()
    }
    fn memory_len(&self) -> usize {
        self.instance.memory_len()
    }
    fn storage_failed(&self) -> bool {
        self.instance.storage_failed()
    }
    fn capture_mutable_state(&mut self) -> anyhow::Result<CapturedState> {
        anyhow::bail!("local debugger instances cannot be captured")
    }
    fn restore_mutable_state(&mut self, _: &CapturedState) -> anyhow::Result<()> {
        anyhow::bail!("local debugger instances cannot be restored")
    }
}

fn unsupported(message: &'static str) -> SliceReport {
    SliceReport {
        status: isoplane_contracts::guest::status::PollStatus::Trapped {
            code: isoplane_contracts::guest::status::TrapCode::CapabilityViolation,
        },
        completion: Completion::Trapped,
        occupancy_ns: 0,
        memory_high_water_bytes: 0,
        occupancy_measurement: Metering::NotExecuted,
        execution_limit: None,
        wall_ns: 0,
        trap: Some(crate::wasm_sandbox::GuestFailure {
            kind: crate::wasm_sandbox::GuestTrap::Capability,
            message: message.into(),
        }),
        grace_end: None,
        overage_ns: 0,
    }
}

#[cfg(test)]
mod tests;
