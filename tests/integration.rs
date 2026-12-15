use nix::fcntl::{OFlag, open};
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::Pid;
use resource_gate::client::{
    DaemonStatusRead, EX_TEMPFAIL, format_status, read_status, send_cap_update,
};
use resource_gate::core::{
    HardwareTopology, HysteresisDurations, MemoryPressure, PolicyConfig, PressureState, QosTier,
    SlotRole, TelemetrySnapshot, ThermalState,
};
use resource_gate::daemon::{
    DaemonConfig, DaemonHandle, spawn_daemon, spawn_daemon_with_controllers,
    spawn_daemon_with_idle_telemetry,
};
use resource_gate::idle::{HumanIdleReading, MockIdleTelemetry, PowerSource};
use resource_gate::paths::GatePaths;
use resource_gate::process_tree::{ProcessTreeController, QosSweepResult};
use resource_gate::protocol::{
    ClientRequest, STATUS_SCHEMA_VERSION, ServerMessage, StatusSnapshot,
};
use resource_gate::telemetry::TelemetrySource;
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const GIB: u64 = 1024 * 1024 * 1024;
const PAGES_PER_MIB_16K: u64 = 64;

struct FakeTelemetry {
    topology: HardwareTopology,
    snapshot: Mutex<TelemetrySnapshot>,
    scripted: Mutex<VecDeque<TelemetrySnapshot>>,
    active_builds: Mutex<usize>,
}

impl FakeTelemetry {
    fn nominal_snapshot(timestamp_ms: u64) -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_ms,
            memory_pressure: MemoryPressure::Normal,
            thermal_state: ThermalState::Nominal,
            compressor_bytes: 2 * GIB,
            internal_bytes: 10 * GIB,
            purgeable_bytes: GIB,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            load_avg_1m: 1.5,
            page_size_bytes: 16_384,
            raw_pressure_level: 1,
            memorystatus_level: Some(70),
            swapfile_cnt: 0,
            swapfile_limit: 100,
            swapfile_size_max: GIB,
            vm_volume_free_bytes: 176 * GIB,
            ..TelemetrySnapshot::default()
        }
    }

    fn nominal() -> Arc<Self> {
        Arc::new(Self {
            topology: HardwareTopology {
                perf_cores: 8,
                efficiency_cores: 4,
                total_memory_bytes: 32 * GIB,
            },
            snapshot: Mutex::new(Self::nominal_snapshot(1_000)),
            scripted: Mutex::new(VecDeque::new()),
            active_builds: Mutex::new(0),
        })
    }

    fn push_script(&self, snaps: impl IntoIterator<Item = TelemetrySnapshot>) {
        let mut q = self.scripted.lock().unwrap();
        q.extend(snaps);
    }

    fn set_snapshot(&self, snap: TelemetrySnapshot) {
        *self.snapshot.lock().unwrap() = snap;
    }

    fn set_pressure(&self, pressure: MemoryPressure) {
        let mut s = self.snapshot.lock().unwrap();
        s.memory_pressure = pressure;
        s.raw_pressure_level = match pressure {
            MemoryPressure::Normal => 1,
            MemoryPressure::Warning => 2,
            MemoryPressure::Critical => 4,
        };
        s.timestamp_ms += 1_000;
    }

    fn set_thermal(&self, thermal: ThermalState) {
        let mut s = self.snapshot.lock().unwrap();
        s.thermal_state = thermal;
        s.timestamp_ms += 1_000;
    }

    fn set_active_builds(&self, count: usize) {
        *self.active_builds.lock().unwrap() = count;
    }
}

impl TelemetrySource for FakeTelemetry {
    fn topology(&self) -> HardwareTopology {
        self.topology
    }

    fn sample(&self) -> TelemetrySnapshot {
        let mut q = self.scripted.lock().unwrap();
        if let Some(next) = q.pop_front() {
            *self.snapshot.lock().unwrap() = next;
            return next;
        }
        *self.snapshot.lock().unwrap()
    }

    fn count_active_build_processes(&self) -> usize {
        *self.active_builds.lock().unwrap()
    }
}

fn fast_test_policy(heavy_slots: usize) -> PolicyConfig {
    let mut policy = PolicyConfig::default();
    policy.budget.normal.heavy_slots = heavy_slots;
    policy.sampling.warmup_ms = 0;
    policy.backfill.cpu_dwell_ms = 0;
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

struct NoopProcessTree;

impl ProcessTreeController for NoopProcessTree {
    fn apply_background_qos(&self, _root_pid: u32) -> QosSweepResult {
        QosSweepResult::default()
    }

    fn clear_background_qos(&self, _root_pid: u32) -> QosSweepResult {
        QosSweepResult::default()
    }
}

fn start_test_daemon_with_policy(
    tmp: &TempDir,
    telemetry: Arc<FakeTelemetry>,
    policy: PolicyConfig,
    tick_interval: Duration,
) -> (GatePaths, DaemonHandle) {
    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let config = DaemonConfig {
        paths: paths.clone(),
        policy,
        tick_interval,
        leak_grace: Duration::from_millis(120),
    };
    let handle = spawn_daemon_with_controllers(
        config,
        telemetry,
        Arc::new(MockIdleTelemetry::idle(0, PowerSource::Ac)),
        Arc::new(NoopProcessTree),
    )
    .expect("daemon should start");
    (paths, handle)
}

fn start_test_daemon(
    tmp: &TempDir,
    telemetry: Arc<FakeTelemetry>,
    heavy_slots: usize,
) -> (GatePaths, DaemonHandle) {
    start_test_daemon_with_policy(
        tmp,
        telemetry,
        fast_test_policy(heavy_slots),
        Duration::from_millis(50),
    )
}

struct TestClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl TestClient {
    fn connect_and_acquire(socket_path: &Path, command: &str) -> Self {
        Self::connect_and_acquire_full(
            socket_path,
            command,
            resource_gate::core::PriorityClass::Normal,
            None,
            true,
        )
    }

    fn connect_and_acquire_with_priority(
        socket_path: &Path,
        command: &str,
        priority_class: resource_gate::core::PriorityClass,
        task_epoch_ms: Option<u64>,
    ) -> Self {
        Self::connect_and_acquire_full(socket_path, command, priority_class, task_epoch_ms, true)
    }

    fn connect_and_acquire_full(
        socket_path: &Path,
        command: &str,
        priority_class: resource_gate::core::PriorityClass,
        task_epoch_ms: Option<u64>,
        allow_backfill: bool,
    ) -> Self {
        let mut stream = UnixStream::connect(socket_path).expect("connect to daemon");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set timeout");
        let req = ClientRequest::Acquire {
            pid: std::process::id(),
            command: command.to_string(),
            priority_class,
            task_epoch_ms,
            allow_backfill,
        };
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        stream.flush().unwrap();

        let reader = BufReader::new(stream.try_clone().unwrap());
        Self { stream, reader }
    }

    fn report_child_pid(&mut self, pid: u32) {
        let req = ClientRequest::ReportChildPid { pid };
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        self.stream.write_all(line.as_bytes()).unwrap();
        self.stream.flush().unwrap();
    }

    fn next_msg(&mut self) -> ServerMessage {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).expect("read server msg");
        assert!(n > 0, "unexpected EOF from daemon");
        serde_json::from_str(line.trim()).expect("valid server json")
    }

    fn wait_for_grant(&mut self) -> ServerMessage {
        loop {
            let msg = self.next_msg();
            if matches!(msg, ServerMessage::Granted { .. }) {
                return msg;
            }
        }
    }
}

