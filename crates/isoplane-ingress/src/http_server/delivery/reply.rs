use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Body as HttpBodyTrait, Frame, SizeHint};
use hyper::header::{HeaderName, HeaderValue, CONTENT_LENGTH};
use hyper::{Method, Response, StatusCode};
use isoplane_contracts::streams::{Disposition, Reply, StreamError};

use super::super::headers::strip_connection_headers;
use super::Body;

pub(super) fn host_response(
    status: StatusCode,
    headers: &[(HeaderName, HeaderValue)],
) -> Response<ReplyBody> {
    let mut resp = Response::new(full(Vec::new()));
    *resp.status_mut() = status;
    for (k, v) in headers {
        resp.headers_mut().insert(k.clone(), v.clone());
    }
    resp
}

fn full<G>(body: Vec<u8>) -> GuardedBody<G> {
    GuardedBody {
        remaining_bytes: Some(body.len() as u64),
        body: Full::new(Bytes::from(body))
            .map_err(|never| match never {})
            .boxed_unsync(),
        guard: None,
    }
}

fn streaming(body: Reply) -> ReplyBody {
    let remaining_bytes = body.remaining();
    let stream = futures::stream::unfold(Some(body), |body| async move {
        let mut body = body?;
        match body.read().await {
            Ok(Some(bytes)) => Some((Ok(Frame::data(Bytes::from(bytes))), Some(body))),
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "HTTP response stream failed");
                Some((Err(anyhow::anyhow!("response stream failed")), None))
            }
        }
    });
    GuardedBody {
        body: StreamBody::new(stream).boxed_unsync(),
        guard: None,
        remaining_bytes,
    }
}

pub(super) type ReplyBody = GuardedBody<super::DeliveryHold>;

/// The transport uses this exact length for framing. Tracing observes
/// the same length and leaves ownership of the delivery permit here.
pub(super) struct GuardedBody<G> {
    body: Body,
    guard: Option<G>,
    remaining_bytes: Option<u64>,
}

impl<G> GuardedBody<G> {
    pub(super) fn hold(mut self, guard: G) -> Self {
        self.guard = Some(guard);
        self
    }
}

impl<G: Unpin> HttpBodyTrait for GuardedBody<G> {
    type Data = Bytes;
    type Error = anyhow::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, anyhow::Error>>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.body).poll_frame(cx);
        match &result {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(remaining), Some(data)) = (&mut this.remaining_bytes, frame.data_ref())
                {
                    *remaining = remaining.saturating_sub(data.len() as u64);
                    if *remaining == 0 {
                        this.guard.take();
                    }
                }
            }
            Poll::Ready(None | Some(Err(_))) => {
                this.guard.take();
            }
            Poll::Pending => {}
        }
        result
    }

    fn size_hint(&self) -> SizeHint {
        self.remaining_bytes
            .map_or_else(|| self.body.size_hint(), SizeHint::with_exact)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
}

pub(super) async fn guest_stream_response(method: &Method, reply: Reply) -> Response<ReplyBody> {
    let response = match guest_head(reply.head().status, &reply.head().headers) {
        Ok(response) => response,
        Err(_) => return host_response(StatusCode::BAD_GATEWAY, &[]),
    };
    if permits_body(method, response.status()) {
        return response.map(|()| streaming(reply));
    }
    match reply.finish(Disposition::NoBody).await {
        Ok(()) => response.map(|()| full(vec![])),
        Err(error) => {
            tracing::warn!(%error, "bodyless guest response did not complete successfully");
            host_response(StatusCode::BAD_GATEWAY, &[])
        }
    }
}

fn permits_body(method: &Method, status: StatusCode) -> bool {
    method != Method::HEAD
        && !(method == Method::CONNECT && status.is_success())
        && !matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
}

