use crate::support::{
    FakeTelemetry, fast_test_policy, start_test_daemon, test_paths, wait_for_status,
};
use resource_gate::client::{DaemonStatusRead, format_status, read_status};
use resource_gate::core::ThermalState;
use resource_gate::daemon::{DaemonConfig, spawn_daemon};
use resource_gate::paths::GatePaths;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn cli_fallback_when_daemon_stopped_and_offline_status() {
    let tmp = TempDir::new().unwrap();
    let paths = GatePaths {
        socket_path: tmp.path().join("missing.sock"),
        status_file: tmp.path().join("missing-status.json"),
        jobserver_fifo: tmp.path().join("missing.fifo"),
    };

    let read = read_status(&paths);
    assert!(matches!(read, DaemonStatusRead::Offline));
    assert_eq!(
        format_status(&read, false).unwrap(),
        "resource-gate: offline"
    );
    let json_text = format_status(&read, true).unwrap();
    assert!(json_text.contains("\"online\": false"));

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let output = Command::new(bin)
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "run",
            "--no-taskpolicy",
            "--",
            "/bin/sh",
            "-c",
            "echo fallback-ok; exit 7",
        ])
        .output()
        .expect("run fallback command");

    assert_eq!(output.status.code(), Some(7));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "fallback-ok"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("daemon unavailable"),
        "expected fallback warning on stderr, got: {stderr}"
    );
}

