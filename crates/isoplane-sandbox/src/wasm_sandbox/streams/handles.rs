use super::ResponseHandle;
use crate::wasm_sandbox::api::RetainedBytes;
use isoplane_contracts::identity::DispatchId;
use isoplane_contracts::streams::StreamError;
use std::collections::HashMap;
use std::mem::size_of;

use bytes::Bytes;

use isoplane_contracts::guest::invocation::{
    ResponseHead, MAX_GUEST_HEADERS, MAX_GUEST_HEADER_BYTES,
};
use serde::de::{DeserializeSeed, Error, SeqAccess, Visitor};

/// A response retained until its dispatch completes or its requester takes it.
#[derive(Debug, Clone)]
pub struct Response {
    /// The dispatch that created it.
    pub dispatch: DispatchId,
    /// A disconnected requester leaves a finishable guest handle with no output.
    pub head: Option<ResponseHead>,
    /// Whether the guest closed this response against further writes.
    pub finished: bool,
}

impl Response {
    #[cfg(any(test, feature = "test-util"))]
    pub fn body(&self) -> Vec<u8> {
        self.head
            .as_ref()
            .expect("expected a response body")
            .body
            .clone()
    }

    pub(super) fn streaming(&self) -> Option<&ResponseHead> {
        self.head.as_ref().filter(|head| head.streaming)
    }

    fn output_bytes(&self) -> usize {
        self.head.as_ref().map_or(0, |head| {
            head.body.capacity() + RetainedBytes::header_bytes(&head.headers)
        })
    }

    fn retained_bytes(&self) -> usize {
        size_of::<Self>() + self.output_bytes()
    }
}

/// Bounds host response buffers independently of the guest's linear memory.
/// The byte ceiling is the application's effective instance-memory limit.
pub(super) struct ReplyHandles {
    next: u32,
    open: HashMap<ResponseHandle, Response>,
    max_count: usize,
    buffers: RetainedBytes,
}

impl ReplyHandles {
    /// Creates an empty table with an aggregate count and retained-byte ceiling.
    #[cfg(test)]
    pub fn new(max_count: usize, max_bytes: u64) -> Self {
        Self::with_buffers(max_count, RetainedBytes::new(max_bytes))
    }

    pub fn with_buffers(max_count: usize, buffers: RetainedBytes) -> Self {
        Self {
            next: 0,
            open: HashMap::new(),
            max_count,
            buffers,
        }
    }

    /// Borrow the fields once into bounded scratch space. Only a completely
    /// validated head within the instance allowance gets owned allocations.
    fn decode_head(&self, payload: &[u8]) -> Result<ResponseHead, ResponseError> {
        self.check_count()?;
        let mut borrowed = [("", ""); MAX_GUEST_HEADERS];
        let remaining_bytes = self.buffers.available();
        let mut exceeded = false;
        let mut deserializer = postcard::Deserializer::from_bytes(payload);
        let result = HeadAllocationSeed {
            max_bytes: remaining_bytes,
            exceeded: &mut exceeded,
            headers: &mut borrowed,
        }
        .deserialize(&mut deserializer);
        let head = match result {
            Ok(head) => head,
            Err(_) if exceeded => return Err(ResponseError::BufferLimit),
            Err(error) => return Err(ResponseError::Malformed(error)),
        };
        if !deserializer
            .finalize()
            .map_err(ResponseError::Malformed)?
            .is_empty()
        {
            return Err(ResponseError::Malformed(
                postcard::Error::DeserializeBadEncoding,
            ));
        }
        let bytes = size_of::<Response>()
            .checked_add(head.headers_bytes)
            .and_then(|bytes| bytes.checked_add(head.body.len()))
            .ok_or(ResponseError::BufferLimit)?;
        self.check_bytes(bytes)?;
        let mut headers = Vec::new();
        headers
            .try_reserve_exact(head.header_count)
            .map_err(|_| ResponseError::BufferLimit)?;
        let reserved_bytes = headers
            .capacity()
            .checked_sub(head.header_count)
            .and_then(|count| count.checked_mul(size_of::<(String, String)>()))
            .and_then(|extra| bytes.checked_add(extra))
            .ok_or(ResponseError::BufferLimit)?;
        self.check_bytes(reserved_bytes)?;
        for &(name, value) in &borrowed[..head.header_count] {
            headers.push((name.to_owned(), value.to_owned()));
        }
        Ok(ResponseHead {
            status: head.status,
            headers,
            body: head.body.to_vec(),
            streaming: head.streaming,
        })
    }