fn wait_for_status(paths: &GatePaths, pred: impl Fn(&StatusSnapshot) -> bool) -> StatusSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let DaemonStatusRead::Online(s) = read_status(paths) {
            if pred(&s) {
                return *s;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for status");
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn socket_admission_fifo_ordering_and_status_json() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let config = DaemonConfig {
        paths: paths.clone(),
        policy: fast_test_policy(2),
        tick_interval: Duration::from_millis(50),
        leak_grace: Duration::from_millis(120),
    };
    let handle = spawn_daemon(config, telemetry).expect("daemon should start");

    let mut c1 = TestClient::connect_and_acquire(&paths.socket_path, "job-1");
    assert!(matches!(
        c1.next_msg(),
        ServerMessage::Granted {
            qos: QosTier::Utility,
            active_slots: 1,
            slot_limit: 2,
            ..
        }
    ));

    let mut c2 = TestClient::connect_and_acquire(&paths.socket_path, "job-2");
    assert!(matches!(
        c2.next_msg(),
        ServerMessage::Granted {
            active_slots: 2,
            slot_limit: 2,
            ..
        }
    ));

    let mut c3 = TestClient::connect_and_acquire(&paths.socket_path, "job-3");
    assert!(matches!(
        c3.next_msg(),
        ServerMessage::Queued {
            position: 1,
            active_slots: 2,
            slot_limit: 2,
            ..
        }
    ));

    let mut c4 = TestClient::connect_and_acquire(&paths.socket_path, "job-4");
    assert!(matches!(
        c4.next_msg(),
        ServerMessage::Queued {
            position: 2,
            active_slots: 2,
            slot_limit: 2,
            ..
        }
    ));

    let status_raw = fs::read_to_string(&paths.status_file).unwrap();
    let snapshot: StatusSnapshot = serde_json::from_str(&status_raw).unwrap();
    assert_eq!(snapshot.schema_version, STATUS_SCHEMA_VERSION);
    assert_eq!(snapshot.pressure.state, PressureState::Normal);
    assert_eq!(snapshot.heavy_slots.active, 2);
    assert_eq!(snapshot.heavy_slots.queued, 2);

    drop(c1);
    assert!(matches!(c3.next_msg(), ServerMessage::Granted { .. }));
    assert!(matches!(
        c4.next_msg(),
        ServerMessage::Queued { position: 1, .. }
    ));

    drop(c2);
    assert!(matches!(c4.next_msg(), ServerMessage::Granted { .. }));

    handle.stop().unwrap();
}

#[test]
fn pressure_and_thermal_gates_hold_new_admissions_without_starving_active() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let (paths, handle) = start_test_daemon(&tmp, telemetry.clone(), 2);

    let mut c1 = TestClient::connect_and_acquire(&paths.socket_path, "long-job");
    assert!(matches!(c1.next_msg(), ServerMessage::Granted { .. }));

    // Trigger Serious thermal throttling and wait for TelemetryTick to step the controller.
    telemetry.set_thermal(ThermalState::Serious);
    wait_for_status(&paths, |s| s.pressure.state == PressureState::Pressured);

    let mut c2 = TestClient::connect_and_acquire(&paths.socket_path, "new-job");
    match c2.next_msg() {
        ServerMessage::Queued {
            slot_limit: 0,
            thermal_state: ThermalState::Serious,
            reason,
            ..
        } => assert!(reason.contains("thermal"), "unexpected reason: {reason}"),
        other => panic!("expected Queued under thermal load, got {other:?}"),
    }

    // Clear thermal state -> controller relaxes and c2 is admitted automatically.
    telemetry.set_thermal(ThermalState::Nominal);
    assert!(matches!(c2.wait_for_grant(), ServerMessage::Granted { .. }));

    // Critical memory pressure holds at 0 slots and shrinks tokens to 1 even with cap override.
    telemetry.set_pressure(MemoryPressure::Critical);
    wait_for_status(&paths, |s| s.pressure.state == PressureState::Critical);
    let (slots, tokens) = send_cap_update(&paths.socket_path, Some(1), Some(4), false).unwrap();
    assert_eq!(slots, 0);
    assert_eq!(tokens, 1);

    telemetry.set_pressure(MemoryPressure::Normal);
    wait_for_status(&paths, |s| s.pressure.state == PressureState::Normal);
    let (slots, tokens) = send_cap_update(&paths.socket_path, None, None, true).unwrap();
    assert_eq!(slots, 2);
    assert_eq!(tokens, 10);

    drop(c1);
    drop(c2);
    handle.stop().unwrap();
}

