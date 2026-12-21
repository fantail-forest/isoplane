use isoplane_contracts::identity::DispatchId;
use parking_lot::Mutex;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) struct SpanId(pub i32);

#[derive(Default)]
pub(super) struct TraceSpans(Mutex<OpenSpans>);

#[derive(Default)]
struct OpenSpans {
    next: i32,
    names_bytes: usize,
    open: HashMap<SpanId, GuestSpan>,
}

struct GuestSpan {
    dispatch: DispatchId,
    name: Box<str>,
    began_ms: u64,
}

impl TraceSpans {
    pub(super) fn begin(
        &self,
        dispatch: DispatchId,
        payload: &[u8],
        began_ms: u64,
        limits: crate::wasm_sandbox::resources::GuestResourceLimits,
    ) -> Option<SpanId> {
        let mut spans = self.0.lock();
        if spans.open.len() >= limits.trace_spans {
            return None;
        }
        let name_bytes = payload.utf8_chunks().try_fold(0usize, |bytes, chunk| {
            bytes
                .checked_add(chunk.valid().len())?
                .checked_add(if chunk.invalid().is_empty() { 0 } else { 3 })
        })?;
        if name_bytes > limits.trace_name_bytes.saturating_sub(spans.names_bytes) {
            return None;
        }
        let id = SpanId(spans.next.checked_add(1)?);
        let name = String::from_utf8_lossy(payload)
            .into_owned()
            .into_boxed_str();
        spans.next = id.0;
        spans.names_bytes += name.len();
        spans.open.insert(
            id,
            GuestSpan {
                dispatch,
                name,
                began_ms,
            },
        );
        Some(id)
    }

    pub(super) fn end(&self, id: SpanId, tenant: &str) -> bool {
        let span = {
            let mut spans = self.0.lock();
            let Some(span) = spans.open.remove(&id) else {
                return false;
            };
            spans.names_bytes -= span.name.len();
            span
        };
        tracing::debug!(tenant = %tenant, dispatch = span.dispatch.number(), span = %span.name,
            began_ms = span.began_ms, "span end");
        true
    }

    pub(super) fn clear(&self) {
        let mut spans = self.0.lock();
        spans.open.clear();
        spans.names_bytes = 0;
    }

    pub(super) fn end_dispatch(&self, dispatch: DispatchId) -> usize {
        let OpenSpans {
            open, names_bytes, ..
        } = &mut *self.0.lock();
        let before = open.len();
        open.retain(|_, span| {
            if span.dispatch == dispatch {
                *names_bytes -= span.name.len();
                return false;
            }
            true
        });
        before - open.len()
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(super) fn usage(&self) -> (usize, usize) {
        let spans = self.0.lock();
        (spans.open.len(), spans.names_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_limits_count_lossy_utf8_bytes_and_release_capacity() {
        let spans = TraceSpans::default();
        let limits = crate::wasm_sandbox::resources::GuestResourceLimits {
            trace_spans: 2,
            trace_name_bytes: 6,
            ..Default::default()
        };
        let first = spans
            .begin(DispatchId::from_number(1), &[0xff], 10, limits)
            .expect("replacement character fits");
        assert_eq!(spans.usage().1, 3);
        let second = spans
            .begin(DispatchId::from_number(2), b"abc", 10, limits)
            .expect("exact byte boundary fits");
        assert!(
            spans
                .begin(DispatchId::from_number(1), b"", 10, limits)
                .is_none(),
            "empty names still consume the count allowance"
        );
        assert!(spans.end(first, "test"));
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
        assert_eq!(spans.usage().1, 3);
        assert!(
            spans.0.lock().open.contains_key(&second),
            "another dispatch retains its span"
        );
        spans.end_dispatch(DispatchId::from_number(2));
        assert_eq!(spans.usage().1, 0);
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
            let spans = TraceSpans::default();
            assert!(spans
                .begin(DispatchId::from_number(1), b"a", 1, limits)
                .is_none());
            assert_eq!(spans.usage().0, 0);
            assert_eq!(spans.usage().1, 0);
        }
        let spans = TraceSpans::default();
        spans.0.lock().next = i32::MAX;
        assert!(spans
            .begin(DispatchId::from_number(1), b"a", 1, Default::default())
            .is_none());
        assert_eq!(spans.usage().0, 0);
    }
}
