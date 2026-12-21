use super::*;
use crate::session::Options;

fn build(sequence: u8, debug: bool) -> Build {
    Build {
        wasm: Arc::from([sequence]),
        options: Options {
            manifest: serde_json::from_str(r#"{"name":"project"}"#).unwrap(),
            state_directory: std::env::temp_dir(),
            runtime_library: Default::default(),
            compilation_directory: Default::default(),
            runtime_cache_directory: Default::default(),
            machine_roots: None,
            configuration: Ok(Default::default()),
            log_filter: String::new(),
            port: Some(0),
            package: Default::default(),
            debug_endpoint: debug.then(|| "127.0.0.1:51239".parse().unwrap()),
        },
    }
}

#[tokio::test]
async fn a_later_detach_keeps_only_the_latest_debug_fallback() {
    let changes = Changes::default();
    changes.begin().unwrap();
    for item in [
        build(1, true),
        build(2, true),
        build(3, false),
        build(4, false),
    ] {
        changes.offer(item).unwrap();
    }
    let Action::Prepare(change) = changes.next(false).await else {
        panic!("no pending build")
    };
    assert_eq!(change.build.wasm.as_ref(), [4]);
    assert_eq!(change.fallback.unwrap().wasm.as_ref(), [2]);
    assert!(changes.ready(false).is_none());
}

#[tokio::test]
async fn stop_wins_over_a_pending_build_and_unpublished_replacement() {
    let changes = Changes::default();
    changes.begin().unwrap();
    assert!(
        changes.begin().is_err(),
        "a native handle can only run once"
    );
    changes.offer(build(1, false)).unwrap();
    changes.stop();
    assert!(matches!(changes.next(true).await, Action::Stop));
    assert!(changes.offer(build(2, false)).is_err());
    changes.failed(Some(build(3, true)), true);
    assert!(matches!(changes.next(false).await, Action::Stop));
}

#[tokio::test]
async fn reload_checks_the_project_and_debugger_identity_before_opening_any_files() {
    let directory = tempfile::tempdir().unwrap();
    let change = |sequence, debug| {
        let mut input = build(sequence, debug);
        input.options.state_directory = directory.path().to_owned();
        input
    };
    let mut project = Project::open(&change(1, false).options).unwrap();
    let mut app = change(2, false);
    app.options.manifest.name = "other".into();
    let mut root = change(3, false);
    root.options.state_directory.push("elsewhere");
    for update in [app, root, change(4, true)] {
        let result = project
            .prepare(update, None, CancellationToken::new())
            .await;
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .contains("cannot change local session identity"));
    }
}
