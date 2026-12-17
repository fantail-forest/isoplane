//! Each pin carries a specific receipt and its file lease. Only readers
//! can trigger collection, and only on release of their final backing.
use super::{ArtifactLease, ArtifactLocator, DeploymentReceipt, LocalArtifactStore, PendingClaim};
use crate::{
    catalog::{DeploymentLock, DeploymentRecords, RecordError},
    protected::{Directory, PrivateFileError},
};
use isoplane_contracts::lifecycle::RegistrationSource;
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

    pub(super) fn verify(&self, registry: &Directory) -> Result<(), PrivateFileError> {
        self.lease.verify()?;
        registry.verify()?;
        if self.lease.directory() != registry.path().join(self.receipt.artifact_key.as_str()) {
            return Err(PrivateFileError::Protection(registry.path().into()));
        }
        Ok(())
    }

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

    pub(crate) fn into_parts(self) -> (DeploymentReceipt, ArtifactBacking) {
        let id = self.lease.id();
        let lease = ArtifactBacking {
            owner: self.lease,
            _cleanup: match self.authority {
                PinAuthority::Reader(store) => Some(RetiredArtifact {
                    id,
                    key: self.receipt.artifact_key.clone(),
                    store,
                }),
                PinAuthority::Publisher { .. } | PinAuthority::Readback => None,
            },
        };
        (self.receipt, lease)
    }
}

/// The activator keeps the recovery directory pinned through the last execution,
/// including terminal cleanup that outlives its HTTP transport.
pub(crate) struct ArtifactBacking {
    // Fields drop in order: the collector may claim this artifact only after the owner releases it.
    owner: Arc<ArtifactLease>,
    _cleanup: Option<RetiredArtifact>,
}

impl ArtifactBacking {
    pub(super) fn verify(&self) -> Result<(), PrivateFileError> {
        self.owner.verify()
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
    pub(crate) fn pin(
        records: &DeploymentRecords,
        receipt: DeploymentReceipt,
        source: RegistrationSource,
    ) -> Result<DeploymentPin, RecordError> {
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

    pub(crate) fn pending(
        records: &DeploymentRecords,
        key: &ArtifactLocator,
    ) -> Result<PendingClaim, RecordError> {
        Ok(ArtifactLease::pending(records.artifacts(), key)?)
    }
}