fn guest_head(
    status: u16,
    guest_headers: &[(String, String)],
) -> Result<Response<()>, StreamError> {
    use isoplane_contracts::guest::invocation::{MAX_GUEST_HEADERS, MAX_GUEST_HEADER_BYTES};
    let fits = guest_headers.len() <= MAX_GUEST_HEADERS
        && guest_headers
            .iter()
            .try_fold(MAX_GUEST_HEADER_BYTES, |left, (key, value)| {
                left.checked_sub(key.len())?.checked_sub(value.len())
            })
            .is_some();
    if !fits {
        tracing::warn!(status, "guest response exceeds header limits");
        return Err(StreamError::Quota);
    }
    let mut b = Response::builder().status(status);
    for (k, v) in guest_headers {
        if k.to_ascii_lowercase().starts_with("x-isoplane-") {
            continue;
        }
        b = b.header(k, v);
    }
    if let Some(headers) = b.headers_mut() {
        strip_connection_headers(headers);
    }
    match b.body(()) {
        Ok(mut resp) => {
            if resp.status().is_informational() {
                tracing::warn!(
                    status,
                    "guest reply cannot be an interim response or protocol upgrade"
                );
                return Err(StreamError::InvalidHead);
            }
            // The guest has no authority over wire framing. HEAD and 304 may omit
            // length metadata, since we cannot verify a corresponding GET response.
            resp.headers_mut().remove(CONTENT_LENGTH);
            Ok(resp)
        }
        Err(e) => {
            tracing::warn!(error = %e, "guest reply carried a status or header HTTP cannot express");
            Err(StreamError::InvalidHead)
        }
    }
}

#[cfg(test)]
mod tests {
    use isoplane_contracts::streams::ReplyReader;
    async fn guest_response(
        method: &Method,
        status: u16,
        headers: &[(String, String)],
        body: Vec<u8>,
    ) -> Response<ReplyBody> {
        guest_stream_response(
            method,
            Reply::new(
                isoplane_contracts::streams::ReplyHead {
                    status,
                    headers: headers.to_vec(),
                },
                CompleteBody(Some(body)),
            ),
        )
        .await
    }

    /// A response body that was complete before the proxy saw its head.
    struct CompleteBody(Option<Vec<u8>>);

    #[async_trait::async_trait]
    impl isoplane_contracts::streams::BodyReader for CompleteBody {
        fn remaining_bytes(&self) -> Option<u64> {
            Some(self.0.as_ref().map_or(0, |body| body.len() as u64))
        }

