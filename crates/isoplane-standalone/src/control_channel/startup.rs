//! Restoration only reads installed selections. A configured application
//! cannot fall back to an unselected candidate or to a package build.
use super::{ApplicationLifecycle, ApplicationPolicy, Installation, Rejection, StartupInventory};
use isoplane_contracts::lifecycle::RevisionRegistration;
use isoplane_local::catalog::{
    LocalApplicationCatalog, PublicationIntent, RoutePublication, StartupGuard,
};
use isoplane_providers::application_metadata_source::ApplicationMetadataSource;
use std::{collections::VecDeque, sync::Arc};

pub(super) struct StartupReconciliation {
    installed: Arc<Installation>,
    applications: Vec<ApplicationPolicy>,
    selected: LocalApplicationCatalog<StartupInventory>,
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
        applications: Vec<ApplicationPolicy>,
        selected: LocalApplicationCatalog<StartupInventory>,
        lifecycle: Arc<dyn ApplicationLifecycle>,
        routes: Arc<RoutePublication>,
    ) -> Self {
        Self {
            installed,
            applications,
            selected,
            lifecycle,
            routes,
        }
    }
    pub(super) async fn reconcile(
        &self,
        guard: &mut StartupGuard,
    ) -> Result<super::StartupReport, Rejection> {
        let names: Vec<_> = self
            .applications
            .iter()
            .map(|app| app.manifest.name.as_str())
            .collect();
        let selected = self.selected.selected().await.map_err(|reason| {
            self.selected
                .failure()
                .map_or(Rejection::Inventory(reason), Rejection::Storage)
        })?;
        if selected.len() != names.len() {
            return Err(Rejection::Receipt);
        }
        let mut restored = Restored::default();
        for (app, selection) in self.applications.iter().zip(selected) {
            if app.manifest != selection.policy {
                return Err(Rejection::Drift(app.manifest.name.clone()));
            }
            let receipt = selection.backing.receipt();
            self.installed.check_runtime(receipt)?;
            let intent = PublicationIntent {
                owner: self.installed.owner.clone(),
                hosts: app.hosts.clone(),
                receipt: receipt.clone(),
            };
            let source = selection.backing.source();
            let offered = self.installed.images.offer(selection.backing)?;
            if offered
                .receipt()
                .template()
                .map_err(|_| Rejection::Receipt)?
                != selection.template
            {
                return Err(Rejection::Receipt);
            }
            let registration = self
                .lifecycle
                .register(&selection.revision, selection.template, source)
                .await?;
            drop(offered);
            restored.0.push_back((intent, registration));
        }
        while let Some((intent, registration)) = restored.0.pop_front() {
            self.routes.restore(guard, intent, registration)?;
        }
        self.routes.finish_startup(guard, &names)?;
        Ok(super::StartupReport {
            restored: names.len(),
        })
    }
}
