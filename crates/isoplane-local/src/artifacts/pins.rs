//! Each pin carries a specific receipt and its file lease. Only readers
//! can trigger collection, and only on release of their final backing.
use super::store::{ArtifactRetirements, LastReader};
use super::{ArtifactLease, DeploymentReceipt, PendingClaim};
use crate::{
    catalog::{DeploymentRecords, PublisherProof, RecordError, SelectionRead},
    protected::{Directory, PrivateFileError},
};
use isoplane_contracts::identity::Revision;
use isoplane_providers::application_metadata_source::RecordError as MetadataError;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
/// The selected artifact and the lease keeping its recovery pathname available.
pub struct DeploymentPin {
    /// Preparation reference selected for the application.
    receipt: DeploymentReceipt,
    lease: Arc<ArtifactLease>,
    authority: PinAuthority,
}

enum PinAuthority {
    Publisher {
        owner: String,
        proof: PublisherProof,
    },
    Readback,
    Installation(DeploymentRecords),
}

impl DeploymentPin {
    pub(crate) fn publication(
        &self,
        owner: &str,
        registry: &Directory,
    ) -> Option<(&PublisherProof, PendingClaim)> {
        let PinAuthority::Publisher {
            owner: issued,
            proof,
        } = &self.authority
        else {
            return None;
        };
        if owner != issued || self.verify(registry).is_err() {
            return None;
        }
        Some((proof, self.lease.pending()))
    }

    fn verify(&self, registry: &Directory) -> Result<(), PrivateFileError> {
        self.lease.verify()?;
        registry.verify()?;
        if self.lease.directory() != registry.path().join(self.receipt.locator().as_str()) {
            return Err(PrivateFileError::Protection(registry.path().into()));
        }
        Ok(())
    }

    pub(crate) fn into_receipt(self) -> DeploymentReceipt {
        self.receipt
    }

    /// Pin the artifact produced under an exclusive staging lease.
    pub(crate) fn from_publication(
        owner: &str,
        proof: PublisherProof,
        receipt: DeploymentReceipt,
        lease: ArtifactLease,
    ) -> Self {
        Self {
            receipt,
            lease: lease.into(),
            authority: PinAuthority::Publisher {
                owner: owner.to_owned(),
                proof,
            },
        }
    }

    /// Borrow the publication whose backing this pin keeps available.
    pub fn receipt(&self) -> &DeploymentReceipt {
        &self.receipt
    }

    /// The publisher retains its original lease through selection. This
    /// readback pin cannot trigger retirement while it verifies staging.
    pub(crate) fn readback(&self) -> Self {
        Self {
            receipt: self.receipt.clone(),
            lease: self.lease.clone(),
            authority: PinAuthority::Readback,
        }
    }

    pub(super) fn into_backing(self) -> Arc<LeasedArtifact> {
        Arc::new(LeasedArtifact {
            pin: self,
            retired: Default::default(),
        })
    }
}

/// A registration request can share files with a draining predecessor.
/// Only the live command receives permission to stage a selection.
pub struct RegistrationPin {
    backing: Arc<LeasedArtifact>,
    source: PinSource,
}

enum PinSource {
    Startup,
    Candidate,
}

impl RegistrationPin {
    pub(crate) fn selection(
        &self,
        records: &DeploymentRecords,
        receipt: &DeploymentReceipt,
    ) -> Result<PendingClaim, RecordError> {
        let pin = &self.backing.pin;
        if !matches!(self.source, PinSource::Candidate)
            || pin.receipt() != receipt
            || !matches!(&pin.authority, PinAuthority::Installation(issuer) if issuer.same_installation(records))
        {
            return Err(RecordError::Identity(receipt.policy().name.clone()));
        }
        pin.verify(records.artifacts())?;
        Ok(pin.lease.pending())
    }

    /// The exact receipt admitted by the selection read or the command.
    pub fn receipt(&self) -> &DeploymentReceipt {
        self.backing.receipt()
    }

    #[cfg(test)]
    pub(crate) fn retain_for_execution(&self, tasks: &ArtifactRetirements) {
        self.backing.retain_for_execution(tasks);
    }
}

