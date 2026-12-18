use crate::support::{FakeTelemetry, TestClient, fast_test_policy, test_paths, wait_for_status};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use resource_gate::client::{DaemonStatusRead, EX_TEMPFAIL, format_status};
use resource_gate::core::{PressureState, ThermalState};
use resource_gate::daemon::{DaemonConfig, spawn_daemon_with_idle_telemetry};
use resource_gate::idle::{HumanIdleReading, MockIdleTelemetry, PowerSource};
use resource_gate::protocol::ServerMessage;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn idle_class_try_admits_and_denies_all_gates_with_single_flight() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let idle_telemetry = Arc::new(MockIdleTelemetry::idle(15 * 60 * 1_000, PowerSource::Ac));

    let paths = test_paths(tmp.path());
    let config = DaemonConfig {
        paths: paths.clone(),
        policy: fast_test_policy(2),
        tick_interval: Duration::from_millis(25),
        leak_grace: Duration::from_millis(120),
    };
    let handle =
        spawn_daemon_with_idle_telemetry(config, telemetry.clone(), idle_telemetry.clone())
            .expect("daemon should start");

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let run_idle = |extra_args: &[&str], cmd: &[&str]| {
        let mut c = Command::new(bin);
        c.args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "run",
            "--class",
            "idle",
            "--try",
            "--no-taskpolicy",
        ]);
        c.args(extra_args);
        c.arg("--");
        c.args(cmd);
        c.output().expect("run resource-gate idle")
    };

    // Status exposes human-idle duration, AC power, and free idle lease.
    let st = wait_for_status(&handle, &paths, |s| {
        matches!(
            s.idle.human_idle,
            HumanIdleReading::Idle {
                duration_ms: 900_000
            }
        )
    });
    assert_eq!(st.idle.power_source, PowerSource::Ac);
    assert!(st.idle.active_lease.is_none());
    let status_text = format_status(&DaemonStatusRead::Online(Box::new(st)), false).unwrap();
    assert!(
        status_text.contains("human idle 15m 0s, power ac, lease free"),
        "unexpected status output: {status_text}"
    );

    // 1. All gates pass -> child executes to completion.
    let ok_out = run_idle(
        &["--min-human-idle", "10m", "--require-ac"],
        &["/bin/sh", "-c", "echo idle-ran"],
    );
    assert_eq!(ok_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&ok_out.stdout).trim(), "idle-ran");

    // 2. Active heavy lease -> denied with EX_TEMPFAIL (75), or 0 with --skip-exit-zero.
    let mut heavy = TestClient::connect_and_acquire(&paths.socket_path, "heavy-build");
    assert!(matches!(heavy.next_msg(), ServerMessage::Granted { .. }));

    let heavy_denied = run_idle(
        &["--min-human-idle", "10m", "--require-ac"],
        &["/bin/sh", "-c", "echo should-not-run"],
    );
    assert_eq!(heavy_denied.status.code(), Some(EX_TEMPFAIL));
    assert!(heavy_denied.stdout.is_empty());

    let heavy_skip_zero = run_idle(
        &[
            "--min-human-idle",
            "10m",
            "--require-ac",
            "--skip-exit-zero",
        ],
        &["/bin/sh", "-c", "echo should-not-run"],
    );
    assert_eq!(heavy_skip_zero.status.code(), Some(0));
    assert!(heavy_skip_zero.stdout.is_empty());

    drop(heavy);
    wait_for_status(&handle, &paths, |s| s.heavy_slots.active == 0);

    // 3. Non-Normal pressure (Elevated via ThermalState::Fair) -> denied.
    telemetry.set_thermal(ThermalState::Fair);
    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Elevated
    });
    let pressure_denied = run_idle(&["--min-human-idle", "10m"], &["/bin/sh", "-c", "exit 0"]);
    assert_eq!(pressure_denied.status.code(), Some(EX_TEMPFAIL));

    telemetry.set_thermal(ThermalState::Nominal);
    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Normal
    });

    // 4. Human idle below threshold -> denied.
    idle_telemetry.set_human_idle(HumanIdleReading::Idle {
        duration_ms: 5 * 60 * 1_000,
    });
    let active_human_denied = run_idle(&["--min-human-idle", "10m"], &["/bin/sh", "-c", "exit 0"]);
    assert_eq!(active_human_denied.status.code(), Some(EX_TEMPFAIL));

    // 5. Headless (NoSession) -> admitted by default, denied with --headless-is-idle=false.
    idle_telemetry.set_human_idle(HumanIdleReading::NoSession);
    let headless_ok = run_idle(&["--min-human-idle", "10m"], &["/bin/sh", "-c", "exit 0"]);
    assert_eq!(headless_ok.status.code(), Some(0));
    let headless_denied = run_idle(
        &["--min-human-idle", "10m", "--headless-is-idle=false"],
        &["/bin/sh", "-c", "exit 0"],
    );
    assert_eq!(headless_denied.status.code(), Some(EX_TEMPFAIL));

    // 6. Battery power -> denied with --require-ac, admitted without --require-ac.
    idle_telemetry.set_human_idle(HumanIdleReading::Idle {
        duration_ms: 15 * 60 * 1_000,
    });
    idle_telemetry.set_power_source(PowerSource::Battery);
    let battery_denied = run_idle(
        &["--min-human-idle", "10m", "--require-ac"],
        &["/bin/sh", "-c", "exit 0"],
    );
    assert_eq!(battery_denied.status.code(), Some(EX_TEMPFAIL));
    let battery_allowed = run_idle(&["--min-human-idle", "10m"], &["/bin/sh", "-c", "exit 0"]);
    assert_eq!(battery_allowed.status.code(), Some(0));

    // 7. Single-flight exclusive idle lock + SIGKILL immediate release.
    idle_telemetry.set_power_source(PowerSource::Ac);
    let mut first_idle = Command::new(bin)
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "run",
            "--class",
            "idle",
            "--try",
            "--min-human-idle",
            "10m",
            "--require-ac",
            "--no-taskpolicy",
            "--",
            "/bin/sleep",
            "30",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn first idle job");

    let active_st = wait_for_status(&handle, &paths, |s| s.idle.active_lease.is_some());
    let active_text = format_status(&DaemonStatusRead::Online(Box::new(active_st)), false).unwrap();
    assert!(
        active_text.contains("lease active (pid"),
        "expected active idle lease in status: {active_text}"
    );

    // Concurrent second idle job is denied immediately.
    let second_denied = run_idle(
        &["--min-human-idle", "10m", "--require-ac"],
        &["/bin/sh", "-c", "exit 0"],
    );
    assert_eq!(second_denied.status.code(), Some(EX_TEMPFAIL));

    // SIGKILL first idle job -> lease clears immediately and next idle job runs.
    kill(Pid::from_raw(first_idle.id() as i32), Signal::SIGKILL).unwrap();
    let _ = first_idle.wait();
    wait_for_status(&handle, &paths, |s| s.idle.active_lease.is_none());

    let after_release = run_idle(
        &["--min-human-idle", "10m", "--require-ac"],
        &["/bin/sh", "-c", "echo after-release"],
    );
    assert_eq!(after_release.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&after_release.stdout).trim(),
        "after-release"
    );

    handle.stop().unwrap();
}

