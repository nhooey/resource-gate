use crate::support::{FakeTelemetry, TestClient, start_test_daemon};
use resource_gate::client::{DaemonStatusRead, read_status};
use resource_gate::core::PriorityClass;
use resource_gate::protocol::ServerMessage;
use std::process::Command;
use tempfile::TempDir;

#[test]
fn priority_classes_and_oldest_epoch_dequeue_in_deterministic_order() {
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
