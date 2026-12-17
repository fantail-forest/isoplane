use super::LivePlatform;
use isoplane_sandbox::wasm_sandbox::platform::GUEST_LOG_TARGET;
#[cfg(test)]
mod tests {
    use super::super::tests::call;
    use super::*;
    use crate::test_events::Events;
    use isoplane_sandbox::wasm_sandbox::PlatformServices;
    use std::sync::Arc;
    use {
        crate::execution_engine::state::scope::InstanceExecution,
        isoplane_sandbox::wasm_sandbox::platform::ApplicationPolicy,
    };

    fn ctx(events: &Events) -> Arc<InstanceExecution> {
        Arc::new(InstanceExecution::new(
            isoplane_contracts::identity::InstanceId::issue().unwrap(),
            ApplicationPolicy {
                module: isoplane_contracts::identity::Revision::new(events.app(), "v1"),
                tenant: "t".into(),
                limits: Default::default(),
                allowlist: None,
            },
            Arc::new(crate::execution_engine::accounting::ApplicationUsage::new()),
            None,
        ))
    }

    fn logs(events: &Events) -> Vec<serde_json::Map<String, serde_json::Value>> {
        events
            .recorded()
            .into_iter()
            .filter(|event| event.target == GUEST_LOG_TARGET)
            .map(|event| event.fields)
            .collect()
    }

    #[test]
    fn the_largest_configured_log_budget_cannot_wrap() {
        let events = Events::new("guest-log");
        let mut context = ctx(&events);
        Arc::get_mut(&mut context)
            .expect("new context has no other owner")
            .configure_resources(
                isoplane_sandbox::wasm_sandbox::resources::GuestResourceLimits {
                    log_bytes_per_dispatch: u32::MAX,
                    ..Default::default()
                },
            );
        context.current().scope.set_log_usage(u32::MAX - 1);
        let mut bindings = LivePlatform::new(context.clone());
        bindings.call_sync(call("log_emit", b"a", [2, 0, 0]));
        bindings.call_sync(call("log_emit", b"b", [2, 0, 0]));
        assert_eq!(
            logs(&events).len(),
            1,
            "the largest configured allowance must reject bytes beyond its boundary"
        );
    }

    #[test]
    fn configured_log_limits_bound_emitted_bytes() {
        for (bytes, expected) in [(3, 1), (100, 2), (0, 0)] {
            let events = Events::new("guest-log");
            let mut context = ctx(&events);
            Arc::get_mut(&mut context)
                .expect("new context has no other owner")
                .configure_resources(
                    isoplane_sandbox::wasm_sandbox::resources::GuestResourceLimits {
                        log_bytes_per_dispatch: bytes,
                        ..Default::default()
                    },
                );
            context.begin_dispatch(1, 1);
            let mut bindings = LivePlatform::new(context.clone());
            bindings.call_sync(call("log_emit", b"abc", [2, 0, 0]));
            bindings.call_sync(call("log_emit", b"d", [2, 0, 0]));
            assert_eq!(
                logs(&events).len(),
                expected,
                "configured log allowances must be enforced"
            );
        }
    }

    #[test]
    fn log_levels_outside_the_canonical_range_are_recorded_as_errors_without_a_trap() {
        for level in [5, 256, u64::MAX] {
            let events = Events::new("guest-log");
            let context = ctx(&events);
            context.begin_dispatch(1, 1);
            let mut bindings = LivePlatform::new(context.clone());
            bindings.call_sync(call("log_emit", b"unknown severity", [level, 0, 0]));
            bindings.call_sync(call("log_emit", b"again", [level, 0, 0]));
            assert_eq!(
                context.take_trap(),
                None,
                "an unknown log severity must not end the instance"
            );
            let records = logs(&events);
            assert_eq!(records.len(), 2, "both lines reach the customer");
            assert!(
                records.iter().all(|record| record["level"] == 4),
                "an unknown severity is recorded as an error, never wrapped into a lower level"
            );
            let reports = events
                .recorded()
                .into_iter()
                .filter(|event| {
                    event.target != GUEST_LOG_TARGET && event.fields.contains_key("level")
                })
                .count();
            assert_eq!(
                reports, 1,
                "the operator hears of the guest's mistake once for the dispatch, outside the guest log"
            );
        }
    }

    #[test]
    fn log_volume_accepts_the_boundary_and_cannot_wrap_back_into_a_fresh_allowance() {
        let events = Events::new("guest-log");
        let context = ctx(&events);
        context.begin_dispatch(1, 1);
        let mut bindings = LivePlatform::new(context.clone());
        bindings.call_sync(call(
            "log_emit",
            &vec![b'x'; context.platform.guest_resources.log_bytes_per_dispatch as usize],
            [2, 0, 0],
        ));
        bindings.call_sync(call("log_emit", b"one byte over", [2, 0, 0]));
        assert_eq!(
            logs(&events).len(),
            1,
            "the exact log-byte boundary is accepted and subsequent bytes are refused"
        );
        context.current().scope.set_log_usage(u32::MAX);
        bindings.call_sync(call("log_emit", b"cannot wrap", [2, 0, 0]));
        assert_eq!(
            logs(&events).len(),
            1,
            "overflow cannot reset a dispatch's exhausted log allowance"
        );
        context.begin_dispatch(2, 2);
        bindings.call_sync(call("log_emit", b"new dispatch", [2, 0, 0]));
        assert_eq!(
            logs(&events).len(),
            2,
            "a new dispatch obtains its own log allowance"
        );
    }

    #[test]
    fn logs_are_structured_charged_and_bounded() {
        let events = Events::new("guest-log");
        let c = ctx(&events);
        c.begin_dispatch(10, 1);
        let mut b = LivePlatform::new(c.clone());
        b.call_sync(call("log_emit", b"{\"msg\":\"hello\"}", [2, 0, 0]));
        assert_eq!(logs(&events).len(), 1, "the line is emitted");
        assert_eq!(logs(&events)[0]["level"], 2, "with its level");

        let big = vec![b'x'; 64 * 1024];
        for _ in 0..8 {
            b.call_sync(call("log_emit", &big, [2, 0, 0]));
        }
        assert!(
            logs(&events).len() < 9,
            "the per-dispatch log byte cap did not bite"
        );
        c.begin_dispatch(11, 2);
        b.call_sync(call("log_emit", b"after", [2, 0, 0]));
        assert!(
            logs(&events).iter().any(|l| l["fields"] == "after"),
            "a new dispatch gets a fresh allowance"
        );
    }
}