#[test]
fn idle_class_try_fails_closed_when_daemon_offline() {
    let tmp = TempDir::new().unwrap();
    let missing_sock = tmp.path().join("missing.sock");
    let bin = env!("CARGO_BIN_EXE_resource-gate");

    let out = Command::new(bin)
        .args([
            "--socket",
            missing_sock.to_str().unwrap(),
            "run",
            "--class",
            "idle",
            "--try",
            "--min-human-idle",
            "10m",
            "--no-taskpolicy",
            "--",
            "/bin/sh",
            "-c",
            "echo should-not-run",
        ])
        .output()
        .expect("run idle offline");
    assert_eq!(out.status.code(), Some(EX_TEMPFAIL));
    assert!(out.stdout.is_empty());

    let out_zero = Command::new(bin)
        .args([
            "--socket",
            missing_sock.to_str().unwrap(),
            "run",
            "--class",
            "idle",
            "--try",
            "--min-human-idle",
            "10m",
            "--skip-exit-zero",
            "--no-taskpolicy",
            "--",
            "/bin/sh",
            "-c",
            "echo should-not-run",
        ])
        .output()
        .expect("run idle offline with skip-exit-zero");
    assert_eq!(out_zero.status.code(), Some(0));
    assert!(out_zero.stdout.is_empty());
}
