use super::OperatorSocket;
use super::{
    socket, Activation, ActivationReply, ApplicationLifecycle, ControlError, Installation,
    Rejection,
};
use crate::configuration::ApplicationPolicy;
use isoplane_contracts::dispatch::Cancellation;
use isoplane_local::catalog::{CandidateInventory, LocalApplicationCatalog};
use isoplane_local::catalog::{PublicationIntent, RoutePublication};
use std::sync::Arc;

pub(super) struct CommandListener {
    installed: Arc<Installation>,
    memory_ceiling: u64,
    candidates: LocalApplicationCatalog<CandidateInventory>,
    lifecycle: Arc<dyn ApplicationLifecycle>,
    routes: Arc<RoutePublication>,
}

impl CommandListener {
    pub(super) fn new(
        installed: Arc<Installation>,
        memory_ceiling: u64,
        candidates: LocalApplicationCatalog<CandidateInventory>,
        lifecycle: Arc<dyn ApplicationLifecycle>,
        routes: Arc<RoutePublication>,
    ) -> Self {
        Self {
            installed,
            memory_ceiling,
            candidates,
            lifecycle,
            routes,
        }
    }

    pub(super) async fn listen(
        &self,
        listener: OperatorSocket,
        stop: &Cancellation,
    ) -> Result<(), ControlError> {
        loop {
            let mut stream = tokio::select! {
                biased;
                ()=stop.cancelled()=>return Ok(()),
                accepted=isoplane_ingress::http_server::retry_accept("deployment",|| listener.accept())=>accepted,
            };
            if let Err(error) = socket::authorize(&stream) {
                tracing::warn!(%error,"refused unauthorized activation peer");
                continue;
            }
            let frame = tokio::select! {
                biased;
                ()=stop.cancelled()=>return Ok(()),
                command=socket::receive(&mut stream)=>command,
            };
            // Once dispatched, neither disconnect nor stop may revoke selection.
            let result = match frame {
                Ok(command) => self.activate(command).await,
                Err(error) => Err(error),
            };
            if let Err(error) = &result {
                tracing::warn!(%error,"live deployment failed")
            }
            let reply = result.map_err(|error| error.to_string());
            tokio::select! {
                biased;
                result=socket::send_reply(&mut stream,&reply)=>if let Err(error)=result {
                    tracing::warn!(%error,"could not acknowledge live deployment");
                },
                ()=stop.cancelled()=>return Ok(()),
            }
        }
    }

    async fn activate(&self, request: Activation) -> Result<ActivationReply, ControlError> {
        let Activation {
            owner,
            hosts,
            receipt,
        } = request;
        if owner != self.installed.owner {
            return Err(ControlError::Denied);
        }
        let app = ApplicationPolicy {
            runtime_release: None,
            manifest: receipt.manifest.clone(),
            hosts: hosts.clone(),
        };
        crate::configuration::ServerConfiguration::applications(&[app], self.memory_ceiling)
            .map_err(Rejection::from)?;
        self.installed.check_runtime(&receipt)?;
        let intent = PublicationIntent {
            owner,
            hosts,
            receipt,
        };
        if let Some(reply) = self.routes.repeated(&intent).map_err(Rejection::from)? {
            return Ok(reply.into());
        }
        let pin = self
            .candidates
            .candidate(intent.receipt.clone())
            .await
            .map_err(Rejection::Candidate)?;
        let source = pin.source();
        let offered = self.installed.images.offer(pin).map_err(Rejection::from)?;
        let template = offered
            .receipt()
            .template()
            .map_err(|_| Rejection::Receipt)?;
        let registration = self
            .lifecycle
            .register(&template.revision, template.clone(), source)
            .await
            .map_err(Rejection::from)?;
        drop(offered);
        let status = self
            .routes
            .stage(intent, registration)
            .map_err(Rejection::from)?;
        Ok(status.into())
    }
}
