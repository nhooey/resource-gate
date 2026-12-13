use crate::client::{DaemonStatusRead, EX_TEMPFAIL, read_status};
use crate::core::{IdleAdmissionRequest, evaluate_idle_admission};
use crate::idle::IdleTelemetrySnapshot;
use crate::paths::GatePaths;
use cli_plugin_config::{LoadSpec, Loaded, NamedYaml};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAINTENANCE_APP_NAME: &str = "idle-maintenance";
pub const IR_SCHEMA_VERSION: u32 = 1;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Errors returned while loading, validating, or running Cleanup IR tasks.
#[derive(Debug)]
pub enum MaintenanceError {
    Loader(cli_plugin_config::ConfigError),
    Yaml(serde_yaml_ng::Error),
    Io(io::Error),
    Validation(String),
}

impl fmt::Display for MaintenanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Loader(err) => write!(f, "{err}"),
            Self::Yaml(err) => write!(f, "invalid YAML: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Validation(msg) => write!(f, "invalid maintenance config: {msg}"),
        }
    }
}

impl std::error::Error for MaintenanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Loader(err) => Some(err),
            Self::Yaml(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Validation(_) => None,
        }
    }
}

impl From<cli_plugin_config::ConfigError> for MaintenanceError {
    fn from(value: cli_plugin_config::ConfigError) -> Self {
        Self::Loader(value)
    }
}

impl From<serde_yaml_ng::Error> for MaintenanceError {
    fn from(value: serde_yaml_ng::Error) -> Self {
        Self::Yaml(value)
    }
}

impl From<io::Error> for MaintenanceError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

fn default_ir_schema_version() -> u32 {
    IR_SCHEMA_VERSION
}

fn default_disk_check_path() -> PathBuf {
    PathBuf::from("/")
}

fn default_resource_gate_bin() -> String {
    "resource-gate".to_string()
}

fn default_min_human_idle() -> Duration {
    Duration::from_secs(10 * 60)
}

fn default_true() -> bool {
    true
}

fn default_priority() -> i32 {
    100
}

/// Settings forwarded to `resource-gate run --class idle --try`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GateSettings {
    #[serde(default = "default_resource_gate_bin", alias = "resource-gate-bin")]
    pub resource_gate_bin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    #[serde(
        default,
        alias = "status-file",
        skip_serializing_if = "Option::is_none"
    )]
    pub status_file: Option<PathBuf>,
    #[serde(
        default = "default_min_human_idle",
        alias = "min-human-idle",
        with = "humantime_serde"
    )]
    pub min_human_idle: Duration,
    #[serde(default, alias = "require-ac")]
    pub require_ac: bool,
    #[serde(default = "default_true", alias = "headless-is-idle")]
    pub headless_is_idle: bool,
    #[serde(default, alias = "no-taskpolicy")]
    pub no_taskpolicy: bool,
}

impl Default for GateSettings {
    fn default() -> Self {
        Self {
            resource_gate_bin: default_resource_gate_bin(),
            socket: None,
            status_file: None,
            min_human_idle: default_min_human_idle(),
            require_ac: false,
            headless_is_idle: true,
            no_taskpolicy: false,
        }
    }
}

/// Declarative recurring task entry in the Cleanup IR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecurringTask {
    pub id: String,
    pub command: Vec<String>,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(alias = "min-interval", with = "humantime_serde")]
    pub min_interval: Duration,
    #[serde(
        default,
        alias = "low-disk-interval",
        with = "humantime_serde::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub low_disk_interval: Option<Duration>,
    #[serde(
        default,
        alias = "low-disk-threshold-gib",
        skip_serializing_if = "Option::is_none"
    )]
    pub low_disk_threshold_gib: Option<f64>,
    #[serde(
        default,
        with = "humantime_serde::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Duration>,
    #[serde(
        default,
        alias = "working-dir",
        skip_serializing_if = "Option::is_none"
    )]
    pub working_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Top-level versioned YAML Cleanup IR configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MaintenanceConfig {
    #[serde(default = "default_ir_schema_version", alias = "schema-version")]
    pub schema_version: u32,
    #[serde(default, alias = "state-dir", skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<PathBuf>,
    #[serde(default = "default_disk_check_path", alias = "disk-check-path")]
    pub disk_check_path: PathBuf,
    #[serde(
        default,
        alias = "low-disk-threshold-gib",
        skip_serializing_if = "Option::is_none"
    )]
    pub low_disk_threshold_gib: Option<f64>,
    #[serde(default)]
    pub gate: GateSettings,
    #[serde(default)]
    pub tasks: Vec<RecurringTask>,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            schema_version: IR_SCHEMA_VERSION,
            state_dir: None,
            disk_check_path: default_disk_check_path(),
            low_disk_threshold_gib: None,
            gate: GateSettings::default(),
            tasks: Vec::new(),
        }
    }
}

impl MaintenanceConfig {
    /// Load and validate Cleanup IR YAML via `cli-plugin-config`.
    pub fn load(path: Option<&Path>) -> Result<Self, MaintenanceError> {
        let loaded: Loaded<Self> =
            cli_plugin_config::load_xdg(MAINTENANCE_APP_NAME, "{}", path, None, &[])?;
        loaded.value.validate()?;
        Ok(loaded.value)
    }

