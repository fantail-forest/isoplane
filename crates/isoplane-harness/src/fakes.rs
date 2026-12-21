use isoplane_contracts::guest::imports::HostImport;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;

use isoplane_contracts::guest::calls::*;
use isoplane_contracts::guest::invocation::GuestDispatch;
use isoplane_contracts::guest::result::*;
use isoplane_contracts::guest::status::{PollStatus, TrapCode};
use isoplane_contracts::guest::PAGE_SIZE;
use isoplane_sandbox::wasm_sandbox::PinnedConnection;
use isoplane_sandbox::wasm_sandbox::{
    testing::{CapturedState, GuestImport, PlatformServices, StoreBackend},
    Completion, RemainingBudget, SliceReport,
};
use isoplane_sandbox::wasm_sandbox::{GuestFailure, GuestTrap};

use isoplane_contracts::identity::Revision;
use isoplane_execution::execution_engine::testing::OccupancyInterval;
use isoplane_sandbox::wasm_sandbox::testing::InstanceSource;

use isoplane_contracts::config::{AppManifest, Bindings};
use isoplane_sandbox::wasm_sandbox::{
    ConnectionLimits, ConnectionSettings, OperationServices, Resolver,
};

pub fn manifest(name: &str) -> AppManifest {
    AppManifest {
        guest_memory_bytes: None,
        resource_limits: Default::default(),
        validation_limits: Default::default(),
        name: name.into(),
        bindings: Bindings::default(),
    }
}

struct Fixed(Vec<std::net::SocketAddr>);
#[async_trait::async_trait]
impl Resolver for Fixed {
    async fn resolve(
        &self,
        _h: &str,
        _p: u16,
    ) -> Result<Vec<std::net::SocketAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
        Ok(self.0.clone())
    }
}

pub(crate) fn scripted_services(
    addresses: Vec<std::net::SocketAddr>,
    connections: u64,
) -> (Arc<OperationServices>, Arc<FakeFetcher>) {
    let fetcher = Arc::new(FakeFetcher::default());
    let settings = ConnectionSettings::new(
        Box::new(Fixed(addresses)),
        ConnectionLimits::uniform(connections).expect("test connection limits"),
    );
    let services = OperationServices::new(settings).with_http(fetcher.clone());
    (Arc::new(services), fetcher)
}

/// Use few execution threads and a short sweep interval in tests.
pub fn execution_config(name: &str) -> isoplane_execution::execution_engine::ExecutionConfig {
    isoplane_execution::execution_engine::ExecutionConfig {
        name: name.into(),
        exec_threads: 4,
        reactor_threads: 2,
        sweep_interval_ms: 25,
        ..Default::default()
    }
}

/// An instance context without an execution engine, for tests of the slot machinery.
pub fn instance_ctx(
    instance: isoplane_contracts::identity::InstanceId,
    limits: isoplane_contracts::config::Limits,
) -> isoplane_execution::execution_engine::testing::InstanceExecution {
    instance_on(instance, limits, None)
}

/// Construct the instance and its background scheduler with a single host.
pub fn instance_on(
    instance: isoplane_contracts::identity::InstanceId,
    limits: isoplane_contracts::config::Limits,
    runtime: Option<Arc<isoplane_execution::execution_engine::testing::OperationRuntime>>,
) -> isoplane_execution::execution_engine::testing::InstanceExecution {
    isoplane_execution::execution_engine::testing::InstanceExecution::new(
        instance,
        isoplane_sandbox::wasm_sandbox::testing::ApplicationPolicy {
            module: Revision::new("test", "v1"),
            tenant: "t".into(),
            limits,
            allowlist: None,
        },
        Arc::new(isoplane_execution::execution_engine::testing::ApplicationUsage::new()),
        runtime,
    )
}

