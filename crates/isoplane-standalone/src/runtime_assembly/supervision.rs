use super::{LiveControl, RuntimeAssembly, Startup};
use crate::{
    diagnostics::DiagnosticsServer,
    memory_pressure::{MemoryPressureMonitor, SamplingStatus},
};
use anyhow::Context;
use isoplane_ingress::http_server::ListenerSettings;
use std::{future::Future, io};
use tokio::{
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};
use tokio_util::{
    sync::CancellationToken,
    task::{task_tracker::TaskTrackerToken, TaskTracker},
};

pub(super) struct Listeners {
    tasks: JoinSet<anyhow::Result<&'static str>>,
    diagnostics: TaskTracker,
    pressure: JoinHandle<()>,
    _active: TaskTrackerToken,
}

impl Listeners {
    fn spawn<E>(
        &mut self,
        ready: CancellationToken,
        name: &'static str,
        task: impl Future<Output = Result<(), E>> + Send + 'static,
    ) where
        E: std::error::Error + Send + Sync + 'static,
    {
        self.tasks.spawn(async move {
            ready.cancelled().await;
            task.await
                .with_context(|| format!("{name} listener failed"))?;
            Ok(name)
        });
    }

    async fn first_failure(&mut self) -> anyhow::Error {
        match self.tasks.join_next().await {
            Some(Ok(Ok(name))) => anyhow::anyhow!("{name} listener stopped before shutdown"),
            Some(Ok(Err(error))) => error,
            Some(Err(error)) => anyhow::Error::new(error).context("lost listener task"),
            None => anyhow::anyhow!("no listener tasks running"),
        }
    }

    async fn join(mut self, mut primary: anyhow::Result<()>) -> anyhow::Result<()> {
        while let Some(listener) = self.tasks.join_next().await {
            let result = listener
                .map_err(anyhow::Error::from)
                .and_then(|task| task.map(drop));
            if let Err(error) = &result {
                tracing::error!(%error,"listener failed during shutdown");
            }
            primary = primary.and(result);
        }
        self.diagnostics.close();
        self.diagnostics.wait().await;
        let sampling = self.pressure.await.context("memory pressure sampler lost");
        primary.and(sampling)
    }
}

impl RuntimeAssembly {
    pub(super) fn listen(
        &self,
        public: TcpListener,
        diagnostic: TcpListener,
        operator: LiveControl,
        startup: &mut Startup,
    ) -> Listeners {
        let ready = CancellationToken::new();
        let diagnostics = DiagnosticsServer::new(
            diagnostic,
            &self.settings.admin,
            &self.settings.node,
            self.observer.clone(),
        );
        let engine = std::sync::Arc::downgrade(&self.engine);
        let monitor =
            MemoryPressureMonitor::new(engine, self.capacity.clone(), &self.settings.host);
        let stopping = self.stop.child_token();
        let pressure = tokio::spawn(async move {
            if let SamplingStatus::Unsupported(reason) = monitor.run(stopping).await {
                tracing::warn!(
                    reason,
                    "host memory sampling unavailable, hard limits remain active"
                );
            }
        });
        let mut listeners = Listeners {
            tasks: JoinSet::new(),
            diagnostics: diagnostics.connections(),
            pressure,
            _active: self.accepting.token(),
        };
        let endpoint = ListenerSettings {
            socket: public,
            limits: self.limits.listener,
            body_idle_secs: self.settings.proxy.body_idle_secs,
        };
        let http = self.http.clone();
        let stop = self.stop.child_token();
        listeners.spawn(ready.clone(), "application", async move {
            http.run(endpoint, stop).await
        });
        listeners.spawn(
            ready.clone(),
            "diagnostic",
            diagnostics.run(self.stop.child_token()),
        );
        let LiveControl { socket, channel } = operator;
        let stop = self.stop.child_token();
        listeners.spawn(ready.clone(), "operator", async move {
            channel.listen(socket, &stop).await
        });

        tracing::info!(capacity=%self.limits,"public HTTP admission");
        // Every acceptor has its socket, its route snapshot and a stop
        // signal before the installation becomes available to producers.
        ready.cancel();
        drop(startup.exclusion.take());
        listeners
    }

    pub(super) async fn supervise(
        &self,
        mut listeners: Listeners,
        signal: impl Future<Output = io::Result<()>>,
    ) -> anyhow::Result<()> {
        let result = tokio::select! {
            biased;
            ()=self.stop.cancelled()=>Ok(()),
            error=listeners.first_failure()=>Err(error),
            read=signal=>read.context("reading shutdown signal"),
        };
        self.request_stop();
        tracing::info!("stopping listeners and cancelling transports");
        let result = listeners.join(result).await;
        tracing::info!("listeners and transports stopped");
        result
    }
}

#[cfg(test)]
mod tests;