    fn check_count(&self) -> Result<(), ResponseError> {
        if self.open.len() >= self.max_count || self.next == u32::MAX {
            return Err(ResponseError::HandleLimit);
        }
        Ok(())
    }

    fn check_bytes(&self, additional_bytes: usize) -> Result<(), ResponseError> {
        if additional_bytes > self.buffers.available() {
            return Err(ResponseError::BufferLimit);
        }
        Ok(())
    }

    pub(super) fn open(
        &mut self,
        dispatch: DispatchId,
        payload: &[u8],
    ) -> Result<ResponseHandle, ResponseError> {
        let head = self.decode_head(payload)?;
        self.retain(dispatch, Some(head))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn create(
        &mut self,
        dispatch: DispatchId,
        head: ResponseHead,
    ) -> Result<ResponseHandle, ResponseError> {
        self.check_count()?;
        self.retain(dispatch, Some(head))
    }

    /// The SDK still needs a handle to finish. Charge the slot alone and
    /// never let a failed allocation replace the original cancellation.
    pub(super) fn cancelled(
        &mut self,
        dispatch: DispatchId,
    ) -> Result<ResponseHandle, ResponseError> {
        self.check_count()
            .and_then(|()| self.retain(dispatch, None))
            .map_err(|_| ResponseError::Cancelled)
    }

    pub(super) fn discard_output(&mut self, handle: ResponseHandle) {
        let entry = self.open.get_mut(&handle).expect("newly issued response");
        self.buffers.refund(entry.output_bytes());
        entry.head = None;
    }

    fn retain(
        &mut self,
        dispatch: DispatchId,
        mut head: Option<ResponseHead>,
    ) -> Result<ResponseHandle, ResponseError> {
        if let Some(head) = &mut head {
            head.headers = std::mem::take(&mut head.headers)
                .into_boxed_slice()
                .into_vec();
            head.body = std::mem::take(&mut head.body).into_boxed_slice().into_vec();
        }
        let response = Response {
            dispatch,
            head,
            finished: false,
        };
        self.buffers
            .reserve(response.retained_bytes())
            .ok_or(ResponseError::BufferLimit)?;
        self.next += 1;
        let handle = ResponseHandle::from_guest(self.next).expect("monotonic handles start at one");
        self.open.insert(handle, response);
        Ok(handle)
    }

    /// Appends only after checking the aggregate byte ceiling, without retaining
    /// a separate allocation or metadata entry for each write.
    pub fn write(&mut self, handle: ResponseHandle, chunk: &[u8]) -> Result<usize, ResponseError> {
        let response = self
            .open
            .get_mut(&handle)
            .ok_or(ResponseError::NoSuchHandle)?;
        let head = response.head.as_mut().ok_or(ResponseError::Cancelled)?;
        if response.finished {
            return Err(ResponseError::AlreadyFinished);
        }
        if chunk.len() > self.buffers.available() {
            return Err(ResponseError::BufferLimit);
        }
        let body = &mut head.body;
        let previous_bytes = body.capacity();
        body.try_reserve_exact(chunk.len())
            .map_err(|_| ResponseError::BufferLimit)?;
        if self
            .buffers
            .reserve(body.capacity() - previous_bytes)
            .is_none()
        {
            *body = std::mem::take(body).into_boxed_slice().into_vec();
            self.buffers.refund(previous_bytes - body.capacity());
            return Err(ResponseError::BufferLimit);
        }
        body.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    /// Closes a live response against further writes.
    pub fn finish(&mut self, handle: ResponseHandle) -> Result<(), ResponseError> {
        let response = self
            .open
            .get_mut(&handle)
            .ok_or(ResponseError::NoSuchHandle)?;
        response.finished = true;
        Ok(())
    }

    /// Looks up a retained response.
    pub fn get(&self, handle: ResponseHandle) -> Option<&Response> {
        self.open.get(&handle)
    }

    /// Transfers a response and releases its retained-byte and count allowances.
    pub fn take(&mut self, handle: ResponseHandle) -> Option<Response> {
        let response = self.open.remove(&handle)?;
        self.buffers.refund(response.retained_bytes());
        Some(response)
    }

    /// Transfers a retained body to its requester with its byte charge.
    pub fn take_body(&mut self, handle: ResponseHandle) -> Option<Bytes> {
        let response = self.open.get_mut(&handle)?;
        let body = std::mem::take(&mut response.head.as_mut()?.body);
        Some(self.buffers.transfer(body))
    }

    pub fn copy_stream_payload(&self, payload: &[u8]) -> Option<Bytes> {
        let mut charge = self.buffers.share();
        charge.reserve(payload.len())?;
        Some(charge.transfer(payload.to_vec()))
    }

    /// Whether `handle` names a response that a dispatch other than `dispatch`
    /// created. An unknown handle is not foreign.
    pub fn is_foreign(&self, dispatch: DispatchId, handle: ResponseHandle) -> bool {
        self.open
            .get(&handle)
            .is_some_and(|response| response.dispatch != dispatch)
    }

    /// A finished streaming response of `dispatch`.
    pub fn finished_stream(&self, dispatch: DispatchId) -> Option<ResponseHandle> {
        self.open.iter().find_map(|(handle, response)| {
            (response.dispatch == dispatch && response.streaming().is_some() && response.finished)
                .then_some(*handle)
        })
    }

    /// Drops only the responses a dispatch left behind and releases their budget.
    pub fn end_dispatch(&mut self, dispatch: DispatchId) {
        self.open.retain(|_, response| {
            if response.dispatch == dispatch {
                self.buffers.refund(response.retained_bytes());
                false
            } else {
                true
            }
        });
    }

    /// Releases all response buffers when an instance is discarded.
    pub fn clear(&mut self) {
        self.open.clear();
        self.buffers.refund(self.buffers.held());
    }

    /// Whether a streaming response can still receive writes.
    #[cfg(test)]
    pub fn is_streaming(&self, handle: ResponseHandle) -> bool {
        self.open
            .get(&handle)
            .is_some_and(|response| response.streaming().is_some() && !response.finished)
    }
}

/// A response allocation, ownership or protocol refusal.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ResponseError {
    #[error("requester disconnected")]
    Cancelled,
    /// The handle is absent from this instance.
    #[error("no such response handle")]
    NoSuchHandle,
    /// The guest already closed the response.
    #[error("response already finished")]
    AlreadyFinished,
    /// The instance exhausted its response count or its non-reusable handle IDs.
    #[error("instance response handle limit exceeded")]
    HandleLimit,
    /// The instance cannot retain the additional metadata or body allocation.
    #[error("instance response-buffer byte limit exceeded")]
    BufferLimit,
    /// The head does not satisfy the complete canonical wire encoding.
    #[error("malformed response head: {0}")]
    Malformed(postcard::Error),
}

impl From<ResponseError> for StreamError {
    fn from(error: ResponseError) -> Self {
        match error {
            ResponseError::NoSuchHandle | ResponseError::AlreadyFinished => Self::Closed,
            ResponseError::Cancelled => Self::Cancelled,
            ResponseError::Malformed(_) => Self::InvalidHead,
            ResponseError::HandleLimit | ResponseError::BufferLimit => Self::Quota,
        }
    }
}

// ResponseHead owns its buffers, so the admission pass uses the same Serde
// struct/sequence representation while borrowing every string and byte slice.
// The nonempty-head test checks this mirror against the public wire encoding.
#[derive(Debug, PartialEq, Eq)]
struct HeadAllocation<'a> {
    status: u16,
    headers_bytes: usize,
    header_count: usize,
    body: &'a [u8],
    streaming: bool,
}

