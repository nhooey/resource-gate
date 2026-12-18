use crate::support::{FakeTelemetry, TestClient, fast_test_policy, test_paths, wait_for_status};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use resource_gate::core::{PressureState, PriorityClass, QosTier, SlotRole, ThermalState};
use resource_gate::daemon::{DaemonConfig, spawn_daemon, spawn_daemon_with_controllers};
use resource_gate::idle::{MockIdleTelemetry, PowerSource};
use resource_gate::process_tree::{ProcessTreeController, QosSweepResult};
use resource_gate::protocol::ServerMessage;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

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

    let paths = test_paths(tmp.path());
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
        PriorityClass::Normal,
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
        PriorityClass::Normal,
        None,
        false,
    );
    assert!(matches!(nix_job.next_msg(), ServerMessage::Queued { .. }));

    // 3. Eligible backfill job stays queued while CPU is 90%.
    let mut backfill = TestClient::connect_and_acquire_full(
        &paths.socket_path,
        "cargo-backfill",
        PriorityClass::Normal,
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
    wait_for_status(&handle, &paths, |s| {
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
    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Elevated
    });
    assert_eq!(count_fifo_bytes(Path::new(&backfill_fifo)), 1);

    // 6. Pressure returns to Normal, then primary exits -> backfill promotes live!
    let mut norm = elev;
    norm.timestamp_ms = 8_000;
    norm.thermal_state = ThermalState::Nominal;
    telemetry.push_script([norm]);
    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Normal
    });

    drop(primary);
    wait_for_status(&handle, &paths, |s| {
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
    use std::process::{Command, Stdio};

    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let mut snap = FakeTelemetry::nominal_snapshot(1_000);
    snap.cpu_utilization = Some(0.25);
    telemetry.set_snapshot(snap);

    let paths = test_paths(tmp.path());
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

    let st = wait_for_status(&handle, &paths, |s| {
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
    wait_for_status(&handle, &paths, |s| {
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