#[test]
fn scripted_counter_series_warn_relaxes_and_admits_queued_client() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();

    // Start under WARN with 23 GiB cold swap and active swap-in (50 MiB/s).
    let mut base = FakeTelemetry::nominal_snapshot(0);
    base.memory_pressure = MemoryPressure::Warning;
    base.raw_pressure_level = 2;
    base.memorystatus_level = Some(36);
    base.swap_used_bytes = 23 * GIB;
    base.swap_total_bytes = 24 * GIB;
    telemetry.set_snapshot(base);

    // Script 8 seconds of 50 MiB/s swap-in so controller enters Pressured (after 5s dwell + 5s warmup).
    let mut script = Vec::new();
    let mut cur = base;
    for _ in 0..8 {
        cur.timestamp_ms += 1_000;
        cur.swapins += 50 * PAGES_PER_MIB_16K;
        script.push(cur);
    }
    telemetry.push_script(script);

    let (paths, handle) = start_test_daemon_with_policy(
        &tmp,
        telemetry.clone(),
        PolicyConfig::default(),
        Duration::from_millis(10),
    );

    // Wait until controller reaches Pressured (0 slots).
    wait_for_status(&paths, |s| {
        s.pressure.state == PressureState::Pressured && s.pressure.signals.warmed_up
    });

    // Client connects while WARN + Pressured -> must be queued with slot_limit 0.
    let mut c1 = TestClient::connect_and_acquire(&paths.socket_path, "waiting-build");
    assert!(matches!(
        c1.next_msg(),
        ServerMessage::Queued { slot_limit: 0, .. }
    ));

    // Now WARN stays ON, swap_used stays 23 GiB, but swap-in subsides to 0 MiB/s.
    // Step in 5s synthetic increments so EWMA decays below 8 MiB/s (~30s) and then
    // holds below exit for the full 60s relax window (total 120s in 24 ticks instead of 120).
    let mut calm_script = Vec::new();
    for _ in 0..24 {
        cur.timestamp_ms += 5_000;
        calm_script.push(cur);
    }
    telemetry.push_script(calm_script);

    // Client must be admitted once controller relaxes to Elevated (slot_limit: 1), even though WARN persists!
    let grant = c1.wait_for_grant();
    assert!(matches!(
        grant,
        ServerMessage::Granted {
            slot_limit: 1,
            qos: QosTier::Background,
            ..
        }
    ));

    let st = wait_for_status(&paths, |s| s.pressure.state == PressureState::Elevated);
    assert_eq!(st.telemetry.memory_pressure, MemoryPressure::Warning);
    assert_eq!(st.pressure.state, PressureState::Elevated);

    drop(c1);
    handle.stop().unwrap();
}

#[test]
fn status_json_v2_carries_pressure_state_and_signals() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let mut snap = FakeTelemetry::nominal_snapshot(10_000);
    snap.memory_pressure = MemoryPressure::Warning;
    snap.raw_pressure_level = 2;
    snap.memorystatus_level = Some(36);
    snap.swap_used_bytes = 23 * GIB;
    snap.swap_total_bytes = 24 * GIB;
    snap.swapfile_cnt = 24;
    snap.swapfile_limit = 100;
    snap.swapfile_size_max = GIB;
    snap.vm_volume_free_bytes = 176 * GIB;
    telemetry.set_snapshot(snap);

    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let config = DaemonConfig {
        paths: paths.clone(),
        policy: fast_test_policy(2),
        tick_interval: Duration::from_millis(50),
        leak_grace: Duration::from_millis(120),
    };
    let handle = spawn_daemon(config, telemetry).expect("daemon should start");
    let st = wait_for_status(&paths, |s| s.schema_version == 2);
    assert_eq!(st.schema_version, 2);
    assert_eq!(st.pressure.state, PressureState::Elevated);
    assert_eq!(st.pressure.signals.available_memory_pct, Some(36.0));
    assert!(st.pressure.signals.swap_headroom_gib.is_some());

    let text = format_status(&DaemonStatusRead::Online(Box::new(st)), false).unwrap();
    assert!(text.contains("pressure:    elevated"), "got: {text}");
    assert!(text.contains("kernel level 2 [warning]"), "got: {text}");
    assert!(text.contains("avail 36%"), "got: {text}");
    assert!(text.contains("swap-in"), "got: {text}");
    assert!(text.contains("headroom"), "got: {text}");

    handle.stop().unwrap();
}

#[test]
fn starvation_trickle_admits_exactly_one_client_after_max_wait() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let mut snap = FakeTelemetry::nominal_snapshot(1_000);
    snap.thermal_state = ThermalState::Serious; // Pressured state
    telemetry.set_snapshot(snap);

    let mut policy = fast_test_policy(2);
    policy.starvation.max_wait_ms = 600_000; // 10 minutes
    policy.starvation.trickle_slots = 1;

    let (paths, handle) =
        start_test_daemon_with_policy(&tmp, telemetry.clone(), policy, Duration::from_millis(15));

    wait_for_status(&paths, |s| s.pressure.state == PressureState::Pressured);

    // Enqueue two clients while in Pressured (0 slots).
    let mut c1 = TestClient::connect_and_acquire(&paths.socket_path, "starved-1");
    assert!(matches!(
        c1.next_msg(),
        ServerMessage::Queued {
            position: 1,
            slot_limit: 0,
            ..
        }
    ));
    let mut c2 = TestClient::connect_and_acquire(&paths.socket_path, "starved-2");
    assert!(matches!(
        c2.next_msg(),
        ServerMessage::Queued {
            position: 2,
            slot_limit: 0,
            ..
        }
    ));

    // Advance synthetic clock past 10 minutes while still Pressured:
    snap.timestamp_ms += 601_000;
    telemetry.push_script([snap]);

    // Exactly ONE client (c1) is admitted via trickle!
    assert!(matches!(
        c1.wait_for_grant(),
        ServerMessage::Granted {
            active_slots: 1,
            slot_limit: 1,
            ..
        }
    ));

    // c2 remains queued at position 1 (NOT granted while c1 holds the trickle slot).
    let st = wait_for_status(&paths, |s| {
        s.heavy_slots.active == 1 && s.heavy_slots.queued == 1
    });
    assert_eq!(st.heavy_slots.active, 1);
    assert_eq!(st.heavy_slots.queued, 1);

    drop(c1);
    drop(c2);
    handle.stop().unwrap();
}

