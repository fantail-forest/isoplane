//! A stage owns its decision independently of the command connection and
//! the first HTTP request. Withdrawal waits for all outstanding decisions.
use super::super::publication::{PublicationError, PublicationIntent, RouteStatus};
use super::{Binding, Installation, PublishedRoute, RouteTable};
use crate::artifacts::{DeploymentReceipt, RegistrationPin};
use crate::catalog::{DeploymentRecords, RecordError};
use isoplane_contracts::identity::RegistrationTarget;
use isoplane_contracts::lifecycle::{LifecycleError, RevisionRegistration, SelectionDecision};
use std::sync::Arc;
use tokio_util::task::TaskTracker;

pub(super) struct RegisteredRoute {
    registration: RevisionRegistration,
    receipt: DeploymentReceipt,
}

impl RegisteredRoute {
    pub(super) fn target(&self) -> &RegistrationTarget {
        self.registration.target()
    }

    pub(super) fn registration(&self) -> &RevisionRegistration {
        &self.registration
    }
}

impl PublishedRoute {
    pub(super) fn bound(registration: RevisionRegistration, receipt: DeploymentReceipt) -> Self {
        Self {
            binding: Binding::Installed(Box::new(RegisteredRoute {
                registration,
                receipt,
            })),
            previous: Default::default(),
        }
    }

    fn matches_receipt(&self, expected: &DeploymentReceipt) -> bool {
        match &self.binding {
            Binding::Installed(route) => &route.receipt == expected,
            #[cfg(any(test, feature = "test-util"))]
            Binding::Fixture(_) => false,
        }
    }
}

impl RouteTable {
    pub(in crate::catalog::routes) fn installed(
        records: DeploymentRecords,
        owner: &str,
        limit: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            installation: Some(Installation {
                owner: owner.into(),
                records,
                decisions: TaskTracker::new(),
            }),
            max_applications: Some(limit),
            ..Default::default()
        })
    }

    pub(super) fn installation(&self) -> Result<&Installation, PublicationError> {
        self.installation.as_ref().ok_or(PublicationError::Denied)
    }

    pub(in crate::catalog::routes) async fn shutdown(&self) {
        self.close();
        if let Some(installation) = &self.installation {
            installation.decisions.close();
            installation.decisions.wait().await;
        }
    }

    pub(in crate::catalog::routes) fn repeated(
        &self,
        intent: &PublicationIntent,
    ) -> Result<Option<RouteStatus>, PublicationError> {
        let installation = self.installation()?;
        let hosts = intent.hosts_for(&installation.owner)?;
        let writer = self.writer.lock();
        if !writer.can_assign() {
            return Err(PublicationError::Unavailable);
        }
        let table = self.table.read();
        let receipt = &intent.receipt;
        let Some(set) = table
            .live
            .hosts
            .get(
                hosts
                    .first()
                    .ok_or(PublicationError::InvalidHosts)?
                    .as_str(),
            )
            .filter(|set| set.route.revision() == &receipt.revision())
        else {
            return Ok(None);
        };
        let route = &set.route;
        if route.target().tenant() != intent.owner
            || !route.matches_receipt(receipt)
            || set.names.len() != hosts.len()
            || !hosts.iter().all(|host| {
                table
                    .live
                    .hosts
                    .get(host.as_str())
                    .is_some_and(|other| Arc::ptr_eq(set, other))
            })
        {
            return Err(PublicationError::Stale);
        }
        let app = &route.revision().app;
        let pending = table.pending.contains_key(app);
        let draining = if pending {
            table
                .rollback
                .applications
                .get(app)
                .and_then(|old| old.draining())
        } else {
            route
                .previous
                .upgrade()
                .map(|old| old.revision().version.clone())
        };
        drop(table);
        if !pending {
            installation
                .records
                .confirm_selection(intent)
                .map_err(|error| match error {
                    RecordError::Io { .. } => PublicationError::Unconfirmed,
                    other => other.into(),
                })?;
        }
        Ok(Some(RouteStatus { pending, draining }))
    }

    pub(in crate::catalog::routes) fn stage(
        self: &Arc<Self>,
        intent: PublicationIntent,
        mut registration: RevisionRegistration,
        pin: &RegistrationPin,
    ) -> Result<RouteStatus, PublicationError> {
        let installation = self.installation()?;
        let hosts = intent.registered_hosts(&installation.owner, &registration)?;
        if !registration.can_decide() {
            return Err(PublicationError::Stale);
        }
        // Check the receipt and encode outside the routing writer. A stale
        // claim precedes host conflicts, which in turn precede size limits.
        let pending = installation.records.prepare_selection(&intent, pin);
        if let Err(error @ RecordError::Identity(_)) = pending {
            return Err(error.into());
        }
        let assignment = self.assign(registration.target(), hosts.to_vec())?;
        let select = pending?;
        let runtime =
            tokio::runtime::Handle::try_current().map_err(|_| PublicationError::Unavailable)?;
        let app = intent.receipt.manifest.name.clone();
        let version = intent.receipt.version.clone();
        let token = installation.decisions.token();
        let route = PublishedRoute::bound(registration.pin(), intent.receipt);
        let draining = assignment.install(route)?;
        let weak = Arc::downgrade(self);
        runtime.spawn(async move {
            let restored = registration.first_use().await;
            // A lost socket or cancelled HTTP request cannot undo a visible selection.
            // The commit task owns both the decision and its shutdown token.
            let joined = tokio::task::spawn_blocking(move || {
                let _token = token;
                let id = registration.id();
                let mut acknowledge = |decision| {
                    if restored.is_ok() {
                        if let Err(error) = registration.confirm(decision) {
                            tracing::error!(%app,%version,%error,"first-use confirmation failed");
                        }
                    }
                };
                let committed = weak.upgrade().and_then(|routes| {
                    routes.decide(
                        &app,
                        id,
                        || Self::commit(&app, version.as_str(), restored, || select.commit()),
                        &mut acknowledge,
                    )
                });
                if committed.is_none() {
                    acknowledge(SelectionDecision::Rejected);
                }
            })
            .await;
            if let Err(error) = joined {
                tracing::error!(%error,"route selection task failed");
            }
        });
        Ok(RouteStatus {
            pending: true,
            draining,
        })
    }

    fn commit(
        app: &str,
        version: &str,
        restored: Result<(), LifecycleError>,
        select: impl FnOnce() -> Result<(), RecordError>,
    ) -> SelectionDecision {
        if let Err(error) = restored {
            tracing::error!(%app,%version,%error,"first restore failed, rolling back deployment");
            return SelectionDecision::Rejected;
        }
        match select() {
            Ok(()) => {
                tracing::info!(%app,%version,"first activation succeeded, selected deployment");
                SelectionDecision::Selected
            }
            Err(error @ RecordError::Durability { .. }) => {
                tracing::error!(%app,%version,%error,"could not confirm selection durability");
                SelectionDecision::VisibleUnconfirmed
            }
            Err(error) => {
                tracing::error!(%app,%version,%error,"selection failed, rolling back deployment");
                SelectionDecision::Rejected
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_visible_selection_is_kept_on_directory_flush_failure() {
        let decision = RouteTable::commit("app", "1", Ok(()), || {
            Err(RecordError::Durability {
                app: "app".into(),
                source: std::io::Error::other("flush failed"),
            })
        });
        assert_eq!(decision, SelectionDecision::VisibleUnconfirmed);
        assert_eq!(
            RouteTable::commit("app", "2", Err(LifecycleError::Verification), || panic!(
                "failed restore cannot select"
            )),
            SelectionDecision::Rejected
        );
    }
}
