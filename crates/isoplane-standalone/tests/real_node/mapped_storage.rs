use std::path::{Path, PathBuf};

use isoplane_test_support::{directories_under, mapped_backing};

use super::{config, get, guest_with_functions, serve, ResponseHead, StandaloneFixture};
use crate::common::manifest;
use crate::common::preparation::LocalDeployment;

/// A guest whose initializer runs, so preparation captures a layer mapped from its baseline.
fn initialized(body: &[u8]) -> Vec<u8> {
    guest_with_functions(
        &ResponseHead {
            status: 200,
            headers: vec![],
            body: body.to_vec(),
            streaming: false,
        },
        r#"(func (export "isoplane_initialize") (result i64)
            (i32.store (i32.const 64) (i32.const 123)) i64.const 0)"#,
        "",
    )
}

/// The published baseline of `deployed`, found under the node's data directory.
fn baseline(data: &Path, deployed: &crate::common::preparation::Deployed) -> PathBuf {
    let key =
        serde_json::to_value(&deployed.prepared.artifact_key).expect("encode the artifact key");
    let key = key.as_str().expect("an artifact key is a string");
    directories_under(data)
        .into_iter()
        .find(|path| path.file_name().is_some_and(|name| name == key))
        .map(|path| path.join("prepared").join("baseline.bin"))
        .expect("the deployment's artifact directory must exist under the node's data")
}

/// Deploys `name` as `acme`'s prepared application answering its own name.
async fn deploy(node: &StandaloneFixture, name: &str) -> crate::common::preparation::Deployed {
    node.deploy_locally(
        name,
        "v1",
        "acme",
        manifest(name),
        &initialized(name.as_bytes()),
    )
    .await
    .expect("deploy a prepared application")
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_storage_beneath_one_application_fails_only_its_requests() {
    let directory = crate::common::private_directory().expect("owned node files");
    let mut cfg = config(directory.path());
    let mut ledger = cfg.apps[0].clone();
    ledger.manifest.name = "ledger".into();
    ledger.hosts = vec!["ledger.isoplane.dev".into()].into();
    cfg.apps.push(ledger);
    let node = StandaloneFixture::build(cfg).expect("real node");
    let failed = baseline(directory.path(), &deploy(&node, "quotes").await);
    deploy(&node, "ledger").await;
    let rig = serve(node, directory).await;
    assert_eq!(
        get(rig.proxy, "quotes.isoplane.dev", "/").await.body,
        "quotes",
        "the application must serve while its storage is intact"
    );
    mapped_backing::truncate(&failed);
    let response = get(rig.proxy, "quotes.isoplane.dev", "/").await;
    assert_eq!(response.status, 500);
    assert!(response.body.is_empty());
    assert_eq!(
        get(rig.proxy, "ledger.isoplane.dev", "/").await.body,
        "ledger",
        "another application in the same process must keep serving"
    );
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_application_serves_again_once_its_failed_storage_reads_back() {
    let directory = crate::common::private_directory().expect("owned node files");
    let node = StandaloneFixture::build(config(directory.path())).expect("real node");
    let failed = baseline(directory.path(), &deploy(&node, "quotes").await);
    let original = std::fs::read(&failed).expect("read the published baseline");
    let rig = serve(node, directory).await;
    assert_eq!(
        get(rig.proxy, "quotes.isoplane.dev", "/").await.body,
        "quotes",
        "the application must serve while its storage is intact"
    );
    {
        let records = isoplane_local::catalog::testing::DeploymentRecords::open(
            &rig.node.settings().data_dir,
        )
        .unwrap();
        let producer = records.deployment().unwrap();
        let report = isoplane_local::catalog::testing::collect(&producer);
        assert!(report.scan_fault.is_none(), "{report:?}");
        assert_eq!(report.failed, 0);
        assert!(report.deferred > 0, "{report:?}");
    }
    assert!(
        failed.is_file(),
        "the activator pins its recovery pathname even without a selected record"
    );
    mapped_backing::truncate(&failed);
    let refused = get(rig.proxy, "quotes.isoplane.dev", "/").await;
    assert_eq!(refused.status, 500);
    assert!(refused.body.is_empty());
    let envelope = failed
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("runtime-settings.json");
    let settings = std::fs::read(&envelope).unwrap();
    std::fs::write(&envelope, b"{}").unwrap();
    mapped_backing::restore(&failed, &original);
    let refused = get(rig.proxy, "quotes.isoplane.dev", "/").await;
    assert_eq!(
        refused.status, 500,
        "a reload must verify the pinned settings envelope again"
    );
    assert!(refused.body.is_empty());
    assert_eq!(
        refused.headers[hyper::header::RETRY_AFTER],
        "1",
        "a failed acquisition must preserve the host retry hint even on a 500"
    );
    std::fs::write(&envelope, settings).unwrap();
    assert_eq!(
        get(rig.proxy, "quotes.isoplane.dev", "/").await.body,
        "quotes",
        "once its artifact verifies again, the application must serve without a node restart"
    );
    rig.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn first_restore_requires_the_registered_settings_even_with_a_healthy_image() {
    let directory = crate::common::private_directory().unwrap();
    let node = StandaloneFixture::build(config(directory.path())).unwrap();
    let deployment = deploy(&node, "quotes").await;
    let envelope = node
        .settings()
        .data_dir
        .join("registry")
        .join(deployment.prepared.artifact_key.as_str())
        .join("runtime-settings.json");
    let rig = serve(node, directory).await;
    // Registration and image readback are complete. Only the stored
    // settings are missing when the first request needs a new instance.
    std::fs::remove_file(envelope).unwrap();
    let response = get(rig.proxy, "quotes.isoplane.dev", "/").await;
    rig.shutdown().await;
    assert_eq!(response.status, 500);
    assert!(response.body.is_empty());
}
