#[test]
fn preparation_uses_the_application_owner_and_execution_network_budgets() {
    let mut config = crate::config::NodeConfig::from_toml(
        r#"owner = "test-owner"
[egress]
deny_ranges = ["8.8.8.0/24"]
nat64_prefix = "64:ff9b::/96""#,
    )
    .expect("operator egress configuration");
    config.network.instance_pending_connections = 1;
    config.network.instance_open_connections = 2;
    config.host.execution.guest_resources.native_handles = 7;
    config.host.execution.buffered_future_bytes = 4096;
    let manifest: isoplane_contracts::config::AppManifest = toml::from_str(
            "name='app'\n[bindings]\nfetch_allowlist=['db.example:5432']\n[resource_limits]\npending_futures_per_dispatch=2",
        ).expect("application policy");
    let endpoint = "127.0.0.1:5432".parse().expect("local database endpoint");
    let policy = super::initialization_network(&config, &manifest, vec![endpoint]);
    assert_eq!(
        policy.tenant, "test-owner",
        "initialization must retain the established owner"
    );
    assert_eq!(
        policy.allowlist, manifest.bindings.fetch_allowlist,
        "application egress restrictions must also apply before capture"
    );
    assert_eq!(
        policy.destinations,
        isoplane_prepare::InitializationDestinations::Public {
            baseline: config.egress.clone(),
            exceptions: vec![endpoint]
        },
        "the explicit local database allowance must reach preparation"
    );
    assert_eq!(
        (
            policy.limits.instance_pending_connections,
            policy.limits.instance_open_connections
        ),
        (1, 2),
        "initialization must obey the host connection limits"
    );
    assert_eq!(
        policy.native_handles, 7,
        "initialization must obey the host native resource limit"
    );
    assert_eq!(
        policy.buffered_bytes, 4096,
        "initialization must obey the host buffering limit"
    );
    assert_eq!(
        policy.pending_futures, 2,
        "initialization must obey application resource overrides"
    );
}

#[test]
fn operator_profiling_configuration_reaches_the_engine() {
    let mut config = crate::config::NodeConfig::from_toml(r#"owner = "test-owner""#)
        .expect("a configuration naming only its owner");
    let trust = config.trust_bundle().expect("the bundled roots must load");
    assert!(
        !super::engine_config(&config, &trust)
            .expect("valid engine configuration")
            .perf_jitdump,
        "normal node operation must not write profiling artifacts"
    );
    config.engine = toml::from_str("perf_jitdump=true")
        .expect("operator profiling configuration must deserialize");
    assert!(
        super::engine_config(&config, &trust)
            .expect("valid engine configuration")
            .perf_jitdump,
        "an operator must be able to enable native guest symbols"
    );
}

#[test]
fn configured_engine_resource_limits_reach_the_execution_engine() {
    let mut config = crate::config::NodeConfig::from_toml(r#"owner = "test-owner""#)
        .expect("a configuration naming only its owner");
    config.engine = toml::from_str(
            "max_core_instance_size_bytes=8388608\ntable_elements=262144\nmax_tables_per_module=8\ncompiler_stack_bytes=16777216\nmax_wasm_stack_bytes=1048576\ntotal_tables=20",
        ).expect("operator engine limits must deserialize");
    let trust = config.trust_bundle().expect("the bundled roots must load");
    let engine = super::engine_config(&config, &trust).expect("platform files must be valid");
    assert_eq!(
        engine.total_tables,
        Some(20),
        "aggregate table slots must reach the engine"
    );
    assert_eq!(
        engine.max_wasm_stack_bytes,
        1 << 20,
        "guest stack limit must reach the engine"
    );
    assert_eq!(
        engine.max_core_instance_size_bytes,
        8 << 20,
        "node metadata limit must reach the engine"
    );
    assert_eq!(
        engine.table_elements, 262144,
        "node table size must reach the engine"
    );
    assert_eq!(
        engine.max_tables_per_module, 8,
        "node table count must reach the engine"
    );
    assert_eq!(
        engine.compiler_stack_bytes,
        16 << 20,
        "node compiler stack must reach the engine"
    );
}

impl super::NodeCells {
    /// Prepares raw `wasm` through this node's deployer and installs the
    /// publication as a restored selection is installed.
    pub(crate) async fn install_prepared(
        &self,
        config: &crate::config::NodeConfig,
        version: &str,
        manifest: &isoplane_contracts::config::AppManifest,
        wasm: &[u8],
    ) -> anyhow::Result<isoplane_contracts::identity::Revision> {
        let artifacts = super::NodeStoragePaths::under(&config.data_dir).artifacts;
        // SAFETY: the node owns this cache and writes it only through the compiler's atomic path.
        let cache = unsafe {
            isoplane_runtime_build::compilation_cache::CompilationCache::from_trusted_directory(
                artifacts,
            )
        }?;
        let provider = isoplane_prepare::LocalPreparation::with_cache(std::sync::Arc::new(cache))?;
        let cancellation = tokio_util::sync::CancellationToken::new();
        let context = crate::deploy::PreparationContext {
            network: super::initialization_network(config, manifest, Vec::new()),
            settings: isoplane_providers::application_secret_source::SettingsSnapshot::freeze(
                &config.owner,
                isoplane_contracts::identity::Revision::new(&manifest.name, version),
                Default::default(),
                vec![],
            )?,
            application_files: Default::default(),
            engine: &self.engine,
            provider: &provider,
            runtime: isoplane_contracts::identity::RuntimeVersion::RawWasm,
            occupancy_ms: isoplane_prepare::preinit::DEFAULT_INITIALIZATION_OCCUPANCY_MS,
            wall_ms: isoplane_prepare::preinit::DEFAULT_INITIALIZATION_WALL_MS,
            log_bytes: isoplane_prepare::preinit::DEFAULT_INITIALIZATION_LOG_BYTES,
            cancellation: &cancellation,
        };
        let prepared = self
            .deployer
            .prepare_application(
                manifest,
                wasm,
                &isoplane_providers::application_metadata_source::PreparationScope {
                    version: isoplane_contracts::identity::DeploymentId(version.to_owned()),
                    tenant: config.owner.clone(),
                },
                &context,
            )
            .await?;
        self.install_application(&config.owner, prepared.into_application().0)
            .await
    }
}
