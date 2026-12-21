//! Only tests can supply a preselected revision and guest module.
use super::*;
use isoplane_contracts::{
    capacity::ExecutionCapacity, config::AppManifest, lifecycle::ApplicationLifecycle,
};
use isoplane_execution::execution_engine::ExecutionEngine;
use isoplane_local::artifacts::InstallationRequest;
use isoplane_local::catalog::{testing::DeploymentPin, AdmittedPackage};
use isoplane_providers::application_secret_source::SettingsSnapshot;
use std::sync::Arc;

impl crate::testing::StandaloneFixture {
    pub async fn prepare_fixture(
        &self,
        manifest: &AppManifest,
        package: AdmittedPackage,
        settings: SettingsSnapshot,
        capacity: Option<Arc<dyn ExecutionCapacity>>,
    ) -> Result<(DeploymentPin, PreparationReport), DeployError> {
        // Fixtures create their own routes. They never reconcile on restart.
        self.release_startup_for_fixture().await;
        let config = self.settings();
        let sources = isoplane_local::settings::ValidatedSources::new(
            &config.owner,
            &config.application_settings,
        )
        .expect("validated fixture inputs");
        let producer = DeploymentProducer::acquire(
            DeploymentInstallation::configured(sources),
            &config.data_dir,
        )
        .await?;
        let request = InstallationRequest {
            network: crate::configuration::initialization_network(
                self.settings(),
                manifest,
                Vec::new(),
            ),
            policy: manifest.clone(),
            engine: self.sandbox(),
            limits: self
                .settings()
                .preparation
                .as_ref()
                .map(|config| config.limits())
                .unwrap_or_default(),
            release: None,
        };
        let staged = producer
            .installation
            .stage_frozen(&producer.lease, package, request, settings)
            .await
            .map_err(DeployError::stage)?;
        let lifecycle = ExecutionEngine::producer(
            capacity.unwrap_or_else(|| self.capacity()),
            staged.artifacts(),
            Arc::new(isoplane_sandbox::wasm_sandbox::NetworkAuthority::system),
            &CancellationToken::new(),
        );
        let report = lifecycle
            .prepare(staged.revision(), staged.runtime())
            .await?;
        let pin = staged
            .into_pin(&producer.lease, &report.template)
            .await
            .map_err(DeployError::selection)?;
        Ok((pin, report))
    }
}
