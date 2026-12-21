#[cfg(test)]
mod tests {
    use isoplane_contracts::guest::result::ResultRecord;
    use std::sync::Arc;
    #[tokio::test]
    async fn abandoned_reads_preserve_the_source_and_undelivered_bytes() {
        use crate::execution_engine::operations::PendingOperations;
        use isoplane_sandbox::wasm_sandbox::testing::UploadReader;
        use std::collections::VecDeque;
        struct Chunks(VecDeque<Vec<u8>>);
        #[async_trait::async_trait]
        impl isoplane_contracts::streams::BodyReader for Chunks {
            async fn read(
                &mut self,
            ) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
                Ok(self.0.pop_front())
            }
        }

        use isoplane_contracts::guest::result::ResultRecord;
        let scope = UploadReader::new(isoplane_contracts::streams::Upload::new(
            true,
            Some(Box::new(Chunks(VecDeque::from([b"ABCD".to_vec()])))),
        ));
        drop(scope.begin_read().expect("first reader"));
        assert!(scope.can_have_body().unwrap());
        for byte_limit in [1, 8] {
            let table = PendingOperations::new(byte_limit);
            let owner = isoplane_contracts::identity::InstanceId::fixture(1);
            let future = table
                .alloc(owner, 1, "req_body_read", 1)
                .expect("allocation");
            let mut read = scope.begin_read().expect("retry reader");
            read.available(2).await.expect("input");
            let bytes = read.consume(2).expect("read");
            assert_eq!(bytes, b"AB");
            table.complete_with_delivery(future, ResultRecord::Ok(bytes), Some(Box::new(read)));
            assert!(table.cancel_owned(owner, future.into()));
        }
        let mut retry = scope.begin_read().expect("retry");
        retry.available(4).await.expect("input");
        assert_eq!(retry.consume(4).unwrap(), b"ABCD");
    }

    use super::super::tests::{call, ctx};
    use isoplane_contracts::guest::invocation::ResponseHead;
    use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;

    #[test]
    fn requester_loss_visible_at_slice_entry_precedes_response_quota_and_decode() {
        let mut context = ctx();
        Arc::get_mut(&mut context)
            .expect("new context")
            .configure_resources(isoplane_sandbox::wasm_sandbox::GuestResourceLimits {
                response_handles: 0,
                ..Default::default()
            });
        let scope = context.start_dispatch(1, 1);
        let transport = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1024);
        scope.attach_reply(transport.clone());
        transport.cancel();
        assert!(scope.request_cancellation());

        let mut bindings = context.bindings();
        bindings.begin_slice();
        assert_eq!(bindings.call_sync(call("resp_new", &[], [1, 0, 0])), 0);
        assert_eq!(
            context.take_trap(),
            None,
            "a lost requester must not turn a cancelled response into a guest trap"
        );
    }

    #[test]
    fn a_response_budget_refusal_cannot_publish_streaming_headers() {
        let mut context = ctx();
        Arc::get_mut(&mut context)
            .expect("new context")
            .configure_resources(isoplane_sandbox::wasm_sandbox::GuestResourceLimits {
                response_handles: 0,
                ..Default::default()
            });
        context.begin_dispatch(1, 1);
        let transport = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1024);
        context.current().attach_reply(transport.clone());
        let mut bindings = context.bindings();
        let head = ResponseHead {
            status: 200,
            headers: vec![],
            body: b"initial".to_vec(),
            streaming: true,
        };
        assert_eq!(
            bindings.call_sync(call(
                "resp_new",
                &postcard::to_allocvec(&head).expect("encode"),
                [1, 0, 0]
            )),
            0
        );
        assert!(
            !transport.has_started(),
            "table admission happens before transport side effects"
        );
        assert_eq!(
            context.take_trap(),
            Some(isoplane_contracts::guest::status::TrapCode::OutOfMemory)
        );
    }

    #[test]
    fn a_streaming_response_begun_after_the_requester_left_is_not_a_guest_fault() {
        use futures::FutureExt;
        let context = ctx();
        context.begin_dispatch(1, 1);
        let transport = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1024);
        context.current().attach_reply(transport.clone());
        assert!(
            transport.exchange().now_or_never().is_none(),
            "no response headers exist for the requester to receive"
        );
        assert!(
            transport.is_cancelled(),
            "the requester left before headers"
        );
        let mut bindings = context.bindings();
        let head = ResponseHead {
            status: 499,
            headers: vec![],
            body: b"cancelled".to_vec(),
            streaming: true,
        };
        let handle = bindings.call_sync(call(
            "resp_new",
            &postcard::to_allocvec(&head).expect("encode"),
            [1, 0, 0],
        ));
        assert_ne!(handle, 0, "the guest gets a response to finish");
        assert_eq!(
            context.take_trap(),
            None,
            "answering a requester that has left is not a protocol violation"
        );
        assert!(
            !transport.has_started(),
            "nothing is sent to the departed requester"
        );
        assert_eq!(
            bindings.call_sync(call("resp_finish", &[], [handle as u64, 0, 0])),
            0,
            "and the guest can finish it"
        );
    }

    #[test]
    fn a_second_streaming_response_for_one_dispatch_is_a_protocol_trap() {
        let context = ctx();
        context.begin_dispatch(1, 1);
        let transport = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1024);
        context.current().attach_reply(transport.clone());
        let mut bindings = context.bindings();
        let head = postcard::to_allocvec(&ResponseHead {
            status: 200,
            headers: vec![],
            body: vec![],
            streaming: true,
        })
        .expect("encode");
        assert_ne!(bindings.call_sync(call("resp_new", &head, [1, 0, 0])), 0);
        assert_eq!(
            bindings.call_sync(call("resp_new", &head, [1, 0, 0])),
            0,
            "a dispatch has one response to start"
        );
        assert_eq!(
            context.take_trap(),
            Some(isoplane_contracts::guest::status::TrapCode::Protocol)
        );
    }

    #[tokio::test]
    async fn response_headers_and_upload_framing_follow_the_named_dispatch() {
        let (context, _) = super::super::tests::reactor_bindings();
        let first = context.start_dispatch(1, 101);
        let second = context.start_dispatch(2, 202);
        let first_stream = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1024);
        let second_stream = isoplane_sandbox::wasm_sandbox::ReplyStream::new(1024);
        first.attach_reply(first_stream.clone());
        second.attach_reply(second_stream.clone());
        first.attach_upload(isoplane_sandbox::wasm_sandbox::testing::UploadReader::new(
            isoplane_contracts::streams::Upload::new(true, None),
        ));
        second.attach_upload(isoplane_sandbox::wasm_sandbox::testing::UploadReader::new(
            isoplane_contracts::streams::Upload::new(false, None),
        ));
        let mut bindings = context.bindings();
        let head = postcard::to_allocvec(&ResponseHead {
            status: 200,
            headers: vec![],
            body: vec![],
            streaming: true,
        })
        .expect("encode");
        assert_eq!(
            bindings.call_sync(call(
                "req_body_can_have_body",
                &[],
                [first.id().number(), 0, 0]
            )),
            1
        );
        assert_eq!(
            bindings.call_sync(call(
                "req_body_can_have_body",
                &[],
                [second.id().number(), 0, 0]
            )),
            0
        );
        assert_ne!(
            bindings.call_sync(call("resp_new", &head, [first.id().number(), 0, 0])),
            0
        );
        assert!(first_stream.has_started());
        assert!(!second_stream.has_started());
        context.end_dispatch(first.id());
        for owner in [0, first.id().number(), 303] {
            assert_eq!(
                bindings.call_sync(call("resp_new", &head, [owner, 0, 0])),
                0
            );
            assert_eq!(
                bindings.call_future(call("req_body_read", &[], [1, owner, 0])),
                None
            );
        }
        assert!(!second_stream.has_started());
    }

    #[tokio::test]
    async fn upload_bytes_and_response_write_completions_follow_the_resource_owner() {
        struct Upload(Option<Vec<u8>>);
        #[async_trait::async_trait]
        impl isoplane_contracts::streams::BodyReader for Upload {
            async fn read(
                &mut self,
            ) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
                Ok(self.0.take())
            }
        }
        let (context, _) = super::super::tests::reactor_bindings();
        let futures = context.test_runtime().futures();
        let mut bindings = context.bindings();
        for (owner, bytes) in [(11, b"first".as_slice()), (22, b"second".as_slice())] {
            let dispatch = context.start_dispatch(0, owner);
            dispatch.attach_upload(isoplane_sandbox::wasm_sandbox::testing::UploadReader::new(
                isoplane_contracts::streams::Upload::new(
                    true,
                    Some(Box::new(Upload(Some(bytes.to_vec())))),
                ),
            ));
        }
        for (owner, bytes) in [(11, b"first".as_slice()), (22, b"second".as_slice())] {
            let id = bindings.call_future(call("req_body_read", &[], [16, owner, 0]));
            let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(ready) = futures.take_ready(context.instance()) {
                        break ready;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("upload completion");
            assert_eq!(
                (Some(ready.operation), ready.dispatch.number(), ready.result),
                (id, owner, ResultRecord::Ok(bytes.to_vec()))
            );
            let head = postcard::to_allocvec(&ResponseHead {
                status: 200,
                headers: vec![],
                body: vec![],
                streaming: false,
            })
            .expect("head");
            let handle = bindings.call_sync(call("resp_new", &head, [owner, 0, 0]));
            let write = bindings.call_future(call("resp_write", bytes, [handle as u64, 0, 0]));
            let ready = futures
                .take_ready(context.instance())
                .expect("buffered write completion");
            assert_eq!(
                (Some(ready.operation), ready.dispatch.number()),
                (write, owner)
            );
            assert_eq!(
                context
                    .test_platform()
                    .streams()
                    .take(handle as u32)
                    .expect("response")
                    .head
                    .expect("the buffered head")
                    .body,
                bytes
            );
        }
    }

    #[test]
    fn responses_are_built_through_the_vtable() {
        let c = ctx();
        c.begin_dispatch(1, 1);
        let mut b = c.bindings();
        let head = ResponseHead {
            status: 201,
            headers: vec![],
            body: b"hi".to_vec(),
            streaming: false,
        };
        let h = b.call_sync(call(
            "resp_new",
            &postcard::to_allocvec(&head).expect("encode"),
            [1, 0, 0],
        ));
        assert_eq!(h, 1, "the first response handle");
        assert_eq!(
            b.call_sync(call("resp_finish", &[], [h as u64, 0, 0])),
            0,
            "finishing a live handle succeeds"
        );
        assert_eq!(
            b.call_sync(call("resp_finish", &[], [99, 0, 0])),
            -1,
            "finishing an unknown handle is refused"
        );
        let r = c
            .test_platform()
            .streams()
            .take(h as u32)
            .expect("the response");
        assert_eq!(
            r.head.expect("the response head").status,
            201,
            "the head is the guest's"
        );
        assert!(r.finished, "and it is finished");
    }
}
