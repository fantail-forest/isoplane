use super::*;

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
            self.table.writer.lock().starting = false;
            for route in provisional.hosts.values() {
                route.retire()
            }
        }
    }
}

impl RouteTable {
    fn check_startup<'a>(
        self: &Arc<Self>,
        guard: &'a mut StartupGuard,
    ) -> Result<&'a mut Selections, PublicationError> {
        if !Arc::ptr_eq(self, &guard.table) {
            return Err(PublicationError::Denied);
        }
        guard.provisional.as_mut().ok_or(PublicationError::Stale)
    }

    pub(super) fn restore(
        self: &Arc<Self>,
        guard: &mut StartupGuard,
        intent: PublicationIntent,
        registration: RevisionRegistration,
    ) -> Result<(), PublicationError> {
        let checked = self.check_startup(guard).and_then(|table| {
            let (_, hosts) = self.validate(&intent)?;
            RoutePublication::check(&intent, &registration)?;
            let app = &intent.receipt.manifest.name;
            if !registration.selected() || table.current(app).is_some() {
                return Err(PublicationError::Stale);
            }
            table.check(&hosts, app, self.max_applications)?;
            Ok((table, hosts))
        });
        let (table, hosts) = match checked {
            Ok(entry) => entry,
            Err(error) => {
                registration.retire();
                return Err(error);
            }
        };
        let route = Arc::new(PublishedRoute::bound(registration, intent.receipt));
        for host in hosts {
            table.hosts.insert(host, route.clone());
        }
        table.applications += 1;
        Ok(())
    }

    pub(super) fn finish_startup(
        self: &Arc<Self>,
        guard: &mut StartupGuard,
        configured: &[&str],
    ) -> Result<(), PublicationError> {
        let mut writer = self.writer.lock();
        if writer.closed || !writer.starting {
            return Err(PublicationError::Unavailable);
        }
        let table = self.check_startup(guard)?;
        let names: std::collections::HashSet<_> = configured.iter().copied().collect();
        if names.len() != configured.len()
            || table.applications != names.len()
            || names.iter().any(|app| table.current(app).is_none())
        {
            return Err(PublicationError::Stale);
        }
        let installation = self.installation.as_ref().ok_or(PublicationError::Denied)?;
        let restored = RestoredSet { guard, names };
        installation.records.retain_configured(restored)?;
        *self.table.write() = guard.provisional.take().ok_or(PublicationError::Stale)?;
        self.generation.fetch_add(1, Ordering::Release);
        writer.starting = false;
        drop(writer);
        crate::artifacts::LocalArtifactStore::collect(&guard.exclusion);
        Ok(())
    }
}

impl RoutePublication {
    /// Exclude deployments before taking daemon ownership. The guard
    /// owns provisional registrations and the installation lock through
    /// listener readiness, even after the table has been committed.
    pub fn begin_startup(&self) -> Result<StartupGuard, PublicationError> {
        let mut writer = self.routes.writer.lock();
        if writer.closed || writer.starting || self.routes.generation() != 0 {
            return Err(PublicationError::Unavailable);
        }
        let installation = self
            .routes
            .installation
            .as_ref()
            .ok_or(PublicationError::Denied)?;
        let exclusion = installation.records.deployment()?;
        writer.starting = true;
        Ok(StartupGuard {
            table: self.routes.clone(),
            provisional: Some(Selections::default()),
            exclusion,
        })
    }
}