#[test]
fn sigkill_of_gated_process_releases_slot_immediately() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let (paths, handle) = start_test_daemon(&tmp, telemetry, 1);

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let mut child = Command::new(bin)
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "run",
            "--no-taskpolicy",
            "--",
            "/bin/sleep",
            "30",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn resource-gate run");

    wait_for_status(&paths, |s| s.heavy_slots.active == 1);

    let mut waiter = TestClient::connect_and_acquire(&paths.socket_path, "after-kill");
    assert!(matches!(
        waiter.next_msg(),
        ServerMessage::Queued { position: 1, .. }
    ));

    let kill_start = Instant::now();
    kill(Pid::from_raw(child.id() as i32), Signal::SIGKILL).unwrap();
    let _ = child.wait();

    assert!(matches!(waiter.next_msg(), ServerMessage::Granted { .. }));
    assert!(
        kill_start.elapsed() < Duration::from_secs(2),
        "slot release after SIGKILL took too long"
    );

    handle.stop().unwrap();
}

#[test]
fn jobserver_fifo_token_pool_resizes_and_recovers_leaked_tokens() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    telemetry.set_active_builds(1);
    let (paths, handle) = start_test_daemon(&tmp, telemetry.clone(), 2);

    let raw_fd = open(
        &paths.jobserver_fifo,
        OFlag::O_RDWR | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .expect("open jobserver fifo");
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut buf = [0u8; 2];
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(n, 2, "should acquire 2 tokens from initial pool of 10");

    wait_for_status(&paths, |s| {
        s.jobserver.available == 8 && s.jobserver.in_use == 2
    });

    telemetry.set_active_builds(0);

    wait_for_status(&paths, |s| {
        s.jobserver.available == 10 && s.jobserver.in_use == 0
    });

    let (_, tokens) = send_cap_update(&paths.socket_path, None, Some(3), false).unwrap();
    assert_eq!(tokens, 3);
    if let DaemonStatusRead::Online(s) = read_status(&paths) {
        assert_eq!(s.jobserver.pool_size, 3);
        assert_eq!(s.jobserver.available, 3);
    } else {
        panic!("expected online status");
    }

    drop(fd);
    handle.stop().unwrap();
}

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
fn idle_class_try_admits_and_denies_all_gates_with_single_flight() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let idle_telemetry = Arc::new(MockIdleTelemetry::idle(15 * 60 * 1_000, PowerSource::Ac));

    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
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
    let st = wait_for_status(&paths, |s| {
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
    wait_for_status(&paths, |s| s.heavy_slots.active == 0);

    // 3. Non-Normal pressure (Elevated via ThermalState::Fair) -> denied.
    telemetry.set_thermal(ThermalState::Fair);
    wait_for_status(&paths, |s| s.pressure.state == PressureState::Elevated);
    let pressure_denied = run_idle(&["--min-human-idle", "10m"], &["/bin/sh", "-c", "exit 0"]);
    assert_eq!(pressure_denied.status.code(), Some(EX_TEMPFAIL));

    telemetry.set_thermal(ThermalState::Nominal);
    wait_for_status(&paths, |s| s.pressure.state == PressureState::Normal);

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

    let active_st = wait_for_status(&paths, |s| s.idle.active_lease.is_some());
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
    wait_for_status(&paths, |s| s.idle.active_lease.is_none());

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

#[test]
fn nested_resource_gate_run_passes_through_without_deadlocking() {
    let tmp = TempDir::new().unwrap();
    let tel = FakeTelemetry::nominal();
    // heavy_slots = 1 would deadlock immediately if nested run tried to acquire a second slot.
    let (paths, handle) = start_test_daemon(&tmp, tel, 1);
    let bin = env!("CARGO_BIN_EXE_resource-gate");

    let out = Command::new(bin)
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "run",
            "--no-taskpolicy",
            "--",
            bin,
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "run",
            "--no-taskpolicy",
            "--",
            "/bin/sh",
            "-c",
            "printf '%s|%s|%s' \"$RESOURCE_GATE_ACTIVE\" \"$RESOURCE_GATE_ROLE\" \"$RESOURCE_GATE_SLOT_ID\"",
        ])
        .output()
        .expect("nested resource-gate run should complete without deadlocking");

    assert!(
        out.status.success(),
        "nested run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parts: Vec<&str> = stdout.split('|').collect();
    assert_eq!(parts.len(), 3, "unexpected output: {stdout}");
    assert_eq!(parts[0], "1");
    assert_eq!(parts[1], "primary");
    assert!(
        parts[2].parse::<u64>().is_ok(),
        "expected numeric slot id, got: {}",
        parts[2]
    );

    handle.stop().unwrap();
}

#[test]
fn custom_runtime_dir_env_wires_status_and_creates_0700_dir() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("custom-rt");
    let tel = FakeTelemetry::nominal();
    let paths = GatePaths {
        socket_path: rt_dir.join("daemon.sock"),
        status_file: rt_dir.join("status.json"),
        jobserver_fifo: rt_dir.join("jobserver.fifo"),
    };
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

    wait_for_status(&paths, |_| true);
    let mode = std::fs::metadata(&rt_dir).unwrap().permissions().mode() & 0o777;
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
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let restricted_dir = tmp.path().join("no-access");
    std::fs::create_dir(&restricted_dir).unwrap();
    let status_file = restricted_dir.join("status.json");
    std::fs::write(&status_file, "{}").unwrap();

    // Remove all permissions so reading status.json fails with EACCES/PermissionDenied.
    std::fs::set_permissions(&status_file, std::fs::Permissions::from_mode(0o000)).unwrap();

    let paths = GatePaths {
        socket_path: restricted_dir.join("daemon.sock"),
        status_file: status_file.clone(),
        jobserver_fifo: restricted_dir.join("jobserver.fifo"),
    };
    let read = read_status(&paths);
    // Restore permissions before asserting so TempDir cleanup always succeeds.
    let _ = std::fs::set_permissions(&status_file, std::fs::Permissions::from_mode(0o600));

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
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let tel = FakeTelemetry::nominal();
    // Elevated pressure uses Background QoS by default.
    tel.set_thermal(ThermalState::Fair);
    let (paths, handle) = start_test_daemon(&tmp, tel, 1);

    // Mock taskpolicy: reject `-b` with exit 70 (simulating sandbox-exec EPERM), allow `-c utility`.
    let mock_tp_utility = tmp.path().join("mock-taskpolicy-utility.sh");
    std::fs::write(
        &mock_tp_utility,
        "#!/bin/sh\nif [ \"$1\" = \"-b\" ]; then\n  exit 70\nfi\nif [ \"$1\" = \"-c\" ] && [ \"$2\" = \"utility\" ]; then\n  shift 2\n  exec \"$@\"\nfi\nexit 70\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_tp_utility, std::fs::Permissions::from_mode(0o755)).unwrap();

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
    std::fs::write(&mock_tp_deny_all, "#!/bin/sh\nexit 70\n").unwrap();
    std::fs::set_permissions(&mock_tp_deny_all, std::fs::Permissions::from_mode(0o755)).unwrap();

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

#[test]
fn priority_classes_and_oldest_epoch_dequeue_in_deterministic_order() {
    use resource_gate::core::PriorityClass;

    let tmp = TempDir::new().unwrap();
    let tel = FakeTelemetry::nominal();
    let (paths, handle) = start_test_daemon(&tmp, tel, 1);

    // Occupy the single slot.
    let mut holder = TestClient::connect_and_acquire_with_priority(
        &paths.socket_path,
        "holder",
        PriorityClass::Normal,
        Some(1_000),
    );
    assert!(matches!(holder.next_msg(), ServerMessage::Granted { .. }));

    // Queue idle, batch, normal(newer), normal(older), interactive while slot is held.
    let mut c_idle = TestClient::connect_and_acquire_with_priority(
        &paths.socket_path,
        "idle-job",
        PriorityClass::Idle,
        Some(500),
    );
    assert!(matches!(c_idle.next_msg(), ServerMessage::Queued { .. }));

    let mut c_batch = TestClient::connect_and_acquire_with_priority(
        &paths.socket_path,
        "batch-job",
        PriorityClass::Batch,
        Some(600),
    );
    assert!(matches!(c_batch.next_msg(), ServerMessage::Queued { .. }));

    let mut c_normal_new = TestClient::connect_and_acquire_with_priority(
        &paths.socket_path,
        "normal-new",
        PriorityClass::Normal,
        Some(900),
    );
    assert!(matches!(
        c_normal_new.next_msg(),
        ServerMessage::Queued { .. }
    ));

    let mut c_normal_old = TestClient::connect_and_acquire_with_priority(
        &paths.socket_path,
        "normal-old",
        PriorityClass::Normal,
        Some(700),
    );
    assert!(matches!(
        c_normal_old.next_msg(),
        ServerMessage::Queued { .. }
    ));

    let mut c_interactive = TestClient::connect_and_acquire_with_priority(
        &paths.socket_path,
        "interactive-job",
        PriorityClass::Interactive,
        Some(2_000),
    );
    assert!(matches!(
        c_interactive.next_msg(),
        ServerMessage::Queued { position: 1, .. }
    ));

    // Verify status.json queue order matches (interactive, normal-old, normal-new, batch, idle).
    let snap = match read_status(&paths) {
        DaemonStatusRead::Online(s) => s,
        other => panic!("expected daemon online, got {other:?}"),
    };
    let queued_cmds: Vec<&str> = snap
        .heavy_slots
        .queue
        .iter()
        .map(|q| q.command.as_str())
        .collect();
    assert_eq!(
        queued_cmds,
        vec![
            "interactive-job",
            "normal-old",
            "normal-new",
            "batch-job",
            "idle-job"
        ]
    );

    // Release each holder and verify strict priority-order grants.
    drop(holder);
    assert!(matches!(
        c_interactive.wait_for_grant(),
        ServerMessage::Granted { .. }
    ));
    drop(c_interactive);
    assert!(matches!(
        c_normal_old.wait_for_grant(),
        ServerMessage::Granted { .. }
    ));
    drop(c_normal_old);
    assert!(matches!(
        c_normal_new.wait_for_grant(),
        ServerMessage::Granted { .. }
    ));
    drop(c_normal_new);
    assert!(matches!(
        c_batch.wait_for_grant(),
        ServerMessage::Granted { .. }
    ));
    drop(c_batch);
    assert!(matches!(
        c_idle.wait_for_grant(),
        ServerMessage::Granted { .. }
    ));
    drop(c_idle);

    handle.stop().unwrap();
}

#[test]
fn cli_env_vars_propagate_priority_class_and_task_epoch() {
    let tmp = TempDir::new().unwrap();
    let tel = FakeTelemetry::nominal();
    let (paths, handle) = start_test_daemon(&tmp, tel, 1);
    let bin = env!("CARGO_BIN_EXE_resource-gate");

    let out = Command::new(bin)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env("RESOURCE_GATE_CLASS", "batch")
        .env("RESOURCE_GATE_TASK_EPOCH", "1700000123456")
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "run",
            "--no-taskpolicy",
            "--",
            "/bin/sh",
            "-c",
            "printf '%s' \"$RESOURCE_GATE_TASK_EPOCH\"",
        ])
        .output()
        .expect("run with env vars");
    assert!(
        out.status.success(),
        "expected success, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1700000123456");

    handle.stop().unwrap();
}

