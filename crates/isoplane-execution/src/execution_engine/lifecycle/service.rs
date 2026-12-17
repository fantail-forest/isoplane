//! The engine accepts only provider-scoped leases. Registration does not
//! change routing or durable state.
use super::*;
use isoplane_contracts::{
    identity::RuntimeVersion,
    lifecycle::{
        ApplicationLifecycle, DrainReport, PreparationReport, RegistrationSource, TemplateReference,
    },
};
use isoplane_providers::artifact_manager::{ArtifactError, Executable};

pub(super) fn read_error(error: ArtifactError) -> LifecycleError {
    match error {
        ArtifactError::Denied => LifecycleError::Denied,
        ArtifactError::Conflict => LifecycleError::Stale,
        ArtifactError::Incompatible => LifecycleError::Incompatible,
        ArtifactError::Missing | ArtifactError::Corrupt => LifecycleError::Verification,
        ArtifactError::Unavailable | ArtifactError::Storage => LifecycleError::Unavailable,
        ArtifactError::Unconfirmed => LifecycleError::Publication(
            isoplane_contracts::lifecycle::PublicationFailure::Unconfirmed,
        ),
    }
}

impl DeploymentLifecycle {
    fn reader(&self) -> Result<&ServingArtifacts, LifecycleError> {
        self.images.as_deref().ok_or(LifecycleError::Denied)
    }

