use super::{OutboundBody, OutboundResponse};
use crate::wasm_sandbox::{
    api::{
        Operation, OperationError, OperationResult, OperationValue, ReadReservation, ResourceOwner,
        ResponseBody, ResultDelivery,
    },
    network::{ConnectionOwner, DenyReason, NetworkError, Reach},
    resources::{BodyClaim, BodyHandle, GuestResourceTable, ResourceError},
    streams::handles::PendingFetch,
};
use isoplane_contracts::guest::result::{BodyChunk, FetchResponse, FutureError};
use parking_lot::Mutex;

enum FetchError {
    InvalidRequest(String),
    Denied(DenyReason),
    Network(String),
    NotFound,
    BufferLimit,
    Cancelled,
    Transport(String),
}

impl From<FetchError> for OperationError {
    fn from(error: FetchError) -> Self {
        match error {
            FetchError::InvalidRequest(reason) => Self::Denied(reason),
            FetchError::Denied(reason) => Self::Denied(reason.to_string()),
            FetchError::Network(reason) | FetchError::Transport(reason) => Self::Network(reason),
            FetchError::NotFound => Self::NotFound,
            FetchError::BufferLimit => Self::BufferLimit,
            FetchError::Cancelled => Self::Cancelled,
        }
    }
}

impl From<ResourceError> for FetchError {
    fn from(error: ResourceError) -> Self {
        match error {
            ResourceError::InvalidHandle | ResourceError::WrongKind => Self::NotFound,
            ResourceError::Quota => Self::BufferLimit,
            ResourceError::Closed => Self::Cancelled,
        }
    }
}

impl From<FutureError> for FetchError {
    fn from(error: FutureError) -> Self {
        match error {
            FutureError::Cancelled => Self::Cancelled,
            FutureError::Denied(reason) => Self::InvalidRequest(reason),
            FutureError::Io(reason) => Self::Transport(reason),
            FutureError::NotFound => Self::NotFound,
            FutureError::BufferLimit => Self::BufferLimit,
        }
    }
}

impl From<NetworkError> for FetchError {
    fn from(error: NetworkError) -> Self {
        match error {
            NetworkError::Denied(reason @ (DenyReason::Malformed(_) | DenyReason::Scheme(_))) => {
                Self::InvalidRequest(reason.to_string())
            }
            NetworkError::Denied(reason) | NetworkError::Quota(reason) => Self::Denied(reason),
            NetworkError::Cancelled => Self::Cancelled,
            failure => Self::Network(failure.to_string()),
        }
    }
}

/// Carries the checked resource reservation with a completed value until
/// execution takes or discards it. The ABI never receives this authority.
struct Delivery<T> {
    value: T,
    claim: Option<BodyClaim>,
}

impl<T: serde::Serialize> Delivery<T> {
    fn encode(self) -> OperationResult {
        let bytes = postcard::to_allocvec(&self.value)
            .map_err(|error| OperationError::HostFailure(error.to_string()))?;
        Ok(OperationValue {
            bytes: bytes.into_boxed_slice().into_vec(),
            delivery: self
                .claim
                .map(|claim| Box::new(claim) as Box<dyn ResultDelivery>),
        })
    }
}

pub(in crate::wasm_sandbox) struct OutboundHttp<'a> {
    owner: &'a dyn ResourceOwner,
    resources: &'a Mutex<GuestResourceTable>,
}

impl<'a> OutboundHttp<'a> {
    pub(in crate::wasm_sandbox) fn new(
        owner: &'a dyn ResourceOwner,
        resources: &'a Mutex<GuestResourceTable>,
    ) -> Self {
        Self { owner, resources }
    }

    pub(in crate::wasm_sandbox) fn fetch(
        &self,
        operation: Operation,
        pending: PendingFetch,
    ) -> u64 {
        let owner = match self.owner.connection_owner() {
            Ok(owner) => owner,
            Err(error) => return operation.settle(Err(OperationError::Network(error.to_string()))),
        };
        let reserved = self.resources.lock().reserve_body(self.owner.instance());
        let claim = match reserved {
            Ok(claim) => claim,
            Err(error) => return operation.settle(Err(FetchError::from(error).into())),
        };
        let allowlist = self.owner.reach().allowlist.map(<[String]>::to_vec);
        let attachment = claim.attachment();
        let completion = operation.clone();
        let task = operation.spawn(async move {
            let response =
                Self::request(&completion, owner, allowlist.as_deref(), pending, claim).await;
            if let Err(FetchError::Denied(reason)) = &response {
                tracing::warn!(%reason, "egress denied");
                completion.connections().record_denial();
            }
            completion.settle(
                response
                    .map_err(OperationError::from)
                    .and_then(Delivery::encode),
            );
        });
        attachment.attach(task);
        operation.id()
    }

