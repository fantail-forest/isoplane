//! Preparation is an explicit authorized operation. Registration and
//! placement cannot fall through into running an initializer.
use super::{state::artifacts::read_error, ServingArtifacts};
use isoplane_contracts::{
    identity::{Revision, RuntimeVersion},
    lifecycle::{LifecycleError, PreparationReport},
};
use isoplane_providers::artifact_manager::Executable;
use std::{sync::Arc, time::Instant};

pub(super) struct TemplatePreparation {
    images: Option<Arc<ServingArtifacts>>,
}

impl TemplatePreparation {
    pub(super) fn reader(images: Option<Arc<ServingArtifacts>>) -> Self {
        Self { images }
    }

    pub(super) async fn prepare(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<PreparationReport, LifecycleError> {
        let start = Instant::now();
        let images = self.images.as_ref().ok_or(LifecycleError::Denied)?;
        match images
            .executable(revision, runtime)
            .await
            .map_err(read_error)?
        {
            Executable::Ready(lease) => {
                lease.verify(revision, runtime).map_err(read_error)?;
                if lease.image.module() != revision {
                    return Err(LifecycleError::Verification);
                }
                Ok(PreparationReport {
                    template: lease.reference.clone(),
                    elapsed: start.elapsed(),
                    occupied: None,
                })
            }
            Executable::Unprepared => Err(LifecycleError::Verification),
            Executable::Inputs(inputs) => match inputs.bundle {},
        }
    }
}