    async fn ready(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Arc<ServingImage>, LifecycleError> {
        match self
            .reader()?
            .executable(revision, runtime)
            .await
            .map_err(read_error)?
        {
            Executable::Ready(lease) => {
                lease.verify(revision, runtime).map_err(read_error)?;
                if lease.image.module() != revision {
                    return Err(LifecycleError::Verification);
                }
                Ok(lease)
            }
            Executable::Unprepared => Err(LifecycleError::Verification),
            Executable::Inputs(inputs) => match inputs.bundle {},
        }
    }

    fn existing(
        &self,
        engine: &Arc<ExecutionEngine>,
        reference: &TemplateReference,
        candidate: bool,
    ) -> Result<Option<RevisionRegistration>, LifecycleError> {
        let modules = self.modules.read();
        let Some(current) = modules.get(&reference.revision) else {
            return Ok(None);
        };
        if current.candidate != candidate
            || &current.lease.reference != reference
            || current.closed.load(Ordering::Acquire)
            || current.first.rejected()
        {
            return Err(LifecycleError::Stale);
        }
        Ok(Some(current.handle(engine, false)))
    }
}

#[async_trait::async_trait]
impl ApplicationLifecycle for ExecutionEngine {
    /// On a serving host, preparation can only observe an already published
    /// image. It can never turn a miss into an initialization request.
    async fn prepare(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<PreparationReport, LifecycleError> {
        let start = Instant::now();
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        let lease = self.lifecycle.ready(revision, runtime).await?;
        Ok(PreparationReport {
            template: lease.reference.clone(),
            elapsed: start.elapsed(),
            occupied: None,
        })
    }

    async fn register(
        &self,
        revision: &Revision,
        template: TemplateReference,
        source: RegistrationSource,
    ) -> Result<RevisionRegistration, LifecycleError> {
        let lifecycle = &self.lifecycle;
        let reader = lifecycle.reader()?;
        let candidate = match source {
            RegistrationSource::Candidate => true,
            RegistrationSource::Selected(proof) => {
                reader
                    .verifier()
                    .ok_or(LifecycleError::Denied)?
                    .check(&proof, &template)?;
                false
            }
        };
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        if revision != &template.revision {
            return Err(LifecycleError::Stale);
        }
        let engine = self.handle.upgrade().ok_or(LifecycleError::Stopped)?;
        if let Some(pin) = lifecycle.existing(&engine, &template, candidate)? {
            return Ok(pin);
        }
        let lease = lifecycle.ready(revision, &template.runtime).await?;
        if lease.reference != template {
            return Err(LifecycleError::Stale);
        }
        // A concurrent lookup may have completed during verification. Only
        // one publisher can allocate an id or prefetch a private mapping.
        let _exclusive = lifecycle.register.lock();
        if self.shutdown.load(Ordering::Acquire) {
            return Err(LifecycleError::Stopped);
        }
        if let Some(pin) = lifecycle.existing(&engine, &template, candidate)? {
            return Ok(pin);
        }
        engine.admit_image(lease, candidate)
    }

    async fn check_ready(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<(), LifecycleError> {
        self.probe(generation, deadline).await
    }

    async fn drain(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<DrainReport, LifecycleError> {
        self.drain_generation(generation, deadline).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::scheduling::workers::worker_tests::{manifest, services};
    use crate::fakes::{execution_config, FakeActivator, FakeBehaviour};
    use isoplane_contracts::lifecycle::{SelectionAuthority, SelectionVerifier, TemplateScope};
    use isoplane_providers::application_secret_source::SettingsSnapshot;
    use std::sync::atomic::AtomicUsize;

    struct RacingReader {
        authority: SelectionAuthority,
        image: Arc<ServingImage>,
        overlap: tokio::sync::Barrier,
        reads: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ArtifactManager<Arc<dyn InstanceSource>> for RacingReader {
        fn verifier(&self) -> Option<SelectionVerifier> {
            Some(self.authority.verifier())
        }
        async fn executable(
            &self,
            revision: &Revision,
            _: &RuntimeVersion,
        ) -> Result<Executable<Arc<dyn InstanceSource>>, ArtifactError> {
            if revision != &self.image.reference.revision {
                return Ok(Executable::Unprepared);
            }
            if self.reads.fetch_add(1, Ordering::AcqRel) < 2 {
                self.overlap.wait().await;
            }
            Ok(Executable::Ready(self.image.clone()))
        }
    }

    #[tokio::test]
    async fn racing_registration_returns_one_decision_and_rejects_promotion_by_retry() {
        let revision = Revision::new("app", "one");
        let settings =
            SettingsSnapshot::freeze("owner", revision.clone(), Default::default(), vec![])
                .unwrap();
        let grant = settings.authorize("owner", &revision).unwrap();
        let mut image = ExecutionEngine::fixture_image(
            "owner",
            Arc::new(FakeActivator::named(
                revision.clone(),
                FakeBehaviour::done(),
            )),
            manifest("app"),
            grant,
        );
        let claimed = Arc::get_mut(&mut image).unwrap();
        claimed.reference.scope = TemplateScope::Installation;
        claimed.grant = settings
            .authorize_installed("owner", &claimed.reference)
            .unwrap();
        let template = image.reference.clone();
        let reader = Arc::new(RacingReader {
            image,
            authority: SelectionAuthority::issue(),
            overlap: tokio::sync::Barrier::new(2),
            reads: AtomicUsize::new(0),
        });
        let cfg = execution_config("registration");
        let engine = ExecutionEngine::assemble(
            cfg.clone(),
            services(),
            instances::test_capacity::TestCapacity::for_host(&cfg),
            Default::default(),
            Some(reader.clone()),
        )
        .unwrap();
        let other = SelectionAuthority::issue().selected(&template).unwrap();
        assert!(matches!(
            engine
                .register(
                    &revision,
                    template.clone(),
                    RegistrationSource::Selected(other)
                )
                .await,
            Err(LifecycleError::Denied)
        ));
        let proof = reader.authority.selected(&template).unwrap();
        let mut mismatch = template.clone();
        mismatch.manifest_sha256[0] ^= 1;
        let selected = RegistrationSource::Selected(proof);
        assert!(matches!(
            engine
                .register(&revision, mismatch.clone(), selected.clone())
                .await,
            Err(LifecycleError::Stale)
        ));
        assert_eq!(
            reader.reads.load(Ordering::Acquire),
            0,
            "checked proof after loading"
        );
        let candidate =
            || engine.register(&revision, template.clone(), RegistrationSource::Candidate);
        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(candidate(), candidate())
        })
        .await
        .expect("duplicate registration deadlocked");
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.id(), b.id());
        assert_ne!(a.can_decide(), b.can_decide());
        let (owner, copy) = if a.can_decide() { (a, b) } else { (b, a) };
        drop(copy);
        assert_eq!(candidate().await.unwrap().id(), owner.id());
        assert!(matches!(
            engine
                .register(&revision, mismatch, RegistrationSource::Candidate)
                .await,
            Err(LifecycleError::Stale)
        ));
        assert!(matches!(
            engine
                .register(&revision, template.clone(), selected.clone())
                .await,
            Err(LifecycleError::Stale)
        ));
        assert_eq!(
            reader.reads.load(Ordering::Acquire),
            2,
            "retry reloaded the deployment"
        );
        owner.retire();
        let ready = engine
            .register(&revision, template.clone(), selected)
            .await
            .unwrap();
        assert_ne!(owner.id(), ready.id());
        assert!(!ready.can_decide());
        assert!(matches!(candidate().await, Err(LifecycleError::Stale)));
        assert_eq!(
            engine
                .prepare(&revision, &template.runtime)
                .await
                .unwrap()
                .template,
            template
        );
        assert!(matches!(
            engine
                .prepare(&Revision::new("absent", "v2"), &template.runtime)
                .await,
            Err(LifecycleError::Verification)
        ));
        engine.shutdown_blocking();
        assert!(matches!(candidate().await, Err(LifecycleError::Stopped)));
    }
}