#[test]
fn shim_fast_path_passthrough_skips_daemon_and_preserves_argv0() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new().unwrap();
    let shim_dir = tmp.path().join("shims");
    let real_dir = tmp.path().join("real");
    fs::create_dir_all(&shim_dir).unwrap();
    fs::create_dir_all(&real_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let shim_link = shim_dir.join("faketool");
    symlink(bin, &shim_link).unwrap();

    let real_tool = real_dir.join("faketool");
    fs::write(&real_tool, include_str!("fixtures/shims/faketool.sh")).unwrap();
    fs::set_permissions(&real_tool, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_path = tmp.path().join("config.yaml");
    fs::write(
        &cfg_path,
        include_str!("fixtures/config/shims-passthrough.yaml"),
    )
    .unwrap();

    let path_env = std::env::join_paths([&shim_dir, &real_dir]).unwrap();

    // 1. RESOURCE_GATE_ACTIVE=1 bypasses config & daemon immediately.
    let active_out = Command::new(&shim_link)
        .env("PATH", &path_env)
        .env("RESOURCE_GATE_ACTIVE", "1")
        .env_remove("RESOURCE_GATE_DISABLE")
        .args(["build", "--release"])
        .output()
        .expect("run shim with RESOURCE_GATE_ACTIVE=1");
    assert!(active_out.status.success());
    assert!(
        active_out.stderr.is_empty(),
        "expected zero daemon warnings, got: {}",
        String::from_utf8_lossy(&active_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&active_out.stdout),
        format!(
            "argv0={} active=1 args=build --release",
            real_tool.display()
        )
    );

    // 2. RESOURCE_GATE_DISABLE=1 bypasses config & daemon immediately.
    let disabled_out = Command::new(&shim_link)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env("RESOURCE_GATE_DISABLE", "1")
        .args(["build"])
        .output()
        .expect("run shim with RESOURCE_GATE_DISABLE=1");
    assert!(disabled_out.status.success());
    assert!(disabled_out.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&disabled_out.stdout),
        format!("argv0={} active=unset args=build", real_tool.display())
    );

    // 3. Non-matching subcommand passes through with zero daemon IPC (no daemon running).
    let non_heavy_out = Command::new(bin)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "shim",
            "faketool",
            "--",
            "--version",
        ])
        .output()
        .expect("run non-heavy shim subcommand");
    assert!(non_heavy_out.status.success());
    assert!(
        non_heavy_out.stderr.is_empty(),
        "expected zero daemon IPC warnings, got: {}",
        String::from_utf8_lossy(&non_heavy_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&non_heavy_out.stdout),
        format!("argv0={} active=unset args=--version", real_tool.display())
    );

    // 4. Loop-safe PATH resolution returns exit 127 when only shims are in PATH.
    let loop_only_path = std::env::join_paths([&shim_dir]).unwrap();
    let loop_out = Command::new(&shim_link)
        .env("PATH", &loop_only_path)
        .env("RESOURCE_GATE_ACTIVE", "1")
        .args(["--version"])
        .output()
        .expect("run shim with loop-only PATH");
    assert_eq!(loop_out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&loop_out.stderr).contains("could not locate real executable"));
}

