//! Preparation and serving have separate entry points. An installed
//! loader can only restore a descriptor with a verified backing lease.
use isoplane_providers::{
    application_metadata_source::{Descriptor, PreparationRecord},
    artifact_manager::{ArtifactError, PreparationInputs},
};
use isoplane_sandbox::wasm_sandbox::image::application::ApplicationPlan;

#[cfg(unix)]
mod installed;
#[cfg(unix)]
pub(super) use installed::{private, ExecutableLoader};

#[cfg(not(unix))]
pub(super) struct ExecutableLoader;

impl ExecutableLoader {
    pub(super) fn preparation(
        plan: &ApplicationPlan,
        descriptor: &Descriptor,
        record: PreparationRecord,
    ) -> Result<PreparationInputs<ApplicationPlan>, ArtifactError> {
        record
            .settings
            .authorize(&descriptor.owner, &descriptor.condition.revision)?;
        if &record.descriptor != descriptor || descriptor.template.is_some() {
            return Err(ArtifactError::Conflict);
        }
        let expected = plan
            .condition(&record.settings, descriptor.condition.record_version)
            .map_err(|_| ArtifactError::Corrupt)?;
        if descriptor.condition != expected {
            return Err(ArtifactError::Conflict);
        }
        Ok(PreparationInputs {
            owner: record.descriptor.owner,
            policy: record.descriptor.policy,
            condition: record.descriptor.condition,
            settings: record.settings,
            bundle: plan.clone(),
        })
    }
}