        async fn read(
            &mut self,
        ) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
            Ok(self.0.take().filter(|body| !body.is_empty()))
        }
    }

    #[async_trait::async_trait]
    impl ReplyReader for CompleteBody {
        async fn finish(
            self: Box<Self>,
            _: Disposition,
        ) -> Result<(), isoplane_contracts::streams::StreamError> {
            Ok(())
        }
    }

    use super::*;

    #[tokio::test]
    async fn successful_connect_framing_waits_for_its_body_owner_without_reading() {
        struct AwaitEnd {
            requested: tokio::sync::oneshot::Sender<Disposition>,
            acknowledged: tokio::sync::oneshot::Receiver<()>,
        }
        #[async_trait::async_trait]
        impl isoplane_contracts::streams::BodyReader for AwaitEnd {
            async fn read(
                &mut self,
            ) -> Result<Option<Vec<u8>>, isoplane_contracts::streams::StreamError> {
                panic!("CONNECT framing must not consume a forbidden response body");
            }
        }
        #[async_trait::async_trait]
        impl ReplyReader for AwaitEnd {
            async fn finish(
                self: Box<Self>,
                disposition: Disposition,
            ) -> Result<(), isoplane_contracts::streams::StreamError> {
                self.requested
                    .send(disposition)
                    .expect("observe the proxy's typed framing disposition");
                self.acknowledged.await.map_err(|_| StreamError::Closed)?;
                Ok(())
            }
        }
        let (requested, mut request) = tokio::sync::oneshot::channel();
        let (acknowledge, acknowledged) = tokio::sync::oneshot::channel();
        let reply = Reply::new(
            isoplane_contracts::streams::ReplyHead {
                status: 200,
                headers: vec![],
            },
            AwaitEnd {
                requested,
                acknowledged,
            },
        );
        let mut response = Box::pin(guest_stream_response(&Method::CONNECT, reply));
        assert!(
            futures::poll!(&mut response).is_pending(),
            "the proxy cannot finish CONNECT before the host acknowledges terminal cleanup"
        );
        assert_eq!(
            request.try_recv().expect("framing request"),
            Disposition::NoBody,
            "successful CONNECT must select deliberate no-body disposition"
        );
        acknowledge.send(()).expect("release terminal cleanup");
        let response = response.await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "successful terminal acknowledgement must retain the guest status"
        );
        assert!(
            response
                .into_body()
                .collect()
                .await
                .expect("valid empty body")
                .to_bytes()
                .is_empty(),
            "CONNECT must not transmit guest body bytes"
        );
    }

    #[tokio::test]
    async fn a_guest_header_http_cannot_carry_is_a_502() {
        let resp = guest_response(
            &Method::GET,
            200,
            &[("not a header".into(), "x".into())],
            b"body".to_vec(),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_GATEWAY,
            "an invalid guest header must fail the request, not the proxy"
        );
    }

    #[tokio::test]
    async fn a_guest_status_http_cannot_carry_is_a_502() {
        let resp = guest_response(&Method::GET, 9999, &[], Vec::new()).await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_GATEWAY,
            "an invalid guest status must fail the request, not the proxy"
        );
    }

    #[tokio::test]
    async fn guest_header_limits_apply_even_to_discarded_or_reserved_headers() {
        use isoplane_contracts::guest::invocation::{MAX_GUEST_HEADERS, MAX_GUEST_HEADER_BYTES};
        let mut pairs = vec![("a".to_owned(), String::new()); MAX_GUEST_HEADERS];
        pairs[0].1 = "B".repeat(MAX_GUEST_HEADER_BYTES - MAX_GUEST_HEADERS);
        assert_eq!(
            guest_response(&Method::GET, 200, &pairs, vec![])
                .await
                .status(),
            StatusCode::OK
        );
        pairs[0].1.push('x');
        assert_eq!(
            guest_response(&Method::GET, 200, &pairs, vec![])
                .await
                .status(),
            StatusCode::BAD_GATEWAY
        );
        pairs[0].1.clear();
        pairs.push(("x-isoplane-extra".to_owned(), "ignored".to_owned()));
        assert_eq!(
            guest_response(&Method::GET, 200, &pairs, vec![])
                .await
                .status(),
            StatusCode::BAD_GATEWAY
        );
    }

    #[tokio::test]
    async fn reserved_platform_headers_are_dropped() {
        let resp = guest_response(
            &Method::GET,
            200,
            &[("X-Isoplane-Version".into(), "forged".into())],
            Vec::new(),
        )
        .await;
        assert!(!resp.headers().contains_key("x-isoplane-version"));
    }
    #[tokio::test]
    async fn a_guest_cannot_use_a_final_reply_to_send_an_interim_response_or_upgrade() {
        for status in [100, 101, 103] {
            let response = guest_response(&Method::GET, status, &[], Vec::new()).await;
            assert_eq!(
                response.status(),
                StatusCode::BAD_GATEWAY,
                "guest status {status} cannot replace the host's interim-response or upgrade path"
            );
        }
    }
    #[tokio::test]
    async fn a_body_lifetime_guard_preserves_known_length_and_releases_at_eof() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let released = Arc::new(AtomicBool::new(false));
        let mut body = full(b"AB".to_vec()).hold(Guard(released.clone()));
        assert_eq!(
            body.size_hint().exact(),
            Some(2),
            "lifetime ownership must preserve buffered wire framing"
        );
        assert!(
            !released.load(Ordering::Acquire),
            "admission must remain held before consumption"
        );
        body.frame().await.expect("body frame").expect("body data");
        assert_eq!(
            body.size_hint().exact(),
            Some(0),
            "the known remaining length must follow consumed bytes"
        );
        assert!(
            body.frame().await.is_none(),
            "the completed buffer must reach EOF"
        );
        assert!(
            released.load(Ordering::Acquire),
            "EOF must release admission even while the body object remains allocated"
        );
    }
}
