use crate::bindings::Recorder;
use crate::dotnet::{budget, fixture, Fixture, GuestRuntime, Request};
use isoplane_contracts::identity::DispatchId;
use isoplane_sandbox::wasm_sandbox::{
    testing::{PrivateStore, StoreBackend},
    Completion,
};

fn activation(runtime: GuestRuntime) -> &'static Fixture {
    fixture("isoplane_guest_dotnet_activation", runtime)
}

fn request(instance: &mut PrivateStore, recorder: &Recorder, path: &str) -> Vec<u8> {
    Request::get(path)
        .now_ms(1_700_000_000_000)
        .answer(instance, recorder)
}

/// Returns the probe after initialization and before it receives its first dispatch.
fn prepared_activation(runtime: GuestRuntime) -> PrivateStore {
    let (mut original, recorder) = activation(runtime).activate_with_entropy(0x21);
    *recorder.runtime_configuration.lock() = Some(br#"{"probe":"captured"}"#.to_vec());
    let initialized = original.run_initialize(budget());
    assert_eq!(
        initialized.completion,
        Completion::Done,
        "the activation fixture must initialize"
    );
    assert!(
        !recorder.entropy_draws.lock().is_empty(),
        "the probe must seed its generator during pre-initialisation, so the template holds it"
    );
    original
}

fn cloned_instance(runtime: GuestRuntime) -> (PrivateStore, Recorder) {
    activation(runtime).restore_from(prepared_activation(runtime), 0x31)
}

fn cloned_instances(runtime: GuestRuntime) -> Vec<(PrivateStore, Recorder)> {
    clone_twice(activation(runtime), prepared_activation(runtime))
}

/// Initializes the ASP.NET fixture through its warmup requests before capture.
fn initialized_aspnet(fixture: &Fixture, settings: Option<Vec<u8>>) -> PrivateStore {
    let (mut original, recorder) = fixture.activate_with_entropy(0x21);
    *recorder.runtime_configuration.lock() = settings;
    let initialized = original.run_initialize(budget());
    assert_eq!(
        initialized.completion,
        Completion::Done,
        "the ASP.NET fixture must initialize"
    );
    original
}

fn clone_twice(fixture: &Fixture, mut original: PrivateStore) -> Vec<(PrivateStore, Recorder)> {
    let state = original
        .capture_mutable_state()
        .expect("the warm heap must be capturable");
    let memory = original.memory().to_vec();
    drop(original);
    [0x31, 0x71]
        .into_iter()
        .map(|first_byte| {
            let (mut instance, recorder) = fixture.activate_with_entropy(first_byte);
            instance
                .restore_mutable_state(&state)
                .expect("both activations must restore the same captured managed state");
            instance.memory().copy_from_slice(&memory);
            (instance, recorder)
        })
        .collect()
}

/// Reads a fixture response header, acknowledging each write of the ASP.NET response.
fn response_header(
    instance: &mut PrivateStore,
    recorder: &Recorder,
    path: &str,
    header: &str,
) -> String {
    let mut outcome = Request::get(path).dispatch(instance);
    for _ in 0..8 {
        if outcome.completion != Completion::Parked {
            break;
        }
        let (future, result) = recorder
            .take_ready(1)
            .expect("a parked ASP.NET response must request a slice or await a write");
        outcome = instance.wake(DispatchId::from_number(1), future, &result, budget());
    }
    assert_eq!(
        outcome.completion,
        Completion::Done,
        "the ASP.NET fixture must answer {path}: {outcome:?}"
    );
    let response = recorder
        .responses
        .lock()
        .pop()
        .expect("the ASP.NET fixture must respond");
    response
        .headers
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(header))
        .map(|(_, value)| value)
        .expect("the fixture must set the requested header")
}

/// One draw from each of two activations of one template.
fn draws(runtime: GuestRuntime, path: &str) -> Vec<Vec<u8>> {
    cloned_instances(runtime)
        .into_iter()
        .map(|(mut instance, recorder)| request(&mut instance, &recorder, path))
        .collect()
}

fn assert_activations_draw_apart(runtime: GuestRuntime, path: &str, generator: &str) {
    let draws = draws(runtime, path);
    assert_ne!(
        draws[0], draws[1],
        "two activations of one template must not replay the {generator} state the snapshot holds"
    );
}

