//! Publication pins the already decoded immutable tree. No second archive
//! read, staging directory or durable package copy is needed.
use crate::catalog::{archive::ArchiveLimits, AdmittedPackage};
use isoplane_contracts::{
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
};
use isoplane_sandbox::wasm_sandbox::{AdmissionError, ModuleHash, WasmSandbox};
use std::sync::OnceLock;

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

    /// Check the authority and limits before measuring or binding any content.
    fn admit(&self, revision: &Revision) -> Result<Binding, BundleError> {
        let package = &self.package;
        let shared = package.runtime.shared_runtime_sdk_version().is_some();
        if revision.app != self.policy.name
            || revision.version.as_str().trim().is_empty()
            || (!shared && !cfg!(feature = "rust-guests"))
        {
            return Err(BundleError::Denied);
        }
        let limits = ArchiveLimits::of(&self.policy);
        if !package.files.within_limits(limits.files, limits.bytes) {
            return Err(BundleError::Invalid);
        }
        let report =
            WasmSandbox::check_application(&package.module, &package.runtime, &self.policy)?;
        if shared && !report.supports_shared_initialization() {
            return Err(BundleError::Invalid);
        }
        Ok(Binding {
            revision: revision.clone(),
            runtime: package.runtime.clone(),
            module: package.module.digest(),
            files: package.files.content_digest(),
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
    module: ModuleHash,
    files: [u8; 32],
}

#[derive(Default)]
pub(crate) struct BundleStaging(OnceLock<Binding>);

impl BundleStaging {
    pub(crate) fn stage(
        &self,
        revision: &Revision,
        input: BundleInput,
    ) -> Result<BundleLease, BundleError> {
        let binding = input.admit(revision)?;
        // Only an admitted input can reserve the producer's binding. An
        // identical repeat keeps the same immutable tree identity.
        if let Err(requested) = self.0.set(binding) {
            if self.0.get() != Some(&requested) {
                return Err(BundleError::Conflict);
            }
        }
        Ok(BundleLease {
            revision: revision.clone(),
            input,
        })
    }
}
