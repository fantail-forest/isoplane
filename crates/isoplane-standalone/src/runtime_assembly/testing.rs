//! Real server integration fixtures with explicit, test-only inspection.
use super::*;
use crate::configuration::CommandInputs;
use isoplane_contracts::identity::Revision;
use isoplane_contracts::lifecycle::{RegistrationSource, RevisionRegistration};
use isoplane_local::catalog::testing::DeploymentPin;

#[cfg(test)]
pub(super) fn test_workers(host: &mut crate::configuration::ExecutionPolicy) {
    host.exec_threads = 4;
    host.reactor_threads = 2;
    host.sweep_interval_ms = 25;
}

/// Keeps test-only installation and engine inspection out of the supervisor.
pub struct StandaloneFixture {
    configuration: ValidatedConfiguration,
    runtime: RuntimeAssembly,
    startup: tokio::sync::Mutex<FixtureStartup>,
}

struct FixtureStartup {
    ready: Option<LiveControl>,
    startup: Startup,
}

impl StandaloneFixture {
    /// Bind an installation for tests that supply their own TCP ports.
    pub fn build(config: CommandInputs) -> anyhow::Result<Arc<Self>> {
        let destinations = Arc::new(config.egress.clone());
        Self::build_with_destinations(config, destinations)
    }

    /// Supply the destination authority for a loopback fixture.
    pub fn build_with_destinations(
        config: CommandInputs,
        destinations: Arc<dyn DestinationPolicy>,
    ) -> anyhow::Result<Arc<Self>> {
        let verified = ServerConfiguration::validate(config)?;
        let limits = IngressCapacityPolicy::derive(&verified, getrlimit(Resource::Nofile).current)?;
        let Bound { runtime, startup } = RuntimeAssembly::assemble(
            &verified,
            limits,
            destinations,
            Arc::new(crate::observation::LocalExecutionObserver::new(
                Default::default(),
            )?),
        )?;
        Ok(Arc::new(Self {
            configuration: verified,
            runtime,
            startup: tokio::sync::Mutex::new(FixtureStartup {
                ready: None,
                startup,
            }),
        }))
    }

    /// Reconcile the production selection records before accepting connections.
    pub async fn restore_installed(&self) -> anyhow::Result<()> {
        let mut fixture = self.startup.lock().await;
        let (_, operator) = fixture.startup.reconcile().await?;
        fixture.ready = Some(operator);
        Ok(())
    }

    pub(crate) async fn release_startup_for_fixture(&self) {
        let mut fixture = self.startup.lock().await;
        if let Some(ready) = &mut fixture.ready {
            drop(ready.exclusion.take());
        } else {
            drop(fixture.startup.exclusion.take());
        }
    }

    /// Run all three listeners on the normal supervisor.
    pub async fn start(
        self: &Arc<Self>,
        public: TcpListener,
        diagnostics: TcpListener,
    ) -> anyhow::Result<tokio::task::JoinHandle<anyhow::Result<()>>> {
        let mut fixture = self.startup.lock().await;
        let operator = match fixture.ready.take() {
            Some(ready) => ready,
            None if fixture.startup.exclusion.is_none() => {
                let (socket, channel) = fixture.startup.attach()?;
                LiveControl {
                    socket,
                    channel: channel.fixture(),
                    exclusion: None,
                }
            }
            None => fixture.startup.reconcile().await?.1,
        };
        let listeners = self.runtime.listen(public, diagnostics, operator);
        let fixture = self.clone();
        Ok(tokio::spawn(async move {
            let result = fixture
                .runtime
                .supervise(listeners, std::future::pending())
                .await;
            let cleanup = fixture.runtime.shutdown().await;
            result.and(cleanup.map_err(Into::into))
        }))
    }

    /// Stop intake and wake the supervisor.
    pub fn shutdown(&self) {
        self.runtime.request_stop();
    }
    /// Join the shared shutdown, including workers and observation.
    pub async fn wait_for_shutdown(&self) -> anyhow::Result<()> {
        Ok(self.runtime.shutdown().await?)
    }
    /// Inspect a test engine's real instances.
    pub fn engine(&self) -> &Arc<ExecutionEngine> {
        &self.runtime.engine
    }
    /// Read the validated host input used for fixture installation.
    pub fn settings(&self) -> &CommandInputs {
        self.configuration.inputs()
    }
    /// Probe route publication against a test deployment.
    pub fn routes(&self) -> RoutePublication {
        self.runtime.routes.commands()
    }
    /// Drive a single connection under a test tracing subscriber.
    pub fn http(&self) -> HTTPServer {
        self.runtime.http.clone()
    }
    pub(crate) fn capacity(&self) -> Arc<LocalExecutionCapacity> {
        self.runtime.capacity.clone()
    }
    pub(crate) fn sandbox(&self) -> Arc<WasmSandbox> {
        self.runtime.sandbox.clone()
    }

    /// Publish a fixture revision on the supplied exact hostnames.
    pub fn route(&self, revision: &Revision, hosts: &[String]) -> anyhow::Result<()> {
        self.routes()
            .insert(self.engine().local_target(revision)?, hosts)?;
        Ok(())
    }

    /// A fixture has no persistent route table. It still uses the verified
    /// artifact loader and resolves a real first restore before handler entry.
    pub async fn install_application(
        &self,
        owner: &str,
        installed: DeploymentPin,
    ) -> anyhow::Result<Revision> {
        anyhow::ensure!(
            owner == self.settings().owner,
            "deployment belongs to another owner"
        );
        let revision = installed.receipt().revision();
        let mut registration = self.install(installed).await?;
        anyhow::ensure!(registration.can_decide(), "existing deployment");
        self.engine().reactor().spawn(async move {
            if registration.first_use().await.is_ok() {
                let _ = registration
                    .confirm(isoplane_contracts::lifecycle::SelectionDecision::Selected);
            }
        });
        Ok(revision)
    }

    async fn install(&self, installed: DeploymentPin) -> anyhow::Result<RevisionRegistration> {
        let offered = self.runtime.candidates.published(installed)?;
        let reference = offered.receipt().template();
        let registration = self
            .engine()
            .register(
                &reference.revision,
                reference.clone(),
                RegistrationSource::Candidate,
            )
            .await?;
        drop(offered);
        tracing::info!(revision=%reference.revision,"prepared deployment registered");
        Ok(registration)
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> crate::observation::MetricsSnapshot {
        self.runtime.observer.snapshot()
    }
}
#[cfg(test)]
pub(crate) mod measured;
