use std::sync::Arc;

use isoplane_contracts::guest::calls::FetchRequest;
use isoplane_contracts::guest::result::{FutureError, ResultRecord};

use super::runtime::CellRuntime;
use super::{from_typed, CellBindings};

impl CellBindings {
    pub(super) fn http_fetch(&self, rt: Arc<CellRuntime>, id: u64, payload: &[u8]) -> u64 {
        let Some(req) = self.decode::<FetchRequest>(payload) else {
            return self.settle_now(
                id,
                ResultRecord::Err(FutureError::Denied("malformed fetch request".into())),
            );
        };
        let Some(pending) = self.ctx.responses.lock().retain_fetch(req) else {
            return self.settle_now(id, ResultRecord::Err(FutureError::BufferLimit));
        };
        let owner = match isoplane_sandbox::wasm_sandbox::network::ConnectionOwner::new(
            self.ctx.tenant.clone(),
            self.ctx.instance,
        ) {
            Ok(owner) => owner
                .with_application_limits(&self.ctx.limits)
                .with_exceptions(self.ctx.endpoint_exceptions.clone()),
            Err(error) => {
                return self.settle_now(id, ResultRecord::Err(FutureError::Io(error.to_string())))
            }
        };
        let scope = self.ctx.http.clone();
        let operation = match scope.begin_fetch() {
            Ok(operation) => operation,
            Err(error) => return self.settle_now(id, ResultRecord::Err(error)),
        };
        let handle = operation.handle();
        let allowlist = self.ctx.allowlist.clone();
        let exceptions = self.ctx.endpoint_exceptions.clone();
        let tenant = self.ctx.tenant.clone();
        let rt2 = rt.clone();
        let dispatch = self.ctx.current();
        let task = self.ctx.spawn(&dispatch, &rt.reactor, async move {
            let crate::response::PendingFetch {
                request: req,
                metadata,
            } = pending;
            let svc = rt2.services.clone();
            let denied = |deny: isoplane_sandbox::wasm_sandbox::network::DenyReason| {
                tracing::warn!(tenant = %tenant, reason = %deny, "egress denied");
                #[cfg(any(test, feature = "test-util"))]
                rt2.metrics
                    .egress_denials
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ResultRecord::Err(FutureError::Denied(deny.to_string()))
            };
            let checked = svc
                .egress
                .check_url(
                    &req.url,
                    isoplane_sandbox::wasm_sandbox::network::Reach {
                        allowlist: allowlist.as_deref(),
                        exceptions: &exceptions,
                    },
                )
                .await;
            let res = match checked {
                Ok(target) => match svc.egress.begin_connect(owner).await {
                    Ok(attempt) => from_typed(
                        svc.fetcher
                            .fetch(attempt, target, req)
                            .await
                            .and_then(|response| operation.response(response)),
                    ),
                    Err(isoplane_sandbox::wasm_sandbox::network::ConnectionError::Denied(deny)) => denied(deny),
                    Err(
                        error @ (isoplane_sandbox::wasm_sandbox::network::ConnectionError::Io(_)
                        | isoplane_sandbox::wasm_sandbox::network::ConnectionError::PeerMismatch { .. }),
                    ) => ResultRecord::Err(FutureError::Io(error.to_string())),
                },
                Err(isoplane_sandbox::wasm_sandbox::network::EgressError::Denied(deny)) => denied(deny),
                Err(isoplane_sandbox::wasm_sandbox::network::EgressError::Dns(error)) => {
                    tracing::warn!(tenant = %tenant, %error, "outbound HTTP DNS failed");
                    ResultRecord::Err(FutureError::Io(error.to_string()))
                }
            };
            drop(metadata);
            CellBindings::settle(&rt2, id, res);
        });
        scope.attach_task(handle, task.abort_handle());
        rt.futures.attach_task(id, task.abort_handle());
        id
    }

    pub(super) fn http_body_read(&self, rt: Arc<CellRuntime>, id: u64, scalars: [u64; 3]) -> u64 {
        let handle = scalars[0] as u32;
        let max = scalars[1] as usize;
        let scope = self.ctx.http.clone();
        let (operation, body) = match scope.begin_read(handle) {
            Ok(read) => read,
            Err(error) => return self.settle_now(id, ResultRecord::Err(error)),
        };
        let resource = operation.handle();
        let rt2 = rt.clone();
        let dispatch = self.ctx.current();
        let task = self.ctx.spawn(&dispatch, &rt.reactor, async move {
            // Postcard encodes the byte length as a varint and EOF as one byte.
            const OVERHEAD_BYTES: usize = (usize::BITS as usize).div_ceil(7) + 1;
            let requested = if max == 0 {
                usize::MAX
            } else {
                max.saturating_add(OVERHEAD_BYTES)
            };
            let space = match rt2.futures.reserve_read(id.into(), requested).await {
                Ok(space) => space,
                Err(error) => {
                    CellBindings::settle(&rt2, id, ResultRecord::Err(error));
                    return;
                }
            };
            let max = space.bytes().saturating_sub(OVERHEAD_BYTES);
            let result = if max == 0 {
                ResultRecord::Err(FutureError::BufferLimit)
            } else {
                match from_typed(operation.read(body, max).await) {
                    ResultRecord::Ok(bytes) => {
                        ResultRecord::Ok(bytes.into_boxed_slice().into_vec())
                    }
                    error @ ResultRecord::Err(_) => error,
                }
            };
            if let crate::futures::WakeTarget::Instance(owner) =
                rt2.futures.complete_read(result, space, None)
            {
                rt2.wake.signal(owner);
            }
        });
        scope.attach_task(resource, task.abort_handle());
        rt.futures.attach_task(id, task.abort_handle());
        id
    }
}
