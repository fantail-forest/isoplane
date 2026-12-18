use super::*;
use crate::{
    configuration::{CommandInputs, ServerConfiguration},
    ingress_capacity::IngressCapacityPolicy,
    runtime_assembly::Bound,
};
use isoplane_local::catalog::{testing::DeploymentRecords, RecordError};
use std::{os::unix::fs::PermissionsExt, sync::Arc, time::Duration};
use tokio::io::AsyncWriteExt;

fn installation() -> (tempfile::TempDir, DeploymentRecords) {
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let records = DeploymentRecords::open(root.path()).unwrap();
    (root, records)
}

fn open(root: &tempfile::TempDir) -> anyhow::Result<Bound> {
    let mut config = CommandInputs::from_toml(include_str!("../../../tests/fixtures/node.toml"))?;
    config.data_dir = root.path().to_owned();
    config.host.execution = isoplane_harness::fakes::execution_config("supervised");
    let destinations = Arc::new(config.egress.clone());
    let verified = ServerConfiguration::validate(config)?;
    let limits = IngressCapacityPolicy::derive(&verified, None)?;
    RuntimeAssembly::assemble(
        verified,
        limits,
        destinations,
        Arc::new(crate::observation::LocalExecutionObserver::new(
            Default::default(),
        )?),
    )
}

async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

#[test]
fn busy_startup_does_not_acquire_daemon_ownership_or_replace_a_socket() {
    let (root, records) = installation();
    let _producer = records.deployment().unwrap();
    let socket = root.path().join("deploy.sock");
    let occupied = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    assert!(open(&root).is_err());
    assert!(!root.path().join("daemon.lock").exists());
    let _client = std::os::unix::net::UnixStream::connect(socket).unwrap();
    occupied.set_nonblocking(true).unwrap();
    occupied
        .accept()
        .expect("the incumbent socket retained the queued connection");
}

#[tokio::test]
async fn ready_handoff_releases_only_the_producer_and_signal_failure_still_joins_every_owner() {
    let (root, records) = installation();
    let mut bound = open(&root).unwrap();
    let runtime = &bound.runtime;
    let socket = bound.startup.control().unwrap();
    assert!(matches!(records.daemon(), Err(RecordError::Busy(_))));
    assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
    let restored = runtime.reconcile(&mut bound.startup).await.unwrap();
    assert_eq!(restored.restored, 0);
    assert!(matches!(records.deployment(), Err(RecordError::Busy(_))));
    let public = listener().await;
    let address = public.local_addr().unwrap();
    let listeners = runtime.listen(public, listener().await, socket, &mut bound.startup);
    let _producer = records
        .deployment()
        .expect("admission starts after the readiness barrier");
    let mut upload = tokio::net::TcpStream::connect(address).await.unwrap();
    upload
        .write_all(b"POST / HTTP/1.1\r\nHost: unfinished")
        .await
        .unwrap();
    let mut control = tokio::net::UnixStream::connect(root.path().join("deploy.sock"))
        .await
        .unwrap();
    control.write_all(&[0]).await.unwrap();

    let failed = async { Err(io::Error::from(io::ErrorKind::BrokenPipe)) };
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        runtime.supervise(listeners, failed),
    )
    .await
    .expect("incomplete HTTP and control inputs cannot delay stop")
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::BrokenPipe
    );
    let (first, second) = tokio::join!(runtime.shutdown(), runtime.shutdown());
    first.unwrap();
    second.unwrap();
    assert!(runtime.accepting.is_empty());
    assert!(matches!(records.daemon(), Err(RecordError::Busy(_))));
    drop(bound);
    assert!(!root.path().join("deploy.sock").exists());
    drop(records.daemon().unwrap());
}

#[tokio::test]
async fn losing_a_listener_is_fatal_both_on_return_and_on_panic() {
    for panic in [false, true] {
        let (root, _records) = installation();
        let mut bound = open(&root).unwrap();
        let runtime = &bound.runtime;
        let socket = bound.startup.control().unwrap();
        runtime.reconcile(&mut bound.startup).await.unwrap();
        let mut listeners = runtime.listen(
            listener().await,
            listener().await,
            socket,
            &mut bound.startup,
        );
        listeners.tasks.spawn(async move {
            assert!(!panic, "injected listener failure");
            Ok("unexpected return")
        });
        let error = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.supervise(listeners, std::future::pending()),
        )
        .await
        .expect("a lost listener must wake the supervisor")
        .unwrap_err();
        if panic {
            assert!(error
                .downcast_ref::<tokio::task::JoinError>()
                .unwrap()
                .is_panic());
        } else {
            assert!(error.to_string().contains("unexpected return"));
        }
        assert!(runtime.stop.is_cancelled());
        runtime.shutdown().await.unwrap();
    }
}
