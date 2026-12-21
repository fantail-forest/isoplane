//! A serving reader can verify a published template. Creating one requires
//! separate authority to read immutable inputs and conditionally publish.
mod initialization;
use super::{
    state::artifacts::{read_error, read_executable, require_ready},
    ServingArtifacts, ServingImage,
};
use isoplane_contracts::{
    capacity::ExecutionCapacity,
    identity::{Revision, RuntimeVersion},
    lifecycle::{
        LifecycleError, PreparationFailure, PreparationPhase, PreparationReport, PreparationStages,
        PreparationWarning, PublicationCondition, PublicationFailure,
    },
};
use isoplane_providers::artifact_manager::{
    ArtifactError, ArtifactManager, Capture, Executable, PreparationInputs,
};
use isoplane_sandbox::wasm_sandbox::{
    ApplicationCapture, ApplicationPlan, CaptureError, ModuleProfile, ModulePurpose,
    NetworkAuthority, PreparationConnections, SandboxStartError, ServingTemplate,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Preparation can read authorized application inputs and publish a matching
/// verified capture. Serving needs only the read side of this contract.
pub type PreparationArtifacts =
    dyn ArtifactManager<Arc<ServingTemplate>, ApplicationPlan, ApplicationCapture>;
type Inputs = PreparationInputs<ApplicationPlan>;

// Every waiter receives the same result of the elected attempt. A retry
// can begin immediately, without replacing an earlier caller's evidence.
pub(super) type CaptureDiagnostic = Option<Arc<CaptureError>>;
pub(super) type PreparationResult =
    Result<PreparationReport, PreparationFailure<CaptureDiagnostic>>;

// The lifecycle can coordinate work by immutable condition. Only the
// elected preparation needs the bundle, settings and baseline.
pub(super) enum Lookup<Missing = PublicationCondition> {
    Ready(Box<PreparationReport>),
    Required(Box<Missing>),
}

pub(super) struct TemplatePreparation {
    images: Arc<PreparationArtifacts>,
    capacity: Arc<dyn ExecutionCapacity>,
    connections: Arc<PreparationConnections>,
}

// Keep the diagnostic on the elected attempt. Only the lifecycle classification
// crosses the ordinary control plane, including on a shared attempt.
fn preinit_failure(cause: &CaptureError) -> LifecycleError {
    match cause {
        CaptureError::Cancelled => LifecycleError::Stopped,
        CaptureError::Capacity(_)
        | CaptureError::Resolver(_)
        | CaptureError::Engine(SandboxStartError::Platform { .. }) => LifecycleError::Unavailable,
        CaptureError::Engine(SandboxStartError::Profile(_) | SandboxStartError::Interface(_))
        | CaptureError::Input(_) => LifecycleError::Incompatible,
        CaptureError::Verification(_)
        | CaptureError::RestoreMismatch(_)
        | CaptureError::Artifact(_)
        | CaptureError::Encoding(_)
        | CaptureError::StorageFault => LifecycleError::Verification,
        CaptureError::Deadline
        | CaptureError::Budget { .. }
        | CaptureError::NoWake
        | CaptureError::UnsupportedResource(_)
        | CaptureError::Initialization { .. }
        | CaptureError::InvalidRequest(_)
        | CaptureError::State(_)
        | CaptureError::Io(_)
        | CaptureError::ForbiddenCapability { .. }
        | CaptureError::Baseline(_) => LifecycleError::Initialization,
    }
}

fn verify(
    lease: Arc<ServingImage>,
    revision: &Revision,
    runtime: &RuntimeVersion,
    start: Instant,
) -> Result<PreparationReport, LifecycleError> {
    ServingTemplate::verify_for(&lease, revision, runtime).map_err(read_error)?;
    Ok(PreparationReport {
        template: lease.reference.clone(),
        elapsed: start.elapsed(),
        occupied: None,
        reused: true,
        compiled: false,
        stages: PreparationStages::default(),
        capabilities: Vec::new(),
        warnings: Vec::new(),
    })
}

fn validate(
    inputs: &Inputs,
    revision: &Revision,
    runtime: &RuntimeVersion,
) -> Result<(), LifecycleError> {
    let grant = inputs
        .settings
        .authorize(&inputs.owner, revision)
        .map_err(|_| LifecycleError::Denied)?;
    let plan = &inputs.bundle;
    let policy = &inputs.policy;
    let profile = &plan.bundle.runtime.policy;
    if policy.name != revision.app
        || profile
            != &ModuleProfile::for_application(runtime.clone(), policy, ModulePurpose::Application)
        || plan.base.baseline_hash().is_some() != runtime.shared_runtime_sdk_version().is_some()
    {
        return Err(LifecycleError::Incompatible);
    }
    if let Some(network) = &plan.bundle.network {
        let limits = policy.effective_limits();
        if network.tenant != inputs.owner
            || network.allowlist != policy.bindings.fetch_allowlist
            || network.open_connections > limits.instance_open_connections
            || network.pending_futures > limits.pending_futures_per_dispatch
            || matches!(&network.destinations,NetworkAuthority::Public{exceptions,..} if exceptions.as_slice()!=grant.destinations().as_ref())
        {
            return Err(LifecycleError::Denied);
        }
    }
    let bound = plan
        .condition(&inputs.settings, inputs.condition.record_version)
        .map_err(|_| LifecycleError::Verification)?;
    if bound != inputs.condition {
        return Err(LifecycleError::Stale);
    }
    Ok(())
}

impl TemplatePreparation {
    pub(super) fn new(
        images: Arc<PreparationArtifacts>,
        capacity: Arc<dyn ExecutionCapacity>,
        connections: Arc<PreparationConnections>,
    ) -> Self {
        Self {
            images,
            capacity,
            connections,
        }
    }

    /// Serving can check an existing publication but has no write capability,
    /// initialization capacity or private input type.
    pub(super) async fn read_ready(
        images: &ServingArtifacts,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<PreparationReport, LifecycleError> {
        let start = Instant::now();
        let image = read_executable(|| images.executable(revision, runtime)).await?;
        verify(require_ready(image)?, revision, runtime, start)
    }

    pub(super) async fn lookup(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
    ) -> Result<Lookup, LifecycleError> {
        match self.read(revision, runtime, None).await? {
            Lookup::Ready(report) => Ok(Lookup::Ready(report)),
            Lookup::Required(inputs) => Ok(Lookup::Required(Box::new(inputs.condition))),
        }
    }

    async fn read(
        &self,
        revision: &Revision,
        runtime: &RuntimeVersion,
        expected: Option<&PublicationCondition>,
    ) -> Result<Lookup<Inputs>, LifecycleError> {
        let start = Instant::now();
        match read_executable(|| self.images.executable(revision, runtime)).await? {
            Executable::Ready(lease) => {
                let epoch = lease.grant.epoch();
                let report = verify(lease, revision, runtime, start)?;
                if expected.is_some_and(|key| key.settings != epoch) {
                    return Err(LifecycleError::Stale);
                }
                Ok(Lookup::Ready(Box::new(report)))
            }
            Executable::Unprepared => Err(LifecycleError::Verification),
            Executable::Inputs(inputs) => {
                validate(&inputs, revision, runtime)?;
                if expected.is_some_and(|key| key != &inputs.condition) {
                    return Err(LifecycleError::Stale);
                }
                Ok(Lookup::Required(inputs))
            }
        }
    }

    /// The lifecycle owns election and publication cancellation. Only the
    /// elected task can cross from a private verified capture into a write.
    pub(super) async fn prepare(
        &self,
        expected: &PublicationCondition,
        cancellation: CancellationToken,
        begin_publication: impl FnOnce() -> bool,
    ) -> PreparationResult {
        let start = Instant::now();
        let revision = &expected.revision;
        let runtime = &expected.runtime;
        // Another attempt can commit between the initiating read and election.
        let current = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(LifecycleError::Stopped.into()),
            result = self.read(revision, runtime, Some(expected)) => result?,
        };
        let inputs = match current {
            Lookup::Ready(winner) => return Ok(*winner),
            Lookup::Required(inputs) => inputs,
        };
        let mut stages = PreparationStages::default();
        let preinit = Instant::now();
        let initialized = Self::initialize(
            self.capacity.clone(),
            self.connections.as_ref(),
            revision.clone(),
            inputs.bundle,
            inputs.settings.configuration().clone(),
            cancellation,
        )
        .await
        .map_err(|diagnostic| PreparationFailure {
            phase: PreparationPhase::Preinit,
            stages,
            cause: preinit_failure(&diagnostic),
            diagnostic: Some(Arc::new(diagnostic)),
        })?;
        stages.preinit_ms = Some(preinit.elapsed().as_secs_f64() * 1000.);
        let mut payload = initialized
            .encode()
            .await
            .map_err(|cause| PreparationFailure {
                phase: PreparationPhase::PreparedEncoding,
                stages,
                cause: LifecycleError::Verification,
                diagnostic: Some(Arc::new(cause)),
            })?;
        stages.preinit_ms = Some(payload.output().preinit_ms);
        stages.prepared_encoding_ms = Some(payload.output().compile_ms);
        let (capabilities, withheld) = payload.take_statistics();
        let compiled = payload.output().initialized.compiled;
        let mut warnings = Vec::new();
        if withheld {
            warnings.push(PreparationWarning::GuestOutputWithheld);
        }
        let occupied = Some(Duration::from_nanos(
            payload.output().initialized.preparation_occupancy_ns,
        ));
        let manifest = payload.output().manifest_sha256();
        let capture = Capture {
            revision: revision.clone(),
            runtime: runtime.clone(),
            payload,
        };
        let failed = |cause| PreparationFailure {
            phase: PreparationPhase::Publish,
            diagnostic: None,
            stages,
            cause,
        };
        if !begin_publication() {
            return Err(failed(LifecycleError::Stopped));
        }
        let started = Instant::now();
        let mut reused = false;
        let template = match self.images.publish(capture, expected.clone()).await {
            Ok(template)
                if &template.revision == revision
                    && &template.runtime == runtime
                    && template.manifest_sha256 == manifest =>
            {
                template
            }
            Ok(_) => return Err(failed(LifecycleError::Verification)),
            Err(ArtifactError::Storage) => {
                return Err(failed(LifecycleError::Publication(
                    PublicationFailure::Storage,
                )))
            }
            Err(ArtifactError::Conflict) => {
                // A competing initializer can produce different bytes for the
                // same inputs. Reuse its verified image without replaying work.
                match self
                    .read(revision, runtime, Some(expected))
                    .await
                    .map_err(failed)?
                {
                    Lookup::Ready(winner) => {
                        reused = true;
                        winner.template
                    }
                    Lookup::Required(_) => return Err(failed(LifecycleError::Stale)),
                }
            }
            Err(error) => return Err(failed(read_error(error))),
        };
        stages.publish_ms = Some(started.elapsed().as_secs_f64() * 1000.);
        Ok(PreparationReport {
            template,
            elapsed: start.elapsed(),
            occupied,
            reused,
            compiled,
            capabilities,
            warnings,
            stages,
        })
    }
}
