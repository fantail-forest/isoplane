use super::*;
use isoplane_local::catalog::testing::DeploymentRecords;

struct Endpoint {
    listener: OperatorSocket,
    _binding: OperatorBinding,
    root: tempfile::TempDir,
}

impl Endpoint {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let daemon = DeploymentRecords::open(root.path())
            .unwrap()
            .daemon()
            .unwrap();
        let (owner, socket) = OperatorBinding::bind(daemon).unwrap();
        Self {
            listener: socket.attach().unwrap(),
            _binding: owner,
            root,
        }
    }
    async fn command(&self) -> Acknowledgement {
        let mut stream = self.listener.accept().await;
        assert_eq!(receive::<String>(&mut stream).await.unwrap(), "version-1");
        Acknowledgement(stream)
    }
    async fn exchange(&self, stop: &CancellationToken) -> Result<ActivationReply, ControlError> {
        let producer = DeploymentRecords::open(self.root.path())
            .unwrap()
            .deployment()
            .unwrap();
        exchange(producer.operator(), &frame(&"version-1").unwrap(), stop).await
    }
}

#[tokio::test]
async fn lost_acknowledgement_replays_one_identical_frame_on_a_fresh_connection() {
    let endpoint = Endpoint::new();
    let stop = CancellationToken::new();
    let server = async {
        drop(endpoint.command().await);
        let retry = endpoint.command().await;
        let reply = Ok(ActivationReply {
            pending: true,
            draining: Some("old".into()),
        });
        retry.send(reply).await.unwrap()
    };
    let (response, ()) = tokio::join!(endpoint.exchange(&stop), server);
    let reply = response.unwrap();
    assert!(reply.pending);
    assert_eq!(reply.draining.as_ref().map(|id| id.as_str()), Some("old"));
}

#[tokio::test]
async fn a_negative_reply_is_definitive() {
    let endpoint = Endpoint::new();
    let stop = CancellationToken::new();
    let server = async {
        let stream = endpoint.command().await;
        // Closing the address after the first accept makes an unintended
        // second connection fail immediately instead of hanging this test.
        fs::remove_file(endpoint.root.path().join("deploy.sock")).unwrap();
        stream.send(Err("bad receipt".into())).await.unwrap()
    };
    let (result, ()) = tokio::join!(endpoint.exchange(&stop), server);
    assert!(
        matches!(result,Err(ControlError::Rejected(super::super::ControlCause::Remote(reason))) if reason=="bad receipt")
    );
}

#[tokio::test]
async fn a_failed_reconnect_cannot_erase_the_first_handoff() {
    let endpoint = Endpoint::new();
    let stop = CancellationToken::new();
    let server = async {
        let stream = endpoint.command().await;
        fs::remove_file(endpoint.root.path().join("deploy.sock")).unwrap();
        drop(stream);
    };
    let (result, ()) = tokio::join!(endpoint.exchange(&stop), server);
    assert!(matches!(result, Err(ControlError::Unconfirmed(_))));
    assert!(matches!(
        endpoint.exchange(&stop).await,
        Err(ControlError::Unavailable(_))
    ));
}

#[tokio::test]
async fn cancellation_before_and_after_a_complete_frame_report_different_outcomes() {
    let endpoint = Endpoint::new();
    let stop = CancellationToken::new();
    let server = async {
        let _stream = endpoint.command().await;
        stop.cancel();
    };
    let (result, ()) = tokio::join!(endpoint.exchange(&stop), server);
    assert!(matches!(result, Err(ControlError::Unconfirmed(_))));
    assert!(matches!(
        endpoint.exchange(&stop).await,
        Err(ControlError::Shutdown)
    ));
}

#[tokio::test]
async fn framing_rejects_overflow_and_truncation_and_keeps_the_reply_shape() {
    let reply: Reply = Ok(ActivationReply {
        pending: false,
        draining: None,
    });
    assert_eq!(&frame(&reply).unwrap()[4..], br#"{"Ok":[false,null]}"#);
    let limit = u32::try_from(MAX_MESSAGE_BYTES).unwrap();
    let prefixes: [&[u8]; 5] = [
        &0u32.to_be_bytes(),
        &(limit + 1).to_be_bytes(),
        &u32::MAX.to_be_bytes(),
        &5u32.to_be_bytes(),
        &[0, 0, 0],
    ];
    for prefix in prefixes {
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        writer.write_all(prefix).await.unwrap();
        drop(writer);
        assert!(matches!(
            receive::<Activation>(&mut reader).await,
            Err(ControlError::InvalidFrame)
        ));
    }
}

#[tokio::test]
async fn daemon_cleanup_only_unlinks_the_socket_it_bound() {
    let endpoint = Endpoint::new();
    let path = endpoint.root.path().join("deploy.sock");
    fs::remove_file(&path).unwrap();
    let replacement = std::os::unix::net::UnixListener::bind(&path).unwrap();
    drop(endpoint._binding);
    assert!(path.exists());
    drop(replacement);
    fs::remove_file(&path).unwrap();
    fs::write(&path, b"regular file").unwrap();
    assert!(matches!(
        OperatorBinding::bind(
            DeploymentRecords::open(endpoint.root.path())
                .unwrap()
                .daemon()
                .unwrap()
        ),
        Err(ControlError::Bind(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), b"regular file");
}

#[test]
fn a_replaced_operator_directory_cannot_redirect_binding_or_remove_another_socket() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("data");
    let records = DeploymentRecords::open(&root).unwrap();
    let daemon = records.daemon().unwrap();
    fs::rename(&root, parent.path().join("original")).unwrap();
    let replacement = DeploymentRecords::open(&root).unwrap();
    let fresh = replacement.daemon().unwrap();
    let (binding, socket) = OperatorBinding::bind(fresh).unwrap();
    assert!(matches!(
        OperatorBinding::bind(daemon),
        Err(ControlError::Bind(_))
    ));
    let metadata = fs::symlink_metadata(root.join("deploy.sock")).unwrap();
    assert_eq!((metadata.dev(), metadata.ino()), binding.identity);
    drop((binding, socket));
}
