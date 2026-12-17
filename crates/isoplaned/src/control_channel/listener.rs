use super::{
    socket, Activation, ActivationReply, ApplicationLifecycle, ControlError, Installation,
    Rejection,
};
use crate::configuration::ApplicationPolicy;
use isoplane_contracts::dispatch::Cancellation;
use isoplane_local::catalog::{PublicationIntent, RoutePublication};
use std::sync::Arc;
use tokio::net::UnixListener;

pub(super) struct CommandListener {
    installed: Arc<Installation>,
    lifecycle: Arc<dyn ApplicationLifecycle>,
    routes: Arc<RoutePublication>,
}

impl CommandListener {
    pub(super) fn new(
        installed: Arc<Installation>,
        lifecycle: Arc<dyn ApplicationLifecycle>,
        routes: Arc<RoutePublication>,
    ) -> Self {
        Self {
            installed,
            lifecycle,
            routes,
        }
    }

    pub(super) async fn listen(
        &self,
        listener: UnixListener,
        stop: &Cancellation,
    ) -> Result<(), ControlError> {
        loop {
            let (mut stream, _) = tokio::select! {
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
            if let Err(error) = socket::send_reply(&mut stream, &reply).await {
                tracing::warn!(%error,"could not acknowledge live deployment");
            }
        }
    }

    async fn activate(&self, request: Activation) -> Result<ActivationReply, ControlError> {
        let Activation {
            owner,
            hosts,
            receipt,
        } = request;
        let cfg = &self.installed.configuration;
        if owner != cfg.owner {
            return Err(ControlError::Denied);
        }
        let app = ApplicationPolicy {
            manifest: receipt.manifest.clone(),
            hosts: hosts.clone(),
        };
        crate::configuration::ServerConfiguration::applications(
            &[app],
            cfg.engine.memory_limit_mib << 20,
        )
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
            .installed
            .records
            .candidate(intent.receipt.clone())
            .map_err(Rejection::from)?;
        let source = pin.source();
        let image = self
            .installed
            .images
            .load(pin)
            .await
            .map_err(Rejection::from)?;
        let registration = self
            .lifecycle
            .register(&image.reference.revision, image.reference.clone(), source)
            .await
            .map_err(Rejection::from)?;
        let status = self
            .routes
            .stage(intent, registration)
            .map_err(Rejection::from)?;
        Ok(status.into())
    }
}
