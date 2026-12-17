use isoplane_local::artifacts::{ArtifactWriter, DeploymentReceipt};
use isoplane_providers::application_secret_source::{
    ApplicationSecretSource, HostGrant, SettingsSnapshot,
};
use std::path::Path;

use isoplane_contracts::config::AppManifest;
use isoplane_providers::application_metadata_source::PreparationScope;

mod baseline;

/// The file in a layered version's artifact directory naming its baseline.
const BASELINE_FILE: &str = "baseline";

/// Prepares immutable local artifacts without retaining deployment history.
pub struct Deployer {
    root: std::path::PathBuf,
    baselines: baseline::Baselines,
}

impl Deployer {
    /// Opens the private store populated by this host's preparation compiler.
    pub fn open(root: &Path) -> anyhow::Result<Self> {
        isoplane_local::protected::directory(root)?;
        Ok(Deployer {
            root: root.to_path_buf(),
            baselines: baseline::Baselines::default(),
        })
    }
}

/// Host-selected preparation provider and its explicit resource policy.
pub struct PreparationContext<'a> {
    /// Application outbound policy and host resource limits used during initialization.
    pub network: isoplane_prepare::InitializationNetwork,
    /// Owner-selected settings bound to this preparation.
    pub settings: SettingsSnapshot,
    /// Engine configuration and decoder used by the consuming cells.
    pub engine: &'a isoplane_sandbox::wasm_sandbox::WasmSandbox,
    /// Controlled local preparation compiler selected by host composition.
    pub provider: &'a dyn isoplane_prepare::Preparation,
    /// Runtime provenance established by the host, never inferred from guest metadata.
    pub runtime: isoplane_contracts::identity::RuntimeVersion,
    /// Immutable application content served within this template only.
    pub application_files: isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    /// Initialization occupancy budget.
    pub occupancy_ms: u32,
    /// Total initialization wall backstop, including waits.
    pub wall_ms: u32,
    /// Retained guest log bytes.
    pub log_bytes: usize,
    /// Cancellation of this owned preparation job.
    pub cancellation: &'a tokio_util::sync::CancellationToken,
}

/// How the daemon prepares a module of one runtime profile. Cargo can turn
/// `rust-guests` on in `isoplane-prepare` without turning it on here, so this
/// crate matches on its own enum and refuses in one place a profile it was
/// not built to prepare.
#[derive(Clone, Copy)]
enum Producer {
    /// An application package over an installed shared runtime.
    SharedRuntime,
    /// A module that carries its whole application.
    #[cfg(feature = "rust-guests")]
    SelfContained,
}

impl Producer {
    fn of(profile: &isoplane_contracts::identity::RuntimeVersion) -> anyhow::Result<Self> {
        match profile.shared_runtime_sdk_version() {
            Some(_) => Ok(Self::SharedRuntime),
            #[cfg(feature = "rust-guests")]
            None => Ok(Self::SelfContained),
            #[cfg(not(feature = "rust-guests"))]
            None => anyhow::bail!(
                "deployments must be prepared from an application package on an installed shared runtime"
            ),
        }
    }
}

/// A publication protected from collection until selected or discarded.
pub struct PreparedInstallation {
    /// The exact immutable output to select.
    pub receipt: DeploymentReceipt,
    pub(crate) lease: isoplane_local::artifacts::ArtifactLease,
    /// Actual initialization observations.
    pub initialized: isoplane_sandbox::wasm_sandbox::image::capture::PreparationStatistics,
    /// Measured producer stages.
    pub stages: Vec<crate::node::DeployStage>,
}

impl PreparedInstallation {
    #[cfg(any(test, feature = "test-util"))]
    /// Transfers artifact ownership and returns the producer observations separately.
    pub fn into_application(
        self,
    ) -> (
        isoplane_local::catalog::DeploymentPin,
        isoplane_sandbox::wasm_sandbox::image::capture::PreparationStatistics,
        Vec<crate::node::DeployStage>,
    ) {
        (
            isoplane_local::catalog::DeploymentPin::from_publication(self.receipt, self.lease),
            self.initialized,
            self.stages,
        )
    }
}

/// A published artifact directory, still owned until its caller keeps it.
struct Published {
    lock: isoplane_local::artifacts::ArtifactLease,
    publication: tempfile::TempDir,
    receipt: DeploymentReceipt,
    publication_ms: f64,
}

