use super::*;

thread_local! {
    pub(super) static IN_FLIGHT: std::cell::RefCell<Option<Weak<DispatchCompletion>>> =
        const { std::cell::RefCell::new(None) };
}

impl Cell {
    pub(super) fn start_exec_pool(self: &Arc<Self>) -> crate::Result<()> {
        let mut handles = Vec::new();
        for i in 0..self.cfg.exec_threads {
            let me = Arc::downgrade(self);
            let queue = self.scheduler.clone();
            let name = format!("{}-exec-{i}", self.cfg.name);
            let subscriber = tracing::dispatcher::get_default(Clone::clone);
            handles.push(std::thread::Builder::new().name(name).spawn(move || {
                tracing::dispatcher::with_default(&subscriber, || {
                    Cell::exec_loop(me, queue, i);
                });
            })?);
        }
        *self.scheduler.workers.lock() = handles;
        Ok(())
    }

    pub(super) fn start_idle_sweeper(self: &Arc<Self>) -> crate::Result<()> {
        let me = Arc::downgrade(self);
        let interval = Duration::from_millis(self.cfg.sweep_interval_ms.max(1));
        let stop = self.shutdown.clone();
        let name = format!("{}-idle", self.cfg.name);
        let subscriber = tracing::dispatcher::get_default(Clone::clone);
        let h = std::thread::Builder::new().name(name).spawn(move || {
            let _subscriber = tracing::dispatcher::set_default(&subscriber);
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(interval);
                let Some(cell) = me.upgrade() else { return };
                // Nothing restarts this thread, and its loss is silent:
                // memory reclamation and template warming would stop.
                let swept =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cell.sweep_idle()));
                if swept.is_err() {
                    cell.note_caught_panic("sweep");
                }
            }
        })?;
        self.scheduler.workers.lock().push(h);
        Ok(())
    }

    /// One execution thread. The job body is caught: a host panic inside a
    /// dispatch ends that owner and its resources without taking the thread.
    /// The completion owner outlives unwinding, including acquisition faults
    /// before an instance exists.
    pub(super) fn exec_loop(me: Weak<Self>, queue: Arc<WorkQueue>, worker: usize) {
        queue.attach_worker(worker);
        while let Some(job) = queue.pop(worker) {
            let cell = me.upgrade();
            if let Some(cell) = &cell {
                let unanswered = match &job {
                    Job::Dispatch(job) => Some((job.responder.clone(), job.completion.clone())),
                    Job::Wake(_) => None,
                };
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match job {
                    Job::Dispatch(j) => cell.run_dispatch(*j),
                    Job::Wake(w) => cell.run_reserved_wake(w),
                }));
                let holding = IN_FLIGHT.replace(None).and_then(|owner| owner.upgrade());
                if ran.is_err() {
                    cell.note_caught_panic("dispatch");
                    if let Some(owner) = &holding {
                        owner.select(TerminalReason::HostPanic, 500);
                    }
                    cell.answer_after_panic(holding.clone());
                    if let Some((responder, owner)) = unanswered {
                        owner.select(TerminalReason::HostPanic, 500);
                        owner.finish();
                        owner.answer(&responder, owner.failure_result(500, "host_panic"));
                    }
                }
            } else if let Job::Dispatch(job) = job {
                Self::cancel_queued_dispatch(*job);
            }
            // Released whether the job ran, panicked, or was dropped with the
            // cell, or the lane reads busy to every later placement.
            queue.job_done(worker);
        }
    }

    pub(super) fn cancel_queued_dispatch(job: DispatchJob) {
        job.completion.select(TerminalReason::CellStopped, 503);
        job.completion.finish();
        job.completion.answer(
            &job.responder,
            job.completion.failure_result(503, "cell_stopped"),
        );
    }

    pub(super) fn note_caught_panic(&self, stage: &'static str) {
        #[cfg(test)]
        self.caught_panics.fetch_add(1, Ordering::Relaxed);
        tracing::error!(
            cell = %self.cfg.name, stage,
            "a host panic was caught at the thread boundary; a guest fault is a trap, so this \
             is a host bug"
        );
    }

    /// Host panics caught and contained; not zero is a host bug. On the cell
    /// rather than [`Metrics`] because it is a fact about this build, not a
    /// tenant.
    #[cfg(test)]
    pub(super) fn caught_panics(&self) -> u64 {
        self.caught_panics.load(Ordering::Relaxed)
    }

    /// Idempotent.
    pub fn shutdown(&self) {
        self.stop(false);
    }

    pub(super) fn stop(&self, from_drop: bool) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.scheduler.close();
        let me = std::thread::current().id();
        for h in self.scheduler.workers.lock().drain(..) {
            // The last strong reference can live on a pool thread, so `Drop`
            // runs there; joining yourself is a deadlock.
            if from_drop && h.thread().id() == me {
                continue;
            }
            if h.join().is_err() {
                tracing::error!(cell = %self.cfg.name, "a cell thread panicked on its way out");
            }
        }
        for job in self.scheduler.drain_stopped() {
            Self::cancel_queued_dispatch(job);
        }
        for (_, starts) in self.instances.starts.drain() {
            for (_, job) in starts {
                Self::cancel_queued_dispatch(job);
            }
        }
        for (id, dispatches) in self.instances.active.drain() {
            let slot = self.slot(id);
            for dispatch in dispatches.into_inner() {
                let owner = dispatch.completion;
                owner.select(TerminalReason::CellStopped, 503);
                let state = slot
                    .as_ref()
                    .and_then(|slot| slot.ctx.dispatch(dispatch.dispatch_id));
                let stream = state
                    .as_ref()
                    .and_then(|state| state.scope.streams.take_reply());
                let _response = stream.as_ref().map(|stream| stream.clone().settlement());
                let _completion = owner.settlement();
                if let Some(stream) = stream {
                    stream.fail("cell_stopped".into());
                }
                if let Some(state) = state {
                    state.request_cancellation();
                }
                if let Some(slot) = &slot {
                    slot.ctx.end_dispatch(dispatch.dispatch_id);
                }
                self.rt.futures.end_dispatch(id, dispatch.dispatch_id);
                if let Some(sender) = dispatch.responder {
                    owner.answer(&sender, owner.failure_result(503, "cell_stopped"));
                }
            }
            if let Some(slot) = slot {
                slot.discard();
                self.instances.forget(&slot);
            }
            self.rt.futures.release_instance(id);
        }
    }
}

