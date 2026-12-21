#[path = "common/outbound_http.rs"]
mod common;

use bytes::Bytes;
use common::{deadline, services, Rig, Server};
use futures::FutureExt;
use hyper::body::Frame;
use isoplane_contracts::guest::result::{BodyChunk, FutureError, ResultRecord};
use isoplane_contracts::identity::InstanceId;

#[tokio::test]
async fn an_unread_response_holds_its_connection_permit_until_eof() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        // One GET (method and URL) fits, two exceed this instance's allowance.
        let mut rig = Rig::with_limits(
            svc.clone(),
            "tenant",
            InstanceId::fixture(1),
            256 * 1024,
            isoplane_contracts::config::Limits {
                instance_memory_max: 32,
                ..Default::default()
            },
        );
        let fetch = rig.fetch(&server);
        let exchange = server
            .requests
            .recv()
            .await
            .expect("the fetch must reach HTTP");
        let pending = rig.fetch(&server);
        assert!(
            matches!(
                rig.result::<isoplane_contracts::guest::result::FetchResponse>(pending)
                    .now_or_never(),
                Some(Err(FutureError::BufferLimit))
            ),
            "the bodyless request must remain charged until its send completes"
        );
        exchange
            .headers
            .send(())
            .expect("the fetch must await its headers");
        let response = rig.response(fetch).await;
        assert_eq!(
            svc.instance_connections(InstanceId::fixture(1)),
            1,
            "headers must not release a streaming response's permit"
        );
        let refused = rig.fetch(&server);
        assert!(
            matches!(
                rig.result::<isoplane_contracts::guest::result::FetchResponse>(refused)
                    .await,
                Err(FutureError::Denied(_))
            ),
            "the configured connection quota must include unread bodies"
        );
        exchange
            .frames
            .send(Ok(Frame::data(Bytes::from_static(b"retained"))))
            .expect("the response must accept bytes");
        drop(exchange.frames);
        let mut bytes = Vec::new();
        loop {
            let read = rig.read(response.body_handle, 3);
            let chunk: BodyChunk = rig
                .result(read)
                .await
                .expect("the body must remain readable");
            bytes.extend_from_slice(&chunk.data);
            if chunk.eof {
                break;
            }
        }
        assert_eq!(
            bytes, b"retained",
            "small reads must preserve the entire response"
        );
        assert_eq!(
            svc.instance_connections(InstanceId::fixture(1)),
            0,
            "EOF must release the connection permit"
        );
        let spent = rig.read(response.body_handle, 3);
        assert!(
            matches!(
                rig.result::<BodyChunk>(spent).await,
                Err(FutureError::NotFound)
            ),
            "EOF must retire its body handle"
        );
    })
    .await;
}

#[tokio::test]
async fn a_retained_http_body_cannot_be_read_by_another_tenant_or_instance() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let mut owner = Rig::new(svc.clone(), "tenant", InstanceId::fixture(1));
        let fetch = owner.fetch(&server);
        let exchange = server.requests.recv().await.expect("the owner must fetch");
        exchange
            .headers
            .send(())
            .expect("the owner must await headers");
        let response = owner.response(fetch).await;
        for (tenant, instance) in [
            ("intruder", InstanceId::fixture(1)),
            ("tenant", InstanceId::fixture(2)),
        ] {
            let mut intruder = Rig::new(svc.clone(), tenant, instance);
            let read = intruder.read(response.body_handle, 8);
            assert!(
                matches!(
                    intruder.result::<BodyChunk>(read).await,
                    Err(FutureError::NotFound)
                ),
                "a different owner must learn nothing from a guessed handle"
            );
        }
        exchange
            .frames
            .send(Ok(Frame::data(Bytes::from_static(b"private"))))
            .expect("the owner's body must remain open");
        drop(exchange.frames);
        let mut received = Vec::new();
        loop {
            let read = owner.read(response.body_handle, 0);
            let chunk: BodyChunk = owner
                .result(read)
                .await
                .expect("the owner must retain access");
            received.extend_from_slice(&chunk.data);
            if chunk.eof {
                break;
            }
        }
        assert_eq!(
            received, b"private",
            "denied readers must not consume the owner's bytes"
        );
    })
    .await;
}

