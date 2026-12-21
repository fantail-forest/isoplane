//! An installation maps a revision only while its catalog pin is live.
//! The index is weak. Verified mappings retain that exact pin through
//! registration, execution and recovery. A project has one private lease.
use isoplane_contracts::identity::{Revision, RuntimeVersion};
#[cfg(feature = "development")]
use isoplane_contracts::lifecycle::TemplateScope;
use isoplane_providers::artifact_manager::{
    ArtifactError, ArtifactManager, Executable, TemplateLease,
};
use isoplane_sandbox::wasm_sandbox::ServingTemplate;
use std::sync::{Arc, Weak};

pub(super) type Image = Arc<ServingTemplate>;
pub(super) type ImageLease = TemplateLease<Image>;

/// Only this module can construct a store. Each constructor binds a single
/// role, and only that role's implementation can reach its private state.
pub(crate) struct LocalArtifactStore<Access = Serving> {
    access: Access,
}

#[cfg(all(unix, feature = "offline-publication"))]
pub(super) mod offline;
pub(super) mod production;

/// The project handoff keeps the first lease until registration takes it.
#[cfg(feature = "development")]
struct ProjectImage {
    lease: Weak<ImageLease>,
}

#[cfg(feature = "development")]
impl LocalArtifactStore<ProjectImage> {
    fn session(lease: &Arc<ImageLease>) -> Result<Self, ArtifactError> {
        if lease.reference.scope != TemplateScope::Session {
            return Err(ArtifactError::Denied);
        }
        lease.verify(&lease.reference.revision, &lease.reference.runtime)?;
        Ok(Self {
            access: ProjectImage {
                lease: Arc::downgrade(lease),
            },
        })
    }
}

#[async_trait::async_trait]
#[cfg(feature = "development")]
impl ArtifactManager<Image> for LocalArtifactStore<ProjectImage> {
    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<Image>, ArtifactError> {
        let Some(lease) = self
            .access
            .lease
            .upgrade()
            .filter(|lease| lease.reference.revision == *revision)
        else {
            return Ok(Executable::Unprepared);
        };
        lease.verify(revision, runtime)?;
        Ok(Executable::Ready(lease))
    }
}

#[cfg(unix)]
mod collection;
#[cfg(unix)]
mod retirement;
#[cfg(unix)]
use super::{
    loader::{ExecutableLoader, InstalledLoader},
    ArtifactLocator, RegistrationPin,
};
#[cfg(unix)]
use crate::{
    artifacts::DeploymentPin,
    catalog::{DeploymentLock, DeploymentRecords, DurableReferences, RecordError},
    protected::{Directory, FileId},
};
#[cfg(unix)]
use collection::ArtifactCollection;
#[cfg(unix)]
pub use collection::CollectionReport;
#[cfg(unix)]
use isoplane_contracts::lifecycle::SelectionVerifier;
#[cfg(unix)]
pub use retirement::ArtifactRetirements;
#[cfg(unix)]
pub(super) use retirement::LastReader;
#[cfg(unix)]
use std::collections::HashMap;

pub(crate) struct Serving {
    #[cfg(unix)]
    verifier: SelectionVerifier,
    #[cfg(unix)]
    retirements: ArtifactRetirements,
    #[cfg(unix)]
    loader: Arc<InstalledLoader>,
    #[cfg(unix)]
    registrations: Arc<RegistrationIndex>,
}

/// Both inventory readers offer pins here. Only the installation reader can
/// turn those pins into executable leases. The index never owns a lease.
#[cfg(unix)]
#[derive(Default)]
pub(crate) struct RegistrationIndex {
    entries: parking_lot::Mutex<HashMap<Revision, Weak<RegistrationPin>>>,
}

#[cfg(unix)]
impl RegistrationIndex {
    /// A catalog pin proves that the receipt and file lease came from one
    /// selection read. Hold an existing mapping only for the identical input.
    pub(crate) fn offer(&self, pin: DeploymentPin) -> Result<Arc<RegistrationPin>, ArtifactError> {
        let revision = pin.receipt().revision();
        let mut index = self.entries.lock();
        if let Some(existing) = index.get(&revision).and_then(Weak::upgrade) {
            drop(index);
            if !existing.matches(&pin) {
                return Err(ArtifactError::Conflict);
            }
            return Ok(existing);
        }
        if index.len() == index.capacity() {
            index.retain(|_, entry| entry.strong_count() != 0);
        }
        let request = pin.registration();
        index.insert(revision, Arc::downgrade(&request));
        Ok(request)
    }

    fn find(&self, revision: &Revision) -> Option<Arc<RegistrationPin>> {
        self.entries.lock().get(revision).and_then(Weak::upgrade)
    }
}

/// Single-use serving constructor for the installation that issued the
/// startup guard. No compiler or preparation input crosses this boundary.
#[cfg(unix)]
pub struct InstalledArtifacts {
    records: DeploymentRecords,
    owner: String,
    retirements: ArtifactRetirements,
    registrations: Arc<RegistrationIndex>,
}

