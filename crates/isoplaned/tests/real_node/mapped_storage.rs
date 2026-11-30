use std::path::{Path, PathBuf};

use isoplane_test_support::{directories_under, mapped_backing};

use super::{config, get, guest_with_functions, serve, Node, ResponseHead};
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
async fn deploy(node: &Node, name: &str) -> crate::common::preparation::Deployed {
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
    // The server and cell run on other threads. Isolate their log subscriber.
    let child = isoplane_test_support::ChildTest::new(
        "mapped_storage::failed_storage_beneath_one_application_fails_only_its_requests",
    );
    if child.child_value().is_none() {
        let output = isoplane_test_support::run_successfully(
            &mut child.command("capture"),
            "storage fault and its public response",
        );
        let logs = String::from_utf8(output.stderr).unwrap();
        assert!(
            logs.lines()
                .any(|line| line.contains("HTTP dispatch did not complete")
                    && line.contains("storage_fault")),
            "{logs}"
        );
        return;
    }
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let directory = crate::common::private_directory().expect("owned node files");
    let mut cfg = config(directory.path());
    let mut ledger = cfg.apps[0].clone();
    ledger.manifest.name = "ledger".into();
    ledger.hosts = vec!["ledger.isoplane.dev".into()];
    cfg.apps.push(ledger);
    let node = Node::build(cfg).expect("real node");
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
    let node = Node::build(config(directory.path())).expect("real node");
    let failed = baseline(directory.path(), &deploy(&node, "quotes").await);
    let original = std::fs::read(&failed).expect("read the published baseline");
    let rig = serve(node, directory).await;
    assert_eq!(
        get(rig.proxy, "quotes.isoplane.dev", "/").await.body,
        "quotes",
        "the application must serve while its storage is intact"
    );
    isoplaned::installed::InstalledApplications::open(&rig.node.cfg.data_dir)
        .unwrap()
        .collect()
        .unwrap();
    assert!(
        failed.is_file(),
        "the activator pins its recovery pathname even without a selected record"
    );
    mapped_backing::truncate(&failed);
    let refused = get(rig.proxy, "quotes.isoplane.dev", "/").await;
    assert_eq!(refused.status, 500);
    assert!(refused.body.is_empty());
    mapped_backing::restore(&failed, &original);
    assert_eq!(
        get(rig.proxy, "quotes.isoplane.dev", "/").await.body,
        "quotes",
        "once its artifact verifies again, the application must serve without a node restart"
    );
    rig.shutdown().await;
}
