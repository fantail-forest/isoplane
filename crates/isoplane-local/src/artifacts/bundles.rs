//! Publication pins the already decoded immutable tree. No second archive
//! read, staging directory or durable package copy is needed.
use crate::catalog::{archive::ArchiveLimits, AdmittedPackage};
use isoplane_contracts::{
    config::AppManifest,
    identity::{Revision, RuntimeVersion},
};
use isoplane_sandbox::wasm_sandbox::admission::{AdmissionError, ModuleAdmission};
use parking_lot::Mutex;

#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error("package outside the installation's authority")]
    Denied,
    #[error("invalid package or package limits exceeded")]
    Invalid,
    #[error("the producer already staged different content")]
    Conflict,
    #[error(transparent)]
    Admission(#[from] AdmissionError),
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
        manifest: &AppManifest,
        package: AdmittedPackage,
    ) -> Result<AdmittedPackage, BundleError> {
        if revision.app != manifest.name || revision.version.trim().is_empty() {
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
        let wasm = package.module.wasm();
        if package.runtime.shared_runtime_sdk_version().is_some() {
            let report = ModuleAdmission::shared_runtime(manifest, wasm)?;
            if !report.has_initialize()
                || !report
                    .optional_exports
                    .contains(&isoplane_contracts::guest::imports::exports::INITIALIZE_RUNTIME)
            {
                return Err(BundleError::Invalid);
            }
        } else {
            #[cfg(feature = "rust-guests")]
            ModuleAdmission::self_contained(manifest, wasm)?;
            #[cfg(not(feature = "rust-guests"))]
            return Err(BundleError::Denied);
        }
        let mut staged = self.0.lock();
        if staged.as_ref().is_some_and(|previous| previous != &binding) {
            return Err(BundleError::Conflict);
        }
        *staged = Some(binding);
        Ok(package)
    }
}