    async fn request(
        operation: &Operation,
        owner: ConnectionOwner,
        allowlist: Option<&[String]>,
        pending: PendingFetch,
        claim: BodyClaim,
    ) -> Result<Delivery<FetchResponse>, FetchError> {
        let PendingFetch { request, metadata } = pending;
        let context = operation.connections();
        let transport = operation.http().ok_or(FetchError::Cancelled)?;
        let parsed = super::destination::parse_url(&request.url)
            .map_err(|reason| FetchError::InvalidRequest(reason.to_string()))?;
        if parsed.scheme() != "http" {
            return Err(FetchError::Transport(
                "legacy http_fetch does not support HTTPS; use guest TLS over sockets".into(),
            ));
        }
        let reach = Reach {
            allowlist,
            exceptions: owner.exceptions(),
        };
        let target = context
            .lifetime()
            .guard(super::destination::pin(context.network(), &parsed, reach))
            .await??;
        let attempt = context
            .lifetime()
            .guard(context.network().begin_connect(owner))
            .await??;
        let OutboundResponse {
            status,
            headers,
            body,
        } = context
            .lifetime()
            .guard(transport.send(attempt.pin(target), request))
            .await??;
        drop(metadata);
        let (body_handle, body_inline, claim) = match body {
            OutboundBody::Inline(bytes) => (0, Some(bytes), None),
            OutboundBody::Stream(body) => (claim.handle().0, None, Some(claim.stage(body, false)?)),
        };
        Ok(Delivery {
            value: FetchResponse {
                status,
                headers,
                body_handle,
                body_inline,
            },
            claim,
        })
    }

    pub(in crate::wasm_sandbox) fn read(&self, operation: Operation, handle: u32, max: u32) -> u64 {
        let borrowed = self
            .resources
            .lock()
            .read_body(self.owner.instance(), BodyHandle(handle));
        let (claim, body) = match borrowed {
            Ok(read) => read,
            Err(error) => return operation.settle(Err(FetchError::from(error).into())),
        };
        let attachment = claim.attachment();
        let completion = operation.clone();
        let task = operation.spawn(async move {
            match Self::chunk(&completion, claim, body, max as usize).await {
                Ok((space, chunk)) => {
                    space.complete(chunk.encode());
                }
                Err(error) => {
                    completion.settle(Err(error.into()));
                }
            }
        });
        attachment.attach(task);
        operation.id()
    }

    async fn chunk(
        operation: &Operation,
        claim: BodyClaim,
        mut body: Box<dyn ResponseBody>,
        max: usize,
    ) -> Result<(Box<dyn ReadReservation>, Delivery<BodyChunk>), FetchError> {
        // A quiet peer must not monopolize the instance's result budget.
        let lifetime = operation.connections().lifetime();
        let available = lifetime.guard(body.available()).await??;
        let wanted = if max == 0 {
            available
        } else {
            available.min(max)
        };
        let space = lifetime
            .guard(operation.reserve_read(encoded_len(wanted.max(1))))
            .await??;
        let bound = data_bound(space.bytes()).ok_or(FetchError::BufferLimit)?;
        let value = lifetime.guard(body.read(bound)).await??;
        if value.data.len() > bound {
            return Err(FetchError::BufferLimit);
        }
        let claim = claim.stage(body, value.eof)?;
        Ok((
            space,
            Delivery {
                value,
                claim: Some(claim),
            },
        ))
    }
}

/// Postcard encodes a byte string with a base-128 length and a one-byte EOF.
fn encoded_len(data: usize) -> usize {
    let bits = usize::BITS - data.leading_zeros();
    data.saturating_add(bits.max(1).div_ceil(7) as usize + 1)
}

fn data_bound(space: usize) -> Option<usize> {
    let mut bound = space.checked_sub(2)?;
    while bound > 0 && encoded_len(bound) > space {
        bound -= 1;
    }
    (bound != 0).then_some(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_read_reserves_the_length_prefix_and_eof_at_varint_boundaries() {
        for count in [1, 2, 126, 127, 128, 129, 16383, 16384, 16385] {
            let chunk = BodyChunk {
                data: vec![1; count],
                eof: true,
            };
            let size = postcard::to_allocvec(&chunk).expect("chunk").len();
            assert_eq!(encoded_len(count), size);
            assert_eq!(data_bound(size), Some(count));
            assert_eq!(data_bound(size - 1), (count > 1).then_some(count - 1));
        }
        for size in 0..3 {
            assert_eq!(data_bound(size), None);
        }
    }
}