/// The file lease can outlive a registration. It carries no right to
/// select a route, and only a verified read can schedule retirement.
pub(super) struct LeasedArtifact {
    // Release the file claim before asking the collector to run.
    pin: DeploymentPin,
    retired: std::sync::OnceLock<LastReader>,
}

impl LeasedArtifact {
    pub(super) fn receipt(&self) -> &DeploymentReceipt {
        self.pin.receipt()
    }

    pub(super) fn verify(&self, registry: &Directory) -> Result<(), PrivateFileError> {
        self.pin.verify(registry)
    }

    pub(super) fn retain_for_execution(&self, tasks: &ArtifactRetirements) {
        if let PinAuthority::Installation(store) = &self.pin.authority {
            self.retired.get_or_init(|| {
                LastReader::new(
                    tasks,
                    store.clone(),
                    self.receipt().locator().clone(),
                    self.pin.lease.id(),
                )
            });
        }
    }
}

/// Read-only access to backing for one installation. Only the corresponding
/// serving reader may turn a registered pin into an executable lease.
pub(crate) struct RegistrationPins {
    records: DeploymentRecords,
    entries: parking_lot::Mutex<HashMap<Revision, Weak<LeasedArtifact>>>,
}

impl RegistrationPins {
    pub(crate) fn new(records: &DeploymentRecords) -> Arc<Self> {
        Arc::new(Self {
            records: records.clone(),
            entries: Default::default(),
        })
    }

    /// Pin while startup still holds the configured owner's entire read.
    pub(crate) fn selected(
        &self,
        read: &SelectionRead<'_>,
        receipt: DeploymentReceipt,
    ) -> Result<RegistrationPin, RecordError> {
        read.verify(&self.records)?;
        self.open(receipt, PinSource::Startup)
    }

    /// Live commands pin one receipt and cannot issue selection proofs.
    pub(crate) fn candidate(
        &self,
        receipt: DeploymentReceipt,
    ) -> Result<RegistrationPin, MetadataError> {
        let _read = self
            .records
            .transaction()
            .map_err(|error| error.read_failure())?;
        self.open(receipt, PinSource::Candidate)
            .map_err(|error| match error {
                RecordError::Identity(_) => MetadataError::Stale,
                other => other.read_failure(),
            })
    }

    // Both callers hold the installation transaction. A request may be
    // running on a retired generation, so check this installation's lease
    // before asking the operating system for a second exclusive claim.
    fn open(
        &self,
        receipt: DeploymentReceipt,
        source: PinSource,
    ) -> Result<RegistrationPin, RecordError> {
        let revision = receipt.revision();
        let registry = self.records.artifacts();
        let backing = if let Some(held) = self.find(&revision) {
            if held.receipt() != &receipt {
                return Err(RecordError::Identity(revision.app));
            }
            held.verify(registry)?;
            held
        } else {
            let directory = registry.child(receipt.locator().as_str(), false)?;
            let lease =
                ArtifactLease::existing(directory)?.ok_or(RecordError::Busy(revision.app))?;
            self.track(DeploymentPin {
                receipt,
                lease: Arc::new(lease),
                authority: PinAuthority::Installation(self.records.clone()),
            })
        };
        Ok(RegistrationPin { backing, source })
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn published(&self, pin: DeploymentPin) -> Result<RegistrationPin, MetadataError> {
        let _read = self
            .records
            .transaction()
            .map_err(|error| error.read_failure())?;
        if self.find(&pin.receipt().revision()).is_some() {
            return Err(MetadataError::Stale);
        }
        Ok(RegistrationPin {
            backing: self.track(pin),
            source: PinSource::Startup,
        })
    }

    fn track(&self, pin: DeploymentPin) -> Arc<LeasedArtifact> {
        let backing = pin.into_backing();
        let mut index = self.entries.lock();
        if index.len() == index.capacity() {
            index.retain(|_, entry| entry.strong_count() != 0);
        }
        index.insert(backing.receipt().revision(), Arc::downgrade(&backing));
        backing
    }

    pub(super) fn find(&self, revision: &Revision) -> Option<Arc<LeasedArtifact>> {
        self.entries.lock().get(revision).and_then(Weak::upgrade)
    }
}
