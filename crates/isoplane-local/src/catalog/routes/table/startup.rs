use super::super::publication::{PublicationError, VerifiedChange};
use super::{PublishedRoute, RouteTable, Selections, Writer};
use crate::catalog::{DeploymentRecords, RecordError};
use std::sync::atomic::Ordering;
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
        self.rollback();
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
    /// Reclaim backing only after selection has completed and the writer
    /// has been released. Collection is best effort under startup exclusion.
    pub(in crate::catalog::routes) fn collect(&self) {
        crate::artifacts::LocalArtifactStore::collect(&self.exclusion);
    }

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
    pub fn rollback(&mut self) {
        if let Some(provisional) = self.provisional.take() {
            {
                let mut writer = self.table.writer.lock();
                if *writer == Writer::Restoring {
                    *writer = Writer::Fresh;
                }
            }
            for route in provisional.hosts.values() {
                route.retire()
            }
        }
    }
}

/// A borrow of this table's unpublished startup set. It cannot survive
/// the guard or be used to change the active selection.
pub(in crate::catalog::routes) struct Restoring<'a>(&'a mut Selections);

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

    pub(in crate::catalog::routes) fn restoring<'a>(
        self: &Arc<Self>,
        guard: &'a mut StartupGuard,
    ) -> Result<Restoring<'a>, PublicationError> {
        if !Arc::ptr_eq(self, &guard.table) {
            return Err(PublicationError::Denied);
        }
        guard
            .provisional
            .as_mut()
            .map(Restoring)
            .ok_or(PublicationError::Stale)
    }

    pub(in crate::catalog::routes) fn restore(
        &self,
        Restoring(table): Restoring<'_>,
        change: VerifiedChange,
    ) -> Result<(), PublicationError> {
        let VerifiedChange {
            intent,
            hosts,
            registration,
        } = change;
        let app = &intent.receipt.manifest.name;
        if table.current(app).is_some() {
            registration.retire();
            return Err(PublicationError::Stale);
        }
        table
            .check(&hosts, app, self.max_applications)
            .inspect_err(|_| registration.retire())?;
        let route = Arc::new(PublishedRoute::bound(registration, intent.receipt));
        for host in hosts {
            table.hosts.insert(host, route.clone());
        }
        table.applications += 1;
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
        let Restoring(table) = self.restoring(guard)?;
        let names: std::collections::HashSet<_> = configured.iter().copied().collect();
        if names.len() != configured.len()
            || table.applications != names.len()
            || names.iter().any(|app| table.current(app).is_none())
        {
            return Err(PublicationError::Stale);
        }
        // Keep the operator's per-application generation even though all
        // restored routes become visible in one transaction.
        let generation = table.applications as u64;
        let installation = self.installation()?;
        let restored = RestoredSet { guard, names };
        installation.records.retain_configured(restored)?;
        *self.table.write() = guard.provisional.take().ok_or(PublicationError::Stale)?;
        self.generation.store(generation, Ordering::Release);
        *writer = Writer::Live;
        Ok(())
    }
}
