//! A single debugger dispatch may span initializer wakes and handler wakes.
//! Each guest call is metered, even when both execute on the same loan.
use super::{
    Completion, GuestTrap, InitializationStep, Metering, PrivateStore, RemainingBudget, SliceEntry,
    SliceExecutor, SliceReport,
};
#[cfg(any(test, feature = "test-util"))]
use crate::wasm_sandbox::{image::CapturedState, store::StoreBackend};
use isoplane_contracts::guest::{invocation::GuestDispatch, result::ResultRecord};
use isoplane_contracts::identity::DispatchId;

pub(in crate::wasm_sandbox) struct DebugDispatch {
    instance: PrivateStore,
    dispatch: Phase,
}

/// The original dispatch owns all initialization wakes. Finishing or
/// failing that dispatch permanently closes the store to guest entry.
enum Phase {
    Fresh,
    Initializing(GuestDispatch),
    Parked(DispatchId),
    Finished,
}

impl DebugDispatch {
    pub(in crate::wasm_sandbox) fn new(instance: PrivateStore) -> Self {
        Self {
            instance,
            dispatch: Phase::Fresh,
        }
    }

    fn dispatch_initialized(
        &mut self,
        record: &GuestDispatch,
        budget: RemainingBudget,
        initialize: SliceReport,
    ) -> SliceReport {
        // Initialization and the handler are two calls even when the
        // initializer finishes synchronously. Carry its measured spend.
        let mut result = SliceExecutor::private(
            &mut self.instance,
            SliceEntry::Start(record).into(),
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
            self.dispatch = Phase::Parked(record.dispatch_id);
        }
        result
    }

    fn start(
        &mut self,
        record: &GuestDispatch,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        if !matches!(self.dispatch, Phase::Fresh) {
            return unsupported("a local debugger instance accepts one dispatch");
        }
        self.dispatch = Phase::Finished;
        let initialize = tracing::info_span!("initialize").in_scope(|| {
            SliceExecutor::execute(
                &mut self.instance,
                InitializationStep::Application.into(),
                budget,
                started_ns,
            )
        });
        match initialize.completion {
            Completion::Done => self.dispatch_initialized(record, budget, initialize),
            Completion::Parked => {
                self.dispatch = Phase::Initializing(record.clone());
                initialize
            }
            _ => initialize,
        }
    }

    fn resume(
        &mut self,
        dispatch: DispatchId,
        operation: crate::wasm_sandbox::OperationId,
        result: &ResultRecord,
        budget: RemainingBudget,
        started_ns: u64,
    ) -> SliceReport {
        let suspended = std::mem::replace(&mut self.dispatch, Phase::Finished);
        match &suspended {
            Phase::Initializing(record) if record.dispatch_id == dispatch => {}
            Phase::Parked(owner) if *owner == dispatch => {}
            _ => return unsupported("a debug wake must resume the original dispatch"),
        }
        let report = SliceExecutor::execute(
            &mut self.instance,
            SliceEntry::Resume {
                dispatch,
                operation,
                result,
            }
            .into(),
            budget,
            started_ns,
        );
        match (report.completion, suspended) {
            (Completion::Parked, previous) => {
                self.dispatch = previous;
                report
            }
            (Completion::Done, Phase::Initializing(record)) => {
                self.dispatch_initialized(&record, budget, report)
            }
            _ => report,
        }
    }

    pub(in crate::wasm_sandbox) fn memory_len(&self) -> usize {
        self.instance.memory_len()
    }

    pub(in crate::wasm_sandbox) fn enter(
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
impl StoreBackend for DebugDispatch {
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
    SliceExecutor::refuse(GuestTrap::Capability, message.into())
}
