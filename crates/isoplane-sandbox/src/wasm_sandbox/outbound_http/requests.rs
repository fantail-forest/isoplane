use super::{OutboundBody, OutboundResponse};
use crate::wasm_sandbox::{
    api::{
        FetchError, HttpTransport, Operation, OperationError, OperationResult, OperationValue,
        ReadReservation, Registration, ResponseBody, ResultDelivery, RetainedBytes,
    },
    network::{ConnectionOwner, DenyReason, NetworkError, NetworkLifetime, OutboundConnections},
    resources::{BodyClaim, BodyHandle, GuestResourceTable, ResourceError},
};
use isoplane_contracts::guest::{
    calls::FetchRequest,
    result::{BodyChunk, FetchResponse},
};
use std::sync::Arc;

struct PendingFetch {
    request: FetchRequest<bytes::Bytes>,
    metadata: RetainedBytes,
}

impl PendingFetch {
    fn retain(req: FetchRequest, mut budget: RetainedBytes) -> Option<Self> {
        let metadata =
            req.method.capacity() + req.url.capacity() + RetainedBytes::header_bytes(&req.headers);
        budget.reserve(req.body.capacity().checked_add(metadata)?)?;
        Some(Self {
            request: FetchRequest {
                method: req.method,
                url: req.url,
                headers: req.headers,
                body: budget.transfer(req.body),
            },
            metadata: budget,
        })
    }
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
    owner: &'a ConnectionOwner,
    resources: &'a GuestResourceTable,
    connections: &'a OutboundConnections,
}

impl<'a> OutboundHttp<'a> {
    pub(in crate::wasm_sandbox) fn new(
        owner: &'a ConnectionOwner,
        resources: &'a GuestResourceTable,
        connections: &'a OutboundConnections,
    ) -> Self {
        Self {
            owner,
            resources,
            connections,
        }
    }

    pub(in crate::wasm_sandbox) fn fetch(
        &self,
        operation: Operation<'_>,
        transport: Arc<dyn HttpTransport>,
        request: FetchRequest,
        budget: RetainedBytes,
    ) {
        let Some(pending) = PendingFetch::retain(request, budget) else {
            return operation.settle(Err(OperationError::BufferLimit));
        };
        let owner = self.owner.clone();
        let reserved = self.resources.reserve_body(self.owner.instance());
        let claim = match reserved {
            Ok(claim) => claim,
            Err(error) => return operation.settle(Err(FetchError::from(error).into())),
        };
        let attachment = claim.attachment();
        let connections = self.connections.clone();
        let task = operation.spawn(move |completion| async move {
            let response =
                Self::request(&connections, transport.as_ref(), owner, pending, claim).await;
            if let Err(FetchError::Denied(reason)) = &response {
                tracing::warn!(%reason, "egress denied");
            }
            completion.settle(
                response
                    .map_err(OperationError::from)
                    .and_then(Delivery::encode),
            );
        });
        attachment.attach(task);
    }

    async fn request(
        connections: &OutboundConnections,
        transport: &dyn HttpTransport,
        owner: ConnectionOwner,
        pending: PendingFetch,
        claim: BodyClaim,
    ) -> Result<Delivery<FetchResponse>, FetchError> {
        let PendingFetch { request, metadata } = pending;
        let (destination, request) = super::destination::prepare(request)?;
        let connection = connections.pin(owner, destination).await?;
        let OutboundResponse {
            status,
            headers,
            body,
        } = connections
            .lifetime()
            .guard(transport.send(connection, request))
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

    pub(in crate::wasm_sandbox) fn read(
        &self,
        operation: Operation<'_>,
        handle: BodyHandle,
        max: u32,
    ) {
        let borrowed = self.resources.read_body(self.owner.instance(), handle);
        let (claim, body) = match borrowed {
            Ok(read) => read,
            Err(error) => return operation.settle(Err(FetchError::from(error).into())),
        };
        let attachment = claim.attachment();
        let lifetime = self.connections.lifetime().clone();
        let task = operation.spawn(move |completion| async move {
            match Self::chunk(&completion, &lifetime, claim, body, max as usize).await {
                Ok((space, chunk)) => {
                    space.complete(chunk.encode());
                }
                Err(error) => {
                    completion.settle(Err(error));
                }
            }
        });
        attachment.attach(task);
    }

    async fn chunk(
        operation: &Registration,
        lifetime: &NetworkLifetime,
        claim: BodyClaim,
        mut body: Box<dyn ResponseBody>,
        max: usize,
    ) -> Result<(Box<dyn ReadReservation>, Delivery<BodyChunk>), OperationError> {
        // A quiet peer must not monopolize the instance's result budget.
        let available = lifetime
            .guard(body.available())
            .await
            .map_err(FetchError::from)??;
        let wanted = if max == 0 {
            available
        } else {
            available.min(max)
        };
        let space = lifetime
            .guard(operation.reserve_read(encoded_len(wanted.max(1))))
            .await
            .map_err(FetchError::from)??;
        let bound = data_bound(space.bytes()).ok_or(FetchError::BufferLimit)?;
        let value = lifetime
            .guard(body.read(bound))
            .await
            .map_err(FetchError::from)??;
        if value.data.len() > bound {
            return Err(OperationError::BufferLimit);
        }
        let claim = claim.stage(body, value.eof).map_err(FetchError::from)?;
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
    fn pending_fetches_hold_byte_capacity_until_the_transport_drops_the_body() {
        let budget = RetainedBytes::new(4);
        let request = || isoplane_contracts::guest::calls::FetchRequest {
            method: String::new(),
            url: String::new(),
            headers: vec![],
            body: vec![1; 4],
        };
        let accepted = PendingFetch::retain(request(), budget.share()).unwrap();
        let body = accepted.request.body.clone();
        drop(accepted);
        assert!(PendingFetch::retain(request(), budget.share()).is_none());
        drop(body);
        assert!(PendingFetch::retain(request(), budget.share()).is_some());
    }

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
