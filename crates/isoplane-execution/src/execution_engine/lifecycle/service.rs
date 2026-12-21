//! The engine accepts only provider-scoped leases. Registration does not
//! change routing or durable state.
use std::{sync::Arc, time::Instant};

use isoplane_contracts::{
    identity::{RegistrationId, Revision, RuntimeVersion},
    lifecycle::{
        DrainReport, LifecycleError, PreparationFailure, PreparationReport, RegistrationSource,
        RevisionRegistration, TemplateReference,
    },
};

use super::{DeploymentLifecycle, RegistrationMode};
use crate::execution_engine::preparation::TemplatePreparation;
use isoplane_providers::artifact_manager::ExecutableRead;

#[cfg(test)]
use std::{sync::atomic::Ordering, time::Duration};

#[cfg(test)]
use isoplane_contracts::identity::CodeTier;
#[cfg(test)]
use isoplane_sandbox::wasm_sandbox::ServingTemplate;

#[cfg(test)]
use crate::execution_engine::{
    instances, state::artifacts::ServingImage, EngineSource, ExecutionEngine,
};
impl DeploymentLifecycle {
    /// A serving engine verifies the installed image. Only the producer
    /// lifecycle can perform an initialization on a miss.
    pub(in crate::execution_engine) async fn prepare(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<PreparationReport, PreparationFailure> {
        let images = self.scope.source.reader().ok_or(LifecycleError::Denied)?;
        self.ensure_running()?;
        let report = TemplatePreparation::read_ready(images.as_ref(), revision, runtime).await;
        self.while_running(report).map_err(Into::into)
    }

    fn existing(
        self: &Arc<Self>,
        reference: &TemplateReference,
        mode: RegistrationMode,
    ) -> Result<Option<RevisionRegistration>, LifecycleError> {
        let registrations = self.scope.current.read();
        let Some(current) = registrations.get(&reference.revision) else {
            return Ok(None);
        };
        let role = current.first.observe(mode)?;
        if current.generation.template() != reference || current.is_closed() {
            return Err(LifecycleError::Stale);
        }
        Ok(Some(current.handle(self, role)))
    }
}

impl DeploymentLifecycle {
    pub(in crate::execution_engine) async fn register(
        self: &Arc<Self>,
        revision: &Revision,
        template: TemplateReference,
        source: RegistrationSource,
    ) -> Result<RevisionRegistration, LifecycleError> {
        let images = self.scope.source.reader().ok_or(LifecycleError::Denied)?;
        let mode = self.while_running(match source {
            RegistrationSource::Candidate => Ok(RegistrationMode::Candidate),
            RegistrationSource::Selected(proof) => self
                .scope
                .selection
                .as_ref()
                .ok_or(LifecycleError::Denied)?
                .check(&proof, &template)
                .map(|()| RegistrationMode::Selected),
        })?;
        if revision != &template.revision {
            return Err(LifecycleError::Stale);
        }
        if let Some(pin) = self.existing(&template, mode)? {
            return Ok(pin);
        }
        let read = ExecutableRead::bind(images.as_ref(), &template);
        let generation = self.scope.instances.executable(read).await;
        // A concurrent lookup may have completed during verification. Only
        // one publisher can allocate an id or prefetch a private mapping.
        let _exclusive = self.scope.register.lock();
        let generation = self.while_running(generation)?;
        if let Some(pin) = self.existing(&template, mode)? {
            return Ok(pin);
        }
        self.publish_generation(generation, mode)
    }

    pub(in crate::execution_engine) async fn check_ready(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<(), LifecycleError> {
        if self.scope.source.debug_only() {
            return Err(LifecycleError::Denied);
        }
        self.ensure_running()?;
        let entry = self.generation(generation).ok_or(LifecycleError::Stale)?;
        self.scope.instances.check_ready(&entry, deadline).await
    }

    pub(in crate::execution_engine) async fn drain(
        &self,
        generation: &RegistrationId,
        deadline: Instant,
    ) -> Result<DrainReport, LifecycleError> {
        self.ensure_running()?;
        let Some(entry) = self.generation(generation) else {
            return Ok(DrainReport::default());
        };
        self.retire_generation(&entry);
        self.scope.instances.drain(&entry, deadline).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_engine::fixtures::{manifest, services};
    use crate::fakes::{execution_config, FakeActivator, FakeBehaviour};
    use isoplane_contracts::lifecycle::ApplicationLifecycle;
    use isoplane_contracts::lifecycle::{SelectionAuthority, SelectionVerifier, TemplateScope};
    use isoplane_providers::application_secret_source::SettingsSnapshot;
    use isoplane_providers::artifact_manager::{ArtifactError, ArtifactManager, Executable};
    use std::sync::atomic::AtomicUsize;

    struct RacingReader {
        authority: SelectionAuthority,
        image: Arc<ServingImage>,
        overlap: tokio::sync::Barrier,
        reads: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ArtifactManager<Arc<ServingTemplate>> for RacingReader {
        fn verifier(&self) -> Option<SelectionVerifier> {
            Some(self.authority.verifier())
        }
        async fn executable(
            &self,
            revision: &Revision,
            _: &RuntimeVersion,
        ) -> Result<Executable<Arc<ServingTemplate>>, ArtifactError> {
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
        let template = TemplateReference {
            revision: revision.clone(),
            runtime: RuntimeVersion::SharedRuntime {
                sdk_version: "fixture".into(),
            },
            manifest_sha256: [0; 32],
            settings: settings.epoch().session_digest(),
            scope: TemplateScope::Installation,
        };
        let image = Arc::new(ServingTemplate::fixture(
            isoplane_providers::artifact_manager::TemplateLease {
                reference: template.clone(),
                owner: "owner".into(),
                policy: manifest("app"),
                grant: settings.authorize_installed("owner", &template).unwrap(),
                tier: CodeTier::Fast,
                image: Arc::new(FakeActivator::named(
                    revision.clone(),
                    FakeBehaviour::done(),
                )),
            },
        ));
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
            EngineSource::Registered(reader.clone()),
        )
        .unwrap();
        let other =
            RegistrationSource::Selected(SelectionAuthority::issue().selected(&template).unwrap());
        let unrelated = || engine.register(&revision, template.clone(), other.clone());
        assert!(matches!(unrelated().await, Err(LifecycleError::Denied)));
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
                .register(&revision, mismatch.clone(), RegistrationSource::Candidate)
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
            .register(&revision, template.clone(), selected.clone())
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
                .await
                .map_err(|failure| failure.cause),
            Err(LifecycleError::Verification)
        ));
        let expired = owner.id();
        drop(owner);
        engine.shutdown_blocking();
        assert!(matches!(candidate().await, Err(LifecycleError::Stopped)));
        assert!(matches!(unrelated().await, Err(LifecycleError::Denied)));
        assert_eq!(
            [
                engine.register(&revision, mismatch, selected).await.err(),
                engine.check_ready(&expired, Instant::now()).await.err(),
                engine.drain(&expired, Instant::now()).await.err(),
            ],
            [Some(LifecycleError::Stopped); 3],
        );
    }
}
