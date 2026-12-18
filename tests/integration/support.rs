use resource_gate::client::{DaemonStatusRead, read_status};
use resource_gate::core::{
    HardwareTopology, HysteresisDurations, MemoryPressure, PolicyConfig, PriorityClass,
    TelemetrySnapshot, ThermalState,
};
use resource_gate::daemon::{DaemonConfig, DaemonHandle, spawn_daemon_with_controllers};
use resource_gate::idle::{MockIdleTelemetry, PowerSource};
use resource_gate::paths::GatePaths;
use resource_gate::process_tree::{ProcessTreeController, QosSweepResult};
use resource_gate::protocol::{ClientRequest, ServerMessage, StatusSnapshot};
use resource_gate::telemetry::TelemetrySource;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

pub const GIB: u64 = 1024 * 1024 * 1024;
pub const PAGES_PER_MIB_16K: u64 = 64;

pub struct FakeTelemetry {
    topology: HardwareTopology,
    snapshot: Mutex<TelemetrySnapshot>,
    scripted: Mutex<VecDeque<TelemetrySnapshot>>,
    active_builds: Mutex<usize>,
}

impl FakeTelemetry {
    pub fn nominal_snapshot(timestamp_ms: u64) -> TelemetrySnapshot {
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

    pub fn nominal() -> Arc<Self> {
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

    pub fn push_script(&self, snaps: impl IntoIterator<Item = TelemetrySnapshot>) {
        let mut q = self.scripted.lock().unwrap();
        q.extend(snaps);
    }

    pub fn set_snapshot(&self, snap: TelemetrySnapshot) {
        *self.snapshot.lock().unwrap() = snap;
    }

    pub fn set_pressure(&self, pressure: MemoryPressure) {
        let mut s = self.snapshot.lock().unwrap();
        s.memory_pressure = pressure;
        s.raw_pressure_level = match pressure {
            MemoryPressure::Normal => 1,
            MemoryPressure::Warning => 2,
            MemoryPressure::Critical => 4,
        };
        s.timestamp_ms += 1_000;
    }

    pub fn set_thermal(&self, thermal: ThermalState) {
        let mut s = self.snapshot.lock().unwrap();
        s.thermal_state = thermal;
        s.timestamp_ms += 1_000;
    }

    pub fn set_active_builds(&self, count: usize) {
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

pub fn fast_test_policy(heavy_slots: usize) -> PolicyConfig {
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

pub struct NoopProcessTree;

impl ProcessTreeController for NoopProcessTree {
    fn apply_background_qos(&self, _root_pid: u32) -> QosSweepResult {
        QosSweepResult::default()
    }

    fn clear_background_qos(&self, _root_pid: u32) -> QosSweepResult {
        QosSweepResult::default()
    }
}

pub fn test_paths(dir: &Path) -> GatePaths {
    GatePaths {
        socket_path: dir.join("daemon.sock"),
        status_file: dir.join("status.json"),
        jobserver_fifo: dir.join("jobserver.fifo"),
    }
}

pub fn start_test_daemon_with_policy(
    tmp: &TempDir,
    telemetry: Arc<FakeTelemetry>,
    policy: PolicyConfig,
    tick_interval: Duration,
) -> (GatePaths, DaemonHandle) {
    let paths = test_paths(tmp.path());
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

pub fn start_test_daemon(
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

pub struct TestClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl TestClient {
    pub fn connect_and_acquire(socket_path: &Path, command: &str) -> Self {
        Self::connect_and_acquire_full(socket_path, command, PriorityClass::Normal, None, true)
    }

    pub fn connect_and_acquire_with_priority(
        socket_path: &Path,
        command: &str,
        priority_class: PriorityClass,
        task_epoch_ms: Option<u64>,
    ) -> Self {
        Self::connect_and_acquire_full(socket_path, command, priority_class, task_epoch_ms, true)
    }

    pub fn connect_and_acquire_full(
        socket_path: &Path,
        command: &str,
        priority_class: PriorityClass,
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

    pub fn report_child_pid(&mut self, pid: u32) {
        let req = ClientRequest::ReportChildPid { pid };
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        self.stream.write_all(line.as_bytes()).unwrap();
        self.stream.flush().unwrap();
    }

    pub fn next_msg(&mut self) -> ServerMessage {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).expect("read server msg");
        assert!(n > 0, "unexpected EOF from daemon");
        serde_json::from_str(line.trim()).expect("valid server json")
    }

    pub fn wait_for_grant(&mut self) -> ServerMessage {
        loop {
            let msg = self.next_msg();
            if matches!(msg, ServerMessage::Granted { .. }) {
                return msg;
            }
        }
    }
}

pub fn wait_for_status(
    handle: &DaemonHandle,
    paths: &GatePaths,
    pred: impl Fn(&StatusSnapshot) -> bool,
) -> StatusSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seen_seq = handle.status_seq();
        if let DaemonStatusRead::Online(s) = read_status(paths) {
            if pred(&s) {
                return *s;
            }
        }
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for status");
        assert!(
            handle.wait_for_status_update(seen_seq, remaining).is_some(),
            "timed out waiting for status"
        );
    }
}
