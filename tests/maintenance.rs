use resource_gate::core::{
    HardwareTopology, HysteresisDurations, MemoryPressure, PolicyConfig, TelemetrySnapshot,
    ThermalState,
};
use resource_gate::daemon::{DaemonConfig, spawn_daemon_with_idle_telemetry};
use resource_gate::idle::{HumanIdleReading, MockIdleTelemetry, PowerSource};
use resource_gate::maintenance::{
    DrainItemOutcome, DrainReport, MaintenanceStatus, queue_dir, read_stamp,
};
use resource_gate::paths::GatePaths;
use resource_gate::telemetry::TelemetrySource;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const GIB: u64 = 1024 * 1024 * 1024;

struct NominalTelemetry;

impl TelemetrySource for NominalTelemetry {
    fn topology(&self) -> HardwareTopology {
        HardwareTopology {
            perf_cores: 8,
            efficiency_cores: 4,
            total_memory_bytes: 32 * GIB,
        }
    }

    fn sample(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_ms: 1_000,
            memory_pressure: MemoryPressure::Normal,
            thermal_state: ThermalState::Nominal,
            load_avg_1m: 1.0,
            raw_pressure_level: 1,
            memorystatus_level: Some(75),
            ..TelemetrySnapshot::default()
        }
    }

    fn count_active_build_processes(&self) -> usize {
        0
    }
}

fn fast_policy() -> PolicyConfig {
    let mut policy = PolicyConfig::default();
    policy.sampling.warmup_ms = 0;
    policy.hysteresis.escalate_after = HysteresisDurations {
        elevated_ms: 0,
        pressured_ms: 0,
        critical_ms: 0,
    };
    policy.hysteresis.relax_after = HysteresisDurations {
        elevated_ms: 0,
        pressured_ms: 0,
        critical_ms: 0,
    };
    policy
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/maintenance")
}

#[test]
fn cli_status_json_enqueue_and_dry_run_on_fixtures() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let config_path = fixtures_dir().join("valid-ir.yaml");
    let maint_bin = env!("CARGO_BIN_EXE_idle-maintenance");

    // 1. config check passes on valid fixture.
    let check_out = Command::new(maint_bin)
        .args(["config", "check", "--config", config_path.to_str().unwrap()])
        .output()
        .expect("run config check");
    assert!(
        check_out.status.success(),
        "config check failed: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );

    // 2. enqueue a dynamic ticket at priority 15.
    let enq_out = Command::new(maint_bin)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "enqueue",
            "--id",
            "extra-ticket",
            "--priority",
            "15",
            "--",
            "/bin/sh",
            "-c",
            "echo extra",
        ])
        .output()
        .expect("run enqueue");
    assert!(
        enq_out.status.success(),
        "enqueue failed: {}",
        String::from_utf8_lossy(&enq_out.stderr)
    );
    let ticket_path = PathBuf::from(String::from_utf8_lossy(&enq_out.stdout).trim());
    assert!(ticket_path.exists());

    // 3. status --json returns deterministic sorted tasks + queued ticket.
    let status_out = Command::new(maint_bin)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "status",
            "--json",
        ])
        .output()
        .expect("run status --json");
    assert!(status_out.status.success());
    let status: MaintenanceStatus =
        serde_json::from_slice(&status_out.stdout).expect("valid status JSON");
    let task_ids: Vec<&str> = status.tasks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(task_ids, vec!["alpha", "beta", "gamma"]);
    assert_eq!(status.tickets.len(), 1);
    assert_eq!(status.tickets[0].id, "extra-ticket");

    // 4. drain --dry-run --json orders tasks and tickets by priority without side effects.
    let dry_out = Command::new(maint_bin)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "drain",
            "--dry-run",
            "--json",
        ])
        .output()
        .expect("run drain --dry-run --json");
    assert!(dry_out.status.success());
    let report: DrainReport = serde_json::from_slice(&dry_out.stdout).expect("valid drain JSON");
    assert!(report.dry_run);
    assert!(!report.halted_busy);
    let order: Vec<&str> = report.results.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(order, vec!["alpha", "extra-ticket", "beta", "gamma"]);
    assert!(
        report
            .results
            .iter()
            .all(|r| r.outcome == DrainItemOutcome::DryRun)
    );
    assert!(read_stamp(&state_dir, "alpha").is_none());
    assert!(ticket_path.exists());
}

