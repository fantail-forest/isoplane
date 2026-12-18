//! Registration, route and first-restore decision belong to this project.
//! No local session can issue a durable selection or switch a server route.
use super::project::{PreparedRevision, RevisionSource};
use isoplane_contracts::{
    lifecycle::{ApplicationLifecycle, RegistrationSource, SelectionDecision},
    observation::ExecutionObserver,
};
use isoplane_ingress::http_server::RoutePublisher;
use isoplane_local::catalog;
use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
use isoplane_sandbox::wasm_sandbox::{
    ConnectionCeilings, ConnectionLimits, ConnectionSettings, LocalDevelopmentDestinations,
    NetworkLimits,
};
use std::{net::SocketAddr, sync::Arc};
use tokio::{sync::Notify, task::JoinHandle};
use {
    isoplane_execution::execution_engine::{ExecutionEngine, ShutdownStatus},
    isoplane_sandbox::wasm_sandbox::OperationServices,
};

#[derive(Default, Clone)]
pub(super) enum EntryPolicy {
    #[default]
    Ordinary,
    #[cfg(feature = "local-debug")]
    Debug(Arc<crate::debug::ActiveDebug>),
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

pub(super) struct ActiveRevision {
    engine: Arc<ExecutionEngine>,
    lookup: Arc<dyn ApplicationMetadataSource>,
    entry: EntryPolicy,
    first_use: Option<JoinHandle<()>>,
}

fn services() -> anyhow::Result<Arc<OperationServices>> {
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
        _changed: Arc<Notify>,
    ) -> anyhow::Result<Self> {
        let PreparedRevision {
            generation,
            config,
            capacity,
            source,
        } = prepared;
        match source {
            RevisionSource::Application(published) => {
                let engine = ExecutionEngine::start(
                    config,
                    services()?,
                    capacity,
                    reports,
                    published.artifacts(),
                )?;
                let result = engine
                    .register(
                        &published.template().revision,
                        published.template().clone(),
                        RegistrationSource::Candidate,
                    )
                    .await;
                let mut registration = match result {
                    Ok(handle) => handle,
                    Err(error) => {
                        engine.shutdown().await;
                        return Err(error.into());
                    }
                };
                let lookup = catalog::project(registration.target().clone(), generation, None);
                let first_use = tokio::spawn(async move {
                    if registration.first_use().await.is_ok() {
                        if let Err(error) = registration.confirm(SelectionDecision::Selected) {
                            tracing::error!(%error,"session activation failed");
                        }
                    }
                });
                Ok(Self {
                    engine,
                    lookup: Arc::new(lookup),
                    entry: EntryPolicy::Ordinary,
                    first_use: Some(first_use),
                })
            }
            #[cfg(feature = "local-debug")]
            RevisionSource::Debug(session) => {
                use isoplane_providers::application_metadata_source::LookupError;
                let engine = ExecutionEngine::start_debug(config, services()?, capacity, reports)?;
                let debug = match session.register(&engine, _changed) {
                    Ok(debug) => debug,
                    Err(error) => {
                        engine.shutdown().await;
                        return Err(error.into());
                    }
                };
                let entry = EntryPolicy::Debug(debug.clone());
                let lookup = catalog::project(
                    debug.target(),
                    generation,
                    Some(Box::new(move || {
                        debug.lease().map_err(|_| LookupError::Unavailable)
                    })),
                );
                Ok(Self {
                    engine,
                    lookup: Arc::new(lookup),
                    entry,
                    first_use: None,
                })
            }
        }
    }

    pub(super) fn policy(&self) -> EntryPolicy {
        self.entry.clone()
    }

    pub(super) fn publish(&self, routes: &mut RoutePublisher) {
        routes.publish(self.lookup.clone(), self.engine.clone());
    }

    pub(super) async fn shutdown(self) -> anyhow::Result<()> {
        self.entry.stop();
        let status = self.engine.shutdown().await;
        if let Some(task) = self.first_use {
            task.await?;
        }
        anyhow::ensure!(
            status == ShutdownStatus::Stopped,
            "execution cleanup failed"
        );
        Ok(())
    }
}
