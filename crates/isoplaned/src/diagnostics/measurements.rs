use crate::testing::{measured::*, StandaloneFixture};
use isoplane_harness::fakes::{FakeBehaviour, Step};
use std::sync::Arc;
use std::time::Duration;

fn scrape(fixture: Arc<StandaloneFixture>) -> String {
    super::prometheus::render("node", fixture.snapshot())
}

#[test]
fn the_public_scrape_includes_reactor_work_after_dispatch_completion_and_retirement() {
    let (_directory, fixture) = server();
    let engine = fixture.engine();
    let mut behaviour = FakeBehaviour::done();
    behaviour.slice_occupancy = Some(Duration::from_millis(2));
    let module = register(engine, behaviour);
    assert_eq!(dispatch(engine, &module).status, 200);
    let meters = engine.meters(&module).expect("application meter");
    meters.record_interval(Some(3_000_000));
    let text = scrape(fixture.clone());
    assert!(
        text.lines()
            .any(|line| line == "isoplane_occupancy_ms_total{node=\"node\"} 5"),
        "the scrape must include both the guest slice and reactor interval: {text}"
    );
    register(engine, FakeBehaviour::done());
    meters.record_interval(Some(250_000));
    let text = scrape(fixture.clone());
    assert!(
        text.lines()
            .any(|line| line == "isoplane_occupancy_ms_total{node=\"node\"} 5.25"),
        "retirement and replacement must retain lifetime usage and late reactor polls: {text}"
    );
    engine.shutdown_blocking();
}

#[test]
fn the_public_scrape_counts_a_refused_instance_transition() {
    let (_directory, fixture) = server();
    let engine = fixture.engine().clone();
    let (entered, started) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let module = register(
        &engine,
        FakeBehaviour::program([Step::Hold {
            entered,
            release: Arc::new(parking_lot::Mutex::new(held)),
        }]),
    );
    let refused = "isoplane_instance_transitions_refused_total{node=\"node\"}";
    let text = scrape(fixture.clone());
    assert!(
        text.lines().any(|line| line == format!("{refused} 0")),
        "the series exists before any refusal: {text}"
    );
    let running = {
        let engine = engine.clone();
        std::thread::spawn(move || dispatch(&engine, &module))
    };
    started
        .recv_timeout(Duration::from_secs(10))
        .expect("the slice must start");
    engine
        .slot(engine.resident_ids()[0])
        .expect("the running instance")
        .discard();
    drop(release);
    assert_eq!(
        running.join().expect("dispatch thread").status,
        200,
        "the dispatch whose instance was lost is still answered"
    );
    // The engine answers a dispatch before it returns the instance to its
    // pool, which is where the park is refused. Stopping the engine joins
    // the thread doing that.
    engine.shutdown_blocking();
    let text = scrape(fixture.clone());
    assert!(
        text.lines().any(|line| line == format!("{refused} 1")),
        "the refused park of the discarded instance is counted: {text}"
    );
}

#[test]
fn the_public_scrape_counts_breaker_rejections_and_keeps_them_after_a_deploy() {
    let (_directory, fixture) = server();
    let engine = fixture.engine();
    let module = register(engine, FakeBehaviour::program([Step::HardKill]));
    assert_eq!(
        dispatch(engine, &module).completion,
        isoplane_sandbox::wasm_sandbox::Completion::BudgetKill
    );
    for _ in 0..2 {
        assert_eq!(
            dispatch(engine, &module).trap.as_deref(),
            Some("breaker_open")
        );
    }
    let before = scrape(fixture.clone());
    // A deploy recovers: the breaker is keyed by version.
    let deployed = register_version(engine, "v2", FakeBehaviour::done());
    assert_eq!(dispatch(engine, &deployed).status, 200);
    let after = scrape(fixture.clone());
    for text in [before, after] {
        assert!(
            text.lines()
                .any(|line| line == "# TYPE isoplane_hang_breaker_rejections_total counter"),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|line| line == "isoplane_hang_breaker_rejections_total{node=\"node\"} 2"),
            "recovery preserves the cumulative refusal count: {text}"
        );
    }
    engine.shutdown_blocking();
}
