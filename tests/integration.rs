use nix::fcntl::{OFlag, open};
use nix::sys::signal::{Signal, kill};
use nix::sys::stat::Mode;
use nix::unistd::Pid;
use resource_gate::client::{DaemonStatusRead, format_status, read_status, send_cap_update};
use resource_gate::core::{
    HardwareTopology, MemoryPressure, PolicyConfig, QosTier, TelemetrySnapshot, ThermalState,
};
use resource_gate::daemon::{DaemonConfig, DaemonHandle, spawn_daemon};
use resource_gate::paths::GatePaths;
use resource_gate::protocol::{
    ClientRequest, STATUS_SCHEMA_VERSION, ServerMessage, StatusSnapshot,
};
use resource_gate::telemetry::TelemetrySource;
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

struct FakeTelemetry {
    topology: HardwareTopology,
    snapshot: Mutex<TelemetrySnapshot>,
    active_builds: Mutex<usize>,
}

impl FakeTelemetry {
    fn nominal() -> Arc<Self> {
        Arc::new(Self {
            topology: HardwareTopology {
                perf_cores: 8,
                efficiency_cores: 4,
                total_memory_bytes: 32 * GIB,
            },
            snapshot: Mutex::new(TelemetrySnapshot {
                timestamp_ms: 1_000,
                memory_pressure: MemoryPressure::Normal,
                thermal_state: ThermalState::Nominal,
                compressor_bytes: 2 * GIB,
                internal_bytes: 10 * GIB,
                purgeable_bytes: GIB,
                pageouts: 0,
                swap_used_bytes: 0,
                swap_total_bytes: 0,
                load_avg_1m: 1.5,
            }),
            active_builds: Mutex::new(0),
        })
    }

    fn set_pressure(&self, pressure: MemoryPressure) {
        self.snapshot.lock().unwrap().memory_pressure = pressure;
    }

    fn set_thermal(&self, thermal: ThermalState) {
        self.snapshot.lock().unwrap().thermal_state = thermal;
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
        *self.snapshot.lock().unwrap()
    }

    fn count_active_build_processes(&self) -> usize {
        *self.active_builds.lock().unwrap()
    }
}

fn start_test_daemon(
    tmp: &TempDir,
    telemetry: Arc<FakeTelemetry>,
    heavy_slots: usize,
) -> (GatePaths, DaemonHandle) {
    let paths = GatePaths {
        socket_path: tmp.path().join("daemon.sock"),
        status_file: tmp.path().join("status.json"),
        jobserver_fifo: tmp.path().join("jobserver.fifo"),
    };
    let config = DaemonConfig {
        paths: paths.clone(),
        policy: PolicyConfig {
            default_heavy_slots: heavy_slots,
            ..PolicyConfig::default()
        },
        tick_interval: Duration::from_millis(50),
        leak_grace: Duration::from_millis(120),
    };
    let handle = spawn_daemon(config, telemetry).expect("daemon should start");
    (paths, handle)
}

struct TestClient {
    _stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl TestClient {
    fn connect_and_acquire(socket_path: &Path, command: &str) -> Self {
        let mut stream = UnixStream::connect(socket_path).expect("connect to daemon");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set timeout");
        let req = ClientRequest::Acquire {
            pid: std::process::id(),
            command: command.to_string(),
        };
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        stream.flush().unwrap();

        let reader = BufReader::new(stream.try_clone().unwrap());
        Self {
            _stream: stream,
            reader,
        }
    }

    fn next_msg(&mut self) -> ServerMessage {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).expect("read server msg");
        assert!(n > 0, "unexpected EOF from daemon");
        serde_json::from_str(line.trim()).expect("valid server json")
    }
}

