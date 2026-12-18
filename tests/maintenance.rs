use resource_gate::client::{DaemonStatusRead, read_status};
use resource_gate::core::{
    HardwareTopology, HysteresisDurations, MemoryPressure, PolicyConfig, TelemetrySnapshot,
    ThermalState,
};
use resource_gate::daemon::{DaemonConfig, DaemonHandle, spawn_daemon_with_idle_telemetry};
use resource_gate::idle::{HumanIdleReading, MockIdleTelemetry, PowerSource};
use resource_gate::maintenance::{
    DrainItemOutcome, DrainReport, MaintenanceStatus, queue_dir, read_stamp,
};
use resource_gate::paths::GatePaths;
use resource_gate::protocol::StatusSnapshot;
use resource_gate::telemetry::TelemetrySource;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const GIB: u64 = 1024 * 1024 * 1024;
const MAINT_BIN: &str = env!("CARGO_BIN_EXE_idle-maintenance");
const GATE_BIN: &str = env!("CARGO_BIN_EXE_resource-gate");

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

struct MaintenanceHarness {
    tmp: TempDir,
    state_dir: PathBuf,
    log_file: PathBuf,
    paths: GatePaths,
    config_path: PathBuf,
    idle_telemetry: Arc<MockIdleTelemetry>,
    daemon: DaemonHandle,
}

impl MaintenanceHarness {
    fn start(config_fixture: &str, log_name: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let log_file = tmp.path().join(log_name);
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

        Self {
            tmp,
            state_dir,
            log_file,
            paths,
            config_path: fixtures_dir().join(config_fixture),
            idle_telemetry,
            daemon,
        }
    }

    fn drain_cmd(&self) -> Command {
        let mut cmd = Command::new(MAINT_BIN);
        cmd.args([
            "--config",
            self.config_path.to_str().unwrap(),
            "--state-dir",
            self.state_dir.to_str().unwrap(),
            "--socket",
            self.paths.socket_path.to_str().unwrap(),
            "--resource-gate-bin",
            GATE_BIN,
            "drain",
            "--json",
        ])
        .env("MAINTENANCE_TEST_LOG", &self.log_file);
        cmd
    }

    fn wait_for_status(&self, pred: impl Fn(&StatusSnapshot) -> bool) -> StatusSnapshot {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen_seq = self.daemon.status_seq();
            if let DaemonStatusRead::Online(s) = read_status(&self.paths) {
                if pred(&s) {
                    return *s;
                }
            }
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("timed out waiting for daemon status");
            assert!(
                self.daemon
                    .wait_for_status_update(seen_seq, remaining)
                    .is_some(),
                "timed out waiting for daemon status"
            );
        }
    }

    fn stop(self) {
        self.daemon.stop().unwrap();
    }
}

#[test]
fn cli_status_json_enqueue_and_dry_run_on_fixtures() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let config_path = fixtures_dir().join("valid-ir.yaml");

    // 1. config check passes on valid fixture.
    let check_out = Command::new(MAINT_BIN)
        .args(["config", "check", "--config", config_path.to_str().unwrap()])
        .output()
        .expect("run config check");
    assert!(
        check_out.status.success(),
        "config check failed: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );

    // 2. enqueue a dynamic ticket at priority 15.
    let enq_out = Command::new(MAINT_BIN)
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
    let status_out = Command::new(MAINT_BIN)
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
    let dry_out = Command::new(MAINT_BIN)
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
    let harness = MaintenanceHarness::start("drain-tasks.yaml", "run.log");

    // Enqueue a priority-15 ticket that appends to $MAINTENANCE_TEST_LOG.
    let enq = Command::new(MAINT_BIN)
        .args([
            "--config",
            harness.config_path.to_str().unwrap(),
            "--state-dir",
            harness.state_dir.to_str().unwrap(),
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
    let drain_out = harness.drain_cmd().output().expect("run drain");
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

    let log_lines: Vec<String> = fs::read_to_string(&harness.log_file)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        log_lines,
        vec!["step-one", "queued-mid", "step-two", "step-three"]
    );
    assert!(read_stamp(&harness.state_dir, "step-one").is_some());
    assert!(read_stamp(&harness.state_dir, "step-two").is_some());
    assert!(read_stamp(&harness.state_dir, "step-three").is_some());
    assert_eq!(
        fs::read_dir(queue_dir(&harness.state_dir)).unwrap().count(),
        0
    );

    // Second drain immediately after: all recurring tasks are within cooldown -> nothing due.
    let second_out = harness.drain_cmd().output().expect("run second drain");
    assert!(second_out.status.success());
    let second_report: DrainReport =
        serde_json::from_slice(&second_out.stdout).expect("valid second drain JSON");
    assert!(second_report.results.is_empty());

    harness.stop();
}

#[test]
fn cli_drain_halts_mid_pass_when_human_returns_between_tasks() {
    let harness = MaintenanceHarness::start("mid-drain-busy.yaml", "busy.log");
    let marker_file = harness.tmp.path().join("step1.started");
    let proceed_file = harness.tmp.path().join("step1.proceed");

    let child = harness
        .drain_cmd()
        .env("MAINTENANCE_STEP1_MARKER", &marker_file)
        .env("MAINTENANCE_PROCEED_FILE", &proceed_file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn drain");

    // Wait until first-step has acquired the idle gate lease from the daemon.
    harness.wait_for_status(|s| s.idle.active_lease.is_some());

    // Human returns before second-step starts!
    harness
        .idle_telemetry
        .set_human_idle(HumanIdleReading::Idle { duration_ms: 0 });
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

    assert_eq!(
        fs::read_to_string(&harness.log_file).unwrap().trim(),
        "first-step"
    );
    assert!(read_stamp(&harness.state_dir, "first-step").is_some());
    assert!(read_stamp(&harness.state_dir, "second-step").is_none());

    harness.stop();
}

#[test]
fn outer_resource_gate_idle_invokes_idle_maintenance_drain_inside_gate() {
    let harness = MaintenanceHarness::start("drain-tasks.yaml", "outer.log");

    let out = Command::new(GATE_BIN)
        .args([
            "--socket",
            harness.paths.socket_path.to_str().unwrap(),
            "--status-file",
            harness.paths.status_file.to_str().unwrap(),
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
            MAINT_BIN,
            "--config",
            harness.config_path.to_str().unwrap(),
            "--state-dir",
            harness.state_dir.to_str().unwrap(),
            "--socket",
            harness.paths.socket_path.to_str().unwrap(),
            "--status-file",
            harness.paths.status_file.to_str().unwrap(),
            "drain",
            "--inside-gate",
            "--json",
        ])
        .env("MAINTENANCE_TEST_LOG", &harness.log_file)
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
    let lines: Vec<String> = fs::read_to_string(&harness.log_file)
        .unwrap()
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(lines, vec!["step-one", "step-two", "step-three"]);

    harness.stop();
}