struct HeadAllocationSeed<'a, 'input> {
    max_bytes: usize,
    exceeded: &'a mut bool,
    headers: &'a mut [(&'input str, &'input str); MAX_GUEST_HEADERS],
}

impl<'de> DeserializeSeed<'de> for HeadAllocationSeed<'_, 'de> {
    type Value = HeadAllocation<'de>;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_struct(
            "ResponseHead",
            &["status", "headers", "body", "streaming"],
            self,
        )
    }
}

struct HeaderAllocationSeed<'a, 'input> {
    max_bytes: usize,
    exceeded: &'a mut bool,
    headers: &'a mut [(&'input str, &'input str); MAX_GUEST_HEADERS],
}

struct HeaderAllocation {
    bytes: usize,
    count: usize,
}

impl<'de> DeserializeSeed<'de> for HeaderAllocationSeed<'_, 'de> {
    type Value = HeaderAllocation;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for HeadAllocationSeed<'_, 'de> {
    type Value = HeadAllocation<'de>;
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a response head")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        let status = sequence
            .next_element()?
            .ok_or_else(|| Error::invalid_length(0, &self))?;
        let headers = sequence
            .next_element_seed(HeaderAllocationSeed {
                max_bytes: self.max_bytes.saturating_sub(size_of::<Response>()),
                exceeded: self.exceeded,
                headers: self.headers,
            })?
            .ok_or_else(|| Error::custom("missing response headers"))?;
        let body = sequence
            .next_element()?
            .ok_or_else(|| Error::custom("missing response body"))?;
        let streaming = sequence
            .next_element()?
            .ok_or_else(|| Error::custom("missing response streaming flag"))?;
        Ok(HeadAllocation {
            status,
            headers_bytes: headers.bytes,
            header_count: headers.count,
            body,
            streaming,
        })
    }
}

