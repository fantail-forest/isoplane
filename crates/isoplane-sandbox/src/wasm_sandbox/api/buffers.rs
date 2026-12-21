use bytes::Bytes;
use std::sync::{
    atomic::{AtomicUsize, Ordering::Relaxed},
    Arc,
};

/// An instance shares a single retained-byte limit across replies and
/// outbound requests. Each owner refunds only the bytes it still holds.
pub(in crate::wasm_sandbox) struct RetainedBytes {
    available: Arc<AtomicUsize>,
    held: usize,
}

impl RetainedBytes {
    pub fn new(limit: u64) -> Self {
        Self {
            available: Arc::new(AtomicUsize::new(
                usize::try_from(limit).unwrap_or(usize::MAX),
            )),
            held: 0,
        }
    }

    /// Start another reservation against the same limit, without transferring any bytes.
    pub fn share(&self) -> Self {
        Self {
            available: self.available.clone(),
            held: 0,
        }
    }

    pub fn available(&self) -> usize {
        self.available.load(Relaxed)
    }

    pub fn held(&self) -> usize {
        self.held
    }

    pub fn header_bytes(headers: &Vec<(String, String)>) -> usize {
        headers.capacity() * size_of::<(String, String)>()
            + headers
                .iter()
                .map(|(name, value)| name.capacity() + value.capacity())
                .sum::<usize>()
    }

    pub fn reserve(&mut self, bytes: usize) -> Option<()> {
        self.available
            .fetch_update(Relaxed, Relaxed, |free| free.checked_sub(bytes))
            .ok()?;
        self.held += bytes;
        Some(())
    }

    pub fn refund(&mut self, bytes: usize) {
        self.held = self
            .held
            .checked_sub(bytes)
            .expect("refund exceeds retained bytes");
        self.available.fetch_add(bytes, Relaxed);
    }

    /// Move an existing charge with a payload. Cloning or slicing the bytes
    /// keeps the original allocation charged through its last consumer.
    pub fn transfer(&mut self, body: Vec<u8>) -> Bytes {
        let mut charge = self.share();
        charge.held = body.capacity();
        self.held = self
            .held
            .checked_sub(charge.held)
            .expect("payload is not charged");
        Bytes::from_owner(Payload {
            body,
            _charge: charge,
        })
    }
}

impl Drop for RetainedBytes {
    fn drop(&mut self) {
        self.available.fetch_add(self.held, Relaxed);
    }
}

struct Payload {
    body: Vec<u8>,
    _charge: RetainedBytes,
}

impl AsRef<[u8]> for Payload {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}
