//! Registration, route and first-restore decision belong to this project.
//! No local session can issue a durable selection or switch a server route.
use super::project::{PreparedRevision, RevisionSource};
use super::Failure;
use isoplane_contracts::{
    identity::RegistrationTarget,
    lifecycle::{
        ApplicationLifecycle, LifecycleError, RegistrationSource, RevisionRegistration,
        SelectionDecision,
    },
    observation::ExecutionObserver,
};
use isoplane_ingress::http_server::RoutePublisher;
use isoplane_local::catalog;
use isoplane_sandbox::wasm_sandbox::{
    ConnectionCeilings, ConnectionLimits, ConnectionLimitsError, ConnectionSettings, DnsError,
    LocalDevelopmentDestinations, NetworkLimits,
};
use std::{net::SocketAddr, sync::Arc};
use tokio::task::JoinHandle;
use {
    isoplane_execution::execution_engine::{ExecutionEngine, ShutdownStatus},
    isoplane_sandbox::wasm_sandbox::OperationServices,
};

pub(super) struct ActiveRevision {
    engine: Arc<ExecutionEngine>,
    generation: u64,
    binding: Binding,
}

/// Ordinary startup must join the task deciding first use. Debug startup
/// owns an interruptible registration and has no publication decision.
enum Binding {
    Application {
        target: RegistrationTarget,
        first_use: JoinHandle<()>,
    },
    #[cfg(feature = "local-debug")]
    Debug(crate::debug::ActiveDebug),
}

#[derive(Default)]
pub(super) enum EntryPolicy {
    #[default]
    Ordinary,
    #[cfg(feature = "local-debug")]
    Debug(Arc<crate::debug::DebugControl>),
}

impl EntryPolicy {
    pub(super) fn endpoint(&self) -> Option<SocketAddr> {
        match self {
            Self::Ordinary => None,
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => Some(debug.endpoint()),
        }
    }
    pub(super) fn busy(&self) -> bool {
        match self {
            Self::Ordinary => false,
            #[cfg(feature = "local-debug")]
            Self::Debug(debug) => debug.active(),
        }
    }
    pub(super) fn pause(&self) {
        #[cfg(feature = "local-debug")]
        if let Self::Debug(debug) = self {
            debug.pause()
        }
    }
    pub(super) fn resume(&self) {
        #[cfg(feature = "local-debug")]
        if let Self::Debug(debug) = self {
            debug.resume()
        }
    }
    pub(super) fn stop(&self) {
        #[cfg(feature = "local-debug")]
        if let Self::Debug(debug) = self {
            debug.stop()
        }
    }
}

impl Binding {
    fn candidate(mut registration: RevisionRegistration) -> Self {
        let target = registration.target().clone();
        let first_use = tokio::spawn(async move {
            if registration.first_use().await.is_ok() {
                if let Err(error) = registration.confirm(SelectionDecision::Selected) {
                    tracing::error!(%error, "session activation failed");
                }
            }
        });
        Self::Application { target, first_use }
    }
}

/// The previous engine has already been stopped when this can fail.
#[derive(Debug, thiserror::Error)]
pub(super) enum StartupError {
    #[error(transparent)]
    Limits(#[from] ConnectionLimitsError),
    #[error(transparent)]
    Resolver(#[from] DnsError),
    #[error(transparent)]
    Engine(#[from] isoplane_execution::execution_engine::EngineStartError),
    #[error(transparent)]
    Registration(#[from] LifecycleError),
    #[cfg(feature = "local-debug")]
    #[error(transparent)]
    Debug(#[from] crate::debug::DebugError),
}

fn services() -> Result<Arc<OperationServices>, StartupError> {
    let network = NetworkLimits::default();
    let limits = ConnectionLimits::new(ConnectionCeilings {
        in_progress: network.instance_pending_connections,
        open: network.instance_open_connections,
    })?;
    let outbound = ConnectionSettings::system(limits)?
        .with_destinations(Arc::new(LocalDevelopmentDestinations));
    Ok(Arc::new(OperationServices::new(outbound)))
}

impl ActiveRevision {
    pub(super) async fn start(
        prepared: PreparedRevision,
        reports: Arc<dyn ExecutionObserver>,
        _on_idle: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, StartupError> {
        let PreparedRevision {
            generation,
            config,
            capacity,
            source,
        } = prepared;
        let services = services()?;
        let (engine, binding) = match source {
            RevisionSource::Application(published) => {
                let engine = ExecutionEngine::start(
                    config,
                    services,
                    capacity,
                    reports,
                    published.artifacts(),
                )?;
                let binding = engine
                    .register(
                        &published.template().revision,
                        published.template().clone(),
                        RegistrationSource::Candidate,
                    )
                    .await
                    .map(Binding::candidate)
                    .map_err(StartupError::Registration);
                (engine, binding)
            }
            #[cfg(feature = "local-debug")]
            RevisionSource::Debug(session) => {
                let engine = ExecutionEngine::start_debug(config, services, capacity, reports)?;
                let binding = session
                    .register(
                        |capability, module| engine.register_debug(capability, module),
                        _on_idle,
                    )
                    .map(Binding::Debug)
                    .map_err(StartupError::Debug);
                (engine, binding)
            }
        };
        match binding {
            Ok(binding) => Ok(Self {
                engine,
                generation,
                binding,
            }),
            Err(error) => {
                engine.shutdown().await;
                Err(error)
            }
        }
    }

    /// Publish the route and return the matching replacement controls.
    /// If another build is queued, close debug entry before exposure.
    pub(super) fn publish(&self, routes: &mut RoutePublisher, pending: bool) -> EntryPolicy {
        let project = |target, admission| {
            catalog::project(target, self.generation, admission, routes.route_observer())
        };
        let (route, policy) = match &self.binding {
            Binding::Application { target, .. } => {
                (project(target.clone(), None), EntryPolicy::Ordinary)
            }
            #[cfg(feature = "local-debug")]
            Binding::Debug(debug) => (
                project(debug.target(), Some(Box::new(debug.admission()))),
                EntryPolicy::Debug(debug.control()),
            ),
        };
        if pending {
            policy.pause();
        }
        routes.publish(route, self.engine.clone());
        policy
    }

    pub(super) async fn shutdown(self) -> Result<(), Failure> {
        let decision = match self.binding {
            Binding::Application { first_use, .. } => Some(first_use),
            #[cfg(feature = "local-debug")]
            Binding::Debug(debug) => {
                // Interrupt a paused request before waiting for its worker.
                drop(debug);
                None
            }
        };
        let status = self.engine.shutdown().await;
        if let Some(task) = decision {
            task.await?;
        }
        match status {
            ShutdownStatus::Stopped => Ok(()),
            _ => Err(Failure::Cleanup),
        }
    }
}
