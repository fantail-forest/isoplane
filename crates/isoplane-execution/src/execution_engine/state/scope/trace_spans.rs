use super::LivePlatform;
#[cfg(test)]
mod tests {
    use super::super::tests::{call, ctx};
    use super::*;
    use isoplane_sandbox::wasm_sandbox::testing::PlatformServices;
    use std::sync::Arc;

    #[test]
    fn discarding_an_instance_releases_trace_and_response_buffers_while_its_context_is_retained() {
        let context = ctx();
        context.begin_dispatch(1, 1);
        let mut bindings = LivePlatform::new(context.clone());
        assert_ne!(
            bindings.call_sync(call("trace_span_begin", b"retained", [0; 3])),
            0
        );
        let response = context
            .test_platform()
            .inspect_responses()
            .create(
                1,
                isoplane_contracts::guest::invocation::ResponseHead {
                    status: 200,
                    headers: vec![],
                    body: b"retained".to_vec(),
                    streaming: false,
                },
            )
            .expect("retain response");
        context.release_native_resources();
        assert_eq!(context.test_platform().trace_usage(), (0, 0));
        assert!(context
            .test_platform()
            .inspect_responses()
            .get(response)
            .is_none());
    }

    #[test]
    fn ending_a_dispatch_releases_its_unfinished_spans_and_resets_drop_accounting() {
        let mut context = ctx();
        Arc::get_mut(&mut context)
            .expect("new context")
            .configure_resources(isoplane_sandbox::wasm_sandbox::GuestResourceLimits {
                trace_spans: 1,
                trace_name_bytes: 4,
                ..Default::default()
            });
        let mut bindings = LivePlatform::new(context.clone());
        for dispatch in 1..=8 {
            context.begin_dispatch(dispatch, dispatch);
            assert_ne!(
                bindings.call_sync(call("trace_span_begin", b"name", [0; 3])),
                0
            );
            assert_eq!(
                bindings.call_sync(call("trace_span_begin", b"name", [0; 3])),
                0
            );
            assert_eq!(context.current().scope.dropped_spans(), 1);
            assert_eq!(
                context.take_trap(),
                None,
                "diagnostic truncation cannot kill the application"
            );
            context.end_dispatch(dispatch);
            assert_eq!(context.test_platform().trace_usage(), (0, 0));
        }
    }
}
