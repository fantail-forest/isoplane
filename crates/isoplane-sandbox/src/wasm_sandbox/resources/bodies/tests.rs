use super::*;
use crate::wasm_sandbox::api::FetchError;
use crate::wasm_sandbox::resources::ResourceLimits;
use isoplane_contracts::guest::result::BodyChunk;
use std::sync::atomic::AtomicBool;

const OWNER: InstanceId = InstanceId::fixture(1);

fn table() -> GuestResourceTable {
    GuestResourceTable::new(
        OWNER,
        ResourceLimits {
            handles: ResourceCount(1),
        },
    )
}

struct GatedBody {
    gate: Arc<tokio::sync::Notify>,
    dropped: Arc<AtomicBool>,
}
impl Drop for GatedBody {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

#[async_trait::async_trait]
impl ResponseBody for GatedBody {
    async fn available(&mut self) -> Result<usize, FetchError> {
        self.gate.notified().await;
        Ok(4)
    }

    async fn read(&mut self, _: usize) -> Result<BodyChunk, FetchError> {
        Ok(BodyChunk {
            data: b"late".to_vec(),
            eof: true,
        })
    }
}

fn fixture() -> (Body, Arc<tokio::sync::Notify>, Arc<AtomicBool>) {
    let gate = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    (
        Box::new(GatedBody {
            gate: gate.clone(),
            dropped: dropped.clone(),
        }),
        gate,
        dropped,
    )
}

#[test]
fn exhausting_body_handles_cannot_wrap_into_a_previous_scope() {
    let next = AtomicU32::new(u32::MAX - 1);
    assert_eq!(allocate_handle(&next), Ok(BodyHandle(u32::MAX - 1)));
    assert_eq!(allocate_handle(&next), Err(ResourceError::Quota));
    assert_eq!(next.load(Ordering::Relaxed), u32::MAX);
}

#[test]
fn a_fetch_completing_after_its_scope_closed_drops_its_response() {
    let resources = table();
    let fetch = resources.reserve_body(OWNER).expect("start fetch");
    resources.revoke();
    let (body, _, dropped) = fixture();
    assert!(matches!(
        fetch.stage(body, false),
        Err(ResourceError::Closed)
    ));
    assert!(dropped.load(Ordering::Acquire));
    assert!(!resources.has_bodies());
}

#[tokio::test]
async fn a_read_completing_after_scope_closure_cannot_restore_its_body() {
    let resources = table();
    let fetch = resources.reserve_body(OWNER).expect("start fetch");
    let handle = fetch.handle();
    let (body, gate, dropped) = fixture();
    fetch.stage(body, false).expect("stage").delivered();
    let (read, mut body) = resources.read_body(OWNER, handle).expect("begin read");
    let pending = async move {
        let len = body.available().await.expect("body ready");
        let chunk = body.read(len).await.expect("read body");
        read.stage(body, chunk.eof)
    };
    tokio::pin!(pending);
    assert!(futures::poll!(&mut pending).is_pending());
    assert!(resources.has_bodies());
    resources.revoke();
    assert!(
        !dropped.load(Ordering::Acquire),
        "the outstanding read still holds the body"
    );
    gate.notify_one();
    assert!(matches!(pending.await, Err(ResourceError::Closed)));
    assert!(dropped.load(Ordering::Acquire));
    assert!(!resources.has_bodies());
}

#[test]
fn body_claims_share_the_instance_quota_and_never_enter_a_template() {
    let resources = table();
    let now = tokio::time::Instant::now();
    let before = resources.prepared(now).expect("fresh resources");
    assert!(matches!(
        resources.reserve_body(InstanceId::fixture(2)),
        Err(ResourceError::InvalidHandle)
    ));
    let fetch = resources.reserve_body(OWNER).expect("fetch");
    assert!(matches!(
        resources.reserve_body(OWNER),
        Err(ResourceError::Quota)
    ));
    assert!(resources
        .generation
        .lock()
        .insert(super::super::Resource::Network)
        .is_err());
    assert!(resources.prepared(now).is_err());
    assert!(resources.restore_prepared(&before, now).is_err());
    drop(fetch);
    assert!(!resources.has_bodies());
    assert!(
        resources.restore_prepared(&before, now).is_err(),
        "a used table cannot be restored"
    );
    resources
        .generation
        .lock()
        .insert(super::super::Resource::Network)
        .expect("fetch refunded");
    assert!(matches!(
        resources.reserve_body(OWNER),
        Err(ResourceError::Quota)
    ));
    resources.revoke();
    assert!(matches!(
        resources.reserve_body(OWNER),
        Err(ResourceError::Closed)
    ));
}

#[tokio::test]
async fn last_chunk_can_contain_bytes_and_releases_the_body_at_delivery() {
    let resources = table();
    let fetch = resources.reserve_body(OWNER).expect("start fetch");
    let handle = fetch.handle();
    let (body, _, dropped) = fixture();
    let mut headers = fetch.stage(body, false).expect("retain body");
    assert!(
        resources.read_body(OWNER, handle).is_err(),
        "undelivered handles stay invisible"
    );
    headers.delivered();
    assert!(resources.read_body(InstanceId::fixture(2), handle).is_err());
    let (read, mut body) = resources.read_body(OWNER, handle).expect("begin read");
    drop(headers);
    let chunk = body.read(4).await.expect("read body");
    assert!(chunk.eof);
    assert_eq!(chunk.data, b"late");
    let mut last = read.stage(body, chunk.eof).expect("stage read");
    assert!(resources.read_body(OWNER, handle).is_err());
    assert!(!dropped.load(Ordering::Acquire));
    last.delivered();
    assert!(dropped.load(Ordering::Acquire));
    assert!(!resources.has_bodies());
}

#[tokio::test]
async fn a_late_fetch_attachment_cannot_replace_a_read_on_the_same_body() {
    let resources = table();
    let fetch = resources.reserve_body(OWNER).expect("start fetch");
    let handle = fetch.handle();
    let original = fetch.attachment();
    let (body, _, _) = fixture();
    fetch.stage(body, false).expect("retain body").delivered();
    let (claim, _body) = resources.read_body(OWNER, handle).expect("begin read");
    let reader = tokio::spawn(std::future::pending::<()>());
    let late = tokio::spawn(std::future::pending::<()>());
    claim.attachment().attach(reader.abort_handle());
    original.attach(late.abort_handle());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        assert!(late.await.expect_err("stale attachment").is_cancelled());
        assert!(!reader.is_finished());
        resources.revoke();
        assert!(reader.await.expect_err("active read").is_cancelled());
    })
    .await
    .expect("revocation must cancel outstanding work");
}