#[tokio::test]
async fn reusing_an_instance_preserves_bodies_until_eof_without_reassigning_handles() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let mut rig = Rig::new(svc.clone(), "tenant", InstanceId::fixture(1));
        let fetch = rig.fetch(&server);
        let first = server
            .requests
            .recv()
            .await
            .expect("the first dispatch must fetch");
        first
            .headers
            .send(())
            .expect("the first dispatch must await headers");
        let old = rig.response(fetch).await.body_handle;
        rig.ctx.begin_dispatch(0, 1);
        assert_eq!(
            svc.instance_connections(InstanceId::fixture(1)),
            1,
            "request completion preserves the instance's unread body"
        );
        drop(first.frames);
        loop {
            let read = rig.read(old, 8);
            if rig
                .result::<BodyChunk>(read)
                .await
                .expect("retained body remains readable")
                .eof
            {
                break;
            }
        }
        assert_eq!(svc.instance_connections(InstanceId::fixture(1)), 0);
        let fetch = rig.fetch(&server);
        let second = server
            .requests
            .recv()
            .await
            .expect("the reused dispatch must fetch");
        second
            .headers
            .send(())
            .expect("the reused dispatch must await headers");
        let current = rig.response(fetch).await.body_handle;
        assert_ne!(
            current, old,
            "even repeated dispatch IDs must not recycle stale guest body handles"
        );
        let stale = rig.read(old, 8);
        assert!(
            matches!(
                rig.result::<BodyChunk>(stale).await,
                Err(FutureError::NotFound)
            ),
            "a stale handle must not read the next dispatch's response"
        );
    })
    .await;
}

#[tokio::test]
async fn a_body_transport_error_releases_its_connection_permit() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let mut rig = Rig::new(svc.clone(), "tenant", InstanceId::fixture(1));
        let fetch = rig.fetch(&server);
        let exchange = server
            .requests
            .recv()
            .await
            .expect("the dispatch must fetch");
        exchange
            .headers
            .send(())
            .expect("the dispatch must await headers");
        let handle = rig.response(fetch).await.body_handle;
        let read = rig.read(handle, 8);
        exchange
            .frames
            .send(Err(std::io::Error::other("fixture body failure")))
            .expect("the server must inject the transport failure");
        assert!(
            matches!(rig.result::<BodyChunk>(read).await, Err(FutureError::Io(_))),
            "a response transport failure must reach the reader"
        );
        assert_eq!(
            svc.instance_connections(InstanceId::fixture(1)),
            0,
            "a failed body must release its admission permit"
        );
    })
    .await;
}

#[tokio::test]
async fn completing_an_executor_dispatch_preserves_its_body_until_instance_discard() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let activator = std::sync::Arc::new(isoplane_harness::fakes::FakeActivator::named(
            isoplane_contracts::identity::Revision::new("outbound-end", "v1"),
            isoplane_harness::fakes::FakeBehaviour::program([
                isoplane_harness::fakes::Step::Fetch {
                    url: server.url(),
                    times: 1,
                },
            ]),
        ));
        let (executor, response) = common::executor(svc.clone(), activator.clone());
        let exchange = server
            .requests
            .recv()
            .await
            .expect("the ExecutionEngine dispatch must fetch");
        exchange
            .headers
            .send(())
            .expect("the dispatch must await its response");
        let result = common::completed(response).await;
        assert_eq!(
            result.status, 200,
            "the guest must complete after receiving headers"
        );
        assert_eq!(svc.instance_connections(result.instance), 1);
        let module = isoplane_sandbox::wasm_sandbox::testing::InstanceSource::module(&*activator).clone();
        while executor.idle_instances(&module) != Some(1) {
            tokio::task::yield_now().await;
        }
        common::register(&executor, activator);
        assert_eq!(
            svc.instance_connections(result.instance),
            0,
            "discarding the instance with its replaced registration must release the retained response's permit"
        );
        executor.shutdown_blocking();
    })
    .await;
}

#[tokio::test]
async fn a_discarded_slot_releases_its_body_while_its_context_remains_reachable() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let activator = std::sync::Arc::new(isoplane_harness::fakes::FakeActivator::named(
            isoplane_contracts::identity::Revision::new("outbound-discard", "v1"),
            isoplane_harness::fakes::FakeBehaviour::program([
                isoplane_harness::fakes::Step::Fetch {
                    url: server.url(),
                    times: 1,
                },
                isoplane_harness::fakes::Step::Park {
                    imports: vec![("clock_deadline_in", 600_000)],
                },
            ]),
        ));
        let (executor, _response) = common::executor(svc.clone(), activator.clone());
        let exchange = server
            .requests
            .recv()
            .await
            .expect("the ExecutionEngine must open a response body");
        exchange
            .headers
            .send(())
            .expect("the guest must await headers");
        while activator.wakes().is_empty() {
            tokio::task::yield_now().await;
        }
        let instance = executor.resident_ids()[0];
        assert_eq!(svc.instance_connections(instance), 1);
        let slot = executor
            .slot(instance)
            .expect("the body owner must be resident");
        slot.discard();
        assert_eq!(
            svc.instance_connections(instance),
            0,
            "a discarded slot cannot retain the outbound transport in its surviving context"
        );
        executor.shutdown_blocking();
    })
    .await;
}

