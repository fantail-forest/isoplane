use super::common;
use isoplane_standalone::testing::{CommandInputs, StandaloneFixture};
use std::net::SocketAddr;
use std::sync::Arc;

struct Serving {
    node: Arc<StandaloneFixture>,
    address: SocketAddr,
    admin: SocketAddr,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Serving {
    async fn start(config: CommandInputs) -> Self {
        let node = tokio::task::spawn_blocking(move || StandaloneFixture::build(config))
            .await
            .unwrap()
            .unwrap();
        node.restore_installed()
            .await
            .expect("restore every selected application before listening");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let diagnostics = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let admin = diagnostics.local_addr().unwrap();
        let task = node.start(listener, diagnostics).await.unwrap();
        Self {
            node,
            address,
            admin,
            task,
        }
    }
    async fn stop(self) {
        self.node.shutdown();
        self.task.await.unwrap().unwrap();
        self.node.wait_for_shutdown().await.unwrap();
        drop(self.node);
    }
}

fn config(directory: &std::path::Path) -> CommandInputs {
    let mut config = common::config(directory);
    let version = isoplane_fixtures::release_version();
    let runtimes = directory.join("runtimes");
    let release = runtimes.join(&version);
    std::fs::create_dir_all(&release).unwrap();
    let module = isoplane_fixtures::mono_runtime_module();
    std::fs::hard_link(&module, release.join("Isoplane.MonoRuntime.wasm")).unwrap();
    std::fs::copy(
        module.parent().unwrap().join("runtime.json"),
        release.join("runtime.json"),
    )
    .unwrap();
    std::fs::write(
        runtimes.join("inventory.json"),
        serde_json::to_vec(&serde_json::json!({"sdkVersions":[version]})).unwrap(),
    )
    .unwrap();
    config.preparation = Some(isoplane_standalone::testing::PreparationPolicy {
        runtimes: Some(runtimes),
        initialization_occupancy_ms: isoplane_contracts::capacity::InitializationLimits::default()
            .occupancy_ms,
        initialization_wall_ms: isoplane_contracts::capacity::InitializationLimits::default()
            .wall_ms,
        initialization_log_bytes: isoplane_contracts::capacity::InitializationLimits::default()
            .log_bytes,
    });
    let mut ledger = config.apps[0].clone();
    ledger.manifest.name = "ledger".into();
    ledger.hosts = vec!["ledger.example".into()].into();
    config.apps.push(ledger);
    config
}

fn selection_bytes(config: &CommandInputs, app: &str) -> Vec<u8> {
    std::fs::read(
        config
            .data_dir
            .join("selected")
            .join(format!("{}.json", blake3::hash(app.as_bytes()).to_hex())),
    )
    .unwrap_or_else(|error| panic!("reading selected application `{app}`: {error}"))
}
fn artifact(config: &CommandInputs, app: &str) -> std::path::PathBuf {
    let selected: serde_json::Value =
        serde_json::from_slice(&selection_bytes(config, app)).unwrap();
    config
        .data_dir
        .join("registry")
        .join(selected["receipt"]["artifactKey"].as_str().unwrap())
}

fn occupied_listeners_preserve_removed_applications(config: &CommandInputs, app: &str) {
    let selected = selection_bytes(config, app);
    let backing = artifact(config, app);
    for occupy_proxy in [true, false] {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut failed = config.clone();
        failed
            .apps
            .retain(|configured| configured.manifest.name != app);
        failed.proxy.listen = "127.0.0.1:0".parse().unwrap();
        failed.admin.listen = "127.0.0.1:0".parse().unwrap();
        if occupy_proxy {
            failed.proxy.listen = occupied.local_addr().unwrap();
        } else {
            failed.admin.listen = occupied.local_addr().unwrap();
        }
        let path = config.data_dir.join("occupied-listener.toml");
        std::fs::write(&path, toml::to_string(&failed).unwrap()).unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_isoplaned"))
            .args(["serve", "--config"])
            .arg(path)
            .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
            .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "startup must fail while its listener is occupied"
        );
        assert_eq!(
            selection_bytes(config, app),
            selected,
            "failed startup must preserve the removed application's selection"
        );
        assert!(
            backing.is_dir(),
            "failed startup must preserve the removed application's artifact"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_replacement_reuses_the_idle_versions_slot_in_a_full_engine() {
    let directory = common::private_directory().unwrap();
    let mut config = config(directory.path());
    config.engine.max_instances = 2;
    deploy_bundle(&config, "ledger", &isoplane_fixtures::mono_package("beta")).await;
    deploy_bundle(&config, "quotes", &isoplane_fixtures::mono_package("alpha")).await;
    let previous = selection_bytes(&config, "quotes");
    let running = Serving::start(config.clone()).await;
    let updated = deploy_bundle(&config, "quotes", &isoplane_fixtures::mono_package("beta")).await;
    assert!(updated.activation_pending);
    assert_eq!(selection_bytes(&config, "quotes"), previous);
    let response = common::get(running.address, "quotes.isoplane.dev", "/two").await;
    assert_eq!(response.status, 200);
    assert_ne!(selection_bytes(&config, "quotes"), previous);
    running.stop().await;
    let restarted = Serving::start(config).await;
    let response = common::get(restarted.address, "quotes.isoplane.dev", "/two").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&response.body).unwrap()["Path"],
        "/two"
    );
    restarted.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_activation_that_cannot_commit_restores_the_previous_hosts_and_version() {
    let directory = common::private_directory().unwrap();
    let mut config = config(directory.path());
    config.apps.truncate(1);
    deploy_bundle(&config, "quotes", &isoplane_fixtures::mono_package("alpha")).await;
    let previous = selection_bytes(&config, "quotes");
    let running = Serving::start(config.clone()).await;
    config.apps[0].hosts = vec!["candidate.example".into()].into();
    deploy_bundle(&config, "quotes", &isoplane_fixtures::mono_package("beta")).await;
    let selected = config.data_dir.join("selected");
    let saved = config.data_dir.join("saved");
    std::fs::rename(&selected, &saved).unwrap();
    let refused = common::get(running.address, "candidate.example", "/first").await;
    std::fs::rename(saved, selected).unwrap();
    assert_eq!(refused.status, 500);
    assert!(refused.body.is_empty());
    assert_eq!(selection_bytes(&config, "quotes"), previous);
    assert_eq!(
        common::get(running.address, "candidate.example", "/")
            .await
            .status,
        404
    );
    let fallback = common::get(running.address, "quotes.isoplane.dev", "/again").await;
    assert_eq!(fallback.status, 200);
    assert_eq!(fallback.body, "alpha:/again");
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_replacement_survives_restart_and_failed_preparation_preserves_live_state() {
    let directory = common::private_directory().unwrap();
    let mut config = config(directory.path());
    let source = directory.path().join("quotes.json");
    isoplane_local::catalog::testing::write_new(&source, br#"{"key":"captured-first"}"#).unwrap();
    config
        .application_settings
        .push(isoplane_local::settings::ApplicationSettings {
            application: "quotes".into(),
            configuration_file: Some(source.clone()),
            allowed_destinations: Vec::new(),
        });
    let cancellation = tokio_util::sync::CancellationToken::new();
    for (app, package) in [("quotes", "alpha"), ("ledger", "beta")] {
        let result = isoplane_standalone::testing::DeploymentProducer::deploy(
            isoplane_standalone::testing::DeployRequest {
                configuration: config.clone(),
                application: app,
                bundle: &isoplane_fixtures::mono_package(package),
                stop: &cancellation,
            },
        )
        .await
        .unwrap();
        assert!(result.restart_required);
    }
    let original = artifact(&config, "quotes");
    let ledger = selection_bytes(&config, "ledger");
    occupied_listeners_preserve_removed_applications(&config, "ledger");
    let mut incompatible = config.clone();
    incompatible.apps.pop();
    incompatible.apps[0].manifest.bindings.fetch_allowlist = Some(Vec::new().into());
    let failed = tokio::task::spawn_blocking(move || StandaloneFixture::build(incompatible))
        .await
        .unwrap()
        .unwrap();
    assert!(failed.restore_installed().await.is_err());
    failed.shutdown();
    failed.wait_for_shutdown().await.unwrap();
    tokio::task::spawn_blocking(move || drop(failed))
        .await
        .unwrap();
    assert_eq!(
        selection_bytes(&config, "ledger"),
        ledger,
        "failed startup cannot retire a sibling removed from that failed configuration"
    );
    std::fs::remove_file(&source).unwrap();
    let running = Serving::start(config.clone()).await;
    assert_eq!(
        common::get(running.address, "quotes.isoplane.dev", "/one")
            .await
            .body,
        "alpha:/one"
    );
    let beta = common::get(running.address, "ledger.example", "/two").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&beta.body).unwrap()["Path"],
        "/two"
    );
    assert_eq!(
        common::get(running.address, "unknown.example", "/")
            .await
            .status,
        404
    );

    let before = selection_bytes(&config, "quotes");
    let invalid = directory.path().join("invalid.tar");
    std::fs::write(&invalid, b"invalid bundle").unwrap();
    assert!(isoplane_standalone::testing::DeploymentProducer::deploy(
        isoplane_standalone::testing::DeployRequest {
            configuration: config.clone(),
            application: "quotes",
            bundle: &invalid,
            stop: &cancellation
        }
    )
    .await
    .is_err());
    assert_eq!(selection_bytes(&config, "quotes"), before);
    assert_eq!(
        common::get(running.address, "quotes.isoplane.dev", "/still")
            .await
            .body,
        "alpha:/still"
    );

    assert!(
        isoplane_standalone::testing::DeploymentProducer::deploy(
            isoplane_standalone::testing::DeployRequest {
                configuration: config.clone(),
                application: "quotes",
                bundle: &isoplane_fixtures::mono_package("beta"),
                stop: &cancellation
            }
        )
        .await
        .is_err(),
        "new preparation requires its selected private source"
    );
    assert_eq!(selection_bytes(&config, "quotes"), before);
    assert_eq!(
        common::get(running.address, "quotes.isoplane.dev", "/settings-missing")
            .await
            .body,
        "alpha:/settings-missing"
    );
    isoplane_local::catalog::testing::write_new(&source, br#"{"key":"captured-second"}"#).unwrap();
    let mut oversized = config.clone();
    oversized.apps[0].manifest.bindings.fetch_allowlist =
        Some(vec!["large.example:443".into(); 64 * 1024].into());
    let error = isoplane_standalone::testing::DeploymentProducer::deploy(
        isoplane_standalone::testing::DeployRequest {
            configuration: oversized,
            application: "quotes",
            bundle: &isoplane_fixtures::mono_package("beta"),
            stop: &cancellation,
        },
    )
    .await
    .expect_err("an oversized selection must not replace the active version");
    assert!(
        format!("{error:#}").contains("installed application record exceeds one MiB"),
        "{error:#}"
    );
    assert_eq!(selection_bytes(&config, "quotes"), before);
    assert_eq!(selection_bytes(&config, "ledger"), ledger);
    assert_eq!(
        common::get(running.address, "quotes.isoplane.dev", "/still-current")
            .await
            .body,
        "alpha:/still-current"
    );
    let mut conflicting = config.clone();
    conflicting.apps.retain(|app| app.manifest.name == "quotes");
    conflicting.apps[0].hosts = vec!["ledger.example".into()].into();
    assert!(
        isoplane_standalone::testing::DeploymentProducer::deploy(
            isoplane_standalone::testing::DeployRequest {
                configuration: conflicting,
                application: "quotes",
                bundle: &isoplane_fixtures::mono_package("beta"),
                stop: &cancellation
            }
        )
        .await
        .is_err(),
        "an app cannot claim a live sibling's host"
    );
    assert_eq!(selection_bytes(&config, "quotes"), before);
    assert_eq!(
        common::get(running.address, "quotes.isoplane.dev", "/original")
            .await
            .body,
        "alpha:/original"
    );

    let result = isoplane_standalone::testing::DeploymentProducer::deploy(
        isoplane_standalone::testing::DeployRequest {
            configuration: config.clone(),
            application: "quotes",
            bundle: &isoplane_fixtures::mono_package("beta"),
            stop: &cancellation,
        },
    )
    .await
    .unwrap();
    assert!(!result.restart_required);
    assert_eq!(selection_bytes(&config, "ledger"), ledger);
    let live = common::get(running.address, "quotes.isoplane.dev", "/live").await;
    assert_eq!(live.status, 200);
    let metrics = common::get(running.admin, "localhost", "/metrics").await;
    assert_eq!(
        super::metric_value(&metrics.body, "isoplane_proxy_route_generation"),
        Some(3.0),
        "two restored applications and one live replacement advance the generation"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&live.body).unwrap()["Path"],
        "/live"
    );
    std::fs::remove_file(&source).unwrap();
    running.stop().await;

    let restarted = Serving::start(config.clone()).await;
    let updated = common::get(restarted.address, "quotes.isoplane.dev", "/new").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&updated.body).unwrap()["Path"],
        "/new"
    );
    assert_eq!(selection_bytes(&config, "ledger"), ledger);
    assert!(
        !original.exists(),
        "unselected old backing is reclaimed after its execution owners end"
    );
    let sibling = common::get(restarted.address, "ledger.example", "/unchanged").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&sibling.body).unwrap()["Path"],
        "/unchanged"
    );
    restarted.stop().await;
}