#[test]
fn shim_gated_execution_acquires_slot_expands_slots_and_injects_jobserver() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new().unwrap();
    let tel = FakeTelemetry::nominal();
    let (paths, handle) = start_test_daemon(&tmp, tel, 1);

    let shim_dir = tmp.path().join("shims");
    let real_dir = tmp.path().join("real");
    fs::create_dir_all(&shim_dir).unwrap();
    fs::create_dir_all(&real_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let cargo_shim = shim_dir.join("fakecargo");
    symlink(bin, &cargo_shim).unwrap();

    let real_cargo = real_dir.join("fakecargo");
    fs::write(&real_cargo, include_str!("fixtures/shims/fakecargo.sh")).unwrap();
    fs::set_permissions(&real_cargo, fs::Permissions::from_mode(0o755)).unwrap();

    let real_nix = real_dir.join("fakenix");
    fs::write(&real_nix, include_str!("fixtures/shims/fakenix.sh")).unwrap();
    fs::set_permissions(&real_nix, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_path = tmp.path().join("config.yaml");
    let cfg_yaml = include_str!("fixtures/config/shims-gated.yaml")
        .replace("__SHIM_DIR__", &shim_dir.display().to_string());
    fs::write(&cfg_path, cfg_yaml).unwrap();

    let path_env = std::env::join_paths([&shim_dir, &real_dir]).unwrap();

    // 1. Explicit `resource-gate shim fakecargo -- +nightly test` gates via daemon,
    // expands ${SLOTS}, unsets CARGO_BUILD_JOBS, injects MAKEFLAGS, and appends args_by_role.
    let cargo_out = Command::new(bin)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_MAKEFLAGS")
        .env("CARGO_BUILD_JOBS", "99")
        .env("RESOURCE_GATE_NO_TASKPOLICY", "1")
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "shim",
            "fakecargo",
            "--",
            "+nightly",
            "test",
        ])
        .output()
        .expect("run gated fakecargo shim");
    assert!(
        cargo_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cargo_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&cargo_out.stdout);
    // FakeTelemetry::nominal() has 8 P-cores + 4 E-cores - 2 reserve = 10 jobserver target tokens.
    assert!(stdout.contains("role=primary"), "stdout: {stdout}");
    assert!(stdout.contains("active=1"), "stdout: {stdout}");
    assert!(stdout.contains("threads=10"), "stdout: {stdout}");
    assert!(stdout.contains("jobs=unset"), "stdout: {stdout}");
    assert!(
        stdout.contains(&format!(
            "makeflags=--jobserver-auth=fifo:{}/slot-",
            tmp.path().display()
        )),
        "expected per-slot FIFO in MAKEFLAGS, stdout: {stdout}"
    );
    assert!(
        stdout.contains("args=+nightly test --extra=10"),
        "stdout: {stdout}"
    );

    // 2. Flag-skipping multi-word match (`--option k v flake check`) with inject_jobserver: false.
    let nix_out = Command::new(bin)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_MAKEFLAGS")
        .env("RESOURCE_GATE_NO_TASKPOLICY", "1")
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "shim",
            "fakenix",
            "--",
            "--option",
            "warn-dirty",
            "false",
            "flake",
            "check",
        ])
        .output()
        .expect("run gated fakenix shim");
    assert!(
        nix_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&nix_out.stderr)
    );
    let nix_stdout = String::from_utf8_lossy(&nix_out.stdout);
    assert_eq!(
        nix_stdout,
        "role=primary nixcfg=max-jobs = 2 makeflags=unset args=--option warn-dirty false flake check"
    );

    // 3. Multi-call symlink dispatch (`fakecargo build`) discovers config via XDG_CONFIG_HOME
    // and gates via daemon paths from RESOURCE_GATE_* env vars.
    let xdg_cfg_dir = tmp.path().join("xdg/resource-gate");
    fs::create_dir_all(&xdg_cfg_dir).unwrap();
    fs::copy(&cfg_path, xdg_cfg_dir.join("config.yaml")).unwrap();

    let symlink_out = Command::new(&cargo_shim)
        .env("PATH", &path_env)
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env("RESOURCE_GATE_SOCKET", &paths.socket_path)
        .env("RESOURCE_GATE_STATUS_FILE", &paths.status_file)
        .env("RESOURCE_GATE_JOBSERVER_FIFO", &paths.jobserver_fifo)
        .env("RESOURCE_GATE_NO_TASKPOLICY", "1")
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_MAKEFLAGS")
        .args(["build"])
        .output()
        .expect("run gated fakecargo via symlink");
    assert!(
        symlink_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&symlink_out.stderr)
    );
    let symlink_stdout = String::from_utf8_lossy(&symlink_out.stdout);
    assert!(
        symlink_stdout.contains("role=primary"),
        "stdout: {symlink_stdout}"
    );
    assert!(
        symlink_stdout.contains("threads=10"),
        "stdout: {symlink_stdout}"
    );
    assert!(
        symlink_stdout.contains("args=build --extra=10"),
        "stdout: {symlink_stdout}"
    );

    handle.stop().unwrap();
}