impl<'de> Visitor<'de> for HeaderAllocationSeed<'_, 'de> {
    type Value = HeaderAllocation;
    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("response header pairs")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        let mut text_bytes_left = MAX_GUEST_HEADER_BYTES;
        let mut bytes = 0usize;
        let mut count = 0usize;
        while let Some((name, value)) = sequence.next_element::<(&str, &str)>()? {
            let Some(left) = text_bytes_left
                .checked_sub(name.len())
                .and_then(|n| n.checked_sub(value.len()))
                .filter(|_| count < MAX_GUEST_HEADERS)
            else {
                *self.exceeded = true;
                return Err(Error::custom("response headers exceed the HTTP limits"));
            };
            text_bytes_left = left;
            let next_bytes = bytes
                .checked_add(size_of::<(String, String)>())
                .and_then(|bytes| bytes.checked_add(name.len()))
                .and_then(|bytes| bytes.checked_add(value.len()));
            match next_bytes {
                Some(next) if next <= self.max_bytes => bytes = next,
                Some(_) | None => {
                    *self.exceeded = true;
                    return Err(Error::custom("response header allocation limit exceeded"));
                }
            }
            self.headers[count] = (name, value);
            count += 1;
        }
        Ok(HeaderAllocation { bytes, count })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Default for ReplyHandles {
        fn default() -> Self {
            Self::new(
                crate::wasm_sandbox::resources::GuestResourceLimits::default().response_handles,
                isoplane_contracts::config::Limits::default().instance_memory_max,
            )
        }
    }

    fn head(streaming: bool) -> ResponseHead {
        ResponseHead {
            status: 200,
            headers: vec![],
            body: b"head".to_vec(),
            streaming,
        }
    }

    #[test]
    fn response_preflight_matches_every_field_of_the_owned_head() {
        let head = ResponseHead {
            status: 201,
            headers: vec![
                ("name".into(), "value".into()),
                ("other".into(), "field".into()),
            ],
            body: vec![0, 255, 1],
            streaming: true,
        };
        let encoded = postcard::to_allocvec(&head).expect("encode canonical head");
        let mut deserializer = postcard::Deserializer::from_bytes(&encoded);
        let mut exceeded = false;
        let allocation = HeadAllocationSeed {
            max_bytes: usize::MAX,
            exceeded: &mut exceeded,
            headers: &mut [("", ""); MAX_GUEST_HEADERS],
        }
        .deserialize(&mut deserializer)
        .expect("preflight wire shape matches");
        assert_eq!(
            allocation,
            HeadAllocation {
                status: head.status,
                headers_bytes: head.headers.len() * size_of::<(String, String)>()
                    + head
                        .headers
                        .iter()
                        .map(|(name, value)| name.len() + value.len())
                        .sum::<usize>(),
                header_count: head.headers.len(),
                body: &head.body,
                streaming: head.streaming
            }
        );
        assert!(
            deserializer
                .finalize()
                .expect("finish preflight")
                .is_empty(),
            "preflight consumes every wire field"
        );
        let table = ReplyHandles::new(
            1,
            (size_of::<Response>() + allocation.headers_bytes + head.body.len()) as u64,
        );
        assert_eq!(
            table.decode_head(&encoded).expect("boundary head decodes"),
            head
        );
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(matches!(
            table.decode_head(&trailing),
            Err(ResponseError::Malformed(_))
        ));
    }