#[test]
fn socket_admission_fifo_ordering_and_status_json() {
    let tmp = TempDir::new().unwrap();
    let telemetry = FakeTelemetry::nominal();
    let (paths, handle) = start_test_daemon(&tmp, telemetry, 2);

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

    // Verify atomic status.json reflects 2 active, 2 queued.
    let status_raw = fs::read_to_string(&paths.status_file).unwrap();
    let snapshot: StatusSnapshot = serde_json::from_str(&status_raw).unwrap();
    assert_eq!(snapshot.schema_version, STATUS_SCHEMA_VERSION);
    assert_eq!(snapshot.heavy_slots.active, 2);
    assert_eq!(snapshot.heavy_slots.queued, 2);

    // Dropping c1 releases slot via socket EOF; c3 MUST be admitted before c4 (strict FIFO).
    drop(c1);
    assert!(matches!(c3.next_msg(), ServerMessage::Granted { .. }));
    assert!(matches!(
        c4.next_msg(),
        ServerMessage::Queued { position: 1, .. }
    ));

    // Dropping c2 admits c4.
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

    // Trigger Serious thermal throttling: c1 stays active, new c2 is held!
    telemetry.set_thermal(ThermalState::Serious);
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

    // Clear thermal state -> c2 is admitted automatically on next telemetry tick.
    telemetry.set_thermal(ThermalState::Nominal);
    assert!(matches!(c2.next_msg(), ServerMessage::Granted { .. }));

    // Now test Warning memory pressure + supervisor cap adjustment.
    telemetry.set_pressure(MemoryPressure::Warning);
    let (slots, tokens) = send_cap_update(&paths.socket_path, Some(1), Some(4), false).unwrap();
    assert_eq!(slots, 0); // safety hold beats supervisor override
    assert_eq!(tokens, 2); // warning pressure shrinks tokens to 2

    telemetry.set_pressure(MemoryPressure::Normal);
    let (slots, tokens) = send_cap_update(&paths.socket_path, None, None, true).unwrap();
    assert_eq!(slots, 2);
    assert_eq!(tokens, 6);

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

    // Wait until the single slot is held by the spawned CLI process.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let DaemonStatusRead::Online(s) = read_status(&paths) {
            if s.heavy_slots.active == 1 {
                break;
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for slot hold");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Queue a second client behind the sleeping CLI process.
    let mut waiter = TestClient::connect_and_acquire(&paths.socket_path, "after-kill");
    assert!(matches!(
        waiter.next_msg(),
        ServerMessage::Queued { position: 1, .. }
    ));

    // SIGKILL the gated CLI process; kernel closes its socket fd immediately -> waiter granted!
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

    // Open the jobserver FIFO as a build tool would and read 2 tokens.
    let raw_fd = open(
        &paths.jobserver_fifo,
        OFlag::O_RDWR | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .expect("open jobserver fifo");
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut buf = [0u8; 2];
    let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    assert_eq!(n, 2, "should acquire 2 tokens from initial pool of 6");

    // Wait until the daemon observes the 2 checked-out tokens while active_builds == 1.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let DaemonStatusRead::Online(s) = read_status(&paths) {
            if s.jobserver.available == 4 && s.jobserver.in_use == 2 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for checked-out tokens in status"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Simulate dead build holder: active_builds drops to 0 without returning the 2 tokens.
    telemetry.set_active_builds(0);

    // Wait for leak recovery (leak_grace = 120ms, tick = 50ms).
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let DaemonStatusRead::Online(s) = read_status(&paths) {
            if s.jobserver.available == 6 && s.jobserver.in_use == 0 {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for leak recovery"
        );
        std::thread::sleep(Duration::from_millis(30));
    }

    // Dynamic shrink via cap override: target drops to 3.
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

    // Offline status should format cleanly without failing.
    let read = read_status(&paths);
    assert!(matches!(read, DaemonStatusRead::Offline));
    assert_eq!(
        format_status(&read, false).unwrap(),
        "resource-gate: offline"
    );
    let json_text = format_status(&read, true).unwrap();
    assert!(json_text.contains("\"online\": false"));

    // `resource-gate run` should warn on stderr and execute the command directly, preserving exit code.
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