struct RecordingProcessTree {
    applied: Mutex<Vec<u32>>,
    cleared: Mutex<Vec<u32>>,
}

impl RecordingProcessTree {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            applied: Mutex::new(Vec::new()),
            cleared: Mutex::new(Vec::new()),
        })
    }
}

impl ProcessTreeController for RecordingProcessTree {
    fn apply_background_qos(&self, root_pid: u32) -> QosSweepResult {
        self.applied.lock().unwrap().push(root_pid);
        QosSweepResult {
            applied_pids: vec![root_pid],
            skipped_pids: Vec::new(),
        }
    }

    fn clear_background_qos(&self, root_pid: u32) -> QosSweepResult {
        self.cleared.lock().unwrap().push(root_pid);
        QosSweepResult {
            applied_pids: vec![root_pid],
            skipped_pids: Vec::new(),
        }
    }
}

fn count_fifo_bytes(path: &Path) -> usize {
    let raw_fd = open(path, OFlag::O_RDONLY | OFlag::O_NONBLOCK, Mode::empty()).expect("open fifo");
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut bytes: libc::c_int = 0;
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &mut bytes) };
    assert_eq!(rc, 0);
    bytes as usize
}

#[test]
fn per_slot_fifos_backfill_hysteresis_and_live_promotion() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let mut snap = FakeTelemetry::nominal_snapshot(1_000);
    snap.cpu_utilization = Some(0.90); // High CPU initially -> backfill closed.
    telemetry.set_snapshot(snap);

    let mut policy = fast_test_policy(2);
    policy.backfill.max_cpu_utilization = 0.70;
    policy.backfill.cpu_dwell_ms = 3_000;

    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let recorder = RecordingProcessTree::new();
    let config = DaemonConfig {
        paths: paths.clone(),
        policy,
        tick_interval: Duration::from_millis(20),
        leak_grace: Duration::from_millis(120),
    };
    let handle = spawn_daemon_with_controllers(
        config,
        telemetry.clone(),
        Arc::new(MockIdleTelemetry::idle(0, PowerSource::Ac)),
        recorder.clone(),
    )
    .expect("daemon should start");

    // 1. Primary job acquires primary slot with 9 FIFO tokens (12 cores - 2 reserve - 1 implicit).
    let mut primary = TestClient::connect_and_acquire_full(
        &paths.socket_path,
        "cargo-primary",
        resource_gate::core::PriorityClass::Normal,
        None,
        true,
    );
    let primary_fifo = match primary.next_msg() {
        ServerMessage::Granted {
            role: SlotRole::Primary,
            qos: QosTier::Utility,
            jobserver_fifo: Some(fifo),
            fifo_tokens: Some(9),
            ..
        } => fifo,
        other => panic!("expected primary grant with 9 fifo tokens, got {other:?}"),
    };
    assert_eq!(count_fifo_bytes(Path::new(&primary_fifo)), 9);

    // 2. Non-backfill job (`nix`) stays queued while primary is running.
    let mut nix_job = TestClient::connect_and_acquire_full(
        &paths.socket_path,
        "nix-build",
        resource_gate::core::PriorityClass::Normal,
        None,
        false,
    );
    assert!(matches!(nix_job.next_msg(), ServerMessage::Queued { .. }));

    // 3. Eligible backfill job stays queued while CPU is 90%.
    let mut backfill = TestClient::connect_and_acquire_full(
        &paths.socket_path,
        "cargo-backfill",
        resource_gate::core::PriorityClass::Normal,
        None,
        true,
    );
    assert!(matches!(backfill.next_msg(), ServerMessage::Queued { .. }));

    // 4. Drop CPU to 35% and advance 4s (> 3s dwell) -> backfill is admitted with 3 E-core tokens!
    snap.timestamp_ms = 2_000;
    snap.cpu_utilization = Some(0.35);
    let mut snap2 = snap;
    snap2.timestamp_ms = 6_000;
    telemetry.push_script([snap, snap2]);

    let backfill_fifo = match backfill.wait_for_grant() {
        ServerMessage::Granted {
            role: SlotRole::Backfill,
            qos: QosTier::Background,
            jobserver_fifo: Some(fifo),
            fifo_tokens: Some(3),
            ..
        } => fifo,
        other => panic!("expected backfill grant with 3 fifo tokens, got {other:?}"),
    };
    assert_eq!(count_fifo_bytes(Path::new(&backfill_fifo)), 3);

    // Report child PID -> daemon applies background QoS to child PID too.
    backfill.report_child_pid(424242);
    wait_for_status(&paths, |s| {
        s.heavy_slots
            .holders
            .iter()
            .any(|h| h.child_pid == Some(424242))
    });
    assert!(recorder.applied.lock().unwrap().contains(&424242));

    // 5. Pressure escalation immediately shrinks backfill's per-slot FIFO to 1 token!
    let mut elev = snap2;
    elev.timestamp_ms = 7_000;
    elev.thermal_state = ThermalState::Fair; // Elevated
    telemetry.push_script([elev]);
    wait_for_status(&paths, |s| s.pressure.state == PressureState::Elevated);
    assert_eq!(count_fifo_bytes(Path::new(&backfill_fifo)), 1);

    // 6. Pressure returns to Normal, then primary exits -> backfill promotes live!
    let mut norm = elev;
    norm.timestamp_ms = 8_000;
    norm.thermal_state = ThermalState::Nominal;
    telemetry.push_script([norm]);
    wait_for_status(&paths, |s| s.pressure.state == PressureState::Normal);

    drop(primary);
    wait_for_status(&paths, |s| {
        s.heavy_slots
            .holders
            .iter()
            .any(|h| h.command == "cargo-backfill" && h.role == SlotRole::Primary)
    });

    // Backfill's FIFO resized upward live to primary's 9 tokens, and clear_background_qos ran on child!
    assert_eq!(count_fifo_bytes(Path::new(&backfill_fifo)), 9);
    assert!(recorder.cleared.lock().unwrap().contains(&424242));

    // `nix-build` (`allow_backfill: false`) was NEVER admitted into backfill; it acquires primary once backfill exits.
    drop(backfill);
    assert!(matches!(
        nix_job.wait_for_grant(),
        ServerMessage::Granted {
            role: SlotRole::Primary,
            ..
        }
    ));

    drop(nix_job);
    handle.stop().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn macos_live_backfill_promotion_sets_and_clears_darwin_bg() {
    use resource_gate::process_tree::is_process_darwin_bg;

    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let mut snap = FakeTelemetry::nominal_snapshot(1_000);
    snap.cpu_utilization = Some(0.25);
    telemetry.set_snapshot(snap);

    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let config = DaemonConfig {
        paths: paths.clone(),
        policy: fast_test_policy(2),
        tick_interval: Duration::from_millis(50),
        leak_grace: Duration::from_millis(120),
    };
    let handle = spawn_daemon(config, telemetry).expect("daemon should start");

    // Hold primary slot.
    let mut primary = TestClient::connect_and_acquire(&paths.socket_path, "primary-holder");
    assert!(matches!(
        primary.next_msg(),
        ServerMessage::Granted {
            role: SlotRole::Primary,
            ..
        }
    ));

    // Spawn a real `resource-gate run` child that lands in backfill slot.
    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let mut backfill_proc = Command::new(bin)
        .args([
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "run",
            "--no-taskpolicy",
            "--",
            "/bin/sleep",
            "15",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn backfill resource-gate run");

    let st = wait_for_status(&paths, |s| {
        s.heavy_slots
            .holders
            .iter()
            .any(|h| h.role == SlotRole::Backfill && h.child_pid.is_some())
    });
    let child_pid = st
        .heavy_slots
        .holders
        .iter()
        .find(|h| h.role == SlotRole::Backfill)
        .and_then(|h| h.child_pid)
        .expect("backfill child pid reported");

    assert_eq!(
        is_process_darwin_bg(child_pid),
        Some(true),
        "expected daemon to apply PRIO_DARWIN_BG to backfill child {child_pid}"
    );

    // Primary exits -> backfill promotes live and daemon clears PRIO_DARWIN_BG!
    drop(primary);
    wait_for_status(&paths, |s| {
        s.heavy_slots
            .holders
            .iter()
            .any(|h| h.child_pid == Some(child_pid) && h.role == SlotRole::Primary)
    });
    assert_eq!(
        is_process_darwin_bg(child_pid),
        Some(false),
        "expected daemon to clear PRIO_DARWIN_BG on live promotion for {child_pid}"
    );

    let _ = backfill_proc.kill();
    let _ = backfill_proc.wait();
    handle.stop().unwrap();
}