    #[test]
    fn response_budgets_include_headers_and_release_only_the_ended_dispatch() {
        let bytes = (size_of::<Response>() + 4) as u64;
        let mut table = ReplyHandles::new(2, bytes * 2);
        let first = table
            .create(DispatchId::from_number(1), head(false))
            .expect("first fits");
        let second = table
            .create(DispatchId::from_number(2), head(false))
            .expect("exact aggregate boundary fits");
        assert_eq!(
            table.create(DispatchId::from_number(1), head(false)),
            Err(ResponseError::HandleLimit)
        );
        assert_eq!(table.write(first, b"x"), Err(ResponseError::BufferLimit));
        table.end_dispatch(DispatchId::from_number(1));
        assert!(table.get(second).is_some());
        let third = table
            .create(DispatchId::from_number(3), head(false))
            .expect("dispatch teardown releases budget");
        table.take(second).expect("take second");
        assert_eq!(table.write(third, b"four"), Ok(4), "take releases bytes");
        for _ in 0..1000 {
            assert_eq!(table.write(third, b""), Ok(0));
        }
        assert_eq!(
            table.buffers.held(),
            size_of::<Response>() + 8,
            "empty writes retain no chunk metadata"
        );
        table.clear();
        assert_eq!(table.buffers.held(), 0);
        assert!(table.open.is_empty());
        let headers = ResponseHead {
            headers: vec![(String::new(), String::new())],
            ..head(false)
        };
        let mut table = ReplyHandles::new(2, bytes);
        assert_eq!(
            table.create(DispatchId::from_number(1), headers),
            Err(ResponseError::BufferLimit),
            "even empty headers retain pair metadata"
        );
    }

    #[test]
    fn response_header_limits_apply_even_with_a_large_instance_budget() {
        let table = ReplyHandles::new(1, u64::MAX);
        let mut head = head(false);
        head.headers = vec![(String::new(), String::new()); MAX_GUEST_HEADERS];
        head.headers[0].1 = "a".repeat(MAX_GUEST_HEADER_BYTES);
        let decode = |head: &ResponseHead| table.decode_head(&postcard::to_allocvec(head).unwrap());
        assert_eq!(decode(&head).unwrap(), head);
        head.headers.push((String::new(), String::new()));
        assert_eq!(decode(&head), Err(ResponseError::BufferLimit));
        head.headers.pop();
        head.headers[0].0.push('x');
        assert_eq!(decode(&head), Err(ResponseError::BufferLimit));
    }

    #[test]
    fn head_preflight_rejects_metadata_before_allocating_or_scanning_the_rest() {
        let table = ReplyHandles::new(
            1,
            (size_of::<Response>() + size_of::<(String, String)>()) as u64,
        );
        let head = ResponseHead {
            status: 200,
            headers: vec![(String::new(), String::new()); 128],
            body: vec![],
            streaming: false,
        };
        let mut encoded = postcard::to_allocvec(&head).expect("encode metadata attack");
        encoded.truncate(12);
        assert_eq!(
            table.decode_head(&encoded),
            Err(ResponseError::BufferLimit),
            "header budget must reject before the deliberately missing body"
        );
        assert_eq!(table.buffers.held(), 0);
        assert!(table.open.is_empty());
        let zero = ReplyHandles::new(0, u64::MAX);
        assert_eq!(
            zero.decode_head(&[]),
            Err(ResponseError::HandleLimit),
            "count rejection precedes decode"
        );
        let zero = ReplyHandles::new(1, 0);
        assert_eq!(
            zero.decode_head(&postcard::to_allocvec(&super::tests::head(false)).expect("encode")),
            Err(ResponseError::BufferLimit)
        );
    }

    #[test]
    fn handles_are_never_zero() {
        let mut t = ReplyHandles::default();
        assert_ne!(
            t.create(DispatchId::from_number(1), head(false))
                .expect("create")
                .number(),
            0,
            "0 means `no response` in PollStatus::Done"
        );
    }

    #[test]
    fn streaming_appends_after_done() {
        let mut t = ReplyHandles::default();
        let h = t
            .create(DispatchId::from_number(1), head(true))
            .expect("create");
        assert!(
            t.is_streaming(h),
            "an unfinished streaming response is open"
        );
        t.write(h, b"-one").expect("write");
        t.write(h, b"-two").expect("write");
        t.finish(h).expect("finish");
        assert!(!t.is_streaming(h), "a finished response is no longer open");
        assert_eq!(
            t.take(h).expect("the response").body(),
            b"head-one-two",
            "chunks follow the head in write order"
        );
    }

    #[test]
    fn writes_after_finish_are_refused() {
        let mut t = ReplyHandles::default();
        let h = t
            .create(DispatchId::from_number(1), head(true))
            .expect("create");
        t.finish(h).expect("finish");
        assert_eq!(
            t.write(h, &[1]),
            Err(ResponseError::AlreadyFinished),
            "a finished response takes no more chunks"
        );
        assert_eq!(
            t.write(ResponseHandle::from_guest(999).unwrap(), &[1]),
            Err(ResponseError::NoSuchHandle),
            "an unknown handle is refused"
        );
    }
}
