use std::sync::Arc;

use super::{Fetcher, ResponseBodies};
use crate::wasm_sandbox::{
    api::{Operation, OperationValue, ResourceOwner},
    streams::{encode, handles::PendingFetch},
};
use isoplane_contracts::guest::result::{FutureError, ResultRecord};

impl ResponseBodies {
    pub fn fetch(
        self: &Arc<Self>,
        launch: Operation,
        bindings: &dyn ResourceOwner,
        fetcher: Arc<dyn Fetcher>,
        pending: PendingFetch,
    ) -> u64 {
        let owner = match bindings.connection_owner() {
            Ok(owner) => owner,
            Err(error) => {
                return launch.complete(ResultRecord::Err(FutureError::Io(error.to_string())))
            }
        };
        let scope = self.clone();
        let operation = match scope.begin_fetch() {
            Ok(operation) => operation,
            Err(error) => return launch.complete(ResultRecord::Err(error)),
        };
        let handle = operation.handle();
        let allowlist = bindings.reach().allowlist.map(<[String]>::to_vec);
        let exceptions = bindings.reach().exceptions.to_vec();
        let tenant = bindings.tenant().to_owned();
        let completion = launch.clone();
        let task = launch.spawn(async move {
            let PendingFetch {
                request: req,
                metadata,
            } = pending;
            let svc = &completion.context;
            let denied = |deny: crate::wasm_sandbox::network::DenyReason| {
                tracing::warn!(tenant = %tenant, reason = %deny, "egress denied");
                svc.record_denial();
                ResultRecord::Err(FutureError::Denied(deny.to_string()))
            };
            let checked = svc
                .egress
                .check_url(
                    &req.url,
                    crate::wasm_sandbox::network::Reach {
                        allowlist: allowlist.as_deref(),
                        exceptions: &exceptions,
                    },
                )
                .await;
            let res = match checked {
                Ok(target) => match svc.egress.begin_connect(owner).await {
                    Ok(attempt) => encode(
                        fetcher
                            .fetch(attempt, target, req)
                            .await
                            .and_then(|response| operation.response(response)),
                    ),
                    Err(crate::wasm_sandbox::network::ConnectionError::Denied(deny)) => {
                        denied(deny)
                    }
                    Err(
                        error @ (crate::wasm_sandbox::network::ConnectionError::Io(_)
                        | crate::wasm_sandbox::network::ConnectionError::PeerMismatch {
                            ..
                        }),
                    ) => ResultRecord::Err(FutureError::Io(error.to_string())),
                },
                Err(crate::wasm_sandbox::network::EgressError::Denied(deny)) => denied(deny),
                Err(crate::wasm_sandbox::network::EgressError::Dns(error)) => {
                    tracing::warn!(tenant = %tenant, %error, "outbound HTTP DNS failed");
                    ResultRecord::Err(FutureError::Io(error.to_string()))
                }
            };
            drop(metadata);
            completion.complete(res);
        });
        scope.attach_task(handle, task);
        launch.id()
    }

    pub fn read(self: &Arc<Self>, launch: Operation, scalars: [u64; 3]) -> u64 {
        let handle = scalars[0] as u32;
        let max = scalars[1] as usize;
        let scope = self.clone();
        let (operation, body) = match scope.begin_read(handle) {
            Ok(read) => read,
            Err(error) => return launch.complete(ResultRecord::Err(error)),
        };
        let resource = operation.handle();
        let completion = launch.clone();
        let task = launch.spawn(async move {
            // Postcard encodes the byte length as a varint and EOF as one byte.
            const OVERHEAD_BYTES: usize = (usize::BITS as usize).div_ceil(7) + 1;
            let requested = if max == 0 {
                usize::MAX
            } else {
                max.saturating_add(OVERHEAD_BYTES)
            };
            let space = match completion.reserve_read(requested).await {
                Ok(space) => space,
                Err(error) => {
                    completion.complete(ResultRecord::Err(error));
                    return;
                }
            };
            let max = space.bytes().saturating_sub(OVERHEAD_BYTES);
            let result = if max == 0 {
                ResultRecord::Err(FutureError::BufferLimit)
            } else {
                match encode(operation.read(body, max).await) {
                    ResultRecord::Ok(bytes) => {
                        ResultRecord::Ok(bytes.into_boxed_slice().into_vec())
                    }
                    error @ ResultRecord::Err(_) => error,
                }
            };
            space.complete(OperationValue {
                result,
                delivery: None,
            });
        });
        scope.attach_task(resource, task);
        launch.id()
    }
}