#[test]
fn cli_drain_runs_in_priority_order_records_stamps_and_consumes_tickets() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let log_file = tmp.path().join("run.log");
    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let idle_telemetry = Arc::new(MockIdleTelemetry::idle(15 * 60 * 1_000, PowerSource::Ac));
    let daemon = spawn_daemon_with_idle_telemetry(
        DaemonConfig {
            paths: paths.clone(),
            policy: fast_policy(),
            tick_interval: Duration::from_millis(25),
            leak_grace: Duration::from_millis(120),
        },
        Arc::new(NominalTelemetry),
        idle_telemetry,
    )
    .expect("start test daemon");

    let config_path = fixtures_dir().join("drain-tasks.yaml");
    let maint_bin = env!("CARGO_BIN_EXE_idle-maintenance");
    let gate_bin = env!("CARGO_BIN_EXE_resource-gate");

    // Enqueue a priority-15 ticket that appends to $MAINTENANCE_TEST_LOG.
    let enq = Command::new(maint_bin)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "enqueue",
            "--id",
            "queued-mid",
            "--priority",
            "15",
            "--",
            "/bin/sh",
            "-c",
            "echo queued-mid >> \"$MAINTENANCE_TEST_LOG\"",
        ])
        .output()
        .expect("enqueue ticket");
    assert!(enq.status.success());

    // First drain runs step-one (10), queued-mid (15), step-two (20), step-three (30).
    let drain_out = Command::new(maint_bin)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--resource-gate-bin",
            gate_bin,
            "drain",
            "--json",
        ])
        .env("MAINTENANCE_TEST_LOG", &log_file)
        .output()
        .expect("run drain");
    assert!(
        drain_out.status.success(),
        "drain failed: {}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    let report: DrainReport = serde_json::from_slice(&drain_out.stdout).expect("valid drain JSON");
    assert!(!report.halted_busy);
    assert_eq!(report.results.len(), 4);
    assert!(
        report
            .results
            .iter()
            .all(|r| r.outcome == DrainItemOutcome::Succeeded)
    );

    let log_lines: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        log_lines,
        vec!["step-one", "queued-mid", "step-two", "step-three"]
    );
    assert!(read_stamp(&state_dir, "step-one").is_some());
    assert!(read_stamp(&state_dir, "step-two").is_some());
    assert!(read_stamp(&state_dir, "step-three").is_some());
    assert_eq!(fs::read_dir(queue_dir(&state_dir)).unwrap().count(), 0);

    // Second drain immediately after: all recurring tasks are within cooldown -> nothing due.
    let second_out = Command::new(maint_bin)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--resource-gate-bin",
            gate_bin,
            "drain",
            "--json",
        ])
        .env("MAINTENANCE_TEST_LOG", &log_file)
        .output()
        .expect("run second drain");
    assert!(second_out.status.success());
    let second_report: DrainReport =
        serde_json::from_slice(&second_out.stdout).expect("valid second drain JSON");
    assert!(second_report.results.is_empty());

    daemon.stop().unwrap();
}