    /// Pure layered configuration loader for deterministic testing.
    pub fn load_from(
        user_yaml: Option<NamedYaml<'_>>,
        env_vars: &BTreeMap<String, String>,
    ) -> Result<Self, MaintenanceError> {
        let mut spec = LoadSpec::new(MAINTENANCE_APP_NAME, "{}", env_vars, &[]);
        spec.user_yaml = user_yaml;
        let loaded: Loaded<Self> = cli_plugin_config::load_from(&spec)?;
        loaded.value.validate()?;
        Ok(loaded.value)
    }

    /// Load and validate a specific YAML file from disk without host env overrides.
    pub fn load_file(path: &Path) -> Result<Self, MaintenanceError> {
        let yaml = fs::read_to_string(path)?;
        let label = path.to_string_lossy();
        Self::load_from(
            Some(NamedYaml {
                label: &label,
                yaml: &yaml,
            }),
            &BTreeMap::new(),
        )
    }

    /// Serialize this configuration to YAML.
    pub fn to_yaml_string(&self) -> Result<String, MaintenanceError> {
        Ok(serde_yaml_ng::to_string(self)?)
    }

    /// Resolve effective state directory (`state_dir` override, `$XDG_STATE_HOME/idle-maintenance`,
    /// or `~/.local/state/idle-maintenance`).
    pub fn resolve_state_dir(&self, cli_override: Option<&Path>) -> PathBuf {
        if let Some(p) = cli_override {
            return p.to_path_buf();
        }
        if let Some(ref p) = self.state_dir {
            return p.clone();
        }
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join(MAINTENANCE_APP_NAME);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".local")
                    .join("state")
                    .join(MAINTENANCE_APP_NAME);
            }
        }
        PathBuf::from("/tmp").join(MAINTENANCE_APP_NAME)
    }

    /// Validate schema version, unique task IDs, commands, intervals, and thresholds.
    pub fn validate(&self) -> Result<(), MaintenanceError> {
        if self.schema_version != IR_SCHEMA_VERSION {
            return Err(MaintenanceError::Validation(format!(
                "unsupported schema_version {} (expected {IR_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if let Some(thresh) = self.low_disk_threshold_gib {
            if !thresh.is_finite() || thresh <= 0.0 {
                return Err(MaintenanceError::Validation(format!(
                    "low_disk_threshold_gib ({thresh}) must be finite and > 0"
                )));
            }
        }
        if self.gate.resource_gate_bin.trim().is_empty() {
            return Err(MaintenanceError::Validation(
                "gate.resource_gate_bin must not be empty".to_string(),
            ));
        }

        let mut seen_ids = HashSet::new();
        for task in &self.tasks {
            validate_id(&task.id)?;
            if !seen_ids.insert(task.id.as_str()) {
                return Err(MaintenanceError::Validation(format!(
                    "duplicate task id '{}'",
                    task.id
                )));
            }
            validate_command(&task.id, &task.command)?;
            if task.min_interval.is_zero() {
                return Err(MaintenanceError::Validation(format!(
                    "task '{}': min_interval must be > 0",
                    task.id
                )));
            }
            if let Some(thresh) = task.low_disk_threshold_gib {
                if !thresh.is_finite() || thresh <= 0.0 {
                    return Err(MaintenanceError::Validation(format!(
                        "task '{}': low_disk_threshold_gib ({thresh}) must be finite and > 0",
                        task.id
                    )));
                }
            }
            if let Some(low_iv) = task.low_disk_interval {
                if low_iv.is_zero() {
                    return Err(MaintenanceError::Validation(format!(
                        "task '{}': low_disk_interval must be > 0",
                        task.id
                    )));
                }
                if low_iv > task.min_interval {
                    return Err(MaintenanceError::Validation(format!(
                        "task '{}': low_disk_interval must be <= min_interval",
                        task.id
                    )));
                }
                if task
                    .low_disk_threshold_gib
                    .or(self.low_disk_threshold_gib)
                    .is_none()
                {
                    return Err(MaintenanceError::Validation(format!(
                        "task '{}': low_disk_interval requires low_disk_threshold_gib on the task or top-level config",
                        task.id
                    )));
                }
            }
            if let Some(timeout) = task.timeout {
                if timeout.is_zero() {
                    return Err(MaintenanceError::Validation(format!(
                        "task '{}': timeout must be > 0",
                        task.id
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Dynamic one-off ticket stored under `<state_dir>/queue.d/*.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueTicket {
    #[serde(default = "default_ir_schema_version", alias = "schema-version")]
    pub schema_version: u32,
    pub id: String,
    pub command: Vec<String>,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default, alias = "created-at-secs")]
    pub created_at_secs: u64,
    #[serde(
        default,
        with = "humantime_serde::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout: Option<Duration>,
    #[serde(
        default,
        alias = "working-dir",
        skip_serializing_if = "Option::is_none"
    )]
    pub working_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl QueueTicket {
    pub fn validate(&self) -> Result<(), MaintenanceError> {
        if self.schema_version != IR_SCHEMA_VERSION {
            return Err(MaintenanceError::Validation(format!(
                "unsupported ticket schema_version {} (expected {IR_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        validate_id(&self.id)?;
        validate_command(&self.id, &self.command)?;
        if let Some(timeout) = self.timeout {
            if timeout.is_zero() {
                return Err(MaintenanceError::Validation(format!(
                    "ticket '{}': timeout must be > 0",
                    self.id
                )));
            }
        }
        Ok(())
    }

    pub fn load_file(path: &Path) -> Result<Self, MaintenanceError> {
        let raw = fs::read_to_string(path)?;
        let ticket: Self = serde_yaml_ng::from_str(&raw)?;
        ticket.validate()?;
        Ok(ticket)
    }

    pub fn to_yaml_string(&self) -> Result<String, MaintenanceError> {
        Ok(serde_yaml_ng::to_string(self)?)
    }
}

fn validate_id(id: &str) -> Result<(), MaintenanceError> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(MaintenanceError::Validation(format!(
            "invalid id '{id}': must be non-empty ASCII [A-Za-z0-9._-]"
        )));
    }
    Ok(())
}

fn validate_command(id: &str, command: &[String]) -> Result<(), MaintenanceError> {
    if command.is_empty() || command[0].trim().is_empty() {
        return Err(MaintenanceError::Validation(format!(
            "item '{id}': command must be a non-empty argv array"
        )));
    }
    Ok(())
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Probe available filesystem space in GiB via POSIX `statvfs`.
pub fn available_disk_gib(path: &Path) -> Option<f64> {
    let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let unit = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let bytes = (stat.f_bavail as u64).saturating_mul(unit);
    Some(bytes as f64 / GIB)
}

pub fn stamps_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("stamps")
}

pub fn queue_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("queue.d")
}

pub fn stamp_path(state_dir: &Path, task_id: &str) -> PathBuf {
    stamps_dir(state_dir).join(format!("{task_id}.stamp"))
}

pub fn read_stamp(state_dir: &Path, task_id: &str) -> Option<u64> {
    let raw = fs::read_to_string(stamp_path(state_dir, task_id)).ok()?;
    raw.trim().parse::<u64>().ok()
}

pub fn write_stamp_atomic(state_dir: &Path, task_id: &str, epoch_secs: u64) -> io::Result<()> {
    let dir = stamps_dir(state_dir);
    fs::create_dir_all(&dir)?;
    let final_path = stamp_path(state_dir, task_id);
    let tmp_path = dir.join(format!(".{task_id}.stamp.tmp.{}", std::process::id()));
    fs::write(&tmp_path, format!("{epoch_secs}\n"))?;
    fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// Loaded drop-in queue ticket paired with its file path on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedTicket {
    pub path: PathBuf,
    pub ticket: QueueTicket,
}

/// Discover and validate all `*.yaml` / `*.yml` tickets under `<state_dir>/queue.d/`,
/// sorted by `(priority, created_at_secs, id, path)`.
pub fn load_queue_tickets(state_dir: &Path) -> Result<Vec<LoadedTicket>, MaintenanceError> {
    let dir = queue_dir(state_dir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut tickets = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str());
        if !matches!(ext, Some("yaml" | "yml")) {
            continue;
        }
        let ticket = QueueTicket::load_file(&path)?;
        tickets.push(LoadedTicket { path, ticket });
    }
    tickets.sort_by(|a, b| {
        (
            a.ticket.priority,
            a.ticket.created_at_secs,
            &a.ticket.id,
            &a.path,
        )
            .cmp(&(
                b.ticket.priority,
                b.ticket.created_at_secs,
                &b.ticket.id,
                &b.path,
            ))
    });
    Ok(tickets)
}

/// Write a validated drop-in ticket atomically into `<state_dir>/queue.d/`.
pub fn enqueue_ticket(state_dir: &Path, ticket: &QueueTicket) -> Result<PathBuf, MaintenanceError> {
    ticket.validate()?;
    let dir = queue_dir(state_dir);
    fs::create_dir_all(&dir)?;

    let mut filename = format!("{:010}-{}.yaml", ticket.created_at_secs, ticket.id);
    let mut final_path = dir.join(&filename);
    let mut suffix = 1u32;
    while final_path.exists() {
        filename = format!("{:010}-{}-{suffix}.yaml", ticket.created_at_secs, ticket.id);
        final_path = dir.join(&filename);
        suffix += 1;
    }

    let tmp_path = dir.join(format!(".{filename}.tmp.{}", std::process::id()));
    let yaml = ticket.to_yaml_string()?;
    fs::write(&tmp_path, yaml)?;
    fs::rename(&tmp_path, &final_path)?;
    Ok(final_path)
}

/// Evaluated status of a single recurring task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecurringTaskStatus {
    pub id: String,
    pub priority: i32,
    pub command: Vec<String>,
    pub min_interval_secs: u64,
    pub effective_interval_secs: u64,
    pub low_disk_active: bool,
    pub last_run_secs: Option<u64>,
    pub due: bool,
    pub next_due_in_secs: u64,
}

/// Evaluated status of a single queued one-off ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueTicketStatus {
    pub id: String,
    pub priority: i32,
    pub created_at_secs: u64,
    pub command: Vec<String>,
    pub path: PathBuf,
}

/// Full status view returned by `idle-maintenance status [--json]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceStatus {
    pub schema_version: u32,
    pub now_secs: u64,
    pub state_dir: PathBuf,
    pub disk_check_path: PathBuf,
    pub free_disk_gib: Option<f64>,
    pub low_disk_threshold_gib: Option<f64>,
    pub low_disk_tier: bool,
    pub tasks: Vec<RecurringTaskStatus>,
    pub tickets: Vec<QueueTicketStatus>,
}

/// Pure evaluation of recurring task schedules and queued tickets.
pub fn compute_status(
    config: &MaintenanceConfig,
    state_dir: &Path,
    free_disk_gib: Option<f64>,
    current_secs: u64,
) -> Result<MaintenanceStatus, MaintenanceError> {
    let mut sorted_tasks = config.tasks.clone();
    sorted_tasks.sort_by(|a, b| (a.priority, &a.id).cmp(&(b.priority, &b.id)));

    let mut any_low_disk = match (free_disk_gib, config.low_disk_threshold_gib) {
        (Some(free), Some(thresh)) => free < thresh,
        _ => false,
    };

    let mut task_statuses = Vec::with_capacity(sorted_tasks.len());
    for task in sorted_tasks {
        let thresh = task
            .low_disk_threshold_gib
            .or(config.low_disk_threshold_gib);
        let low_disk_active = match (free_disk_gib, thresh, task.low_disk_interval) {
            (Some(free), Some(t), Some(_)) => free < t,
            _ => false,
        };
        if low_disk_active {
            any_low_disk = true;
        }
        let effective_interval = if low_disk_active {
            task.low_disk_interval.unwrap_or(task.min_interval)
        } else {
            task.min_interval
        };
        let last_run_secs = read_stamp(state_dir, &task.id);
        let (due, next_due_in_secs) = match last_run_secs {
            None => (true, 0),
            Some(last) => {
                let elapsed = current_secs.saturating_sub(last);
                let eff_secs = effective_interval.as_secs();
                if elapsed >= eff_secs {
                    (true, 0)
                } else {
                    (false, eff_secs - elapsed)
                }
            }
        };

        task_statuses.push(RecurringTaskStatus {
            id: task.id,
            priority: task.priority,
            command: task.command,
            min_interval_secs: task.min_interval.as_secs(),
            effective_interval_secs: effective_interval.as_secs(),
            low_disk_active,
            last_run_secs,
            due,
            next_due_in_secs,
        });
    }

    let tickets = load_queue_tickets(state_dir)?
        .into_iter()
        .map(|lt| QueueTicketStatus {
            id: lt.ticket.id,
            priority: lt.ticket.priority,
            created_at_secs: lt.ticket.created_at_secs,
            command: lt.ticket.command,
            path: lt.path,
        })
        .collect();

    Ok(MaintenanceStatus {
        schema_version: config.schema_version,
        now_secs: current_secs,
        state_dir: state_dir.to_path_buf(),
        disk_check_path: config.disk_check_path.clone(),
        free_disk_gib,
        low_disk_threshold_gib: config.low_disk_threshold_gib,
        low_disk_tier: any_low_disk,
        tasks: task_statuses,
        tickets,
    })
}

/// Format `MaintenanceStatus` for human or `--json` output.
pub fn format_maintenance_status(
    status: &MaintenanceStatus,
    json: bool,
) -> Result<String, MaintenanceError> {
    if json {
        return serde_json::to_string_pretty(status)
            .map_err(|e| MaintenanceError::Io(io::Error::new(io::ErrorKind::InvalidData, e)));
    }

    let free_str = match status.free_disk_gib {
        Some(gib) => format!("{gib:.1} GiB free"),
        None => "free space unavailable".to_string(),
    };
    let tier_str = if status.low_disk_tier {
        "low-disk"
    } else {
        "normal"
    };
    let mut out = format!(
        "idle-maintenance: {} ({}, tier: {})\n  state dir: {}",
        status.disk_check_path.display(),
        free_str,
        tier_str,
        status.state_dir.display(),
    );

    out.push_str("\n  recurring tasks:");
    if status.tasks.is_empty() {
        out.push_str("\n    (none)");
    } else {
        for t in &status.tasks {
            let state = if t.due {
                "due".to_string()
            } else {
                format!("next in {}", format_duration_short(t.next_due_in_secs))
            };
            let tier_note = if t.low_disk_active { " [low-disk]" } else { "" };
            let last = match t.last_run_secs {
                Some(ts) => format!("last={ts}"),
                None => "never".to_string(),
            };
            out.push_str(&format!(
                "\n    [p={}] {} — {state}{tier_note} (interval={}, {last})",
                t.priority,
                t.id,
                format_duration_short(t.effective_interval_secs),
            ));
        }
    }

    out.push_str("\n  queued tickets:");
    if status.tickets.is_empty() {
        out.push_str("\n    (none)");
    } else {
        for q in &status.tickets {
            out.push_str(&format!(
                "\n    [p={}] {} — {}",
                q.priority,
                q.id,
                q.command.join(" "),
            ));
        }
    }

    Ok(out)
}

fn format_duration_short(total_secs: u64) -> String {
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m {secs}s")
    } else if total_secs < 86_400 {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        format!("{hours}h {mins}m")
    } else {
        let days = total_secs / 86_400;
        let hours = (total_secs % 86_400) / 3600;
        format!("{days}d {hours}h")
    }
}

/// Distinguishes recurring IR tasks from dynamic `queue.d/` tickets in a drain plan/report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemKind {
    Recurring,
    Ticket,
}

/// Concrete work item scheduled for execution in a `drain` pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedWorkItem {
    pub kind: WorkItemKind,
    pub id: String,
    pub priority: i32,
    pub created_at_secs: u64,
    pub command: Vec<String>,
    pub timeout: Option<Duration>,
    pub working_dir: Option<PathBuf>,
    pub ticket_path: Option<PathBuf>,
}

/// Outcome of a single item in a `drain` pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainItemOutcome {
    DryRun,
    Succeeded,
    Failed { exit_code: i32 },
    TimedOut,
    SkippedBusy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainItemResult {
    pub kind: WorkItemKind,
    pub id: String,
    pub priority: i32,
    pub command: Vec<String>,
    pub outcome: DrainItemOutcome,
}

/// Summary of an `idle-maintenance drain [--dry-run]` pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainReport {
    pub dry_run: bool,
    pub halted_busy: bool,
    pub results: Vec<DrainItemResult>,
}

/// Result of attempting to run one work item through the idle admission gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateRunOutcome {
    Succeeded,
    Failed(i32),
    TimedOut,
    DeniedBusy,
}

/// Abstraction over invoking a work item through `resource-gate run --class idle --try`.
pub trait IdleTaskExecutor {
    fn run_gated(
        &mut self,
        gate: &GateSettings,
        item: &PlannedWorkItem,
    ) -> io::Result<GateRunOutcome>;
}

/// Default production executor invoking `resource-gate run --class idle --try`.
pub struct ResourceGateExecutor;

impl IdleTaskExecutor for ResourceGateExecutor {
    fn run_gated(
        &mut self,
        gate: &GateSettings,
        item: &PlannedWorkItem,
    ) -> io::Result<GateRunOutcome> {
        let mut cmd = Command::new(&gate.resource_gate_bin);
        if let Some(ref sock) = gate.socket {
            cmd.args(["--socket", &sock.to_string_lossy()]);
        }
        cmd.args([
            "run",
            "--class",
            "idle",
            "--try",
            "--min-human-idle",
            &humantime::format_duration(gate.min_human_idle).to_string(),
        ]);
        if gate.require_ac {
            cmd.arg("--require-ac");
        }
        cmd.arg(format!("--headless-is-idle={}", gate.headless_is_idle));
        if gate.no_taskpolicy {
            cmd.arg("--no-taskpolicy");
        }
        cmd.arg("--");
        cmd.args(&item.command);

        if let Some(ref dir) = item.working_dir {
            cmd.current_dir(dir);
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        run_command_with_timeout(cmd, item.timeout, true)
    }
}

/// Executor used when `idle-maintenance drain --inside-gate` is already running inside an outer
/// `resource-gate run --class idle --try` single-flight lease. Re-checks the daemon's atomic
/// status snapshot before every task (without deadlocking on its own outer idle lease) and runs
/// the task command directly under the inherited QoS/throttling.
pub struct InsideGateExecutor;

impl IdleTaskExecutor for InsideGateExecutor {
    fn run_gated(
        &mut self,
        gate: &GateSettings,
        item: &PlannedWorkItem,
    ) -> io::Result<GateRunOutcome> {
        let paths = GatePaths::resolve(gate.socket.clone(), gate.status_file.clone(), None);
        let DaemonStatusRead::Online(snapshot) = read_status(&paths) else {
            return Ok(GateRunOutcome::DeniedBusy);
        };
        if snapshot.admission_blocked_reason.is_some() {
            return Ok(GateRunOutcome::DeniedBusy);
        }
        let idle_snap = IdleTelemetrySnapshot {
            human_idle: snapshot.idle.human_idle,
            power_source: snapshot.idle.power_source,
        };
        let idle_req = IdleAdmissionRequest {
            min_human_idle_ms: gate.min_human_idle.as_millis().min(u64::MAX as u128) as u64,
            require_ac: gate.require_ac,
            headless_is_idle: gate.headless_is_idle,
        };
        if evaluate_idle_admission(
            snapshot.pressure.state,
            None,
            snapshot.heavy_slots.active,
            None,
            &idle_snap,
            &idle_req,
        )
        .is_err()
        {
            return Ok(GateRunOutcome::DeniedBusy);
        }

        let mut cmd = Command::new(&item.command[0]);
        cmd.args(&item.command[1..]);
        if let Some(ref dir) = item.working_dir {
            cmd.current_dir(dir);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        run_command_with_timeout(cmd, item.timeout, false)
    }
}

fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Option<Duration>,
    interpret_tempfail_as_busy: bool,
) -> io::Result<GateRunOutcome> {
    let mut child = cmd.spawn()?;
    let start = Instant::now();

    let status = match timeout {
        None => child.wait()?,
        Some(limit) => loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if start.elapsed() >= limit {
                let pid = Pid::from_raw(child.id() as i32);
                let _ = kill(pid, Signal::SIGTERM);
                let grace = Instant::now();
                let exited = loop {
                    if let Some(st) = child.try_wait()? {
                        break Some(st);
                    }
                    if grace.elapsed() >= Duration::from_secs(2) {
                        break None;
                    }
                    thread::sleep(Duration::from_millis(20));
                };
                if exited.is_none() {
                    let _ = kill(pid, Signal::SIGKILL);
                    let _ = child.wait();
                }
                return Ok(GateRunOutcome::TimedOut);
            }
            thread::sleep(Duration::from_millis(20));
        },
    };

    let code = status.code().unwrap_or(1);
    if interpret_tempfail_as_busy && code == EX_TEMPFAIL {
        Ok(GateRunOutcome::DeniedBusy)
    } else if code == 0 {
        Ok(GateRunOutcome::Succeeded)
    } else {
        Ok(GateRunOutcome::Failed(code))
    }
}

/// Build the ordered list of due recurring tasks and queued tickets.
pub fn plan_due_work(
    config: &MaintenanceConfig,
    state_dir: &Path,
    free_disk_gib: Option<f64>,
    current_secs: u64,
) -> Result<Vec<PlannedWorkItem>, MaintenanceError> {
    let status = compute_status(config, state_dir, free_disk_gib, current_secs)?;
    let task_by_id: BTreeMap<&str, &RecurringTask> =
        config.tasks.iter().map(|t| (t.id.as_str(), t)).collect();

    let mut items = Vec::new();
    for ts in status.tasks {
        if !ts.due {
            continue;
        }
        if let Some(task) = task_by_id.get(ts.id.as_str()) {
            items.push(PlannedWorkItem {
                kind: WorkItemKind::Recurring,
                id: task.id.clone(),
                priority: task.priority,
                created_at_secs: 0,
                command: task.command.clone(),
                timeout: task.timeout,
                working_dir: task.working_dir.clone(),
                ticket_path: None,
            });
        }
    }

    for lt in load_queue_tickets(state_dir)? {
        items.push(PlannedWorkItem {
            kind: WorkItemKind::Ticket,
            id: lt.ticket.id,
            priority: lt.ticket.priority,
            created_at_secs: lt.ticket.created_at_secs,
            command: lt.ticket.command,
            timeout: lt.ticket.timeout,
            working_dir: lt.ticket.working_dir,
            ticket_path: Some(lt.path),
        });
    }

    items.sort_by(|a, b| {
        (a.priority, a.created_at_secs, &a.id, &a.ticket_path).cmp(&(
            b.priority,
            b.created_at_secs,
            &b.id,
            &b.ticket_path,
        ))
    });
    Ok(items)
}

/// Drain due recurring tasks and queued tickets sequentially in priority order.
/// Re-checks idle admission before every task via `executor.run_gated`; halts remaining
/// items immediately when `GateRunOutcome::DeniedBusy` is returned.
pub fn drain_due_work<E: IdleTaskExecutor>(
    config: &MaintenanceConfig,
    state_dir: &Path,
    free_disk_gib: Option<f64>,
    current_secs: u64,
    dry_run: bool,
    executor: &mut E,
) -> Result<DrainReport, MaintenanceError> {
    let items = plan_due_work(config, state_dir, free_disk_gib, current_secs)?;
    let mut results = Vec::with_capacity(items.len());
    let mut halted_busy = false;

    for item in items {
        if dry_run {
            results.push(DrainItemResult {
                kind: item.kind,
                id: item.id,
                priority: item.priority,
                command: item.command,
                outcome: DrainItemOutcome::DryRun,
            });
            continue;
        }

        if halted_busy {
            results.push(DrainItemResult {
                kind: item.kind,
                id: item.id,
                priority: item.priority,
                command: item.command,
                outcome: DrainItemOutcome::SkippedBusy,
            });
            continue;
        }

        let outcome = match executor.run_gated(&config.gate, &item)? {
            GateRunOutcome::Succeeded => {
                match item.kind {
                    WorkItemKind::Recurring => {
                        write_stamp_atomic(state_dir, &item.id, current_secs)?;
                    }
                    WorkItemKind::Ticket => {
                        if let Some(ref path) = item.ticket_path {
                            let _ = fs::remove_file(path);
                        }
                    }
                }
                DrainItemOutcome::Succeeded
            }
            GateRunOutcome::Failed(exit_code) => {
                if item.kind == WorkItemKind::Ticket {
                    if let Some(ref path) = item.ticket_path {
                        mark_ticket_failed(path)?;
                    }
                }
                DrainItemOutcome::Failed { exit_code }
            }
            GateRunOutcome::TimedOut => {
                if item.kind == WorkItemKind::Ticket {
                    if let Some(ref path) = item.ticket_path {
                        mark_ticket_failed(path)?;
                    }
                }
                DrainItemOutcome::TimedOut
            }
            GateRunOutcome::DeniedBusy => {
                halted_busy = true;
                DrainItemOutcome::SkippedBusy
            }
        };

        results.push(DrainItemResult {
            kind: item.kind,
            id: item.id,
            priority: item.priority,
            command: item.command,
            outcome,
        });
    }

    Ok(DrainReport {
        dry_run,
        halted_busy,
        results,
    })
}

fn mark_ticket_failed(path: &Path) -> io::Result<()> {
    let mut failed_os = path.as_os_str().to_os_string();
    failed_os.push(".failed");
    fs::rename(path, PathBuf::from(failed_os))
}

/// Format `DrainReport` for human or `--json` output.
pub fn format_drain_report(report: &DrainReport, json: bool) -> Result<String, MaintenanceError> {
    if json {
        return serde_json::to_string_pretty(report)
            .map_err(|e| MaintenanceError::Io(io::Error::new(io::ErrorKind::InvalidData, e)));
    }

    let mode = if report.dry_run { "dry-run" } else { "drain" };
    if report.results.is_empty() {
        return Ok(format!("idle-maintenance {mode}: nothing due"));
    }

    let mut out = format!(
        "idle-maintenance {mode}: {} item(s){}",
        report.results.len(),
        if report.halted_busy {
            " (halted: host busy)"
        } else {
            ""
        }
    );
    for r in &report.results {
        let kind = match r.kind {
            WorkItemKind::Recurring => "task",
            WorkItemKind::Ticket => "ticket",
        };
        let status = match r.outcome {
            DrainItemOutcome::DryRun => "would-run".to_string(),
            DrainItemOutcome::Succeeded => "ok".to_string(),
            DrainItemOutcome::Failed { exit_code } => format!("failed (exit {exit_code})"),
            DrainItemOutcome::TimedOut => "timed-out".to_string(),
            DrainItemOutcome::SkippedBusy => "skipped (busy)".to_string(),
        };
        out.push_str(&format!(
            "\n  [p={}] {kind}:{} — {status} ({})",
            r.priority,
            r.id,
            r.command.join(" "),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tempfile::TempDir;

    fn fixtures_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/maintenance")
    }

    struct ScriptedExecutor {
        outcomes: VecDeque<GateRunOutcome>,
        ran_ids: Vec<String>,
    }

    impl ScriptedExecutor {
        fn new(outcomes: impl IntoIterator<Item = GateRunOutcome>) -> Self {
            Self {
                outcomes: outcomes.into_iter().collect(),
                ran_ids: Vec::new(),
            }
        }
    }

    impl IdleTaskExecutor for ScriptedExecutor {
        fn run_gated(
            &mut self,
            _gate: &GateSettings,
            item: &PlannedWorkItem,
        ) -> io::Result<GateRunOutcome> {
            self.ran_ids.push(item.id.clone());
            Ok(self
                .outcomes
                .pop_front()
                .unwrap_or(GateRunOutcome::Succeeded))
        }
    }

    #[test]
    fn loads_valid_ir_fixture_and_rejects_invalid_fixtures() {
        let dir = fixtures_dir();
        let cfg = MaintenanceConfig::load_file(&dir.join("valid-ir.yaml"))
            .expect("valid-ir.yaml should load");
        assert_eq!(cfg.schema_version, 1);
        assert_eq!(cfg.low_disk_threshold_gib, Some(50.0));
        assert_eq!(cfg.tasks.len(), 3);
        assert_eq!(cfg.gate.min_human_idle, Duration::from_secs(10 * 60));
        assert!(cfg.gate.require_ac);

        assert!(MaintenanceConfig::load_file(&dir.join("invalid-unknown-field.yaml")).is_err());
        assert!(MaintenanceConfig::load_file(&dir.join("invalid-duplicate-id.yaml")).is_err());
        assert!(
            MaintenanceConfig::load_file(&dir.join("invalid-low-disk-no-threshold.yaml")).is_err()
        );
        assert!(QueueTicket::load_file(&dir.join("queue.d/003-invalid-empty-cmd.yaml")).is_err());
    }

    #[test]
    fn priority_ordering_cooldown_stamps_and_low_disk_acceleration() {
        let dir = fixtures_dir();
        let cfg = MaintenanceConfig::load_file(&dir.join("valid-ir.yaml")).unwrap();
        let state_tmp = TempDir::new().unwrap();
        let now = 1_700_100_000u64;

        // Fresh state: all 3 tasks due in ascending priority order (alpha=10, beta=20, gamma=30).
        let status = compute_status(&cfg, state_tmp.path(), Some(120.0), now).unwrap();
        assert!(!status.low_disk_tier);
        let ids: Vec<&str> = status.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "beta", "gamma"]);
        assert!(status.tasks.iter().all(|t| t.due));

        // Stamp all tasks at `now - 3h` (10800s ago):
        // - alpha: min_interval=24h, low_disk_interval=2h (threshold 50 GiB)
        // - beta: min_interval=6h, no low_disk_interval
        // - gamma: min_interval=48h, low_disk_interval=4h (task threshold 25 GiB)
        for id in ["alpha", "beta", "gamma"] {
            write_stamp_atomic(state_tmp.path(), id, now - 3 * 3600).unwrap();
        }

        // At 120 GiB free (normal tier): none are due at 3h elapsed.
        let normal = compute_status(&cfg, state_tmp.path(), Some(120.0), now).unwrap();
        assert!(!normal.low_disk_tier);
        assert!(normal.tasks.iter().all(|t| !t.due));

        // At 30 GiB free (< 50 GiB global threshold, >= 25 GiB gamma threshold):
        // alpha accelerates to 2h -> due! beta (6h) and gamma (48h) still not due.
        let low = compute_status(&cfg, state_tmp.path(), Some(30.0), now).unwrap();
        assert!(low.low_disk_tier);
        assert!(low.tasks[0].due && low.tasks[0].low_disk_active);
        assert!(!low.tasks[1].due && !low.tasks[1].low_disk_active);
        assert!(!low.tasks[2].due && !low.tasks[2].low_disk_active);
    }

    #[test]
    fn drain_dry_run_has_no_side_effects_and_busy_recheck_halts_remaining() {
        let dir = fixtures_dir();
        let cfg = MaintenanceConfig::load_file(&dir.join("valid-ir.yaml")).unwrap();
        let state_tmp = TempDir::new().unwrap();
        let qdir = queue_dir(state_tmp.path());
        fs::create_dir_all(&qdir).unwrap();
        fs::copy(
            dir.join("queue.d/001-urgent.yaml"),
            qdir.join("001-urgent.yaml"),
        )
        .unwrap();
        fs::copy(
            dir.join("queue.d/002-normal.yaml"),
            qdir.join("002-normal.yaml"),
        )
        .unwrap();

        let now = 1_700_200_000u64;
        let mut dry_exec = ScriptedExecutor::new([]);
        let dry_report = drain_due_work(
            &cfg,
            state_tmp.path(),
            Some(100.0),
            now,
            true,
            &mut dry_exec,
        )
        .unwrap();
        assert!(dry_report.dry_run);
        assert!(!dry_report.halted_busy);
        assert!(dry_exec.ran_ids.is_empty());
        let dry_ids: Vec<&str> = dry_report.results.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            dry_ids,
            vec!["urgent-ticket", "alpha", "beta", "normal-ticket", "gamma"]
        );
        // Dry-run left stamps and tickets untouched.
        assert!(read_stamp(state_tmp.path(), "alpha").is_none());
        assert!(qdir.join("001-urgent.yaml").exists());

        // Real drain: urgent-ticket succeeds, alpha fails (does not block), beta hits DeniedBusy ->
        // normal-ticket and gamma are skipped without invoking executor!
        let mut exec = ScriptedExecutor::new([
            GateRunOutcome::Succeeded,
            GateRunOutcome::Failed(2),
            GateRunOutcome::DeniedBusy,
        ]);
        let report =
            drain_due_work(&cfg, state_tmp.path(), Some(100.0), now, false, &mut exec).unwrap();
        assert!(report.halted_busy);
        assert_eq!(exec.ran_ids, vec!["urgent-ticket", "alpha", "beta"]);
        assert_eq!(report.results[0].outcome, DrainItemOutcome::Succeeded);
        assert_eq!(
            report.results[1].outcome,
            DrainItemOutcome::Failed { exit_code: 2 }
        );
        assert_eq!(report.results[2].outcome, DrainItemOutcome::SkippedBusy);
        assert_eq!(report.results[3].outcome, DrainItemOutcome::SkippedBusy);
        assert_eq!(report.results[4].outcome, DrainItemOutcome::SkippedBusy);

        // Succeeded ticket was removed; failed recurring task has no stamp; remaining ticket stays queued.
        assert!(!qdir.join("001-urgent.yaml").exists());
        assert!(read_stamp(state_tmp.path(), "alpha").is_none());
        assert!(qdir.join("002-normal.yaml").exists());
    }

    #[test]
    fn failed_ticket_is_marked_failed_without_blocking_later_tasks() {
        let dir = fixtures_dir();
        let cfg = MaintenanceConfig::load_file(&dir.join("valid-ir.yaml")).unwrap();
        let state_tmp = TempDir::new().unwrap();
        let qdir = queue_dir(state_tmp.path());
        fs::create_dir_all(&qdir).unwrap();
        fs::copy(
            dir.join("queue.d/001-urgent.yaml"),
            qdir.join("001-urgent.yaml"),
        )
        .unwrap();

        let now = 1_700_300_000u64;
        let mut exec = ScriptedExecutor::new([
            GateRunOutcome::Failed(1),
            GateRunOutcome::Succeeded,
            GateRunOutcome::Succeeded,
            GateRunOutcome::Succeeded,
        ]);
        let report =
            drain_due_work(&cfg, state_tmp.path(), Some(100.0), now, false, &mut exec).unwrap();
        assert!(!report.halted_busy);
        assert!(!qdir.join("001-urgent.yaml").exists());
        assert!(qdir.join("001-urgent.yaml.failed").exists());
        assert_eq!(read_stamp(state_tmp.path(), "alpha"), Some(now));
        assert_eq!(read_stamp(state_tmp.path(), "beta"), Some(now));
        assert_eq!(read_stamp(state_tmp.path(), "gamma"), Some(now));
    }
}
