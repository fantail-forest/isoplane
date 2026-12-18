//! Each pin carries a specific receipt and its file lease. Only readers
//! can trigger collection, and only on release of their final backing.
use super::store::ImageLease;
use super::{ArtifactLease, ArtifactLocator, DeploymentReceipt, LocalArtifactStore, PendingClaim};
use crate::{
    catalog::{DeploymentLock, DeploymentRecords, RecordError, Transaction},
    protected::{Directory, PrivateFileError},
};
use isoplane_contracts::lifecycle::RegistrationSource;
use isoplane_providers::artifact_manager::ArtifactError;
use std::sync::{Arc, Weak};
/// The selected artifact and the lease keeping its recovery pathname available.
pub struct DeploymentPin {
    source: RegistrationSource,
    /// Preparation reference selected for the application.
    receipt: DeploymentReceipt,
    lease: Arc<ArtifactLease>,
    authority: PinAuthority,
}

enum PinAuthority {
    Publisher {
        owner: String,
        producer: Weak<DeploymentLock>,
    },
    Readback,
    Reader(DeploymentRecords),
}

impl DeploymentPin {
    pub(crate) fn publisher(&self, owner: &str) -> Option<Arc<DeploymentLock>> {
        let PinAuthority::Publisher {
            owner: issued,
            producer,
        } = &self.authority
        else {
            return None;
        };
        let producer = producer.upgrade()?;
        if owner != issued || self.verify(producer.registry()).is_err() {
            return None;
        }
        Some(producer)
    }

    fn verify(&self, registry: &Directory) -> Result<(), PrivateFileError> {
        self.lease.verify()?;
        registry.verify()?;
        if self.lease.directory() != registry.path().join(self.receipt.artifact_key.as_str()) {
            return Err(PrivateFileError::Protection(registry.path().into()));
        }
        Ok(())
    }

    pub(crate) fn pending(&self) -> PendingClaim {
        self.lease.pending()
    }

    /// Whether registration needs a first-use decision or already has a durable selection.
    pub fn source(&self) -> RegistrationSource {
        self.source.clone()
    }

    /// Pin the artifact produced under an exclusive staging lease.
    pub(crate) fn from_publication(
        owner: &str,
        producer: &Arc<DeploymentLock>,
        receipt: DeploymentReceipt,
        lease: ArtifactLease,
    ) -> Self {
        Self {
            source: RegistrationSource::Candidate,
            receipt,
            lease: lease.into(),
            authority: PinAuthority::Publisher {
                owner: owner.to_owned(),
                producer: Arc::downgrade(producer),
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
            source: RegistrationSource::Candidate,
            receipt: self.receipt.clone(),
            lease: self.lease.clone(),
            authority: PinAuthority::Readback,
        }
    }

    /// Move this read into the serving registry. A pending read owns only
    /// the file lease. Collection starts on final release of a verified image.
    pub(crate) fn registration(self) -> Arc<RegistrationPin> {
        Arc::new(RegistrationPin {
            pin: self,
            retired: Default::default(),
            loaded: Default::default(),
        })
    }
}

/// One pinned receipt, shared by registration and the recovery reader.
pub struct RegistrationPin {
    // Release the file lease before the collector tries to reclaim it.
    pin: DeploymentPin,
    retired: std::sync::OnceLock<RetiredArtifact>,
    loaded: tokio::sync::Mutex<Weak<ImageLease>>,
}

impl RegistrationPin {
    /// Transfer only the right to verify the live claim. Reopening the
    /// artifact later cannot authorize a decision for this registration.
    pub(crate) fn selection(
        &self,
        records: &DeploymentRecords,
        receipt: &DeploymentReceipt,
    ) -> Result<PendingClaim, RecordError> {
        if self.receipt() != receipt
            || !matches!(self.pin.source, RegistrationSource::Candidate)
            || !matches!(&self.pin.authority, PinAuthority::Reader(issuer) if issuer.same_installation(records))
        {
            return Err(RecordError::Identity(receipt.manifest.name.clone()));
        }
        self.verify(records.artifacts())?;
        Ok(self.pin.pending())
    }

    /// Borrow the receipt for this exact registration, even after route replacement.
    pub fn receipt(&self) -> &DeploymentReceipt {
        self.pin.receipt()
    }

    pub(super) fn matches(&self, pin: &DeploymentPin) -> bool {
        self.receipt() == pin.receipt()
            && self.pin.lease.id() == pin.lease.id()
            && self.pin.lease.directory() == pin.lease.directory()
    }

    pub(super) fn verify(&self, registry: &Directory) -> Result<(), PrivateFileError> {
        self.pin.verify(registry)
    }

    pub(crate) fn retain_for_execution(&self) {
        if let PinAuthority::Reader(store) = &self.pin.authority {
            self.retired.get_or_init(|| RetiredArtifact {
                id: self.pin.lease.id(),
                key: self.receipt().artifact_key.clone(),
                store: store.clone(),
            });
        }
    }

    /// Only requests for this pinned input wait on one another. The lease
    /// holds the pin through its recovery closure, so the reverse link is weak.
    pub(super) async fn acquire(
        &self,
        read: impl std::future::Future<Output = Result<ImageLease, ArtifactError>>,
    ) -> Result<Arc<ImageLease>, ArtifactError> {
        let mut loaded = self.loaded.lock().await;
        if let Some(lease) = loaded.upgrade() {
            return Ok(lease);
        }
        let lease = Arc::new(read.await?);
        lease.verify(&self.receipt().revision(), &self.receipt().runtime_profile)?;
        self.retain_for_execution();
        *loaded = Arc::downgrade(&lease);
        Ok(lease)
    }
}

struct RetiredArtifact {
    id: crate::protected::FileId,
    key: ArtifactLocator,
    store: DeploymentRecords,
}

impl Drop for RetiredArtifact {
    fn drop(&mut self) {
        LocalArtifactStore::retired(&self.store, &self.key, self.id);
    }
}

impl LocalArtifactStore {
    /// Candidate registration has no selection proof. Serialize the
    /// binding with retirement before offering it to the serving registry.
    pub(crate) fn candidate(
        records: &DeploymentRecords,
        receipt: DeploymentReceipt,
    ) -> Result<DeploymentPin, RecordError> {
        Self::pin(
            &records.transaction()?,
            receipt,
            RegistrationSource::Candidate,
        )
    }

    pub(crate) fn pin(
        transaction: &Transaction<'_>,
        receipt: DeploymentReceipt,
        source: RegistrationSource,
    ) -> Result<DeploymentPin, RecordError> {
        let records = transaction.records()?;
        let directory = records
            .artifacts()
            .child(receipt.artifact_key.as_str(), false)?;
        let lease = ArtifactLease::existing(directory)?
            .ok_or_else(|| RecordError::Busy(receipt.manifest.name.clone()))?;
        Ok(DeploymentPin {
            source,
            receipt,
            lease: Arc::new(lease),
            authority: PinAuthority::Reader(records.clone()),
        })
    }
}
