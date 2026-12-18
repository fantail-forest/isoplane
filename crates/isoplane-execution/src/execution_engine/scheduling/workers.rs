use std::sync::{Arc, Weak};

use super::{SliceScheduler, Visit};
use crate::execution_engine::{
    completion::{InvocationCompletion, InvocationOwner, TerminalReason},
    shutdown::ShutdownStatus,
};

#[cfg(test)]
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

#[cfg(test)]
use isoplane_contracts::{
    guest::invocation::{DispatchKind, DispatchRecord},
    identity::Revision,
};
#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::WasmSandbox;

#[cfg(test)]
use crate::execution_engine::{
    admission::request::RequestRoute,
    instances::{self, idle::Allocation, resident::LifecycleTier},
    state::{scope::ExecutionServices, UnstartedInvocation},
    ExecutionConfig, ExecutionEngine,
};

thread_local! {
    pub(in crate::execution_engine) static IN_FLIGHT: std::cell::RefCell<Option<Weak<InvocationOwner>>> =
        const { std::cell::RefCell::new(None) };
}

impl SliceScheduler {
    pub(in crate::execution_engine) fn start_workers(self: &Arc<Self>) -> anyhow::Result<()> {
        let mut handles = self.workers.lock();
        for i in 0..self.worker_count {
            let me = Arc::downgrade(self);
            let queue = self.ready.clone();
            let name = format!("{}-exec-{i}", self.name);
            let subscriber = tracing::dispatcher::get_default(Clone::clone);
            handles.push(std::thread::Builder::new().name(name).spawn(move || {
                tracing::dispatcher::with_default(&subscriber, || {
                    SliceScheduler::exec_loop(me, queue, i);
                });
            })?);
        }
        Ok(())
    }

    /// Stop wakes the queue before joining. Pre-existing grants and
    /// dispatches in a closed lane still carry accepted ownership.
    pub(in crate::execution_engine) fn join_workers(&self) -> ShutdownStatus {
        let mut result = ShutdownStatus::Stopped;
        let current = std::thread::current().id();
        let workers = std::mem::take(&mut *self.workers.lock());
        for handle in workers {
            if handle.thread().id() != current && handle.join().is_err() {
                result = ShutdownStatus::Failed;
                tracing::error!(engine=%self.name,"a scheduler worker panicked while stopping");
            }
        }
        for job in self.ready.drain_stopped() {
            InvocationCompletion::stop_unstarted(job);
        }
        result
    }

    #[cfg(test)]
    pub(in crate::execution_engine) fn include_worker(&self, handle: std::thread::JoinHandle<()>) {
        self.workers.lock().push(handle);
    }

    /// One execution thread. The job body is caught: a host panic inside a
    /// dispatch ends that owner and its resources without taking the thread.
    /// The completion owner outlives unwinding, including acquisition faults
    /// before an instance exists.
    pub(in crate::execution_engine) fn exec_loop(
        me: Weak<Self>,
        queue: Arc<super::ReadyQueue>,
        worker: usize,
    ) {
        queue.attach_worker(worker);
        while let Some(selection) = queue.take_turn(worker) {
            let scheduler = me.upgrade();
            if let Some(scheduler) = &scheduler {
                let unanswered = match &selection.visit {
                    Visit::Dispatch(job) => Some((job.responder.clone(), job.completion.clone())),
                    Visit::Wake(_) => None,
                };
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    scheduler.run_turn(selection);
                }));
                let holding = IN_FLIGHT.replace(None).and_then(|owner| owner.upgrade());
                if ran.is_err() {
                    scheduler.note_caught_panic("dispatch");
                    if let Some(owner) = &holding {
                        owner.select(TerminalReason::HostPanic, 500);
                    }
                    scheduler.completion.answer_after_panic(holding.clone());
                    if let Some((responder, owner)) = unanswered {
                        owner.select(TerminalReason::HostPanic, 500);
                        owner.finish();
                        owner.answer(&responder, owner.failure_result(500, "host_panic"));
                    }
                }
            } else if let Visit::Dispatch(job) = selection.visit {
                InvocationCompletion::stop_unstarted(*job);
            }
            // Released whether the job ran, panicked, or was dropped with the
            // scheduler, or the lane reads busy to every later placement.
            queue.job_done(worker);
        }
    }

    pub(in crate::execution_engine) fn note_caught_panic(&self, stage: &'static str) {
        #[cfg(test)]
        self.caught_panics.fetch_add(1, Ordering::Relaxed);
        tracing::error!(
            cell = %self.name, stage,
            "a host panic was caught at the thread boundary; a guest fault is a trap, so this \
             is a host bug"
        );
    }

    /// Host faults counted independently of the application.
    #[cfg(test)]
    pub(in crate::execution_engine) fn caught_panics(&self) -> u64 {
        self.caught_panics.load(Ordering::Relaxed)
    }
}