/// What the scripted guest does for one call into it.
#[derive(Debug, Clone)]
pub enum Step {
    Done {
        status: u16,
        body: Vec<u8>,
    },
    /// Issue these `(import, scalars[0])` calls and return `pending`. Parking
    /// on `("clock_deadline_in", 60_000)` holds an instance Parked for as long
    /// as a test needs to look at it.
    Park {
        imports: Vec<(&'static str, u64)>,
    },
    /// Enter cancellation grace and return to receive its wake.
    EnterGrace,
    Trap(TrapCode),
    /// Return a non-trapping terminal status without producing a response.
    Terminal(PollStatus),
    /// Hold the worker until the test drops the release sender.
    Hold {
        entered: std::sync::mpsc::Sender<()>,
        release: Arc<Mutex<std::sync::mpsc::Receiver<()>>>,
    },
    /// Report a hard budget kill without running an actual busy loop.
    HardKill,
    /// Report a cooperative budget kill with prescribed overage.
    BudgetExit {
        overage_ns: u64,
    },
    /// Touch `pages` pages of linear memory.
    Dirty {
        pages: usize,
    },
    /// Emit `times` log lines of `bytes` each, then return `done`.
    Log {
        bytes: usize,
        times: usize,
    },
    /// Issue `http_fetch` for `url` `times` over, then park.
    Fetch {
        url: String,
        times: usize,
    },
    /// Fill `bytes` from `entropy_fill` and record what came back.
    Entropy {
        bytes: usize,
    },
    /// Issue these `(import, scalars[0])` calls, then respond and return
    /// `done` with their futures still pending: work left after the response.
    RespondLeaving {
        imports: Vec<(&'static str, u64)>,
    },
    /// Return `done` with the dispatch record this call was handed as the
    /// body, so the epoch and socket handle the host chose are observable
    /// from the guest's side.
    EchoRecord,
}

#[derive(Debug, Clone, Default)]
pub struct FakeBehaviour {
    /// One step per slice; exhausted means `done` with 200.
    pub program: Vec<Step>,
    /// A lazy initializer: the guest checks a flag in linear memory,
    /// sets it if unset, and reports the value it observed in the body, so a
    /// test can see whether the instance carried residue.
    pub lazy_init_probe: bool,
    pub memory_bytes: usize,
    /// Prescribed occupancy for each ordinary slice in accounting tests.
    pub slice_occupancy: Option<std::time::Duration>,
    /// Emit the scripted final response through the streaming transport.
    pub response_streaming: bool,
}

impl FakeBehaviour {
    pub fn done() -> Self {
        Self {
            program: vec![],
            lazy_init_probe: false,
            memory_bytes: 4 * PAGE_SIZE,
            slice_occupancy: None,
            response_streaming: false,
        }
    }
    pub fn program(steps: impl IntoIterator<Item = Step>) -> Self {
        Self {
            program: steps.into_iter().collect(),
            lazy_init_probe: false,
            memory_bytes: 4 * PAGE_SIZE,
            slice_occupancy: None,
            response_streaming: false,
        }
    }
    pub fn with_lazy_init_probe(mut self) -> Self {
        self.lazy_init_probe = true;
        self
    }
}

const LAZY_INIT_FLAG: usize = 0;
const LAZY_INIT_RUNS: usize = 8;

pub struct FakeInstance {
    /// Every wake this instance received, shared with the
    /// [`FakeActivator`] so a test asserts what the guest observed.
    pub wakes_seen: Arc<Mutex<Vec<Wake>>>,
    bindings: Box<dyn PlatformServices>,
    memory: Vec<u8>,
    program: VecDeque<Step>,
    behaviour: FakeBehaviour,
    image: CapturedState,
    stack_empty: bool,
    last_parked: bool,
    /// A trap or a kill leaves arbitrary memory, never capturable.
    survived_last_call: bool,
    dirty_pages: usize,
    gc_hints: u32,
    entropy: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl FakeInstance {
    /// One slice, bracketed by the binding hooks the engine calls around every
    /// entry, so what the guest observes is fixed for it as the engine fixes it.
    fn slice(
        &mut self,
        budget: RemainingBudget,
        dispatch: u64,
        rec: Option<&GuestDispatch>,
    ) -> SliceReport {
        self.bindings.begin_slice();
        let outcome = self.run(budget, dispatch, rec);
        self.bindings.end_slice();
        outcome
    }

    fn run(
        &mut self,
        budget: RemainingBudget,
        dispatch: u64,
        rec: Option<&GuestDispatch>,
    ) -> SliceReport {
        self.stack_empty = false;
        let interval = OccupancyInterval::start();
        let wall = std::time::Instant::now();

        let observed_init = if self.behaviour.lazy_init_probe {
            let already = self.memory[LAZY_INIT_FLAG];
            if already == 0 {
                self.memory[LAZY_INIT_FLAG] = 1;
                let runs = u64::from_le_bytes(
                    self.memory[LAZY_INIT_RUNS..LAZY_INIT_RUNS + 8]
                        .try_into()
                        .expect("an 8-byte slice"),
                );
                self.memory[LAZY_INIT_RUNS..LAZY_INIT_RUNS + 8]
                    .copy_from_slice(&(runs + 1).to_le_bytes());
                self.dirty_pages = self.dirty_pages.max(1);
            }
            already
        } else {
            0
        };

        let step = self.program.pop_front().unwrap_or(Step::Done {
            status: 200,
            body: vec![observed_init],
        });

        let status = match step {
            Step::Done { status, body } => {
                let head = isoplane_contracts::guest::invocation::ResponseHead {
                    status,
                    headers: vec![],
                    body: if self.behaviour.lazy_init_probe {
                        vec![observed_init]
                    } else {
                        body
                    },
                    streaming: self.behaviour.response_streaming,
                };
                let h = self.respond(dispatch, head);
                PollStatus::Done { response: h }
            }
            Step::Park { imports } => {
                for (name, scalar) in imports {
                    let payload = fake_payload_for(name);
                    let fid = self.bindings.call_future(GuestImport {
                        import: isoplane_contracts::guest::imports::lookup(name)
                            .expect("declared fixture import")
                            .operation,
                        payload: &payload,
                        scalars: [scalar, 0, 0],
                    });
                    if fid == isoplane_execution::execution_engine::testing::INVALID_FUTURE {
                        break;
                    }
                }
                PollStatus::Pending
            }
            Step::EnterGrace => {
                self.bindings.enter_grace();
                PollStatus::Pending
            }
            Step::Trap(code) => PollStatus::Trapped { code },
            Step::Terminal(status) => status,
            Step::Dirty { pages } => {
                for p in 0..pages {
                    let off = p * PAGE_SIZE;
                    if off < self.memory.len() {
                        self.memory[off] = self.memory[off].wrapping_add(1);
                    }
                }
                self.dirty_pages = self.dirty_pages.max(pages);
                PollStatus::Done { response: 0 }
            }
            Step::Entropy { bytes } => {
                let mut buf = vec![0u8; bytes];
                let n = self.bindings.call_fill(
                    GuestImport {
                        import: HostImport::EntropyFill,
                        payload: &[],
                        scalars: [0; 3],
                    },
                    &mut buf,
                );
                let n = n.expect("the fake guest entropy draw must succeed");
                debug_assert_eq!(n, bytes as i64);
                self.entropy.lock().push(buf);
                PollStatus::Done { response: 0 }
            }
            Step::Log { bytes, times } => {
                let line = vec![b'x'; bytes];
                for _ in 0..times {
                    self.bindings.call_sync(GuestImport {
                        import: HostImport::LogEmit,
                        payload: &line,
                        scalars: [2, 0, 0],
                    });
                }
                PollStatus::Done { response: 0 }
            }
            Step::Fetch { url, times } => {
                let payload = enc(&FetchRequest {
                    method: "GET".into(),
                    url,
                    headers: vec![],
                    body: vec![],
                });
                for _ in 0..times {
                    self.bindings.call_future(GuestImport {
                        import: HostImport::HttpFetch,
                        payload: &payload,
                        scalars: [0; 3],
                    });
                }
                PollStatus::Pending
            }
            Step::RespondLeaving { imports } => {
                for (name, scalar) in imports {
                    let payload = fake_payload_for(name);
                    self.bindings.call_future(GuestImport {
                        import: isoplane_contracts::guest::imports::lookup(name)
                            .expect("declared fixture import")
                            .operation,
                        payload: &payload,
                        scalars: [scalar, 0, 0],
                    });
                }
                let h = self.respond(
                    dispatch,
                    isoplane_contracts::guest::invocation::ResponseHead {
                        status: 200,
                        headers: vec![],
                        body: b"responded".to_vec(),
                        streaming: false,
                    },
                );
                PollStatus::Done { response: h }
            }
            Step::EchoRecord => {
                let body = rec
                    .map(|r| postcard::to_allocvec(r).unwrap_or_default())
                    .unwrap_or_default();
                let h = self.respond(
                    dispatch,
                    isoplane_contracts::guest::invocation::ResponseHead {
                        status: 200,
                        headers: vec![],
                        body,
                        streaming: false,
                    },
                );
                PollStatus::Done { response: h }
            }
            Step::Hold { entered, release } => {
                entered
                    .send(())
                    .expect("the hold observer remains available");
                match release
                    .lock()
                    .recv_timeout(std::time::Duration::from_secs(30))
                {
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) | Ok(()) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        panic!("test did not release held worker")
                    }
                }
                let response = self.respond(
                    dispatch,
                    isoplane_contracts::guest::invocation::ResponseHead {
                        status: 200,
                        headers: vec![],
                        body: vec![],
                        streaming: false,
                    },
                );
                PollStatus::Done { response }
            }
            Step::HardKill | Step::BudgetExit { .. } => {
                let (cooperative, overage_ns) = if let Step::BudgetExit { overage_ns } = step {
                    (true, overage_ns)
                } else {
                    (false, budget.grace_ns())
                };
                let occupancy_ns = budget
                    .budget_ns()
                    .saturating_add(overage_ns)
                    .saturating_sub(budget.spent_ns);
                if cooperative {
                    self.bindings.enter_grace();
                }
                self.stack_empty = true;
                self.last_parked = false;
                if cooperative {
                    self.survived_last_call = true;
                    return SliceReport {
                        status: PollStatus::Done { response: 0 },
                        completion: Completion::BudgetExit,
                        occupancy_ns,
                        memory_high_water_bytes: self.memory.len() as u64,
                        occupancy_measurement: isoplane_sandbox::wasm_sandbox::Metering::Complete,
                        execution_limit: None,
                        wall_ns: wall.elapsed().as_nanos() as u64,
                        trap: None,
                        grace_end: Some(isoplane_sandbox::wasm_sandbox::BudgetEnd::Exited),
                        overage_ns,
                    };
                }
                self.survived_last_call = false;
                return SliceReport {
                    status: PollStatus::Trapped {
                        code: TrapCode::Unknown,
                    },
                    completion: Completion::BudgetKill,
                    occupancy_ns,
                    memory_high_water_bytes: self.memory.len() as u64,
                    occupancy_measurement: isoplane_sandbox::wasm_sandbox::Metering::Complete,
                    execution_limit: None,
                    wall_ns: wall.elapsed().as_nanos() as u64,
                    trap: Some(GuestFailure {
                        kind: GuestTrap::Occupancy,
                        message: "occupancy budget exceeded at the B+G hard deadline; terminated \
                                  without unwinding"
                            .into(),
                    }),
                    grace_end: Some(isoplane_sandbox::wasm_sandbox::BudgetEnd::Killed),
                    overage_ns,
                };
            }
        };

        self.stack_empty = true;
        let completion = Completion::from_status(status);
        self.last_parked = completion == Completion::Parked;
        self.survived_last_call = completion.instance_survives();
        SliceReport {
            status,
            completion,
            memory_high_water_bytes: self.memory.len() as u64,
            occupancy_measurement: isoplane_sandbox::wasm_sandbox::Metering::Complete,
            execution_limit: None,
            occupancy_ns: self.behaviour.slice_occupancy.map_or_else(
                || interval.try_elapsed_ns().unwrap_or(0),
                |value| value.as_nanos() as u64,
            ),
            wall_ns: wall.elapsed().as_nanos() as u64,
            trap: match status {
                PollStatus::Trapped { .. } => Some(GuestFailure {
                    kind: GuestTrap::GuestPanic,
                    message: "fake guest trapped".into(),
                }),
                _ => None,
            },
            grace_end: None,
            overage_ns: 0,
        }
    }

    /// `resp_new` then `resp_finish` through the vtable, returning the handle.
    fn respond(
        &mut self,
        dispatch: u64,
        head: isoplane_contracts::guest::invocation::ResponseHead,
    ) -> u32 {
        let payload = enc(&head);
        let h = self.bindings.call_sync(GuestImport {
            import: HostImport::RespNew,
            payload: &payload,
            scalars: [dispatch, 0, 0],
        });
        self.bindings.call_sync(GuestImport {
            import: HostImport::RespFinish,
            payload: &[],
            scalars: [h as u64, 0, 0],
        });
        h as u32
    }
}

fn enc<T: serde::Serialize>(v: &T) -> Vec<u8> {
    postcard::to_allocvec(v).expect("a fixed-shape payload built here encodes")
}

/// `scalar` doubles as the one variable a scripted call needs, mostly a
/// socket handle.
fn fake_payload_for(name: &'static str) -> Vec<u8> {
    match name {
        "http_fetch" => enc(&FetchRequest {
            method: "GET".into(),
            url: "http://example.com/".into(),
            headers: vec![],
            body: vec![],
        }),
        _ => Vec::new(),
    }
}

impl StoreBackend for FakeInstance {
    fn enter(
        &mut self,
        entry: isoplane_sandbox::wasm_sandbox::SliceEntry<'_>,
        budget: RemainingBudget,
        _: u64,
    ) -> SliceReport {
        use isoplane_sandbox::wasm_sandbox::SliceEntry;
        let (dispatch, future, result) = match entry {
            SliceEntry::Start(record) => {
                return self.slice(budget, record.dispatch_id.number(), Some(record))
            }
            SliceEntry::Resume {
                dispatch,
                operation,
                result,
            } => (dispatch.number(), operation, result),
            SliceEntry::Background { operation, result } => (
                isoplane_contracts::guest::invocation::INSTANCE_WORK,
                operation,
                result,
            ),
        };
        self.wakes_seen.lock().push(Wake {
            future,
            result: result.clone(),
        });
        self.slice(budget, dispatch, None)
    }
    fn gc_hint(&mut self, _pressure: u8) -> SliceReport {
        // Zeroes the upper half, enough for the delta size to respond.
        self.gc_hints += 1;
        let half = self.memory.len() / 2;
        for b in &mut self.memory[half..] {
            *b = 0;
        }
        SliceReport {
            status: PollStatus::Done { response: 0 },
            completion: Completion::Done,
            occupancy_ns: 0,
            memory_high_water_bytes: self.memory.len() as u64,
            occupancy_measurement: isoplane_sandbox::wasm_sandbox::Metering::Complete,
            execution_limit: None,
            wall_ns: 0,
            trap: None,
            grace_end: None,
            overage_ns: 0,
        }
    }
    fn is_parked(&self) -> bool {
        self.stack_empty && self.last_parked
    }
    fn is_capture_eligible(&self) -> bool {
        self.stack_empty && self.survived_last_call
    }
    fn memory(&mut self) -> &mut [u8] {
        &mut self.memory
    }
    fn memory_len(&self) -> usize {
        self.memory.len()
    }
    fn storage_failed(&self) -> bool {
        false
    }
    fn capture_mutable_state(&mut self) -> anyhow::Result<CapturedState> {
        Ok(CapturedState {
            globals: self.image.globals.clone(),
            memory_pages: (self.memory.len() / isoplane_contracts::guest::WASM_PAGE_SIZE) as u32,
        })
    }
    fn restore_mutable_state(&mut self, img: &CapturedState) -> anyhow::Result<()> {
        self.image = img.clone();
        Ok(())
    }
}

/// A fake template whose memory image is a deterministic pattern, so a page
/// diff means something.
pub struct FakeActivator {
    module: Revision,
    template: Arc<Vec<u8>>,
    behaviour: FakeBehaviour,
    pub activations: AtomicU64,
    /// How many times the host asked to warm the template's page cache.
    pub warmed: AtomicU64,
    pub wakes_seen: Arc<Mutex<Vec<Wake>>>,
    pub entropy: Arc<Mutex<Vec<Vec<u8>>>>,
}

/// A completed future a [`FakeInstance`] was woken with.
#[derive(Clone, Debug)]
pub struct Wake {
    pub future: u64,
    pub result: ResultRecord,
}

impl FakeActivator {
    pub fn new(behaviour: FakeBehaviour) -> Self {
        Self::named(Revision::new("fake", "v1"), behaviour)
    }
    pub fn named(module: Revision, behaviour: FakeBehaviour) -> Self {
        let bytes = if behaviour.memory_bytes == 0 {
            4 * PAGE_SIZE
        } else {
            behaviour.memory_bytes
        };
        let image: Vec<u8> = (0..bytes)
            .map(|i| ((i / PAGE_SIZE) as u8).wrapping_mul(31))
            .collect();
        Self {
            module,
            template: Arc::new(image),
            behaviour: FakeBehaviour {
                memory_bytes: bytes,
                ..behaviour
            },
            activations: AtomicU64::new(0),
            warmed: AtomicU64::new(0),
            wakes_seen: Arc::new(Mutex::new(Vec::new())),
            entropy: Arc::new(Mutex::new(Vec::new())),
        }
    }
    pub fn wakes(&self) -> Vec<Wake> {
        self.wakes_seen.lock().clone()
    }
    pub fn activation_count(&self) -> u64 {
        self.activations.load(Ordering::Relaxed)
    }
}

impl InstanceSource for FakeActivator {
    fn module(&self) -> &Revision {
        &self.module
    }
    fn warm_page_cache(&self) -> anyhow::Result<()> {
        self.warmed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn activate(
        &self,
        bindings: Box<dyn PlatformServices>,
    ) -> anyhow::Result<Box<dyn StoreBackend + Send>> {
        self.activations.fetch_add(1, Ordering::Relaxed);
        let mut memory = (*self.template).clone();
        memory.resize(self.behaviour.memory_bytes, 0);
        Ok(Box::new(FakeInstance {
            entropy: self.entropy.clone(),
            wakes_seen: self.wakes_seen.clone(),
            bindings,
            memory,
            program: self.behaviour.program.clone().into(),
            behaviour: self.behaviour.clone(),
            image: CapturedState::default(),
            stack_empty: true,
            last_parked: false,
            survived_last_call: true,
            dirty_pages: 0,
            gc_hints: 0,
        }))
    }
}

/// Records the address it was told to connect to.
#[derive(Default)]
pub struct FakeFetcher {
    pub connected_to: Mutex<Vec<std::net::SocketAddr>>,
}

#[async_trait]
impl isoplane_sandbox::wasm_sandbox::HttpTransport for FakeFetcher {
    async fn send(
        &self,
        connection: PinnedConnection,
        _req: isoplane_sandbox::wasm_sandbox::OutboundRequest,
    ) -> Result<
        isoplane_sandbox::wasm_sandbox::OutboundResponse,
        isoplane_sandbox::wasm_sandbox::FetchError,
    > {
        self.connected_to.lock().push(connection.address());
        Ok(isoplane_sandbox::wasm_sandbox::OutboundResponse {
            status: 200,
            headers: vec![],
            body: isoplane_sandbox::wasm_sandbox::OutboundBody::Inline(b"ok".to_vec()),
        })
    }
}

/// A [`isoplane_execution::execution_engine::testing::ReadySignal`] that records, for tests without an execution engine.
#[derive(Default)]
pub struct RecordingWake {
    pub signalled: Mutex<Vec<isoplane_contracts::identity::InstanceId>>,
}

impl isoplane_execution::execution_engine::testing::ReadySignal for RecordingWake {
    fn wake(
        &self,
        ready: isoplane_execution::execution_engine::testing::ReadyWork,
    ) -> isoplane_execution::execution_engine::testing::ScheduleResult {
        self.signalled.lock().push(ready.instance());
        isoplane_execution::execution_engine::testing::ScheduleResult::Queued
    }
}
