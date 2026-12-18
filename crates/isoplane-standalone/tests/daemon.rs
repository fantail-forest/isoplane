use isoplane_standalone::testing::CommandInputs;

#[test]
fn telemetry_configuration_uses_flag_then_environment_then_file() {
    for traces in [false, true] {
        let directory = tempfile::tempdir().expect("unique config directory");
        let mut cfg = CommandInputs::from_toml(r#"owner = "operator""#)
            .expect("a configuration naming only its owner");
        let endpoint = Some("http://127.0.0.1:4318/from-file".parse().unwrap());
        let (environment_name, flag_name) = if traces {
            cfg.otlp_traces_endpoint = endpoint;
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "--otlp-traces-endpoint",
            )
        } else {
            cfg.otlp_logs_endpoint = endpoint;
            ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "--otlp-logs-endpoint")
        };
        let path = directory.path().join("isoplaned.toml");
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
        for (environment, flag, expected) in [
            (None, None, "http://127.0.0.1:4318/from-file"),
            (
                Some("http://127.0.0.1:4318/from-env"),
                None,
                "http://127.0.0.1:4318/from-env",
            ),
            (
                Some("http://127.0.0.1:4318/from-env"),
                Some("http://127.0.0.1:4318/from-flag"),
                "http://127.0.0.1:4318/from-flag",
            ),
        ] {
            let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_isoplaned"));
            command
                .arg("serve")
                .arg("--config")
                .arg(&path)
                .arg("--print-config")
                .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
                .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT");
            if let Some(endpoint) = environment {
                command.env(environment_name, endpoint);
            }
            if let Some(endpoint) = flag {
                command.arg(flag_name).arg(endpoint);
            }
            let output = isoplane_test_support::run_successfully(
                &mut command,
                "print a valid telemetry config",
            );
            let effective: CommandInputs =
                toml::from_str(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
            assert_eq!(
                String::from(
                    if traces {
                        effective.otlp_traces_endpoint
                    } else {
                        effective.otlp_logs_endpoint
                    }
                    .unwrap()
                ),
                expected,
                "telemetry precedence must be flag, environment, then file"
            );
        }
    }
}

#[test]
fn checking_configuration_never_creates_or_retires_installation_state() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("host.toml");
    std::fs::write(&path, "owner = 'operator'\ndata_dir = 'state'\n").unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_isoplaned"));
    command.args(["serve", "--check", "--config"]).arg(&path);
    isoplane_test_support::run_successfully(&mut command, "static configuration check");
    assert!(!directory.path().join("state").exists());
    let state = directory.path().join("state");
    std::fs::create_dir_all(state.join("selected")).unwrap();
    let existing = state.join("selected/invalid.json");
    std::fs::write(&existing, b"existing-selection").unwrap();
    isoplane_test_support::run_successfully(&mut command, "read-only static configuration check");
    assert_eq!(std::fs::read(existing).unwrap(), b"existing-selection");
}

#[test]
fn malformed_telemetry_endpoints_never_echo_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("configuration.toml");
    let endpoint = "https://operator:operator-private-value@collector.example/v1/logs";
    for origin in ["flag", "environment", "file"] {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_isoplaned"));
        command
            .args(["serve", "--check", "--config"])
            .arg(&path)
            .env_remove("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
            .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT");
        let mut config = String::from("owner='operator'\n");
        match origin {
            "flag" => {
                command.args(["--otlp-logs-endpoint", endpoint]);
            }
            "environment" => {
                command.env("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", endpoint);
            }
            _ => config.push_str(&format!("otlp_logs_endpoint='{endpoint}'\n")),
        }
        std::fs::write(&path, config).unwrap();
        let output = command.output().unwrap();
        assert!(!output.status.success(), "{origin}");
        for text in [&output.stdout, &output.stderr] {
            assert!(
                !String::from_utf8_lossy(text).contains("operator-private-value"),
                "{origin} repeated a credential in output"
            );
        }
    }
}

/// Hold a real configuration read open until the signal has been sent.
/// The writer cannot open until the command is reading its configuration.
#[test]
fn deploy_observes_shutdown_while_reading_configuration() {
    use isoplane_test_support::{wait_for, ChildGuard};
    use rustix::{
        fs::{mkfifoat, openat, Mode, OFlags, CWD},
        io::Errno,
        process::{kill_process, Pid, Signal},
    };
    use std::{
        io::{Read, Write},
        process::{Command, Stdio},
        time::Duration,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("host.toml");
    mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
    let mut child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_isoplaned"))
            .args(["deploy", "--config"])
            .arg(&path)
            .args(["--app", "quotes", "--bundle", "unused.tar"])
            .current_dir(directory.path())
            .stderr(Stdio::piped()),
        "deploy during configuration read",
    )
    .unwrap();

    let mut input = None;
    let timeout = Duration::from_secs(15);
    assert!(
        wait_for(
            || {
                match openat(
                    CWD,
                    &path,
                    OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                ) {
                    Err(Errno::NXIO) => false,
                    result => {
                        input = Some(std::fs::File::from(result.unwrap()));
                        true
                    }
                }
            },
            timeout
        ),
        "deploy did not start reading its configuration"
    );
    let mut input = input.unwrap();
    input
        .write_all(
            br#"owner = "acme"
data_dir = "state"
[preparation]
runtimes = "unused"
[[apps]]
hosts = ["quotes.example"]
manifest = { name = "quotes" }
"#,
        )
        .unwrap();
    kill_process(Pid::from_child(&child), Signal::TERM).unwrap();
    drop(input);

    assert!(
        wait_for(|| child.try_wait().unwrap().is_some(), timeout),
        "deploy did not stop"
    );
    let status = child.wait().unwrap();
    let mut diagnostic = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut diagnostic)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{status} {diagnostic}");
    assert!(diagnostic.contains("deployment cancelled"), "{diagnostic}");
    assert!(!directory.path().join("state").exists());
}