#[tokio::test]
async fn a_pending_fetch_survives_handover_and_request_state_cleanup() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let mut rig = Rig::new(svc.clone(), "tenant", InstanceId::fixture(1));
        let fetch = rig.fetch(&server);
        let exchange = server
            .requests
            .recv()
            .await
            .expect("pending fetch reached peer");
        assert_eq!(
            rig.runtime
                .futures()
                .finish_retaining(rig.ctx.instance(), 1),
            1
        );
        assert!(!rig.runtime.futures().end_dispatch(rig.ctx.instance(), 1));
        rig.ctx.begin_dispatch(0, 1);
        exchange
            .headers
            .send(())
            .expect("handed-over fetch remains live");
        let ready = loop {
            if let Some(ready) = rig
                .runtime
                .futures()
                .take_background_ready(rig.ctx.instance())
            {
                break ready;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(ready.operation.number(), fetch);
        let ResultRecord::Ok(bytes) = ready.result else {
            panic!("fetch must succeed after handover")
        };
        let head: isoplane_contracts::guest::result::FetchResponse =
            postcard::from_bytes(&bytes).expect("response head");
        exchange
            .frames
            .send(Ok(Frame::data(Bytes::from_static(b"handed over"))))
            .expect("body remains open");
        drop(exchange.frames);
        let mut received = Vec::new();
        loop {
            let read = rig.read(head.body_handle, 32);
            let chunk = rig
                .result::<BodyChunk>(read)
                .await
                .expect("handed-over body");
            received.extend(chunk.data);
            if chunk.eof {
                break;
            }
        }
        assert_eq!(received, b"handed over");
        assert_eq!(svc.instance_connections(rig.ctx.instance()), 0);
    })
    .await;
}

#[tokio::test]
async fn discarding_undelivered_headers_disposes_the_unreachable_response() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let instance = InstanceId::fixture(1);
        let mut rig = Rig::new(svc.clone(), "tenant", instance);
        let fetch = rig.fetch(&server);
        let exchange = server
            .requests
            .recv()
            .await
            .expect("fetch reached the server");
        exchange.headers.send(()).expect("send headers");
        rig.wait_ready().await;
        assert_eq!(svc.instance_connections(instance), 1);
        assert!(rig.runtime.futures().cancel_owned(instance, fetch.into()));
        assert_eq!(
            svc.instance_connections(instance),
            0,
            "a discarded header result conveyed no right to the response"
        );
        assert!(!rig.ctx.test_platform().has_outbound_http());
    })
    .await;
}

#[tokio::test]
async fn oversized_undelivered_headers_do_not_leave_a_body_or_permit() {
    deadline(async {
        let mut server = Server::start().await;
        let svc = services(server.address);
        let instance = InstanceId::fixture(1);
        let mut rig = Rig::with_budget(svc.clone(), "tenant", instance, 1);
        let fetch = rig.fetch(&server);
        let exchange = server
            .requests
            .recv()
            .await
            .expect("fetch reached the server");
        exchange.headers.send(()).expect("send headers");
        assert!(matches!(
            rig.result::<isoplane_contracts::guest::result::FetchResponse>(fetch)
                .await,
            Err(FutureError::BufferLimit)
        ));
        assert_eq!(
            svc.instance_connections(instance),
            0,
            "the guest never received a usable handle"
        );
        assert!(!rig.ctx.test_platform().has_outbound_http());
    })
    .await;
}

#[tokio::test]
async fn a_body_accepts_only_one_read_until_delivery() {
    deadline(async {
        let mut server = Server::start().await;
        let mut rig = Rig::new(services(server.address), "tenant", InstanceId::fixture(1));
        let fetch = rig.fetch(&server);
        let exchange = server
            .requests
            .recv()
            .await
            .expect("fetch reached the server");
        exchange.headers.send(()).expect("send headers");
        let handle = rig.response(fetch).await.body_handle;
        exchange
            .frames
            .send(Ok(Frame::data(Bytes::from_static(b"ab"))))
            .expect("send data");
        let first = rig.read(handle, 1);
        rig.wait_ready().await;
        let concurrent = rig.read(handle, 1);
        assert_eq!(
            rig.result::<BodyChunk>(first)
                .await
                .expect("first read")
                .data,
            b"a"
        );
        assert!(
            matches!(
                rig.result::<BodyChunk>(concurrent).await,
                Err(FutureError::NotFound)
            ),
            "a ready result still owns the pending read until taken"
        );
        let after_delivery = rig.read(handle, 1);
        assert_eq!(
            rig.result::<BodyChunk>(after_delivery)
                .await
                .expect("next read")
                .data,
            b"b"
        );
    })
    .await;
}
