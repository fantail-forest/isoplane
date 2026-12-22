//! Restoration only reads installed selections. A configured application
//! cannot fall back to an unselected candidate or to a package build.
use super::{ApplicationLifecycle, ControlCause, Installation, SelectionError, StartupApplication};
use isoplane_contracts::lifecycle::{RegistrationSource, RevisionRegistration};
use isoplane_local::{
    artifacts::RegistrationPin,
    catalog::{PublicationIntent, RoutePublication, StartupGuard, StartupRoutes},
};
use isoplane_providers::application_metadata_source::SelectionLookup;
use std::{collections::VecDeque, sync::Arc};

pub(super) type InstalledSelections = SelectionLookup<Arc<RegistrationPin>, SelectionError>;

pub(super) struct StartupReconciliation {
    installed: Arc<Installation>,
    applications: Vec<StartupApplication>,
    selections: InstalledSelections,
    lifecycle: Arc<dyn ApplicationLifecycle>,
    routes: RoutePublication<StartupRoutes>,
}

/// Before publication this attempt owns every selected registration.
/// Each restore transfers one to the guard. Failure or cancellation
/// must retire both groups while the host still holds exclusion.
struct PendingRestore<'a> {
    guard: &'a mut StartupGuard,
    registrations: VecDeque<(PublicationIntent, RevisionRegistration)>,
}

impl Drop for PendingRestore<'_> {
    fn drop(&mut self) {
        // A successful finish has already consumed the provisional table.
        self.guard.discard_provisional();
        for (_, registration) in &self.registrations {
            registration.retire();
        }
    }
}

impl StartupReconciliation {
    pub(super) fn new(
        installed: Arc<Installation>,
        applications: Vec<StartupApplication>,
        selections: InstalledSelections,
        lifecycle: Arc<dyn ApplicationLifecycle>,
        routes: RoutePublication<StartupRoutes>,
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
        let mut pending = PendingRestore {
            guard,
            registrations: VecDeque::with_capacity(self.applications.len()),
        };
        let names: Vec<_> = self
            .applications
            .iter()
            .map(|app| app.manifest.name.as_str())
            .collect();
        let selected = self.selections.selected().await?;
        if selected.len() != names.len() {
            return Err(ControlCause::Receipt);
        }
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
                .register(&intent.receipt.revision(), selection.template, source)
                .await?;
            drop(selection.backing);
            pending.registrations.push_back((intent, registration));
        }
        while let Some((intent, registration)) = pending.registrations.pop_front() {
            self.routes.restore(pending.guard, intent, registration)?;
        }
        self.routes.finish_startup(pending.guard, &names)?;
        Ok(super::StartupReport {
            restored: names.len(),
        })
    }
}