/// Cell-level tests: what survives a host panic.
#[cfg(test)]
pub(super) mod cell_tests {
    use super::*;
    use crate::fakes::*;
    use crate::test_events::Events;
    use isoplane_contracts::config::{AppManifest, Bindings};
    use isoplane_test_support::wait_for;

    struct NoResolver;
    #[async_trait::async_trait]
    impl isoplane_sandbox::wasm_sandbox::network::Resolver for NoResolver {
        async fn resolve(
            &self,
            _h: &str,
            _p: u16,
        ) -> Result<Vec<std::net::SocketAddr>, isoplane_sandbox::wasm_sandbox::network::DnsError>
        {
            Ok(vec![])
        }
    }

    pub(in crate::cell) fn services() -> Arc<Services> {
        Arc::new(Services {
            egress: Arc::new(
                isoplane_sandbox::wasm_sandbox::network::OutboundConnections::new(
                    Box::new(NoResolver),
                    isoplane_sandbox::wasm_sandbox::network::ConnectionLimits::uniform(64)
                        .expect("connection limits"),
                ),
            ),
            fetcher: Arc::new(FakeFetcher::default()),
        })
    }

    pub(in crate::cell) fn manifest(name: &str) -> AppManifest {
        AppManifest {
            guest_memory_bytes: None,
            resource_limits: Default::default(),
            validation_limits: Default::default(),
            name: name.into(),
            bindings: Bindings::default(),
        }
    }