#[test]
fn cli_drain_halts_mid_pass_when_human_returns_between_tasks() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let log_file = tmp.path().join("busy.log");
    let marker_file = tmp.path().join("step1.started");
    let proceed_file = tmp.path().join("step1.proceed");

    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let idle_telemetry = Arc::new(MockIdleTelemetry::idle(15 * 60 * 1_000, PowerSource::Ac));
    let daemon = spawn_daemon_with_idle_telemetry(
        DaemonConfig {
            paths: paths.clone(),
            policy: fast_policy(),
            tick_interval: Duration::from_millis(25),
            leak_grace: Duration::from_millis(120),
        },
        Arc::new(NominalTelemetry),
        idle_telemetry.clone(),
    )
    .expect("start test daemon");

    let config_path = fixtures_dir().join("mid-drain-busy.yaml");
    let maint_bin = env!("CARGO_BIN_EXE_idle-maintenance");
    let gate_bin = env!("CARGO_BIN_EXE_resource-gate");

    let child = Command::new(maint_bin)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--resource-gate-bin",
            gate_bin,
            "drain",
            "--json",
        ])
        .env("MAINTENANCE_TEST_LOG", &log_file)
        .env("MAINTENANCE_STEP1_MARKER", &marker_file)
        .env("MAINTENANCE_PROCEED_FILE", &proceed_file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn drain");

    // Wait until first-step has started inside the idle gate.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker_file.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for step 1");
        std::thread::sleep(Duration::from_millis(15));
    }

    // Human returns before second-step starts!
    idle_telemetry.set_human_idle(HumanIdleReading::Idle { duration_ms: 0 });
    fs::write(&proceed_file, "go\n").unwrap();

    let output = child.wait_with_output().expect("wait for drain");
    assert!(
        output.status.success(),
        "drain failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: DrainReport = serde_json::from_slice(&output.stdout).expect("valid drain JSON");
    assert!(report.halted_busy);
    assert_eq!(report.results.len(), 2);
    assert_eq!(report.results[0].id, "first-step");
    assert_eq!(report.results[0].outcome, DrainItemOutcome::Succeeded);
    assert_eq!(report.results[1].id, "second-step");
    assert_eq!(report.results[1].outcome, DrainItemOutcome::SkippedBusy);

    assert_eq!(fs::read_to_string(&log_file).unwrap().trim(), "first-step");
    assert!(read_stamp(&state_dir, "first-step").is_some());
    assert!(read_stamp(&state_dir, "second-step").is_none());

    daemon.stop().unwrap();
}

#[test]
fn outer_resource_gate_idle_invokes_idle_maintenance_drain_inside_gate() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let log_file = tmp.path().join("outer.log");
    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let idle_telemetry = Arc::new(MockIdleTelemetry::idle(15 * 60 * 1_000, PowerSource::Ac));
    let daemon = spawn_daemon_with_idle_telemetry(
        DaemonConfig {
            paths: paths.clone(),
            policy: fast_policy(),
            tick_interval: Duration::from_millis(25),
            leak_grace: Duration::from_millis(120),
        },
        Arc::new(NominalTelemetry),
        idle_telemetry,
    )
    .expect("start test daemon");

    let config_path = fixtures_dir().join("drain-tasks.yaml");
    let maint_bin = env!("CARGO_BIN_EXE_idle-maintenance");
    let gate_bin = env!("CARGO_BIN_EXE_resource-gate");

    let out = Command::new(gate_bin)
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "run",
            "--class",
            "idle",
            "--try",
            "--skip-exit-zero",
            "--min-human-idle",
            "10m",
            "--require-ac",
            "--no-taskpolicy",
            "--",
            maint_bin,
            "--config",
            config_path.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "drain",
            "--inside-gate",
            "--json",
        ])
        .env("MAINTENANCE_TEST_LOG", &log_file)
        .output()
        .expect("run outer resource-gate -> idle-maintenance drain --inside-gate");
    assert!(
        out.status.success(),
        "outer idle drain failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: DrainReport = serde_json::from_slice(&out.stdout).expect("valid drain JSON");
    assert!(!report.halted_busy);
    assert_eq!(report.results.len(), 3);
    assert!(
        report
            .results
            .iter()
            .all(|r| r.outcome == DrainItemOutcome::Succeeded)
    );
    let lines: Vec<String> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(lines, vec!["step-one", "step-two", "step-three"]);

    daemon.stop().unwrap();
}