#[cfg(unix)]
impl InstalledArtifacts {
    pub(crate) fn bound(
        records: DeploymentRecords,
        owner: &str,
        registrations: Arc<RegistrationIndex>,
    ) -> Self {
        Self {
            records,
            owner: owner.to_owned(),
            retirements: ArtifactRetirements::default(),
            registrations,
        }
    }

    /// Join cleanup for this installation after releasing serving registrations.
    pub fn retirements(&self) -> ArtifactRetirements {
        self.retirements.clone()
    }

    /// # Safety
    /// Only the controlled builder or verified runtime publisher can write
    /// to this installation. No submitted package may contain native code.
    pub unsafe fn reader(
        self,
        guard: &crate::catalog::StartupGuard,
        engine: Arc<isoplane_sandbox::wasm_sandbox::WasmSandbox>,
        policies: HashMap<String, isoplane_providers::artifact_manager::ReleaseAuthority>,
    ) -> Result<Arc<dyn ArtifactManager<Image>>, ArtifactError> {
        if !guard.authorizes(&self.records) {
            return Err(ArtifactError::Denied);
        }
        let records = &self.records;
        // SAFETY: this constructor requires a trusted registry as above.
        let loader = unsafe {
            ExecutableLoader::installed(
                records.artifacts(),
                &self.owner,
                engine,
                isoplane_sandbox::wasm_sandbox::NativeLoad::ShareVerified,
                policies
                    .into_iter()
                    .map(|(app, policy)| {
                        (
                            app,
                            super::release::InstalledRelease::at(records.registry(), policy),
                        )
                    })
                    .collect(),
            )
        }?;
        Ok(Arc::new(LocalArtifactStore {
            access: Serving {
                verifier: records.verifier(),
                retirements: self.retirements,
                registrations: self.registrations,
                loader: Arc::new(loader),
            },
        }))
    }
}

#[cfg(unix)]
impl LocalArtifactStore {
    pub(super) async fn readback(
        loader: &Arc<InstalledLoader>,
        pin: Arc<RegistrationPin>,
    ) -> Result<ImageLease, ArtifactError> {
        use isoplane_providers::application_metadata_source::ApplicationMetadataSource;

        let (owner, registry) = loader.location(&pin)?;
        let (source, recheck) = crate::catalog::installed_revision(owner, registry, pin.receipt())?;
        let revision = pin.receipt().revision();
        let descriptor = source.describe(&revision).await?;
        let reference = descriptor.template.as_ref().ok_or(ArtifactError::Missing)?;
        let grant = source.host_grant(&revision, reference).await?;
        loader
            .load(descriptor, grant, pin, move || {
                recheck().map_err(ArtifactError::from)
            })
            .await
    }
}

#[cfg(unix)]
#[async_trait::async_trait]
impl ArtifactManager<Image> for LocalArtifactStore {
    fn verifier(&self) -> Option<SelectionVerifier> {
        Some(self.access.verifier.clone())
    }

    async fn executable(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Executable<Image>, ArtifactError> {
        let Some(pin) = self.access.registrations.find(revision) else {
            return Ok(Executable::Unprepared);
        };
        if pin.receipt().runtime_profile != *runtime {
            return Err(ArtifactError::Incompatible);
        }
        let lease = pin
            .acquire(
                &self.access.retirements,
                Self::readback(&self.access.loader, pin.clone()),
            )
            .await?;
        Ok(Executable::Ready(lease))
    }
}

/// The store binds the registry and the durable reference view to the
/// same installation before handing removal to the collector.
#[cfg(unix)]
struct CollectionScope<'a> {
    registry: &'a Directory,
    references: DurableReferences<'a>,
    trigger: Trigger<'a>,
}

#[cfg(unix)]
enum Trigger<'a> {
    Publication,
    LastReader(&'a ArtifactLocator, FileId),
}

#[cfg(unix)]
impl LocalArtifactStore {
    pub(crate) fn collect(producer: &DeploymentLock) -> CollectionReport {
        Self::collect_in(
            producer
                .durable_references()
                .map(|references| CollectionScope {
                    registry: producer.registry(),
                    references,
                    trigger: Trigger::Publication,
                }),
        )
    }

    fn retired(records: &DeploymentRecords, key: &ArtifactLocator, id: FileId) {
        Self::collect_in(
            records
                .retired_references()
                .map(|references| CollectionScope {
                    registry: records.artifacts(),
                    references,
                    trigger: Trigger::LastReader(key, id),
                }),
        );
    }

    fn collect_in(scope: Result<CollectionScope<'_>, RecordError>) -> CollectionReport {
        match scope {
            Ok(scope) => ArtifactCollection::collect(scope),
            Err(error) => CollectionReport {
                scan_fault: Some(error),
                ..Default::default()
            },
        }
        .report()
    }
}