    pub(in crate::cell) fn http(id: u64) -> DispatchRecord {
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

    pub(in crate::cell) fn app(cell: &Arc<Cell>, name: &str, behaviour: FakeBehaviour) -> Revision {
        let act = Arc::new(FakeActivator::named(Revision::new(name, "v1"), behaviour));
        let module = act.module().clone();
        cell.register_module("acme", act, manifest(name))
            .expect("register");
        module
    }

    pub(in crate::cell) fn cell(cfg: CellConfig) -> Arc<Cell> {
        Cell::new(cfg, services()).expect("a cell starts")
    }

    #[test]
    fn the_sweeper_warms_a_template_only_while_its_module_has_instances() {
        let cell = cell(crate::fakes::cell_config("template-warm"));
        let act = Arc::new(FakeActivator::named(
            Revision::new("warm", "v1"),
            FakeBehaviour::done(),
        ));
        let module = act.module().clone();
        cell.register_module("acme", act.clone(), manifest("warm"))
            .expect("register");
        cell.sweep_idle();
        assert_eq!(
            act.warmed.load(Ordering::Relaxed),
            0,
            "a module with no instances leaves its template to the kernel"
        );

        let done = cell
            .dispatch_blocking(
                &module,
                Target::Handler {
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
        let cell = cell(CellConfig {
            exec_threads: 1,
            ..crate::fakes::cell_config("panic-dispatch")
        });

        let events = Events::new("bad");
        let bad = Revision::new(events.app(), "v1");
        cell.register_module(
            "acme",
            super::super::completion::tests::panic_activator(bad.clone()),
            manifest("bad"),
        )
        .expect("register");

        let good = app(&cell, "good", FakeBehaviour::done());

        let route = |p: &str| Target::Handler { route: p.into() };
        let failed = cell
            .dispatch_blocking(&bad, route("/go"), http(1), Duration::from_secs(10))
            .expect("the caller must be answered, not left waiting");
        assert_eq!(failed.status, 500, "a host fault is a 500: {failed:?}");
        assert_eq!(
            failed.trap.as_deref(),
            Some("host_panic"),
            "and it says what happened"
        );

        assert!(
            cell.slot(failed.instance).is_none(),
            "the caught panic evicts its instance"
        );

        let ok = cell
            .dispatch_blocking(&good, route("/go"), http(2), Duration::from_secs(10))
            .expect("the pool's only thread must still be running");
        assert!(
            (200..300).contains(&ok.status),
            "the next dispatch is served normally: {ok:?}"
        );

        assert_eq!(
            cell.caught_panics(),
            1,
            "exactly one panic is counted; an uncounted contained fault is a silently slower \
             cell"
        );
        cell.shutdown();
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
        use isoplane_sandbox::wasm_sandbox::streams::UploadReader;
        let events = Events::new("busy-upload");
        let cell = cell(CellConfig {
            exec_threads: 0,
            ..crate::fakes::cell_config("busy-upload")
        });
        let act = Arc::new(FakeActivator::named(
            Revision::new(events.app(), "v1"),
            FakeBehaviour::done(),
        ));
        let module = act.module().clone();
        cell.register_module("acme", act, manifest("busy-upload"))
            .expect("register reusable guest");
        let run = |id, upload| {
            let (responder, response) = std::sync::mpsc::sync_channel(1);
            cell.run_dispatch(DispatchJob {
                stream: None,
                upload,
                module: module.clone(),
                target: Target::Handler { route: "/".into() }.into(),
                rec: http(id),
                responder: responder.into(),
                completion: cell
                    .completion_owner(&module, &http(id))
                    .expect("registered dispatch owner"),
            });
            response
                .recv_timeout(Duration::from_secs(10))
                .expect("dispatch must answer")
        };
        let first = run(1, None);
        let slot = cell.slot(first.instance).expect("reusable resident");
        let entered = slot.store.reserve().expect("hold the reusable slot busy");
        let upload = UploadReader::new(None, true);
        let refused = run(2, Some(upload.clone()));
        assert_eq!(
            refused.status, 503,
            "the held slice must exercise slot entry refusal"
        );
        assert!(
            matches!(
                upload.can_have_body(),
                Err(isoplane_contracts::guest::result::FutureError::Cancelled)
            ),
            "entry refusal must close the attached upload even while its context is retained"
        );
        assert_eq!(
            cell.futures().live_futures(),
            0,
            "entry refusal must end dispatch-owned futures"
        );
        drop(entered);
        cell.shutdown();
        let records = events.completed(2);
        assert_eq!(
            records.len(),
            2,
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
        let cell = cell(CellConfig {
            exec_threads: 0,
            ..crate::fakes::cell_config("discarded-idle-cleanup")
        });
        let act = Arc::new(FakeActivator::new(FakeBehaviour::done()));
        let module = act.module().clone();
        cell.register_module("acme", act, manifest("discarded-idle-cleanup"))
            .expect("register");
        let entry = cell.lifecycle.modules.read().get(&module).cloned().unwrap();
        let (candidate, _) = cell
            .instances
            .acquire_handler(&cell, &entry, None)
            .expect("initial activation");
        entry
            .pool
            .release(candidate.clone(), crate::disposition::warm())
            .expect("release");
        candidate.discard();
        let (replacement, source) = cell
            .instances
            .acquire_handler(&cell, &entry, None)
            .expect("fallback activation");
        assert_eq!(
            source,
            AcquireSource::Activated,
            "a discarded idle instance requires activation"
        );
        assert!(
            !cell.instances.index.lock().contains_key(&candidate.id),
            "a discarded idle instance must leave the instance index"
        );
        let residents = cell.instances.residents.lock();
        assert!(
            !residents.contains_key(&candidate.id),
            "a discarded idle instance must not retain resident metadata"
        );
        assert!(
            residents.contains_key(&replacement.id),
            "fallback activation must register its replacement"
        );
        drop(residents);
        cell.shutdown();
    }

    #[test]
    fn a_stale_panic_handler_does_not_answer_the_caller_of_another_dispatch() {
        const LIVE: u64 = 900;
        let cell = cell(CellConfig {
            exec_threads: 2,
            ..crate::fakes::cell_config("stale-panic")
        });
        let m = app(
            &cell,
            "parker",
            FakeBehaviour::program([Step::Park {
                imports: vec![("clock_deadline_in", 600_000)],
            }]),
        );
        let target = Target::Handler { route: "/".into() };
        let rx = cell.submit(&m, target, http(LIVE)).expect("admitted");
        assert!(
            wait_for(|| !cell.resident_ids().is_empty(), Duration::from_secs(10)),
            "the handler never became resident"
        );
        let id = *cell.resident_ids().first().expect("resident");
        assert!(
            wait_for(
                || cell.instances.first_active(id, |a| a.dispatch_id) == Some(LIVE),
                Duration::from_secs(10)
            ),
            "dispatch {LIVE} never reached `active`"
        );

        let stale = cell
            .completion_owner(&m, &http(LIVE))
            .expect("same caller ID with distinct ownership");
        stale.acquired(id, "warm_parked");
        cell.answer_after_panic(Some(stale));
        assert!(
            matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
            "a handler holding a stale dispatch id answered the live dispatch's caller"
        );
        assert_eq!(
            cell.instances.first_active(id, |a| a.dispatch_id),
            Some(LIVE),
            "and it deleted the live dispatch's entry on the way past"
        );

        let current = cell
            .instances
            .first_active(id, |dispatch| dispatch.completion.clone())
            .expect("live owner");
        current.select(TerminalReason::HostPanic, 500);
        cell.answer_after_panic(Some(current));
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
        cell.shutdown();
    }

    #[tokio::test]
    async fn a_streaming_dispatch_records_every_hot_slice_once_at_final_completion() {
        let events = Events::new("stream-occupancy");
        let cell = cell(crate::fakes::cell_config("stream-occupancy"));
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
        let module = app(&cell, events.app(), behaviour);
        let stream = isoplane_sandbox::wasm_sandbox::streams::ReplyStream::new(1);
        let dispatch = {
            let cell = cell.clone();
            let module = module.clone();
            let stream = stream.clone();
            tokio::task::spawn_blocking(move || {
                cell.dispatch_with_stream(
                    &module,
                    Target::Handler {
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
        let slot = cell
            .slot(result.instance)
            .expect("streaming instance retained");
        assert!(
            wait_for(
                || {
                    !cell.instances.active.contains_key(&slot.id)
                        && !slot.ctx.background.has_work()
                        && cell.futures().pending_total(slot.id) == 0
                },
                Duration::from_secs(10)
            ),
            "background polls settle"
        );
        let meters = cell.meters(&module).expect("module meters");
        assert_eq!(
            meters.occupancy_ns(),
            records[0]["occupancy_ns"]
                .as_u64()
                .expect("final occupancy")
                + slot.ctx.background.consumed_ns(),
            "application usage includes request execution and transferred work exactly once"
        );
        assert_eq!(
            cell.metrics().dispatches,
            1,
            "parks and EOF must not count extra dispatches"
        );
        assert_eq!(
            cell.futures().live_futures(),
            0,
            "stream EOF must leave no dispatch futures after settlement"
        );
        cell.shutdown();
    }

    #[tokio::test]
    async fn a_client_going_away_leaves_the_other_dispatches_on_its_instance_running() {
        let cell = cell(crate::fakes::cell_config("client-gone"));
        let module = app(
            &cell,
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
            let cell = cell.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        if let [id] = cell.resident_ids()[..] {
                            if cell.slot(id).is_some_and(|slot| {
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
        let waiting = cell
            .submit(
                &module,
                Target::Handler {
                    route: "/go".into(),
                },
                http(1),
            )
            .expect("admit the waiting dispatch");
        let instance = parked_after(1).await;
        let stream = isoplane_sandbox::wasm_sandbox::streams::ReplyStream::new(1);
        let gone = {
            let cell = cell.clone();
            let module = module.clone();
            let stream = stream.clone();
            tokio::task::spawn_blocking(move || {
                cell.dispatch_with_stream(
                    &module,
                    Target::Handler {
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
                || cell.instances.active_dispatch_ids(instance) == [1],
                Duration::from_secs(10)
            ),
            "the abandoned dispatch must end once its guest stops"
        );
        assert!(
            cell.slot(instance).is_some(),
            "a dispatch whose client went away must not take its instance with it"
        );
        assert!(
            matches!(
                waiting.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "the other dispatch must still be waiting"
        );
        cell.shutdown();
    }

    #[test]
    fn a_dispatch_joins_only_an_instance_with_nothing_waiting_for_its_thread() {
        let events = Events::new("join-rule");
        let cell = cell(CellConfig {
            requests_per_instance: std::num::NonZeroU16::new(2).unwrap(),
            ..crate::fakes::cell_config("join-rule")
        });
        let module = app(
            &cell,
            events.app(),
            FakeBehaviour::program([Step::Park {
                imports: vec![("clock_deadline_in", 60_000)],
            }]),
        );
        let _waiting = cell
            .submit(
                &module,
                Target::Handler {
                    route: "/go".into(),
                },
                http(1),
            )
            .expect("admit the waiting dispatch");
        let parked = || {
            let [id] = cell.resident_ids()[..] else {
                return None;
            };
            cell.slot(id)
                .filter(|slot| slot.parks() > 0 && slot.state() == LifecycleTier::Parked)
        };
        assert!(
            wait_for(|| parked().is_some(), Duration::from_secs(10)),
            "the first dispatch must park"
        );
        let slot = parked().expect("parked instance");
        let entry = cell
            .lifecycle
            .modules
            .read()
            .get(&module)
            .cloned()
            .expect("entry");

        let job = |id: u64| {
            let (responder, answer) = std::sync::mpsc::sync_channel(1);
            let job = DispatchJob {
                stream: None,
                upload: None,
                module: module.clone(),
                target: Target::Handler {
                    route: "/go".into(),
                }
                .into(),
                rec: http(id),
                responder: responder.into(),
                completion: cell
                    .completion_owner(&module, &http(id))
                    .expect("registered dispatch owner"),
            };
            (job, answer)
        };
        let (waiting_start, _) = job(2);
        cell.instances.starts.upsert(slot.id, |starts| {
            starts.push_back((Instant::now(), waiting_start))
        });
        assert!(
            matches!(
                cell.instances.join_shared(&entry, false),
                instances::Join::Unavailable { held: false }
            ),
            "a dispatch waiting to start means the instance is behind"
        );
        let (_, waiting_start) = cell
            .instances
            .starts
            .with_mut_or_remove(&slot.id, VecDeque::pop_front, VecDeque::is_empty)
            .flatten()
            .expect("the queued start");
        Cell::cancel_queued_dispatch(waiting_start);

        let instances::Join::Joined(joined) = cell.instances.join_shared(&entry, false) else {
            panic!("an instance with nothing waiting for its thread must take a dispatch")
        };
        assert_eq!(joined.id, slot.id, "the parked instance takes the dispatch");
        assert!(
            matches!(
                cell.instances.join_shared(&entry, true),
                instances::Join::Unavailable { held: false }
            ),
            "one parked request and one reservation fill the configured two slots"
        );
        // As a dispatch that joined while a slice ran: it starts from the wake.
        let (start, answer) = job(3);
        cell.instances.starts.upsert(slot.id, |starts| {
            starts.push_back((Instant::now() - Duration::from_millis(5), start))
        });
        cell.queue_wake(joined);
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

        cell.shutdown();
    }
}