/// ExecutionEngine-level tests: what survives a host panic.
#[cfg(test)]
pub(in crate::execution_engine) mod worker_tests {
    use super::*;
    use crate::fakes::*;
    use crate::test_events::Events;
    use isoplane_contracts::config::{AppManifest, Bindings};
    use isoplane_sandbox::wasm_sandbox::testing::InstanceSource;
    use isoplane_test_support::wait_for;

    struct NoResolver;
    #[async_trait::async_trait]
    impl isoplane_sandbox::wasm_sandbox::Resolver for NoResolver {
        async fn resolve(
            &self,
            _h: &str,
            _p: u16,
        ) -> Result<Vec<std::net::SocketAddr>, isoplane_sandbox::wasm_sandbox::DnsError> {
            Ok(vec![])
        }
    }

    pub(in crate::execution_engine) fn services() -> Arc<ExecutionServices> {
        Arc::new(ExecutionServices {
            egress: Arc::new(isoplane_sandbox::wasm_sandbox::OutboundConnections::new(
                Box::new(NoResolver),
                isoplane_sandbox::wasm_sandbox::ConnectionLimits::uniform(64)
                    .expect("connection limits"),
            )),
            http: Arc::new(FakeFetcher::default()),
        })
    }

    pub(in crate::execution_engine) fn manifest(name: &str) -> AppManifest {
        AppManifest {
            guest_memory_bytes: None,
            resource_limits: Default::default(),
            validation_limits: Default::default(),
            name: name.into(),
            bindings: Bindings::default(),
        }
    }

    pub(in crate::execution_engine) fn http(id: u64) -> DispatchRecord {
        DispatchRecord {
            dispatch_id: id,
            kind: DispatchKind::Http(isoplane_contracts::guest::HttpRequest {
                method: "GET".into(),
                url: "http://app.example/go".into(),
                path: "/go".into(),
                query: vec![],
                headers: vec![],
            }),
            cancel_future: 0,
            occupancy_budget_ms: 1_000,
            pending_futures_limit: 64,
            now_ms: 0,
        }
    }

    pub(in crate::execution_engine) fn app(
        executor: &Arc<ExecutionEngine>,
        name: &str,
        behaviour: FakeBehaviour,
    ) -> Revision {
        let act = Arc::new(FakeActivator::named(Revision::new(name, "v1"), behaviour));
        let module = act.module().clone();
        executor
            .register_module("acme", act, manifest(name))
            .expect("register");
        module
    }

    pub(in crate::execution_engine) fn executor(cfg: ExecutionConfig) -> Arc<ExecutionEngine> {
        ExecutionEngine::new(cfg, services()).expect("an executor starts")
    }

