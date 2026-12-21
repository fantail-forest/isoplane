use super::super::publication::{PublicationError, PublicationIntent};
use super::{HostSet, PublishedRoute, RouteTable, Selections, Writer};
use crate::catalog::{DeploymentRecords, RecordError};
use isoplane_contracts::lifecycle::RevisionRegistration;
use std::sync::Arc;

/// An uncommitted set is unreachable by request lookup. Dropping it
/// retires every selected registration acquired during this attempt.
pub struct StartupGuard {
    table: Arc<RouteTable>,
    provisional: Option<Selections>,
    exclusion: crate::catalog::DeploymentLock,
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        self.discard_provisional();
    }
}

pub(in crate::catalog) struct RestoredSet<'a> {
    guard: &'a StartupGuard,
    names: std::collections::HashSet<&'a str>,
}

impl RestoredSet<'_> {
    pub(in crate::catalog) fn contains(&self, app: &str) -> bool {
        self.names.contains(app)
    }

    pub(in crate::catalog) fn owner(
        &self,
        records: &DeploymentRecords,
    ) -> Result<&str, RecordError> {
        self.guard
            .table
            .installation
            .as_ref()
            .filter(|installation| {
                self.guard.provisional.is_some() && installation.records.same_installation(records)
            })
            .map(|access| access.owner.as_str())
            .ok_or_else(|| RecordError::Identity("startup".into()))
    }
}

impl StartupGuard {
    /// Daemon ownership follows startup exclusion. It can outlive the
    /// startup guard, which is released at readiness.
    pub fn daemon(&self) -> Result<crate::catalog::DaemonLease, RecordError> {
        self.exclusion.verify()?.daemon()
    }

    pub(crate) fn authorizes(&self, records: &DeploymentRecords) -> bool {
        self.provisional.is_some()
            && self
                .exclusion
                .verify()
                .is_ok_and(|bound| bound.same_installation(records))
    }

    /// Retire provisional registrations while retaining startup exclusion
    /// through worker cleanup and removal of the owned control socket.
    pub fn discard_provisional(&mut self) {
        if let Some(provisional) = self.provisional.take() {
            {
                let mut writer = self.table.writer.lock();
                if *writer == Writer::Restoring {
                    *writer = Writer::Fresh;
                }
            }
            provisional.live.retire();
        }
    }
}

impl RouteTable {
    pub(in crate::catalog::routes) fn begin_startup(
        self: &Arc<Self>,
    ) -> Result<StartupGuard, PublicationError> {
        let mut writer = self.writer.lock();
        if *writer != Writer::Fresh {
            return Err(PublicationError::Unavailable);
        }
        let exclusion = self.installation()?.records.deployment()?;
        *writer = Writer::Restoring;
        Ok(StartupGuard {
            table: self.clone(),
            provisional: Some(Selections::default()),
            exclusion,
        })
    }

    fn restoring<'a>(
        self: &Arc<Self>,
        guard: &'a mut StartupGuard,
    ) -> Result<&'a mut Selections, PublicationError> {
        if !Arc::ptr_eq(self, &guard.table) {
            return Err(PublicationError::Denied);
        }
        guard.provisional.as_mut().ok_or(PublicationError::Stale)
    }

    pub(in crate::catalog::routes) fn restore(
        self: &Arc<Self>,
        guard: &mut StartupGuard,
        intent: PublicationIntent,
        registration: RevisionRegistration,
    ) -> Result<(), PublicationError> {
        let app = &intent.receipt.manifest.name;
        let (table, hosts) = self
            .restoring(guard)
            .and_then(|table| {
                let hosts = intent.registered_hosts(&self.installation()?.owner, &registration)?;
                if !registration.selected() || table.live.applications.contains_key(app) {
                    return Err(PublicationError::Stale);
                }
                table.check(hosts, app, self.max_applications)?;
                Ok((table, hosts.to_vec()))
            })
            .inspect_err(|_| registration.retire())?;
        let route = PublishedRoute::bound(registration, intent.receipt);
        table.live.install(HostSet::new(hosts, route));
        Ok(())
    }

    pub(in crate::catalog::routes) fn finish_startup(
        self: &Arc<Self>,
        guard: &mut StartupGuard,
        configured: &[&str],
    ) -> Result<(), PublicationError> {
        let mut writer = self.writer.lock();
        if *writer != Writer::Restoring {
            return Err(PublicationError::Unavailable);
        }
        let table = self.restoring(guard)?;
        let names: std::collections::HashSet<_> = configured.iter().copied().collect();
        if names.len() != configured.len()
            || table.live.applications.len() != names.len()
            || names
                .iter()
                .any(|app| !table.live.applications.contains_key(*app))
        {
            return Err(PublicationError::Stale);
        }
        // Keep the operator's per-application generation even though all
        // restored routes become visible in one transaction.
        table.generation = table.live.applications.len() as u64;
        let installation = self.installation()?;
        let restored = RestoredSet { guard, names };
        installation.records.retain_configured(restored)?;
        *self.table.write() = guard.provisional.take().ok_or(PublicationError::Stale)?;
        *writer = Writer::Live;
        drop(writer);
        // Retain deployment exclusion through readiness. Collection is
        // best effort and runs outside the route writer.
        crate::artifacts::LocalArtifactStore::collect(&guard.exclusion);
        Ok(())
    }
}
