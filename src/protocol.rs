use crate::core::{
    HardwareTopology, Holder, MemoryPressure, PressureSignals, PressureState, PriorityClass,
    QosTier, QueuedRequest, TelemetrySnapshot, ThermalState,
};
use crate::idle::{HumanIdleReading, PowerSource};
use serde::{Deserialize, Serialize};

pub const STATUS_SCHEMA_VERSION: u32 = 2;

/// Line-delimited JSON requests sent from CLI clients to the daemon over the Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientRequest {
    Acquire {
        pid: u32,
        command: String,
        #[serde(default)]
        priority_class: PriorityClass,
        #[serde(default)]
        task_epoch_ms: Option<u64>,
    },
    TryAcquireIdle {
        pid: u32,
        command: String,
        min_human_idle_ms: u64,
        require_ac: bool,
        headless_is_idle: bool,
    },
    SetCap {
        heavy_slots: Option<usize>,
        jobserver_tokens: Option<usize>,
        #[serde(default)]
        reset: bool,
    },
    Ping,
}

/// Line-delimited JSON messages sent from the daemon back to clients over the Unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Queued {
        position: usize,
        active_slots: usize,
        slot_limit: usize,
        reason: String,
        memory_pressure: MemoryPressure,
        thermal_state: ThermalState,
    },
    Granted {
        slot_id: u64,
        qos: QosTier,
        active_slots: usize,
        slot_limit: usize,
    },
    Denied {
        reason: String,
    },
    CapUpdated {
        heavy_slot_limit: usize,
        jobserver_token_target: usize,
    },
    Pong {
        pid: u32,
    },
    Error {
        message: String,
    },
}

/// Heavy-command slot summary embedded in `status.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeavySlotsStatus {
    pub active: usize,
    pub limit: usize,
    pub queued: usize,
    pub cap_override: Option<usize>,
    pub holders: Vec<Holder>,
    pub queue: Vec<QueuedRequest>,
}

/// GNU Make 4.4 FIFO jobserver summary embedded in `status.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobserverStatus {
    pub in_use: usize,
    pub available: usize,
    pub target: usize,
    pub pool_size: usize,
    pub cap_override: Option<usize>,
}

/// EWMA hysteresis controller state and signals embedded in `status.json` v2.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PressureStatus {
    pub state: PressureState,
    pub since_ms: u64,
    pub reasons: Vec<String>,
    pub signals: PressureSignals,
}

/// Human-idle telemetry and single-flight idle-class lease summary embedded in `status.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleStatus {
    pub human_idle: HumanIdleReading,
    pub power_source: PowerSource,
    pub active_lease: Option<Holder>,
}

impl Default for IdleStatus {
    fn default() -> Self {
        Self {
            human_idle: HumanIdleReading::Unavailable,
            power_source: PowerSource::Unknown,
            active_lease: None,
        }
    }
}

/// Atomic JSON status snapshot written by `resource-gate daemon` and consumed by
/// `agentree-statusline` and `resource-gate status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub schema_version: u32,
    pub updated_at_ms: u64,
    pub daemon_pid: u32,
    pub started_at_ms: u64,
    pub socket_path: String,
    pub jobserver_fifo_path: String,
    pub heavy_slots: HeavySlotsStatus,
    pub jobserver: JobserverStatus,
    pub pressure: PressureStatus,
    #[serde(default)]
    pub idle: IdleStatus,
    pub telemetry: TelemetrySnapshot,
    pub topology: HardwareTopology,
    pub recommended_qos: QosTier,
    pub admission_blocked_reason: Option<String>,
}