    #[test]
    fn the_sweeper_warms_a_template_only_while_its_module_has_instances() {
        let executor = executor(crate::fakes::execution_config("template-warm"));
        let act = Arc::new(FakeActivator::named(
            Revision::new("warm", "v1"),
            FakeBehaviour::done(),
        ));
        let module = act.module().clone();
        executor
            .register_module("acme", act.clone(), manifest("warm"))
            .expect("register");
        executor.instances.sweep_idle();
        assert_eq!(
            act.warmed.load(Ordering::Relaxed),
            0,
            "a module with no instances leaves its template to the kernel"
        );

        let done = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler {
                    route: "/go".into(),
                },
                http(1),
                Duration::from_secs(10),
            )
            .expect("the dispatch must finish");
        assert_eq!(done.status, 200, "the dispatch must succeed: {done:?}");
        assert!(
            wait_for(
                || act.warmed.load(Ordering::Relaxed) > 0,
                Duration::from_secs(10)
            ),
            "a module with a resident instance has its template warmed"
        );
    }

    /// One execution thread, so there is no second one to hide the loss. The
    /// panic's backtrace on stderr is intended: a caught host panic is a host
    /// bug and stays loud.
    #[test]
    fn a_panicking_dispatch_does_not_take_the_execution_thread_with_it() {
        let executor = executor(ExecutionConfig {
            exec_threads: 1,
            ..crate::fakes::execution_config("panic-dispatch")
        });

        let events = Events::new("bad");
        let bad = Revision::new(events.app(), "v1");
        executor
            .register_module(
                "acme",
                crate::execution_engine::completion::tests::panic_activator(bad.clone()),
                manifest(&bad.app),
            )
            .expect("register");

        let good = app(&executor, "good", FakeBehaviour::done());

        let route = |p: &str| RequestRoute::Handler { route: p.into() };
        let failed = executor
            .dispatch_blocking(&bad, route("/go"), http(1), Duration::from_secs(10))
            .expect("the caller must be answered, not left waiting");
        assert_eq!(failed.status, 500, "a host fault is a 500: {failed:?}");
        assert_eq!(
            failed.trap.as_deref(),
            Some("host_panic"),
            "and it says what happened"
        );

        assert!(
            executor.slot(failed.instance).is_none(),
            "the caught panic evicts its instance"
        );

        let ok = executor
            .dispatch_blocking(&good, route("/go"), http(2), Duration::from_secs(10))
            .expect("the pool's only thread must still be running");
        assert!(
            (200..300).contains(&ok.status),
            "the next dispatch is served normally: {ok:?}"
        );

        assert_eq!(
            executor.scheduler.caught_panics(),
            1,
            "exactly one panic is counted; an uncounted contained fault is a silently slower \
             executor"
        );
        executor.shutdown_blocking();
        let records = events.completed(1);
        assert_eq!(
            records.len(),
            1,
            "a caught dispatch panic must emit exactly one completion"
        );
        assert_eq!(
            records[0]["outcome"], "host_panic",
            "the canonical outcome must name the caught host fault"
        );
        assert_eq!(
            records[0]["tenant"], "acme",
            "panic attribution must retain the registered tenant"
        );
        assert_eq!(
            records[0]["occupancy_complete"], false,
            "an interrupted slice cannot claim a complete zero occupancy measurement"
        );
    }

    #[test]
    fn a_refused_slot_entry_closes_its_attached_upload_scope() {
        use isoplane_sandbox::wasm_sandbox::UploadReader;
        let events = Events::new("busy-upload");
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("busy-upload")
        });
        let act = Arc::new(FakeActivator::named(
            Revision::new(events.app(), "v1"),
            FakeBehaviour::done(),
        ));
        let module = act.module().clone();
        executor
            .register_module("acme", act, manifest(&module.app))
            .expect("register reusable guest");
        let run = |id, upload| {
            let (responder, response) = std::sync::mpsc::sync_channel(1);
            executor.scheduler.run_dispatch(UnstartedInvocation {
                provisional: None,
                stream: None,
                upload,

                rec: http(id),
                responder: responder.into(),
                completion: executor
                    .completion_owner(&module, &http(id))
                    .expect("registered dispatch owner"),
            });
            response
        };
        let first = run(1, None).try_recv().expect("first request");
        let slot = executor.slot(first.instance).expect("reusable resident");
        let reserve = || WasmSandbox::claim(&slot.store).expect("hold the reusable slot busy");
        let drive = || {
            assert!(wait_for(
                || executor.scheduler.ready().depth() == 1,
                Duration::from_secs(5)
            ));
            executor.scheduler.run_queued_wake(&slot);
        };

        let entered = reserve();
        let retained = UploadReader::new(None, true);
        let waiting = run(2, Some(retained.clone()));
        assert!(matches!(
            waiting.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert_eq!(retained.can_have_body(), Ok(true));
        assert_eq!(
            executor.scheduler.ready().depth(),
            0,
            "no worker spins on the held permit"
        );
        assert!(executor.instances.has_starts(slot.id));
        assert_eq!(executor.futures().live_futures(), 0);
        drop(entered);
        drive();
        let completed = waiting.try_recv().expect("the retained request resumes");
        assert_eq!((completed.status, completed.instance), (200, slot.id));
        assert_eq!(
            retained.can_have_body(),
            Err(isoplane_contracts::guest::result::FutureError::Cancelled)
        );

        let entered = reserve();
        let upload = UploadReader::new(None, true);
        let refused = run(3, Some(upload.clone()));
        assert!(matches!(
            refused.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert_eq!(upload.can_have_body(), Ok(true));
        slot.discard();
        drive();
        assert_eq!(refused.try_recv().expect("discarded store").status, 503);
        assert!(executor.slot(slot.id).is_none());
        assert!(
            matches!(
                upload.can_have_body(),
                Err(isoplane_contracts::guest::result::FutureError::Cancelled)
            ),
            "entry refusal must close the attached upload even while its context is retained"
        );
        assert_eq!(
            executor.futures().live_futures(),
            0,
            "entry refusal must end dispatch-owned futures"
        );
        drop(entered);
        executor.shutdown_blocking();
        let records = events.completed(3);
        assert_eq!(
            records.len(),
            3,
            "each admitted dispatch must have exactly one final record"
        );
        assert!(
            records
                .iter()
                .any(|event| event["outcome"] == "entry_refused" && event["status"] == 503),
            "the handled terminal refusal must be present in the canonical events"
        );
    }

    #[test]
    fn a_discarded_idle_instance_leaves_the_index_when_acquisition_skips_it() {
        let executor = executor(ExecutionConfig {
            exec_threads: 0,
            ..crate::fakes::execution_config("discarded-idle-cleanup")
        });
        let act = Arc::new(FakeActivator::new(FakeBehaviour::done()));
        let module = act.module().clone();
        executor
            .register_module("acme", act, manifest(&module.app))
            .expect("register");
        let entry = executor.lifecycle.current(&module).unwrap();
        let (candidate, _) = executor
            .instances
            .reuse_or_restore(&entry, None)
            .expect("initial activation");
        entry
            .generation()
            .release(
                candidate.clone(),
                crate::execution_engine::completion::disposition::warm(),
            )
            .expect("release");
        candidate.discard();
        let (replacement, source) = executor
            .instances
            .reuse_or_restore(&entry, None)
            .expect("fallback activation");
        assert_eq!(
            source,
            Allocation::Restored,
            "a discarded idle instance requires activation"
        );
        assert!(
            executor.instances.resident(candidate.id).is_none(),
            "a discarded idle instance must leave the instance index"
        );
        let residents = executor.instances.ids();
        assert!(
            !residents.contains(&candidate.id),
            "a discarded idle instance must not retain resident metadata"
        );
        assert!(
            residents.contains(&replacement.id),
            "fallback activation must register its replacement"
        );
        drop(residents);
        executor.shutdown_blocking();
    }

    #[test]
    fn a_stale_panic_handler_does_not_answer_the_caller_of_another_dispatch() {
        const LIVE: u64 = 900;
        let executor = executor(ExecutionConfig {
            exec_threads: 2,
            ..crate::fakes::execution_config("stale-panic")
        });
        let m = app(
            &executor,
            "parker",
            FakeBehaviour::program([Step::Park {
                imports: vec![("clock_deadline_in", 600_000)],
            }]),
        );
        let target = RequestRoute::Handler { route: "/".into() };
        let rx = executor.submit(&m, target, http(LIVE)).expect("admitted");
        assert!(
            wait_for(
                || !executor.resident_ids().is_empty(),
                Duration::from_secs(10)
            ),
            "the handler never became resident"
        );
        let id = *executor.resident_ids().first().expect("resident");
        assert!(
            wait_for(
                || executor.instances.first_active(id, |a| a.dispatch_id) == Some(LIVE),
                Duration::from_secs(10)
            ),
            "dispatch {LIVE} never reached `active`"
        );

        let stale = executor
            .completion_owner(&m, &http(LIVE))
            .expect("same caller ID with distinct ownership");
        stale.acquired(id, "warm_parked");
        executor.completion.answer_after_panic(Some(stale));
        assert!(
            matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
            "a handler holding a stale dispatch id answered the live dispatch's caller"
        );
        assert_eq!(
            executor.instances.first_active(id, |a| a.dispatch_id),
            Some(LIVE),
            "and it deleted the live dispatch's entry on the way past"
        );

        let current = executor
            .instances
            .first_active(id, |dispatch| dispatch.completion.clone())
            .expect("live owner");
        current.select(TerminalReason::HostPanic, 500);
        executor.completion.answer_after_panic(Some(current));
        let out = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the owning handler must answer");
        assert_eq!(out.status, 500, "a host fault is a 500");
        assert_eq!(
            out.trap.as_deref(),
            Some("host_panic"),
            "and names the panic"
        );
        assert_eq!(out.dispatch_id, LIVE, "for the live dispatch");
        executor.shutdown_blocking();
    }

    #[tokio::test]
    async fn a_streaming_dispatch_records_every_hot_slice_once_at_final_completion() {
        let events = Events::new("stream-occupancy");
        let executor = executor(crate::fakes::execution_config("stream-occupancy"));
        let mut behaviour = FakeBehaviour::program([
            Step::Park {
                imports: vec![("clock_deadline_in", 0)],
            },
            Step::Park {
                imports: vec![("clock_deadline_in", 0)],
            },
            Step::Done {
                status: 200,
                body: b"AB".to_vec(),
            },
        ]);
        behaviour.slice_occupancy = Some(Duration::from_nanos(11));
        behaviour.response_streaming = true;
        let module = app(&executor, events.app(), behaviour);
        let stream = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1);
        let dispatch = {
            let executor = executor.clone();
            let module = module.clone();
            let stream = stream.clone();
            tokio::task::spawn_blocking(move || {
                executor.dispatch_with_stream(
                    &module,
                    RequestRoute::Handler {
                        route: "/go".into(),
                    },
                    http(1),
                    Duration::from_secs(10),
                    Some(stream),
                )
            })
        };
        let mut exchange = stream.exchange().await.expect("stream headers");
        let mut body = vec![];
        while let Some(chunk) = exchange.body.read().await.expect("stream body") {
            body.extend(chunk);
        }
        let result = dispatch
            .await
            .expect("dispatch task")
            .expect("completed dispatch");
        assert_eq!(
            body, b"AB",
            "the initial streamed body must drain before EOF"
        );
        assert_eq!(
            result.slices, 3,
            "both awaited timers and final response must be accounted"
        );
        assert!(
            result.occupancy_ns >= 33,
            "response usage includes every prescribed hot slice"
        );
        let records = events.completed(1);
        assert_eq!(records[0]["slice_occupancy_ns"], 33);
        let slot = executor
            .slot(result.instance)
            .expect("streaming instance retained");
        assert!(
            wait_for(
                || {
                    !executor.instances.occupied(slot.id)
                        && !slot.ctx.background.has_work()
                        && executor.futures().pending_total(slot.id) == 0
                },
                Duration::from_secs(10)
            ),
            "background polls settle"
        );
        let meters = executor.meters(&module).expect("module meters");
        assert_eq!(
            meters.occupancy_ns(),
            records[0]["occupancy_ns"]
                .as_u64()
                .expect("final occupancy")
                + slot.ctx.background.consumed_ns(),
            "application usage includes request execution and transferred work exactly once"
        );
        assert_eq!(
            executor.metrics().dispatches,
            1,
            "parks and EOF must not count extra dispatches"
        );
        assert_eq!(
            executor.futures().live_futures(),
            0,
            "stream EOF must leave no dispatch futures after settlement"
        );
        executor.shutdown_blocking();
    }

    #[tokio::test]
    async fn a_client_going_away_leaves_the_other_dispatches_on_its_instance_running() {
        let executor = executor(crate::fakes::execution_config("client-gone"));
        let module = app(
            &executor,
            "client-gone",
            FakeBehaviour::program([
                Step::Park {
                    imports: vec![("clock_deadline_in", 60_000)],
                },
                // The second dispatch waits for nothing but its cancellation.
                Step::Park { imports: vec![] },
                // Told its client has gone, it stops.
                Step::Done {
                    status: 200,
                    body: vec![],
                },
            ]),
        );
        let parked_after = |parks: u64| {
            let executor = executor.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let [id] = executor.resident_ids()[..] {
                            if executor.slot(id).is_some_and(|slot| {
                                slot.parks() >= parks && slot.state() == LifecycleTier::Parked
                            }) {
                                return id;
                            }
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the instance must park")
            }
        };
        let waiting = executor
            .submit(
                &module,
                RequestRoute::Handler {
                    route: "/go".into(),
                },
                http(1),
            )
            .expect("admit the waiting dispatch");
        let instance = parked_after(1).await;
        let stream = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1);
        let gone = {
            let executor = executor.clone();
            let module = module.clone();
            let stream = stream.clone();
            tokio::task::spawn_blocking(move || {
                executor.dispatch_with_stream(
                    &module,
                    RequestRoute::Handler {
                        route: "/go".into(),
                    },
                    http(2),
                    Duration::from_secs(10),
                    Some(stream),
                )
            })
        };
        assert_eq!(
            parked_after(2).await,
            instance,
            "the dispatches share one instance"
        );
        stream.fail("client went away".into());
        let gone = gone
            .await
            .expect("dispatch task")
            .expect("the client is answered");
        assert_eq!(gone.status, 502, "the client is answered for its transport");
        assert!(
            wait_for(
                || executor.instances.active_dispatch_ids(instance) == [1],
                Duration::from_secs(10)
            ),
            "the abandoned dispatch must end once its guest stops"
        );
        assert!(
            executor.slot(instance).is_some(),
            "a dispatch whose client went away must not take its instance with it"
        );
        assert!(
            matches!(
                waiting.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "the other dispatch must still be waiting"
        );
        executor.shutdown_blocking();
    }

    #[test]
    fn a_dispatch_joins_only_an_instance_with_nothing_waiting_for_its_thread() {
        let events = Events::new("join-rule");
        let executor = executor(ExecutionConfig {
            requests_per_instance: std::num::NonZeroU16::new(2).unwrap(),
            ..crate::fakes::execution_config("join-rule")
        });
        let module = app(
            &executor,
            events.app(),
            FakeBehaviour::program([Step::Park {
                imports: vec![("clock_deadline_in", 60_000)],
            }]),
        );
        let _waiting = executor
            .submit(
                &module,
                RequestRoute::Handler {
                    route: "/go".into(),
                },
                http(1),
            )
            .expect("admit the waiting dispatch");
        let parked = || {
            let [id] = executor.resident_ids()[..] else {
                return None;
            };
            executor
                .slot(id)
                .filter(|slot| slot.parks() > 0 && slot.state() == LifecycleTier::Parked)
        };
        assert!(
            wait_for(|| parked().is_some(), Duration::from_secs(10)),
            "the first dispatch must park"
        );
        let slot = parked().expect("parked instance");
        let entry = executor.lifecycle.current(&module).expect("entry");

        let job = |id: u64| {
            let (responder, answer) = std::sync::mpsc::sync_channel(1);
            let job = UnstartedInvocation {
                provisional: None,
                stream: None,
                upload: None,

                rec: http(id),
                responder: responder.into(),
                completion: executor
                    .completion_owner(&module, &http(id))
                    .expect("registered dispatch owner"),
            };
            (job, answer)
        };
        let (waiting_start, _) = job(2);
        executor
            .instances
            .queue_start(slot.id, Allocation::Joined, Instant::now(), waiting_start);
        assert!(
            matches!(
                executor.instances.join_shared(&entry, false),
                instances::Join::Unavailable { held: false }
            ),
            "a dispatch waiting to start means the instance is behind"
        );
        let waiting_start = executor
            .instances
            .next_start(slot.id)
            .expect("the queued start");
        InvocationCompletion::stop_unstarted(waiting_start.job);

        let instances::Join::Joined(joined) = executor.instances.join_shared(&entry, false) else {
            panic!("an instance with nothing waiting for its thread must take a dispatch")
        };
        assert_eq!(joined.id, slot.id, "the parked instance takes the dispatch");
        assert!(
            matches!(
                executor.instances.join_shared(&entry, true),
                instances::Join::Unavailable { held: false }
            ),
            "one parked request and one reservation fill the configured two slots"
        );
        // As a dispatch that joined while a slice ran: it starts from the wake.
        let (start, answer) = job(3);
        executor.instances.queue_start(
            slot.id,
            Allocation::Joined,
            Instant::now() - Duration::from_millis(5),
            start,
        );
        executor.scheduler.queue_wake(joined);
        let joined = answer
            .recv_timeout(Duration::from_secs(10))
            .expect("the joined dispatch must be answered");
        assert_eq!(joined.status, 200);
        // The cancelled start and the joined dispatch have each completed.
        let completed = events.completed(2);
        let joined = completed
            .iter()
            .find(|event| event["dispatch_id"] == 3)
            .expect("the joined dispatch's completion");
        assert!(
            joined["thread_wait_ns"].as_u64() >= Some(5_000_000),
            "the joined dispatch's wait for the thread must be measured: {joined:?}"
        );

        executor.shutdown_blocking();
    }
}
