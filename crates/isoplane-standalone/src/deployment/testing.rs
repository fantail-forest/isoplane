//! Only tests can supply a preselected revision and guest module.
use super::*;
use isoplane_local::catalog::{AdmittedPackage, DeploymentPin};
use isoplane_providers::application_secret_source::SettingsSnapshot;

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
        let producer = DeploymentProducer::acquire(
            self.settings(),
            capacity.unwrap_or_else(|| self.capacity()),
        )?;
        let request = DeploymentProducer::request(
            self.settings(),
            manifest,
            self.sandbox(),
            self.settings()
                .preparation
                .as_ref()
                .map(|config| config.limits())
                .unwrap_or_default(),
            None,
        )
        .map_err(DeployError::Configuration)?;
        let staged = producer
            .installation
            .stage_frozen(&producer.lease, package, request, settings)
            .await
            .map_err(DeployError::Stage)?;
        let report = producer.prepare(&staged, &CancellationToken::new()).await?;
        let pin = staged
            .into_pin(&producer.lease, &report.template)
            .await
            .map_err(DeployError::selection)?;
        Ok((pin, report))
    }
}
