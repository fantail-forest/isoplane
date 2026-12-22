use super::*;

#[test]
fn invalid_pressure_thresholds_are_refused_before_startup() {
    for (trigger, recovery) in [(10, 10), (20, 10), (0, 101)] {
        let mut cfg = CommandInputs::from_toml(r#"owner = "operator""#).unwrap();
        cfg.host.reclamation = ReclamationConfig {
            reclaim_below_percent: trigger,
            recover_above_percent: recovery,
        };
        assert!(
            matches!(
                ServerConfiguration::validate(cfg),
                Err(ConfigurationError::InvalidField(FieldViolation::Pressure))
            ),
            "thresholds must require increasing hysteresis within a percentage"
        );
    }
}

#[test]
fn ownership_must_be_explicit_and_nonempty() {
    assert!(CommandInputs::from_toml("").is_err());
    ServerConfiguration::validate(CommandInputs::from_toml(r#"owner = "operator""#).unwrap())
        .unwrap();
    assert!(matches!(
        ServerConfiguration::validate(CommandInputs::from_toml(r#"owner = " ""#).unwrap()),
        Err(ConfigurationError::InvalidField(FieldViolation::Owner))
    ));
}
#[test]
fn a_host_refuses_more_apps_than_its_deployment_capacity() {
    let cfg = CommandInputs::from_toml(
        r#"
owner = "operator"
max_applications = 0
[[apps]]
hosts = ["api.example"]
manifest = { name = "app" }
"#,
    )
    .unwrap();
    assert!(matches!(
        ServerConfiguration::validate(cfg),
        Err(ConfigurationError::InvalidField(
            FieldViolation::ApplicationCapacity {
                configured: 1,
                limit: 0
            }
        ))
    ));
}

#[test]
fn duplicate_normalized_hosts_fail_before_service_construction() {
    let config = CommandInputs::from_toml(
        r#"
owner = "operator"
[[apps]]
hosts = ["api.example"]
manifest = { name = "a" }
runtime_release = { name = "sdk", sdk_version = "1.2.3", public_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f" }
[[apps]]
hosts = ["API.example"]
manifest = { name = "b" }
"#,
    )
    .unwrap();
    assert!(matches!(
        ServerConfiguration::validate(config),
        Err(ConfigurationError::Conflict(_))
    ));
}

#[test]
fn a_later_route_conflict_cannot_hide_an_invalid_runtime_release() {
    let config = CommandInputs::from_toml(
        r#"
owner = "operator"
[[apps]]
manifest = { name = "first" }
hosts = ["api.example"]
runtime_release = { name = "sdk", sdk_version = "latest", public_key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f" }
[[apps]]
manifest = { name = "second" }
hosts = ["api.example"]
"#,
    )
    .unwrap();
    assert!(matches!(
        ServerConfiguration::validate(config),
        Err(ConfigurationError::InvalidField(FieldViolation::Preparation(reason)))
            if reason.contains("exact SDK version")
    ));
}

#[test]
fn printed_configuration_preserves_operational_budgets() {
    let mut config = CommandInputs::from_toml(
        r#"owner = "operator"
[host]
queue_depth_per_worker=3
[host.reclamation]
reclaim_below_percent=8
recover_above_percent=17
"#,
    )
    .unwrap();
    config.network.instance_open_connections = 9;
    config.host.buffered_future_bytes = 23;
    let restored = CommandInputs::from_toml(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(restored.host.queue_depth_per_worker, 3);
    assert_eq!(restored.network.instance_open_connections, 9);
    assert_eq!(restored.host.buffered_future_bytes, 23);
    assert_eq!(restored.host.reclamation.reclaim_below_percent, 8);
    assert_eq!(restored.host.reclamation.recover_above_percent, 17);
    assert!(matches!(
        CommandInputs::from_toml("owner='a'\n[host]\nmisspelled=4"),
        Err(ConfigurationError::Parse { line: 3 })
    ));
}

#[test]
fn inventory_access_distinguishes_missing_files_from_invalid_content() {
    let dir = tempfile::tempdir().unwrap();
    let mut raw = CommandInputs::from_toml("owner='operator'\n[preparation]").unwrap();
    raw.preparation.as_mut().unwrap().runtimes = Some(dir.path().to_owned());
    let config = ServerConfiguration::validate(raw).unwrap();
    assert!(matches!(
        ServerConfiguration::inventory(&config),
        Err(ConfigurationError::Read { .. })
    ));
    std::fs::write(dir.path().join(INVENTORY), br#"{"sdkVersions":[]}"#).unwrap();
    assert!(matches!(
        ServerConfiguration::inventory(&config),
        Err(ConfigurationError::InvalidInventory(_))
    ));
}

#[test]
fn static_validation_checks_overflow_before_loading_trust_files() {
    let mut config = CommandInputs::from_toml("owner='user'").unwrap();
    config.trust.bundle = Some("missing.pem".into());
    config.engine.guard_mib = u64::MAX;
    assert!(matches!(
        ServerConfiguration::validate(config.clone()),
        Err(ConfigurationError::InvalidField(
            FieldViolation::InvalidEngine(_)
        ))
    ));
    config.engine.guard_mib = 32;
    config.host.exec_threads = 2;
    config.host.queue_depth_per_worker = tokio::sync::Semaphore::MAX_PERMITS / 2 + 1;
    assert!(matches!(
        ServerConfiguration::validate(config.clone()),
        Err(ConfigurationError::InvalidField(
            FieldViolation::InvalidHost(
                isoplane_execution::execution_engine::InvalidExecutionConfig::QueueCapacity
            )
        ))
    ));
    config.host.queue_depth_per_worker = 64;
    config.admin.limits.max_connections =
        std::num::NonZeroUsize::new(tokio::sync::Semaphore::MAX_PERMITS + 1).unwrap();
    assert!(matches!(
        ServerConfiguration::validate(config),
        Err(ConfigurationError::InvalidField(
            FieldViolation::Diagnostics
        ))
    ));
}
