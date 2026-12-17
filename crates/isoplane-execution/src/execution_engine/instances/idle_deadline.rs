use crate::execution_engine::*;
use isoplane_sandbox::wasm_sandbox::resources::IdleTimers;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleStep {
    Wake {
        at: tokio::time::Instant,
        stop_at: tokio::time::Instant,
    },
    Stop {
        at: tokio::time::Instant,
    },
}

impl IdleStep {
    fn after(timers: IdleTimers, stop_at: tokio::time::Instant) -> Self {
        match timers.earliest_deadline {
            Some(at) if at < stop_at => Self::Wake { at, stop_at },
            Some(_) | None => Self::Stop { at: stop_at },
        }
    }

    fn at(self) -> tokio::time::Instant {
        match self {
            Self::Wake { at, .. } | Self::Stop { at } => at,
        }
    }
}

impl ExecutionEngine {
    pub(in crate::execution_engine) fn watch_idle_timers(
        self: &Arc<Self>,
        slot: &Arc<ResidentInstance>,
        entry: &Arc<Registration>,
    ) {
        let has_host_work = slot.ctx.background.has_work()
            || self.rt.futures.pending_total(slot.id) > 0
            || self.rt.futures.has_background_ready(slot.id);
        #[cfg(feature = "rust-guests")]
        let has_host_work = has_host_work || slot.ctx.platform.has_outbound_http();
        let timers = slot.ctx.idle_timers().or_else(|| {
            has_host_work.then_some(IdleTimers {
                earliest_deadline: None,
            })
        });
        let (Some(timers), Some(stop_at)) = (timers, slot.ctx.background.idle_stop_at()) else {
            return;
        };
        slot.ctx.report_background();
        let generation = slot.ctx.dispatch_generation();
        let step = IdleStep::after(timers, stop_at);
        let executor = Arc::downgrade(self);
        let watched = Arc::downgrade(slot);
        let entry = entry.clone();
        let task = self.rt.reactor.spawn(async move {
            tokio::time::sleep_until(step.at()).await;
            let (Some(executor), Some(slot)) = (executor.upgrade(), watched.upgrade()) else {
                return;
            };
            let reactor = executor.rt.reactor.clone();
            reactor.spawn_blocking(move || {
                let _execution = slot.lock_execution();
                if slot.ctx.dispatch_generation() != generation {
                    return;
                }
                let shared = entry.shared.lock();
                let Some(idle) = entry.pool.take_idle(slot.id, |slot| {
                    matches!(slot.state(), LifecycleTier::Parked)
                }) else {
                    return;
                };
                match step {
                    IdleStep::Stop { .. } => {
                        drop(shared);
                        executor.stop_idle(&entry, idle);
                    }
                    IdleStep::Wake { .. } => {
                        executor.release_to_pool(&entry, &idle);
                        drop(shared);
                        slot.ctx.background.requested.store(true, Ordering::Release);
                        executor.schedule_remaining(&slot);
                    }
                }
            });
        });
        slot.ctx.background.watch_idle(task.abort_handle());
    }

    pub(in crate::execution_engine) fn stop_idle(
        &self,
        entry: &Arc<Registration>,
        slot: Arc<ResidentInstance>,
    ) {
        let module = entry.activator.module();
        tracing::info!(target: "isoplane_execution::execution_engine::transition",
            event = "instance_transition", tenant = %entry.tenant,
            app = %module.app, version = %module.version,
            instance = slot.id.0, previous = slot.state().as_str(), current = "discarded",
            cause = "no_request_for_background");
        self.rt.futures.release_instance(slot.id);
        self.instances.forget(&slot);
        slot.discard();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_non_timer_work_arms_the_idle_stop() {
        use crate::execution_engine::scheduling::workers::worker_tests::{app, executor, http};
        use crate::fakes::FakeBehaviour;
        use isoplane_test_support::wait_for;
        let executor = executor(crate::fakes::execution_config("background-idle-stop"));
        let module = app(&executor, "background-idle-stop", FakeBehaviour::done());
        let result = executor
            .dispatch_blocking(
                &module,
                RequestRoute::Handler { route: "/".into() },
                http(1),
                Duration::from_secs(10),
            )
            .expect("request completes");
        assert!(wait_for(
            || executor.idle_instances(&module) == Some(1),
            Duration::from_secs(10)
        ));
        let slot = executor.slot(result.instance).expect("warm instance");
        executor
            .rt
            .futures
            .alloc(
                slot.id,
                crate::execution_engine::operations::INSTANCE_WORK,
                "http_fetch",
                8,
            )
            .expect("retained operation");
        slot.ctx.background.request_finished(Duration::ZERO);
        let entry = executor.lifecycle.modules.read()[&module].clone();
        executor.watch_idle_timers(&slot, &entry);
        assert!(wait_for(
            || executor.slot(slot.id).is_none(),
            Duration::from_secs(10)
        ));
        assert_eq!(executor.futures().live_futures(), 0);
        executor.shutdown();
    }

    #[test]
    fn the_idle_stop_applies_to_timers_and_non_timer_resources() {
        let now = tokio::time::Instant::now();
        let stop_at = now + Duration::from_secs(300);
        for deadline in [None, Some(stop_at), Some(stop_at + Duration::from_secs(1))] {
            assert_eq!(
                IdleStep::after(
                    IdleTimers {
                        earliest_deadline: deadline
                    },
                    stop_at
                ),
                IdleStep::Stop { at: stop_at }
            );
        }
        let due = now + Duration::from_secs(1);
        assert_eq!(
            IdleStep::after(
                IdleTimers {
                    earliest_deadline: Some(due)
                },
                stop_at
            ),
            IdleStep::Wake { at: due, stop_at }
        );
    }
}
