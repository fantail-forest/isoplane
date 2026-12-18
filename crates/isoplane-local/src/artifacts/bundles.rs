//! Publication pins the already decoded immutable tree. No second archive
//! read, staging directory or durable package copy is needed.
use crate::catalog::{archive::ArchiveLimits, AdmittedPackage};
use isoplane_contracts::{
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
};
use isoplane_sandbox::wasm_sandbox::{AdmissionError, WasmSandbox};
use parking_lot::Mutex;

/// Why the producer could not bind the submitted files to the requested revision.
#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    /// The requested revision or guest mode lies outside the producer's authority.
    #[error("package outside the installation's authority")]
    Denied,
    /// The input violates the configured package bounds or lacks a required runtime
    /// export.
    #[error("invalid package or package limits exceeded")]
    Invalid,
    /// The same producer has already staged another input.
    #[error("the producer already staged different content")]
    Conflict,
    /// The sandbox rejected the portable module before staging.
    #[error(transparent)]
    Admission(#[from] AdmissionError),
}

/// Only portable content and the manifest's admission policy reach staging.
pub(crate) struct BundleInput {
    pub(super) policy: AppManifest,
    pub(super) package: AdmittedPackage,
}

impl BundleInput {
    pub(crate) fn runtime(&self) -> &RuntimeVersion {
        &self.package.runtime
    }

    /// Check the portable source before the producer can reserve this slot.
    /// This path never receives settings, a compiler or a live sandbox.
    fn admit(self, revision: &Revision) -> Result<BundleLease, BundleError> {
        let package = &self.package;
        let manifest = &self.policy;
        let shared = package.runtime.shared_runtime_sdk_version().is_some();
        if !shared && !cfg!(feature = "rust-guests") {
            return Err(BundleError::Denied);
        }
        let report = WasmSandbox::check_application(&package.module, &package.runtime, manifest)?;
        if shared
            && (!report.has_initialize()
                || !report
                    .optional_exports
                    .contains(&isoplane_contracts::guest::imports::exports::INITIALIZE_RUNTIME))
        {
            return Err(BundleError::Invalid);
        }
        Ok(BundleLease {
            revision: revision.clone(),
            input: self,
        })
    }
}

/// A producer can hand off only the files it admitted for this revision.
/// Moving the contents into a preparation plan retains the same backing.
pub(crate) struct BundleLease {
    revision: Revision,
    input: BundleInput,
}

impl BundleLease {
    pub(super) fn into_input(self, revision: &Revision) -> Result<BundleInput, BundleError> {
        if &self.revision != revision {
            return Err(BundleError::Denied);
        }
        Ok(self.input)
    }
}

#[derive(PartialEq, Eq)]
struct Binding {
    revision: Revision,
    runtime: RuntimeVersion,
    module: [u8; 32],
    files: [u8; 32],
}

#[derive(Default)]
pub(crate) struct BundleStaging(Mutex<Option<Binding>>);

impl BundleStaging {
    pub(crate) fn stage(
        &self,
        revision: &Revision,
        input: BundleInput,
    ) -> Result<BundleLease, BundleError> {
        let BundleInput {
            policy: manifest,
            package,
        } = &input;
        if revision.app != manifest.name || revision.version.as_str().trim().is_empty() {
            return Err(BundleError::Denied);
        }
        let limits = ArchiveLimits::of(manifest);
        let files = package.files.files();
        if files.len() > limits.files as usize {
            return Err(BundleError::Invalid);
        }
        let mut remaining = limits.bytes;
        for file in files {
            remaining = remaining
                .checked_sub(file.bytes.len() as u64)
                .ok_or(BundleError::Invalid)?;
        }
        let binding = Binding {
            revision: revision.clone(),
            runtime: package.runtime.clone(),
            module: package.module.digest().0,
            files: package.files.content_digest(),
        };
        if self
            .0
            .lock()
            .as_ref()
            .is_some_and(|current| current != &binding)
        {
            return Err(BundleError::Conflict);
        }
        let lease = input.admit(revision)?;
        let mut staged = self.0.lock();
        if staged.as_ref().is_some_and(|previous| previous != &binding) {
            return Err(BundleError::Conflict);
        }
        *staged = Some(binding);
        Ok(lease)
    }
}
