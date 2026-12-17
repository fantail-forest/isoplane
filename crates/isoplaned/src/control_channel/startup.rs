//! Restoration only reads installed selections. A configured application
//! cannot fall back to an unselected candidate or to a package build.
use super::{ApplicationLifecycle, Installation, Rejection};
use isoplane_contracts::lifecycle::RevisionRegistration;
use isoplane_local::catalog::{
    LocalApplicationCatalog, PublicationIntent, RoutePublication, StartupGuard,
};
use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
use std::{collections::VecDeque, sync::Arc};

pub(super) struct StartupReconciliation {
    installed: Arc<Installation>,
    lifecycle: Arc<dyn ApplicationLifecycle>,
    routes: Arc<RoutePublication>,
}

/// Selected registrations need explicit retirement if a subsequent
/// registration fails. The startup guard takes over one route at a time.
#[derive(Default)]
struct Restored(VecDeque<(PublicationIntent, RevisionRegistration)>);
impl Drop for Restored {
    fn drop(&mut self) {
        for (_, registration) in &self.0 {
            registration.retire()
        }
    }
}

impl StartupReconciliation {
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
    pub(super) async fn reconcile(&self, guard: &mut StartupGuard) -> Result<usize, Rejection> {
        let cfg = &self.installed.configuration;
        let names: Vec<_> = cfg
            .apps
            .iter()
            .map(|app| app.manifest.name.as_str())
            .collect();
        let inventory =
            LocalApplicationCatalog::startup(&self.installed.records, &cfg.owner, &names);
        let selected = inventory.selected().await.map_err(|reason| {
            inventory
                .failure()
                .map_or(Rejection::Inventory(reason), Rejection::Storage)
        })?;
        if selected.len() != names.len() {
            return Err(Rejection::Receipt);
        }
        let mut restored = Restored::default();
        for (app, selection) in cfg.apps.iter().zip(selected) {
            if app.manifest != selection.policy {
                return Err(Rejection::Drift(app.manifest.name.clone()));
            }
            let receipt = selection.backing.receipt();
            self.installed.check_runtime(receipt)?;
            let intent = PublicationIntent {
                owner: cfg.owner.clone(),
                hosts: app.hosts.clone(),
                receipt: receipt.clone(),
            };
            let source = selection.backing.source();
            let image = self.installed.images.load(selection.backing).await?;
            if image.reference != selection.template {
                return Err(Rejection::Receipt);
            }
            let registration = self
                .lifecycle
                .register(&selection.revision, selection.template, source)
                .await?;
            restored.0.push_back((intent, registration));
        }
        while let Some((intent, registration)) = restored.0.pop_front() {
            self.routes.restore(guard, intent, registration)?;
        }
        self.routes.finish_startup(guard, &names)?;
        Ok(names.len())
    }
}
