use isoplane_contracts::identity::DispatchId;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct TraceSpans {
    next: i32,
    names_bytes: usize,
    open: HashMap<i32, GuestSpan>,
}

pub(super) struct GuestSpan {
    pub(super) dispatch: DispatchId,
    pub(super) name: Box<str>,
    pub(super) began_ms: u64,
}

impl TraceSpans {
    pub(super) fn begin(
        &mut self,
        dispatch: DispatchId,
        payload: &[u8],
        began_ms: u64,
        limits: crate::wasm_sandbox::resources::GuestResourceLimits,
    ) -> Option<i32> {
        if self.open.len() >= limits.trace_spans {
            return None;
        }
        let name_bytes = payload.utf8_chunks().try_fold(0usize, |bytes, chunk| {
            bytes
                .checked_add(chunk.valid().len())?
                .checked_add(if chunk.invalid().is_empty() { 0 } else { 3 })
        })?;
        if name_bytes > limits.trace_name_bytes.saturating_sub(self.names_bytes) {
            return None;
        }
        let id = self.next.checked_add(1)?;
        let name = String::from_utf8_lossy(payload)
            .into_owned()
            .into_boxed_str();
        self.next = id;
        self.names_bytes += name.len();
        self.open.insert(
            id,
            GuestSpan {
                dispatch,
                name,
                began_ms,
            },
        );
        Some(id)
    }

    pub(super) fn end(&mut self, id: i32) -> Option<GuestSpan> {
        let span = self.open.remove(&id)?;
        self.names_bytes -= span.name.len();
        Some(span)
    }

    pub(super) fn clear(&mut self) {
        self.open.clear();
        self.names_bytes = 0;
    }

    pub(super) fn end_dispatch(&mut self, dispatch: DispatchId) -> usize {
        let before = self.open.len();
        self.open.retain(|_, span| {
            if span.dispatch == dispatch {
                self.names_bytes -= span.name.len();
                false
            } else {
                true
            }
        });
        before - self.open.len()
    }
}

#[cfg(feature = "test-util")]
impl TraceSpans {
    pub(super) fn usage(&self) -> (usize, usize) {
        (self.open.len(), self.names_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_limits_count_lossy_utf8_bytes_and_release_capacity() {
        let mut spans = TraceSpans::default();
        let limits = crate::wasm_sandbox::resources::GuestResourceLimits {
            trace_spans: 2,
            trace_name_bytes: 6,
            ..Default::default()
        };
        let first = spans
            .begin(DispatchId::from_number(1), &[0xff], 10, limits)
            .expect("replacement character fits");
        assert_eq!(spans.names_bytes, 3);
        let second = spans
            .begin(DispatchId::from_number(2), b"abc", 10, limits)
            .expect("exact byte boundary fits");
        assert!(
            spans
                .begin(DispatchId::from_number(1), b"", 10, limits)
                .is_none(),
            "empty names still consume the count allowance"
        );
        assert!(spans.end(first).is_some());
        assert!(
            spans
                .begin(DispatchId::from_number(1), b"abcd", 10, limits)
                .is_none(),
            "aggregate byte allowance applies across dispatches"
        );
        let third = spans
            .begin(DispatchId::from_number(1), b"abc", 10, limits)
            .expect("ended span releases its bytes");
        assert!(third > second, "stale handles cannot address a new span");
        spans.end_dispatch(DispatchId::from_number(1));
        assert_eq!(spans.names_bytes, 3);
        assert!(
            spans.open.contains_key(&second),
            "another dispatch retains its span"
        );
        spans.end_dispatch(DispatchId::from_number(2));
        assert_eq!(spans.names_bytes, 0);
    }

    #[test]
    fn disabled_trace_limits_and_exhausted_ids_refuse_without_allocating() {
        for limits in [
            crate::wasm_sandbox::resources::GuestResourceLimits {
                trace_spans: 0,
                ..Default::default()
            },
            crate::wasm_sandbox::resources::GuestResourceLimits {
                trace_name_bytes: 0,
                ..Default::default()
            },
        ] {
            let mut spans = TraceSpans::default();
            assert!(spans
                .begin(DispatchId::from_number(1), b"a", 1, limits)
                .is_none());
            assert!(spans.open.is_empty());
            assert_eq!(spans.names_bytes, 0);
        }
        let mut spans = TraceSpans {
            next: i32::MAX,
            ..Default::default()
        };
        assert!(spans
            .begin(DispatchId::from_number(1), b"a", 1, Default::default())
            .is_none());
        assert!(spans.open.is_empty());
    }
}