#[derive(serde::Deserialize)]
struct Deployment {
    deployment: String,
    restart_required: bool,
    activation_pending: bool,
    draining: Option<String>,
}

async fn deploy_bundle(config: &CommandInputs, app: &str, bundle: &std::path::Path) -> Deployment {
    let path = config.data_dir.join("host.toml");
    std::fs::write(&path, toml::to_string(config).unwrap()).unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_isoplaned"))
        .args(["deploy", "--config"])
        .arg(path)
        .args(["--app", app, "--bundle"])
        .arg(bundle)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["app"], app);
    let initialization = &value["initialization"];
    assert!(initialization["preparation_occupancy_ns"].is_u64());
    assert!(initialization["compiled"].is_boolean());
    assert!(initialization["pal_calls"].is_array());
    assert_eq!(initialization["logs"], serde_json::json!([]));
    assert_eq!(value["reused"], false);
    let stages = value["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 3);
    for (stage, expected) in stages
        .iter()
        .zip(["preinit", "prepared_encoding", "publish"])
    {
        assert_eq!(stage["name"], expected);
        assert!(stage["ms"].as_f64().is_some_and(|ms| ms >= 0.0));
    }
    serde_json::from_value(value).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deploy_adds_an_app_and_drains_its_open_stream_across_a_live_update() {
    exercise_streaming_replacement(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_engine_returns_capacity_until_the_old_stream_finishes() {
    exercise_streaming_replacement(true).await;
}

async fn exercise_streaming_replacement(full: bool) {
    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;

    let directory = common::private_directory().unwrap();
    let mut config = config(directory.path());
    if full {
        config.engine.max_instances = 2;
        config.host.requests_per_instance = std::num::NonZeroU16::new(2).unwrap();
    }
    let quotes = config.apps.remove(0);
    let alpha = isoplane_fixtures::mono_package("alpha");
    deploy_bundle(&config, "ledger", &alpha).await;
    let running = Serving::start(config.clone()).await;
    assert_eq!(
        common::get(running.address, "quotes.isoplane.dev", "/")
            .await
            .status,
        404
    );

    let gate = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    config.apps.push(quotes);
    config
        .application_settings
        .push(isoplane_local::settings::ApplicationSettings {
            application: "quotes".into(),
            configuration_file: None,
            // TcpClient uses a dual-stack socket for the IPv4 gate.
            allowed_destinations: vec![
                SocketAddr::new(
                    std::net::Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(),
                    gate.local_addr().unwrap().port(),
                ),
                gate.local_addr().unwrap(),
            ],
        });
    let probe = isoplane_fixtures::managed_probe_bundle("isoplane_guest_aspnet");
    let first = deploy_bundle(&config, "quotes", &probe).await;
    assert!(!first.restart_required);
    assert_eq!(first.draining, None);

    let mut persistent = common::HttpConnection::connect(running.address).await;
    let request = |path: &'static str| {
        hyper::Request::builder()
            .uri(path)
            .header("Host", "quotes.isoplane.dev")
            .body(http_body_util::Full::new(bytes::Bytes::new()))
            .unwrap()
    };
    let previous = persistent.request(request("/")).await;
    assert_eq!(previous.status(), 200);
    assert_eq!(
        previous.into_body().collect().await.unwrap().to_bytes(),
        "Isoplane ASP.NET"
    );
    let old_artifact = artifact(&config, "quotes");
    tokio::time::timeout(std::time::Duration::from_secs(180), async {
        let mut client = super::streaming::first_chunk(running.address, &gate).await;
        assert_eq!(client.response.status(), 200);
        let (mut peer, _) = tokio::select! {
            result = gate.accept() => result.unwrap(),
            frame = client.response.body_mut().frame() => panic!("old stream ended before its gate: {frame:?}"),
        };
        // Three parked requests require both engine slots while leaving a fourth HTTP permit.
        let mut streams = Vec::new();
        if full {
            for _ in 0..2 {
                let client = super::streaming::first_chunk(running.address, &gate).await;
                let (peer, _) = gate.accept().await.unwrap();
                streams.push((client, peer));
            }
        }
        let updated = deploy_bundle(&config, "quotes", &alpha).await;
        assert!(!updated.restart_required);
        assert_eq!(updated.draining.as_ref(), Some(&first.deployment));
        if full {
            let refused = persistent.request(request("/new")).await;
            assert_eq!(refused.status(), 503);
            assert_eq!(refused.headers()[hyper::header::RETRY_AFTER], "1");
            assert!(refused.into_body().collect().await.unwrap().to_bytes().is_empty());
            assert_eq!(artifact(&config, "quotes"), old_artifact);
        } else {
            let next = persistent.request(request("/new")).await;
            assert_eq!(next.into_body().collect().await.unwrap().to_bytes(), "alpha:/new");
        }
        if !full {
            let sibling = common::get(running.address, "ledger.example", "/still").await;
            assert_eq!(sibling.body, "alpha:/still");
            assert_eq!(sibling.status, 200);
        }
        assert!(
            old_artifact.is_dir(),
            "the old stream retains its recovery files"
        );
        for (mut client, mut peer) in streams {
            peer.write_all(&[1]).await.unwrap();
            assert_eq!(client.response.body_mut().collect().await.unwrap().to_bytes(), "B");
        }
        peer.write_all(&[1]).await.unwrap();
        assert_eq!(
            client
                .response
                .body_mut()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
            "B"
        );
        if full {
            // The guest can finish writing its body before terminal cleanup returns the slot.
            loop {
                let next = persistent.request(request("/new")).await;
                let status = next.status();
                let body = next.into_body().collect().await.unwrap().to_bytes();
                if status == 200 {
                    assert_eq!(body, "alpha:/new");
                    break;
                }
                assert_eq!(status, 503);
                assert!(body.is_empty());
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }
    })
    .await
    .expect("a deploy must acknowledge cutover before the old stream ends");
    assert!(
        tokio::task::spawn_blocking(move || isoplane_test_support::wait_for(
            || !old_artifact.exists(),
            std::time::Duration::from_secs(10)
        ))
        .await
        .unwrap(),
        "drain completion must reclaim the old backing without another deploy"
    );
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_replay_checks_the_complete_selection_and_supersession_rolls_back_all_hosts() {
    use isoplane_local::catalog::{PublicationError, PublicationIntent, RouteStatus};
    let directory = common::private_directory().unwrap();
    let mut config = config(directory.path());
    config.apps.truncate(1);
    config.apps[0].hosts = vec!["first.test".into(), "old.test".into()].into();
    let initial = isoplane_fixtures::mono_package("alpha");
    let replacement = isoplane_fixtures::mono_package("beta");
    deploy_bundle(&config, "quotes", &initial).await;
    let original = selection_bytes(&config, "quotes");
    let selected: serde_json::Value = serde_json::from_slice(&original).unwrap();
    let mut intent = PublicationIntent {
        owner: config.owner.clone(),
        hosts: vec!["OLD.TEST".into(), "first.test".into()].into(),
        receipt: serde_json::from_value(selected["receipt"].clone()).unwrap(),
    };
    let running = Serving::start(config.clone()).await;
    let routes = running.node.routes();
    assert_eq!(
        routes.repeated(&intent),
        Ok(Some(RouteStatus {
            pending: false,
            draining: None
        }))
    );
    intent.hosts = vec!["OLD.TEST".into()].into();
    assert_eq!(routes.repeated(&intent), Err(PublicationError::Stale));
    intent.hosts = vec!["OLD.TEST".into(), "old.test".into()].into();
    assert_eq!(
        routes.repeated(&intent),
        Err(PublicationError::InvalidHosts)
    );
    intent.owner = "someone-else".into();
    assert_eq!(routes.repeated(&intent), Err(PublicationError::Denied));
    intent.owner = config.owner.clone();
    intent.hosts = config.apps[0].hosts.clone();
    let mut changed = selected["receipt"].clone();
    let mut policy = intent.receipt.policy().clone();
    policy.bindings.fetch_allowlist = Some(vec![].into());
    changed["manifest"] = serde_json::to_value(policy).unwrap();
    intent.receipt = serde_json::from_value(changed).unwrap();
    assert_eq!(routes.repeated(&intent), Err(PublicationError::Stale));

    // The first candidate has no clients. Replacing it must release the
    // decision waiter and transfer the original confirmed rollback set.
    config.apps[0].hosts = vec!["pending.test".into()].into();
    let pending = deploy_bundle(&config, "quotes", &replacement).await;
    assert!(pending.activation_pending);
    config.apps[0].hosts = vec!["last.test".into()].into();
    let last = deploy_bundle(&config, "quotes", &replacement).await;
    assert_ne!(last.deployment, pending.deployment);
    assert!(last.activation_pending);
    assert_eq!(
        common::get(running.address, "pending.test", "/")
            .await
            .status,
        404
    );
    let path = config.data_dir.join("selected");
    let saved = config.data_dir.join("saved");
    std::fs::rename(&path, &saved).unwrap();
    let failure = common::get(running.address, "last.test", "/").await;
    std::fs::rename(saved, path).unwrap();
    assert_eq!(failure.status, 500);
    assert_eq!(selection_bytes(&config, "quotes"), original);
    for host in ["first.test", "old.test"] {
        assert_eq!(
            common::get(running.address, host, "/after").await.body,
            "alpha:/after"
        );
    }
    for host in ["pending.test", "last.test"] {
        assert_eq!(
            common::get(running.address, host, "/after").await.status,
            404
        );
    }
    deploy_bundle(&config, "quotes", &replacement).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), running.stop())
        .await
        .expect("shutdown retained an unused candidate");
    assert_eq!(selection_bytes(&config, "quotes"), original);
}

#[cfg(feature = "offline-publication")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_release_serves_offline_and_live_deployments_without_a_signer_or_compiler() {
    use isoplane_local::catalog::testing::write_new;
    use isoplane_standalone::testing::RuntimeRelease;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let directory = common::private_directory().unwrap();
    let mut config = config(directory.path());
    config.apps.truncate(1);
    let key = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
    let signer = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
    let key_path = directory.path().join("offline.der");
    write_new(&key_path, key.as_ref()).unwrap();
    config.apps[0].runtime_release = Some(
        RuntimeRelease {
            name: "quotes-sdk".into(),
            sdk_version: isoplane_fixtures::release_version(),
            public_key: hex::encode(signer.public_key().as_ref()),
        }
        .into(),
    );
    let root = &config.data_dir;
    let path = root.join("release.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let publisher = || {
        let mut command =
            tokio::process::Command::new(env!("CARGO_BIN_EXE_isoplane-publish-runtime"));
        command
            .arg("--config")
            .arg(&path)
            .args(["--app", "quotes", "--signing-key"])
            .arg(&key_path);
        command
    };
    let local = root.join("artifacts");
    let offline = root.join("runtime-compiler");
    std::fs::rename(&local, &offline).unwrap();
    let output = publisher().output().await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let published = String::from_utf8(output.stdout).unwrap();
    assert_eq!(hex::decode(published.trim()).unwrap().len(), 32);
    // A new invocation must reopen and verify the same published output.
    // Reinitializing the interpreter can produce a different image.
    std::fs::rename(&offline, root.join("offline-disabled")).unwrap();
    let again = publisher().output().await.unwrap();
    assert!(!offline.exists(), "a retry recreated the compiler cache");
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    assert_eq!(again.stdout, published.as_bytes());
    std::fs::remove_file(key_path).unwrap();
    std::fs::write(&local, b"local compiler disabled").unwrap();

    deploy_bundle(&config, "quotes", &isoplane_fixtures::mono_package("alpha")).await;
    let before = selection_bytes(&config, "quotes");
    let running = Serving::start(config.clone()).await;
    let response = common::get(running.address, "quotes.isoplane.dev", "/one").await;
    assert_eq!(response.status, 200);
    let updated = deploy_bundle(&config, "quotes", &isoplane_fixtures::mono_package("beta")).await;
    assert!(updated.activation_pending);
    let response = common::get(running.address, "quotes.isoplane.dev", "/two").await;
    assert_eq!(response.status, 200);
    assert_ne!(selection_bytes(&config, "quotes"), before);
    running.stop().await;
    let restarted = Serving::start(config.clone()).await;
    let response = common::get(restarted.address, "quotes.isoplane.dev", "/restarted").await;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&response.body).unwrap()["Path"],
        "/restarted"
    );
    restarted.stop().await;
    assert_eq!(std::fs::read(local).unwrap(), b"local compiler disabled");
    assert!(!offline.exists());

    let prior = selection_bytes(&config, "quotes");
    let release = std::fs::read_dir(root.join("registry"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .find(|entry| entry.file_name().to_string_lossy().starts_with("release-"))
        .unwrap();
    let binding = release.path().join("release.bin");
    let mut bytes = std::fs::read(&binding).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(binding, bytes).unwrap();
    let changed = config.clone();
    let refused = tokio::task::spawn_blocking(move || StandaloneFixture::build(changed))
        .await
        .unwrap()
        .unwrap();
    assert!(refused.restore_installed().await.is_err());
    assert_eq!(selection_bytes(&config, "quotes"), prior);
    refused.shutdown();
    refused.wait_for_shutdown().await.unwrap();
}
