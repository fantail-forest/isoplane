//! Restoration only reads installed selections. A configured application
//! cannot fall back to an unselected candidate or to a package build.
use super::{ApplicationLifecycle, ControlCause, Installation, SelectionError, StartupApplication};
use isoplane_contracts::lifecycle::{RegistrationSource, RevisionRegistration};
use isoplane_local::{
    artifacts::RegistrationPin,
    catalog::{PublicationIntent, RoutePublication, StartupGuard},
};
use isoplane_providers::application_metadata_source::SelectionLookup;
use std::{collections::VecDeque, sync::Arc};

pub(super) type InstalledSelections = SelectionLookup<Arc<RegistrationPin>, SelectionError>;

pub(super) struct StartupReconciliation {
    installed: Arc<Installation>,
    applications: Vec<StartupApplication>,
    selections: InstalledSelections,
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
        applications: Vec<StartupApplication>,
        selections: InstalledSelections,
        lifecycle: Arc<dyn ApplicationLifecycle>,
        routes: Arc<RoutePublication>,
    ) -> Self {
        Self {
            installed,
            applications,
            selections,
            lifecycle,
            routes,
        }
    }
    pub(super) async fn reconcile(
        self,
        guard: &mut StartupGuard,
    ) -> Result<super::StartupReport, ControlCause> {
        let names: Vec<_> = self
            .applications
            .iter()
            .map(|app| app.manifest.name.as_str())
            .collect();
        let selected = self.selections.selected().await?;
        if selected.len() != names.len() {
            return Err(ControlCause::Receipt);
        }
        let mut restored = Restored::default();
        for (app, selection) in self.applications.iter().zip(selected) {
            if app.manifest != selection.policy {
                return Err(ControlCause::Drift(app.manifest.name.clone()));
            }
            let receipt = selection.backing.receipt();
            self.installed.check_runtime(&selection.template)?;
            let intent = PublicationIntent {
                owner: self.installed.owner.clone(),
                hosts: app.hosts.clone(),
                receipt: receipt.clone(),
            };
            let source = RegistrationSource::Selected(selection.proof);
            let registration = self
                .lifecycle
                .register(&selection.revision, selection.template, source)
                .await?;
            drop(selection.backing);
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
