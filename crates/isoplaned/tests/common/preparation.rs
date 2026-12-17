use isoplane_contracts::config::AppManifest;
use isoplaned::node::Node;

#[allow(
    dead_code,
    reason = "shared fixture results are inspected by different integration binaries"
)]
pub struct Deployed {
    pub prepared: isoplane_local::artifacts::DeploymentReceipt,
    pub report: isoplane_contracts::lifecycle::PreparationReport,
}

#[derive(Clone)]
pub struct Guest {
    pub wasm: Vec<u8>,
    pub files: isoplane_sandbox::wasm_sandbox::GuestFileSystem,
    pub runtime: isoplane_contracts::identity::RuntimeVersion,
}

impl From<Vec<u8>> for Guest {
    fn from(wasm: Vec<u8>) -> Self {
        Self {
            wasm,
            files: Default::default(),
            runtime: isoplane_contracts::identity::RuntimeVersion::RawWasm,
        }
    }
}

impl From<&str> for Guest {
    fn from(name: &str) -> Self {
        let files = isoplane_fixtures::managed_probe(name)
            .into_iter()
            .map(|file| isoplane_sandbox::wasm_sandbox::GuestFile {
                path: file.path,
                bytes: file.bytes.into(),
                modified_ns: 0,
            })
            .collect();
        Self {
            wasm: isoplane_fixtures::mono_runtime(),
            runtime: isoplane_contracts::identity::RuntimeVersion::SharedRuntime {
                sdk_version: isoplane_fixtures::release_version(),
            },
            files: isoplane_sandbox::wasm_sandbox::GuestFileSystem::new(files)
                .expect("valid managed fixture files"),
        }
    }
}

impl From<&Vec<u8>> for Guest {
    fn from(wasm: &Vec<u8>) -> Self {
        Self::from(wasm.clone())
    }
}
impl From<&[u8]> for Guest {
    fn from(wasm: &[u8]) -> Self {
        Self::from(wasm.to_vec())
    }
}
impl From<&Guest> for Guest {
    fn from(guest: &Guest) -> Self {
        guest.clone()
    }
}

pub(crate) trait LocalDeployment {
    /// Deploys with no deployment settings.
    #[allow(
        dead_code,
        reason = "one integration binary deploys only with settings"
    )]
    async fn deploy_locally(
        &self,
        app: &str,
        version: &str,
        tenant: &str,
        manifest: AppManifest,
        guest: impl Into<Guest>,
    ) -> anyhow::Result<Deployed> {
        self.deploy_locally_with_settings(app, version, tenant, manifest, guest, Default::default())
            .await
    }

    async fn deploy_locally_with_settings(
        &self,
        app: &str,
        version: &str,
        tenant: &str,
        manifest: AppManifest,
        guest: impl Into<Guest>,
        settings: isoplane_providers::application_secret_source::GuestSettings,
    ) -> anyhow::Result<Deployed>;
}

impl Guest {
    pub fn package(self) -> isoplane_local::catalog::AdmittedPackage {
        isoplane_local::catalog::AdmittedPackage {
            runtime: self.runtime,
            module: isoplane_sandbox::wasm_sandbox::api::ModuleInput::new(&self.wasm),
            files: self.files,
        }
    }
}

/// Publishes the hosts `node` configures for `app` to its registered `version`.
pub fn route(node: &Node, app: &str, version: &str) {
    let hosts = &node
        .cfg
        .apps
        .iter()
        .find(|configured| configured.manifest.name == app)
        .expect("a routed application is configured")
        .hosts;
    node.routes
        .insert(
            node.execution
                .target(
                    &isoplane_contracts::identity::Revision::new(app, version),
                    isoplane_contracts::identity::CodeTier::Optimized,
                )
                .expect("registered fixture"),
            hosts,
        )
        .expect("fixture host routes");
}

impl LocalDeployment for Node {
    async fn deploy_locally_with_settings(
        &self,
        app: &str,
        version: &str,
        tenant: &str,
        mut manifest: AppManifest,
        guest: impl Into<Guest>,
        settings: isoplane_providers::application_secret_source::GuestSettings,
    ) -> anyhow::Result<Deployed> {
        manifest.name = app.to_string();
        let settings = isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
            tenant,
            isoplane_contracts::identity::Revision::new(app, version),
            settings,
            vec![],
        )?;
        let (installed, report) = self
            .prepare_fixture(&manifest, guest.into().package(), settings, None)
            .await?;
        let receipt = installed.receipt().clone();
        self.execution
            .install_application(tenant, installed)
            .await?;
        route(self, app, version);
        Ok(Deployed {
            prepared: receipt,
            report,
        })
    }
}
