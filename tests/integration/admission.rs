use crate::support::{
    FakeTelemetry, GIB, PAGES_PER_MIB_16K, TestClient, fast_test_policy, start_test_daemon,
    start_test_daemon_with_policy, test_paths, wait_for_status,
};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use resource_gate::client::{DaemonStatusRead, format_status, send_cap_update};
use resource_gate::core::{MemoryPressure, PolicyConfig, PressureState, QosTier, ThermalState};
use resource_gate::daemon::{DaemonConfig, spawn_daemon};
use resource_gate::protocol::{STATUS_SCHEMA_VERSION, ServerMessage, StatusSnapshot};
use std::fs;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[test]
fn socket_admission_fifo_ordering_and_status_json() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let paths = test_paths(tmp.path());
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
    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Pressured
    });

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
    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Critical
    });
    let (slots, tokens) = send_cap_update(&paths.socket_path, Some(1), Some(4), false).unwrap();
    assert_eq!(slots, 0);
    assert_eq!(tokens, 1);

    telemetry.set_pressure(MemoryPressure::Normal);
    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Normal
    });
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
    wait_for_status(&handle, &paths, |s| {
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

    let st = wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Elevated
    });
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

    let paths = test_paths(tmp.path());
    let config = DaemonConfig {
        paths: paths.clone(),
        policy: fast_test_policy(2),
        tick_interval: Duration::from_millis(50),
        leak_grace: Duration::from_millis(120),
    };
    let handle = spawn_daemon(config, telemetry).expect("daemon should start");
    let st = wait_for_status(&handle, &paths, |s| s.schema_version == 2);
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

    wait_for_status(&handle, &paths, |s| {
        s.pressure.state == PressureState::Pressured
    });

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
    let st = wait_for_status(&handle, &paths, |s| {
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

    wait_for_status(&handle, &paths, |s| s.heavy_slots.active == 1);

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