#[test]
fn cli_config_show_check_and_print_default() {
    let tmp = TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config");

    // 1. config print-default round-trips to Config::default().
    let print_out = Command::new(bin)
        .args(["config", "print-default"])
        .output()
        .expect("run config print-default");
    assert!(
        print_out.status.success(),
        "print-default failed: {}",
        String::from_utf8_lossy(&print_out.stderr)
    );
    let default_yaml = String::from_utf8(print_out.stdout).unwrap();
    let parsed_default =
        resource_gate::config::Config::from_yaml_str(&default_yaml).expect("valid default YAML");
    assert_eq!(parsed_default, resource_gate::config::Config::default());

    // 2. config check --config <valid> succeeds.
    let valid_path = fixtures.join("valid.yaml");
    let check_ok = Command::new(bin)
        .args(["config", "check", "--config", valid_path.to_str().unwrap()])
        .output()
        .expect("run config check on valid file");
    assert!(
        check_ok.status.success(),
        "config check failed: {}",
        String::from_utf8_lossy(&check_ok.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&check_ok.stdout).trim(),
        "config ok"
    );

    // 3. config check --config <invalid> rejects unknown keys.
    let invalid_path = fixtures.join("invalid-unknown-section.yaml");
    let check_err = Command::new(bin)
        .args([
            "config",
            "check",
            "--config",
            invalid_path.to_str().unwrap(),
        ])
        .output()
        .expect("run config check on invalid file");
    assert!(!check_err.status.success());

    // 4. config show --config <valid> merges file + RESOURCE_GATE__* env as lean YAML.
    let show_out = Command::new(bin)
        .args(["config", "show", "--config", valid_path.to_str().unwrap()])
        .env("RESOURCE_GATE__SAMPLING__TICK", "3s")
        .env("RESOURCE_GATE__STARVATION__MAX_WAIT", "12m")
        .output()
        .expect("run config show");
    assert!(
        show_out.status.success(),
        "config show failed: {}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let shown_yaml = String::from_utf8(show_out.stdout).unwrap();
    assert!(
        !shown_yaml.contains("# "),
        "config show should emit lean YAML without provenance comments: {shown_yaml}"
    );
    let parsed_shown =
        resource_gate::config::Config::from_yaml_str(&shown_yaml).expect("valid shown YAML");
    assert_eq!(parsed_shown.sampling.tick, Duration::from_secs(3));
    assert_eq!(parsed_shown.memory.swapin_mib_per_s.elevated.enter, 6.0);
    assert_eq!(parsed_shown.memory.swapin_mib_per_s.elevated.exit, 2.0);
    assert_eq!(
        parsed_shown.starvation.max_wait,
        Duration::from_secs(12 * 60)
    );

    // 5. config show without --config discovers $XDG_CONFIG_HOME/resource-gate/config.yaml.
    let xdg_dir = tmp.path().join("xdg");
    let xdg_app_dir = xdg_dir.join("resource-gate");
    fs::create_dir_all(&xdg_app_dir).unwrap();
    fs::copy(
        fixtures.join("xdg-warmup.yaml"),
        xdg_app_dir.join("config.yaml"),
    )
    .unwrap();
    let xdg_show = Command::new(bin)
        .args(["config", "show"])
        .env("XDG_CONFIG_HOME", &xdg_dir)
        .output()
        .expect("run config show with XDG_CONFIG_HOME");
    assert!(
        xdg_show.status.success(),
        "XDG config show failed: {}",
        String::from_utf8_lossy(&xdg_show.stderr)
    );
    let parsed_xdg =
        resource_gate::config::Config::from_yaml_str(&String::from_utf8(xdg_show.stdout).unwrap())
            .expect("valid XDG shown YAML");
    assert_eq!(parsed_xdg.sampling.warmup, Duration::from_secs(9));
}

#[test]
fn custom_runtime_dir_env_wires_status_and_creates_0700_dir() {
    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("custom-rt");
    let tel = FakeTelemetry::nominal();
    let paths = test_paths(&rt_dir);
    let handle = spawn_daemon(
        DaemonConfig {
            paths: paths.clone(),
            policy: fast_test_policy(1),
            tick_interval: Duration::from_millis(50),
            leak_grace: Duration::from_millis(200),
        },
        tel,
    )
    .expect("start daemon in custom runtime_dir");

    wait_for_status(&handle, &paths, |_| true);
    let mode = fs::metadata(&rt_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "runtime_dir should be 0700");

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let out = Command::new(bin)
        .env("RESOURCE_GATE_RUNTIME_DIR", &rt_dir)
        .env_remove("RESOURCE_GATE_SOCKET")
        .env_remove("RESOURCE_GATE_STATUS_FILE")
        .env_remove("RESOURCE_GATE_JOBSERVER_FIFO")
        .args(["status", "--json"])
        .output()
        .expect("run status with RESOURCE_GATE_RUNTIME_DIR");
    assert!(out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["online"], true);

    handle.stop().unwrap();
}

#[test]
fn status_distinguishes_permission_denied_from_offline() {
    let tmp = TempDir::new().unwrap();
    let restricted_dir = tmp.path().join("no-access");
    fs::create_dir(&restricted_dir).unwrap();
    let status_file = restricted_dir.join("status.json");
    fs::write(&status_file, "{}").unwrap();

    // Remove all permissions so reading status.json fails with EACCES/PermissionDenied.
    fs::set_permissions(&status_file, fs::Permissions::from_mode(0o000)).unwrap();

    let paths = GatePaths {
        socket_path: restricted_dir.join("daemon.sock"),
        status_file: status_file.clone(),
        jobserver_fifo: restricted_dir.join("jobserver.fifo"),
    };
    let read = read_status(&paths);
    // Restore permissions before asserting so TempDir cleanup always succeeds.
    let _ = fs::set_permissions(&status_file, fs::Permissions::from_mode(0o600));

    assert!(
        matches!(read, DaemonStatusRead::PermissionDenied { .. }),
        "expected PermissionDenied, got {read:?}"
    );
    let human = format_status(&read, false).unwrap();
    assert!(human.contains("permission denied"));
    assert!(human.contains("RESOURCE_GATE_RUNTIME_DIR"));

    let json_text = format_status(&read, true).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(parsed["online"], false);
    assert_eq!(parsed["permission_denied"], true);
}

#[test]
fn taskpolicy_background_eperm_falls_back_gracefully() {
    let tmp = TempDir::new().unwrap();
    let tel = FakeTelemetry::nominal();
    // Elevated pressure uses Background QoS by default.
    tel.set_thermal(ThermalState::Fair);
    let (paths, handle) = start_test_daemon(&tmp, tel, 1);

    // Mock taskpolicy: reject `-b` with exit 70 (simulating sandbox-exec EPERM), allow `-c utility`.
    let mock_tp_utility = tmp.path().join("mock-taskpolicy-utility.sh");
    fs::write(
        &mock_tp_utility,
        include_str!("../fixtures/shims/mock-taskpolicy-utility.sh"),
    )
    .unwrap();
    fs::set_permissions(&mock_tp_utility, fs::Permissions::from_mode(0o755)).unwrap();

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let out = Command::new(bin)
        .env("RESOURCE_GATE_TASKPOLICY_BIN", &mock_tp_utility)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_NO_TASKPOLICY")
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "run",
            "--",
            "/bin/sh",
            "-c",
            "echo ok-utility",
        ])
        .output()
        .expect("run with mock taskpolicy falling back to -c utility");
    assert!(
        out.status.success(),
        "expected success after -b fallback, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok-utility");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("falling back to taskpolicy -c utility"),
        "expected fallback warning, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Mock taskpolicy: reject BOTH `-b` and `-c utility` with exit 70 -> direct exec fallback.
    let mock_tp_deny_all = tmp.path().join("mock-taskpolicy-deny-all.sh");
    fs::write(
        &mock_tp_deny_all,
        include_str!("../fixtures/shims/mock-taskpolicy-deny-all.sh"),
    )
    .unwrap();
    fs::set_permissions(&mock_tp_deny_all, fs::Permissions::from_mode(0o755)).unwrap();

    let out_direct = Command::new(bin)
        .env("RESOURCE_GATE_TASKPOLICY_BIN", &mock_tp_deny_all)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_NO_TASKPOLICY")
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "run",
            "--",
            "/bin/sh",
            "-c",
            "echo ok-direct",
        ])
        .output()
        .expect("run with mock taskpolicy falling back to direct exec");
    assert!(
        out_direct.status.success(),
        "expected success after direct exec fallback, stderr: {}",
        String::from_utf8_lossy(&out_direct.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_direct.stdout).trim(),
        "ok-direct"
    );
    assert!(
        String::from_utf8_lossy(&out_direct.stderr).contains("executing command directly"),
        "expected direct fallback warning, got: {}",
        String::from_utf8_lossy(&out_direct.stderr)
    );

    handle.stop().unwrap();
}