fn guid_bytes(draw: &[u8]) -> Option<[u8; 16]> {
    let mut bytes = <[u8; 16]>::try_from(draw).ok()?;
    // Guid.ToByteArray uses little-endian order for the version field.
    bytes[7] = (bytes[7] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Some(bytes)
}

in_mono_runtime! {
    fn each_clone_draws_its_guids_from_its_own_host(runtime: GuestRuntime) {
        let mut identifiers = std::collections::BTreeSet::new();
        for (mut instance, recorder) in cloned_instances(runtime) {
            for _ in 0..2 {
                let before = recorder.entropy_draws.lock().len();
                let guid = request(&mut instance, &recorder, "/guid");
                let draws = recorder.entropy_draws.lock();
                assert!(
                    draws[before..].iter().filter_map(|draw| guid_bytes(draw)).any(|bytes| bytes == guid.as_slice()),
                    "Guid.NewGuid must use a fresh 16-byte draw from this instance's host"
                );
                assert!(identifiers.insert(guid), "GUIDs must be distinct across requests and clones");
            }
        }
    }

    fn the_runtimes_shared_generator_is_reseeded_in_each_activation(runtime: GuestRuntime) {
        assert_activations_draw_apart(runtime, "/shared-draw", "Random.Shared");
    }

    fn the_runtimes_trace_id_generator_is_reseeded_in_each_activation(runtime: GuestRuntime) {
        assert_activations_draw_apart(runtime, "/trace-id", "trace identifier");
    }

    fn a_generator_an_app_created_without_a_seed_is_reseeded_in_each_activation(runtime: GuestRuntime) {
        assert_activations_draw_apart(runtime, "/unseeded-draw", "unseeded Random");
        assert_activations_draw_apart(runtime, "/unseeded-derived-draw", "unseeded derived Random");
    }

    fn aspnet_request_identifiers_differ_between_activations(runtime: GuestRuntime) {
        let fixture = fixture("isoplane_guest_aspnet", runtime);
        let original = initialized_aspnet(fixture, None);
        let identifiers: Vec<_> = clone_twice(fixture, original)
            .into_iter()
            .map(|(mut instance, recorder)| response_header(&mut instance, &recorder, "/request-id", "x-request-id"))
            .collect();
        assert_ne!(
            identifiers[0], identifiers[1],
            "two activations of one template must not number their requests alike"
        );
    }

    fn aspnet_key_stores_reload_with_instance_settings_before_starting_callbacks(runtime: GuestRuntime) {
        let fixture = fixture("isoplane_guest_aspnet", runtime);
        let original = initialized_aspnet(fixture, Some(br#"{"KeyStoreProbe":"preparation"}"#.to_vec()));
        let (mut instance, recorder) = fixture.restore_from(original, 0x31);
        *recorder.runtime_configuration.lock() = Some(br#"{"KeyStoreProbe":"activation"}"#.to_vec());
        assert_eq!(response_header(&mut instance, &recorder, "/key-store", "x-key-store"), "activation");
    }

    fn a_generator_given_a_fixed_seed_keeps_its_sequence_in_every_activation(runtime: GuestRuntime) {
        let draws = draws(runtime, "/fixed-seed-draw");
        assert_eq!(
            draws[0], draws[1],
            "a generator seeded by the app is deterministic by request and must not be reseeded"
        );
    }

    fn initialization_can_capture_settings_before_activation(runtime: GuestRuntime) {
        for (mut instance, recorder) in cloned_instances(runtime) {
            assert_eq!(request(&mut instance, &recorder, "/prepared-setting"), b"captured",
                "the SDK must allow initialization-time settings and retain them in each clone");
        }
    }

    fn initialization_hook_state_is_captured_before_instances_are_cloned(runtime: GuestRuntime) {
        for (mut instance, recorder) in cloned_instances(runtime) {
            assert_eq!(
                request(&mut instance, &recorder, "/initializations"),
                b"1",
                "each clone must inherit the completed initialization hook"
            );
            assert_eq!(
                request(&mut instance, &recorder, "/initializations"),
                b"1",
                "request handling must not rerun template initialization"
            );
        }
    }

    fn a_generator_seeded_before_the_snapshot_is_reseeded_from_each_activations_host(runtime: GuestRuntime) {
        let mut draws = Vec::new();
        for (mut instance, recorder) in cloned_instances(runtime) {
            let before = recorder.entropy_draws.lock().len();
            let draw = request(&mut instance, &recorder, "/draw");
            assert!(
                recorder.entropy_draws.lock().len() > before,
                "the activation hook must reseed from this activation's host"
            );
            draws.push(draw);
        }
        assert_ne!(
            draws[0], draws[1],
            "two activations of one template must not replay the generator the snapshot holds"
        );
    }

    fn prepared_background_work_waits_for_startup_and_runs_afterwards(runtime: GuestRuntime) {
        let (mut instance, recorder) = cloned_instance(runtime);
        let ready = isoplane_contracts::guest::result::ResultRecord::Ok(Vec::new());
        let background = DispatchId::BACKGROUND;
        let wake = instance.wake(background, 0, &ready, budget());
        assert_eq!(wake.completion, Completion::Done);

        let first = Request::get("/prepared-work").dispatch(&mut instance);
        assert_eq!(first.completion, Completion::Parked, "the starting callback yields");
        let wake = instance.wake(background, 0, &ready, budget());
        assert_eq!(wake.completion, Completion::Done);
        let (future, result) = recorder
            .take_ready(1)
            .expect("the starting callback requested a slice");
        let response = instance.wake(DispatchId::from_number(1), future, &result, budget());
        assert_eq!(response.completion, Completion::Done, "{response:?}");
        assert_eq!(recorder.responses.lock().pop().expect("first response").body, b"waiting");

        let (future, result) = recorder
            .take_ready(background.number())
            .expect("activation must release prepared work");
        let wake = instance.wake(background, future, &result, budget());
        assert_eq!(wake.completion, Completion::Done);
        assert_eq!(request(&mut instance, &recorder, "/prepared-work"), b"after-start");
    }

    fn the_hook_fires_once_per_activation_and_not_on_a_later_dispatch(runtime: GuestRuntime) {
        let (mut instance, recorder) = cloned_instance(runtime);
        assert_eq!(
            request(&mut instance, &recorder, "/activations"),
            b"1",
            "the first dispatch of an activation raises the hook once"
        );
        assert_eq!(
            request(&mut instance, &recorder, "/activations"),
            b"1",
            "a later dispatch of the same activation must not raise it again"
        );
    }
}