impl Deployer {
    pub(crate) async fn activation_grant(
        &self,
        owner: &str,
        receipt: &DeploymentReceipt,
    ) -> anyhow::Result<HostGrant> {
        let reference = receipt.template()?;
        let source =
            isoplane_local::settings::LocalSecretStore::installed(owner, &self.root, receipt)?;
        Ok(source.host_grant(&reference.revision, &reference).await?)
    }

    pub(crate) fn restore_prepared(
        &self,
        engine: &isoplane_sandbox::wasm_sandbox::WasmSandbox,
        receipt: &DeploymentReceipt,
    ) -> anyhow::Result<isoplane_sandbox::wasm_sandbox::TemplateImage> {
        let digest: [u8; 32] = hex::decode(&receipt.manifest_sha256)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("prepared manifest SHA256 must be 32 bytes"))?;
        let artifact = self.root.join(receipt.artifact_key.as_str());
        let runtime_profile = receipt.runtime_profile.digest()?;
        if let Some(name) = baseline::named_by(&artifact)? {
            let base = self.base(engine, &name, runtime_profile)?;
            // SAFETY: as below; the base is a published baseline this deployer never modifies.
            return Ok(unsafe {
                engine.restore_prepared_over(
                    &base,
                    &artifact.join("prepared"),
                    digest,
                    runtime_profile,
                    &[],
                )
            }?);
        }
        // SAFETY: this operator-owned root contains only controlled local compiler output
        // published by this deployer. Publication never modifies payloads, and the engine
        // contains a later storage fault.
        Ok(unsafe {
            engine.restore_prepared(&artifact.join("prepared"), digest, runtime_profile, &[])
        }?)
    }
    /// Publish an application without retaining deployment history.
    /// Initializes the installed platform runtime as a shared baseline and
    /// the application as a layer over it on Linux.
    pub async fn prepare_application(
        &self,
        manifest: &AppManifest,
        wasm: &[u8],
        options: &PreparationScope,
        context: &PreparationContext<'_>,
    ) -> anyhow::Result<PreparedInstallation> {
        let producer = Producer::of(&context.runtime)?;
        let (report, request, identity) = self
            .admit_request(manifest, wasm, options, context, producer)
            .await?;
        let (product, artifact, baseline): (_, _, Option<String>) = match producer {
            Producer::SharedRuntime => {
                anyhow::ensure!(
                    report.has_initialize()
                        && report.optional_exports.contains(
                            &isoplane_contracts::guest::imports::exports::INITIALIZE_RUNTIME
                        ),
                    "installed runtime needs runtime and application initialization exports"
                );
                let held = self.baseline(&request, context).await?;
                let product = context
                    .provider
                    .prepare_over(&held.published, &request, context.cancellation)
                    .await?;
                // SAFETY: only the host-selected provider supplies native output; the baseline remains owned.
                let artifact = unsafe {
                    context.engine.decode_builder_output_over(
                        &held.template,
                        product.prepared_bytes(),
                        identity,
                    )
                }?;
                (product, artifact, Some(held.name))
            }
            #[cfg(feature = "rust-guests")]
            Producer::SelfContained => {
                let product = context
                    .provider
                    .prepare(&request, context.cancellation)
                    .await?;
                // SAFETY: native output comes only from the selected trusted producer, never a bundle.
                let artifact = unsafe {
                    context
                        .engine
                        .decode_builder_output(product.prepared_bytes(), identity)
                }?;
                (product, artifact, None)
            }
        };
        let published = self
            .publish(&artifact, manifest, options, context, baseline.as_deref())
            .await?;
        let stages = vec![
            crate::node::DeployStage {
                name: "preinit".into(),
                ms: product.preinit_ms,
            },
            crate::node::DeployStage {
                name: "prepared_encoding".into(),
                ms: product.compile_ms,
            },
            crate::node::DeployStage {
                name: "publish".into(),
                ms: published.publication_ms,
            },
        ];
        let _path = published.publication.keep();
        Ok(PreparedInstallation {
            receipt: published.receipt,
            lease: published.lock,
            initialized: product.initialized,
            stages,
        })
    }

    /// Admits `wasm` and builds the request that prepares it.
    async fn admit_request<'a>(
        &self,
        manifest: &'a AppManifest,
        wasm: &'a [u8],
        opts: &PreparationScope,
        context: &PreparationContext<'_>,
        producer: Producer,
    ) -> anyhow::Result<(
        isoplane_sandbox::wasm_sandbox::admission::ValidationReport,
        isoplane_prepare::BuildRequest,
        isoplane_sandbox::wasm_sandbox::image::format::PreparedIdentity,
    )> {
        anyhow::ensure!(
            !opts.tenant.trim().is_empty() && context.network.tenant == opts.tenant,
            "preparation requires the established application owner"
        );
        let revision = isoplane_contracts::identity::Revision::new(&manifest.name, &opts.version.0);
        let grant = context.settings.authorize(&opts.tenant, &revision)?;
        anyhow::ensure!(
            matches!(&context.network.destinations,
                isoplane_prepare::InitializationDestinations::Public {exceptions,..}
                if exceptions.as_slice() == grant.destinations().as_ref()
            ),
            "daemon preparation requires the revision's public destination policy"
        );
        let admitted = match producer {
            Producer::SharedRuntime => {
                isoplane_sandbox::wasm_sandbox::admission::ModuleAdmission::shared_runtime(
                    manifest, wasm,
                )?
            }
            #[cfg(feature = "rust-guests")]
            Producer::SelfContained => {
                isoplane_sandbox::wasm_sandbox::admission::ModuleAdmission::self_contained(
                    manifest, wasm,
                )?
            }
        };
        let mut runtime_config = Vec::new();
        context
            .settings
            .configuration()
            .write_json(&mut runtime_config)?;
        let initialization = isoplane_prepare::Initialization {
            network: Some(context.network.clone()),
            runtime_config,
            occupancy_ms: context.occupancy_ms,
            wall_ms: context.wall_ms,
            log_bytes: context.log_bytes,
        };
        let request = isoplane_prepare::BuildRequest {
            guest_memory_bytes: manifest.guest_memory_bytes,
            validation_limits: manifest.validation_limits,
            application_files: context.application_files.clone(),
            engine: context.engine.configuration(),
            runtime: context.runtime.clone(),
            memory_limit: manifest.memory_limit(),
            initialization,
            module: isoplane_sandbox::wasm_sandbox::api::ModuleInput::new(wasm),
        };
        let identity = request.identity()?;
        Ok((admitted, request, identity))
    }

    /// Publishes `artifact` in a new artifact directory, naming the baseline
    /// it was prepared over, if any, and returns its selection receipt.
    async fn publish(
        &self,
        artifact: &isoplane_sandbox::wasm_sandbox::image::format::PreparedTemplate,
        manifest: &AppManifest,
        opts: &PreparationScope,
        context: &PreparationContext<'_>,
        baseline: Option<&str>,
    ) -> anyhow::Result<Published> {
        let (publication, publication_lock) = isoplane_local::catalog::new_publication(&self.root)?;
        if let Some(name) = baseline {
            isoplane_local::protected::write_new(
                &publication.path().join(BASELINE_FILE),
                name.as_bytes(),
            )?;
        }
        let directory = publication.path().join("prepared");
        let clock = std::time::Instant::now();
        artifact.publish(&directory)?;
        let mut receipt = DeploymentReceipt {
            version: opts.version.0.clone(),
            artifact_key: publication
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| anyhow::anyhow!("invalid generated artifact directory"))?
                .to_owned()
                .try_into()
                .map_err(anyhow::Error::msg)?,
            manifest_sha256: hex::encode(context.engine.prepared_manifest_sha256(&directory)?),
            settings_digest: String::new(),
            runtime_profile: context.runtime.clone(),
            manifest: manifest.clone(),
        };
        let writer = ArtifactWriter::new(publication.path(), &opts.tenant);
        writer.seal_settings(&mut receipt, &context.settings)?;
        std::fs::File::open(publication.path())?.sync_all()?;
        std::fs::File::open(&self.root)?.sync_all()?;
        let publication_ms = clock.elapsed().as_secs_f64() * 1000.0;
        Ok(Published {
            publication,
            lock: publication_lock,
            receipt,
            publication_ms,
        })
    }
}
