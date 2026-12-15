use crate::config::{RoleArgsConfig, RoleEnvConfig};
use crate::core::{IdleAdmissionRequest, PriorityClass, QosTier, SlotRole};
use crate::epoch::resolve_task_epoch;
use crate::idle::HumanIdleReading;
use crate::paths::GatePaths;
use crate::protocol::{ClientRequest, ServerMessage, StatusSnapshot};
use crate::shim::{merge_jobserver_flag, resolve_role_args, resolve_role_env};
use crate::telemetry::now_ms;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Distinct exit code returned when `--class idle --try` is denied (sysexits `EX_TEMPFAIL`).
pub const EX_TEMPFAIL: i32 = 75;

/// Environment variable exported to gated child processes to prevent nested re-entrancy deadlocks.
pub const ENV_ACTIVE: &str = "RESOURCE_GATE_ACTIVE";
/// Environment variable carrying the daemon-assigned slot ID into gated child processes.
pub const ENV_SLOT_ID: &str = "RESOURCE_GATE_SLOT_ID";
/// Environment variable carrying the scheduling role (`primary`, `idle`, `direct`) into gated children.
pub const ENV_ROLE: &str = "RESOURCE_GATE_ROLE";
/// Environment variable selecting the default priority class (`interactive`, `normal`, `batch`, `idle`).
pub const ENV_CLASS: &str = "RESOURCE_GATE_CLASS";
/// Environment variable carrying the task start epoch in milliseconds since Unix epoch.
pub const ENV_TASK_EPOCH: &str = "RESOURCE_GATE_TASK_EPOCH";
/// Optional override for the `taskpolicy` binary path (primarily for testing).
pub const ENV_TASKPOLICY_BIN: &str = "RESOURCE_GATE_TASKPOLICY_BIN";

/// Exit code returned by macOS `/usr/sbin/taskpolicy -b` when `setpriority()` fails with `EPERM`
/// inside `sandbox-exec` (sysexits `EX_SOFTWARE`).
const TASKPOLICY_EPERM_EXIT_CODE: i32 = 70;

struct SlotEnv<'a> {
    slot_id: Option<u64>,
    role: &'a str,
    task_epoch_ms: Option<u64>,
    extra_env: Vec<(String, Option<String>)>,
}

/// Optional per-role environment, argument, and jobserver overrides for gated shim executions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleOverrides {
    pub env_by_role: RoleEnvConfig,
    pub args_by_role: RoleArgsConfig,
    pub slots: usize,
    pub jobserver_fifo: Option<PathBuf>,
}

fn is_permission_denied(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(libc::EPERM) | Some(libc::EACCES))
}

/// Options for `resource-gate run`.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub socket_path: std::path::PathBuf,
    pub command: Vec<String>,
    pub arg0: Option<String>,
    pub no_taskpolicy: bool,
    pub class: PriorityClass,
    pub task_epoch_ms: Option<u64>,
    pub ancestor_stop_list: Vec<String>,
    pub allow_backfill: bool,
    pub role_overrides: Option<RoleOverrides>,
    pub try_only: bool,
    pub min_human_idle: Duration,
    pub require_ac: bool,
    pub headless_is_idle: bool,
    pub skip_exit_zero: bool,
}

/// Execute a command gated by the daemon's priority admission queue or single-flight idle gate.
/// Queued requests fall back gracefully to direct execution (under `taskpolicy -c utility` on
/// macOS) if the daemon is unavailable. Idle-class `--try` requests fail closed with `EX_TEMPFAIL`
/// (or `0` with `--skip-exit-zero`) whenever denied or when the daemon is unreachable.
pub fn run_gated_command(opts: &RunOptions) -> io::Result<i32> {
    if opts.command.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no command specified",
        ));
    }

    if env::var_os(ENV_ACTIVE).is_some_and(|v| v == "1") {
        // Already inside a gated process tree: pass through immediately to prevent nested deadlocks.
        return spawn_and_forward_signals(
            &opts.command,
            opts.arg0.as_deref(),
            QosTier::Utility,
            true,
            None,
            None,
        );
    }

    let command_summary = opts.command.join(" ");

    if opts.try_only {
        if opts.class != PriorityClass::Idle {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--try is only supported with --class idle",
            ));
        }
        let skip_code = if opts.skip_exit_zero { 0 } else { EX_TEMPFAIL };
        let idle_req = IdleAdmissionRequest {
            min_human_idle_ms: opts.min_human_idle.as_millis().min(u64::MAX as u128) as u64,
            require_ac: opts.require_ac,
            headless_is_idle: opts.headless_is_idle,
        };
        return match try_acquire_idle_slot(&opts.socket_path, &command_summary, &idle_req) {
            Ok(IdleAcquireOutcome::Granted(mut stream, slot_id, qos)) => {
                let status_code = spawn_and_forward_signals(
                    &opts.command,
                    opts.arg0.as_deref(),
                    qos,
                    opts.no_taskpolicy,
                    Some(SlotEnv {
                        slot_id: Some(slot_id),
                        role: "idle",
                        task_epoch_ms: None,
                        extra_env: Vec::new(),
                    }),
                    Some(&mut stream),
                )?;
                drop(stream);
                Ok(status_code)
            }
            Ok(IdleAcquireOutcome::Denied(reason)) => {
                eprintln!("resource-gate: idle admission denied: {reason}");
                Ok(skip_code)
            }
            Err(err) if is_permission_denied(&err) => {
                eprintln!(
                    "resource-gate: idle admission denied (permission denied connecting to {}: {err}; configure runtime_dir or RESOURCE_GATE_RUNTIME_DIR)",
                    opts.socket_path.display()
                );
                Ok(skip_code)
            }
            Err(err) => {
                eprintln!("resource-gate: idle admission denied (daemon unavailable: {err})");
                Ok(skip_code)
            }
        };
    }

    let resolved_epoch_ms =
        resolve_task_epoch(opts.task_epoch_ms, &opts.ancestor_stop_list, now_ms());

    let (mut held_stream, slot_id, spawn_qos, role_str, granted_fifo, granted_fifo_tokens) =
        match acquire_slot(
            &opts.socket_path,
            &command_summary,
            opts.class,
            resolved_epoch_ms,
            opts.allow_backfill,
        ) {
            Ok(acquired) => {
                let role_str = match acquired.role {
                    SlotRole::Primary => "primary",
                    SlotRole::Backfill => "backfill",
                    SlotRole::Idle => "idle",
                };
                // Backfill PRIO_DARWIN_BG is enforced and cleared live by the unsandboxed daemon;
                // spawn under Utility so sandbox-exec does not EPERM on `taskpolicy -b`.
                let spawn_qos = if acquired.role == SlotRole::Backfill {
                    QosTier::Utility
                } else {
                    acquired.qos
                };
                (
                    Some(acquired.stream),
                    Some(acquired.slot_id),
                    spawn_qos,
                    role_str,
                    acquired.jobserver_fifo,
                    acquired.fifo_tokens,
                )
            }
            Err(err) if is_permission_denied(&err) => {
                eprintln!(
                    "resource-gate: warning: permission denied connecting to {} ({err}); likely sandboxed — configure runtime_dir or RESOURCE_GATE_RUNTIME_DIR, running directly",
                    opts.socket_path.display()
                );
                (None, None, QosTier::Utility, "direct", None, None)
            }
            Err(err) => {
                eprintln!("resource-gate: warning: daemon unavailable ({err}), running directly");
                (None, None, QosTier::Utility, "direct", None, None)
            }
        };

    let mut effective_command = opts.command.clone();
    let mut extra_env = Vec::new();
    if let Some(ref overrides) = opts.role_overrides {
        let effective_slots = granted_fifo_tokens
            .map(|t| t.saturating_add(1))
            .unwrap_or(overrides.slots)
            .max(1);
        let extra_args = resolve_role_args(&overrides.args_by_role, role_str, effective_slots);
        effective_command.extend(extra_args);
        extra_env.extend(resolve_role_env(
            &overrides.env_by_role,
            role_str,
            effective_slots,
        ));
        if role_str != "direct" {
            let effective_fifo = if overrides.jobserver_fifo.is_some() {
                granted_fifo.as_ref().or(overrides.jobserver_fifo.as_ref())
            } else {
                None
            };
            if let Some(fifo) = effective_fifo {
                if fifo.exists() {
                    for var in ["MAKEFLAGS", "CARGO_MAKEFLAGS"] {
                        if !extra_env.iter().any(|(k, _)| k == var) {
                            let merged = merge_jobserver_flag(env::var(var).ok().as_deref(), fifo);
                            extra_env.push((var.to_string(), Some(merged)));
                        }
                    }
                }
            }
        }
    }

    let status_code = spawn_and_forward_signals(
        &effective_command,
        opts.arg0.as_deref(),
        spawn_qos,
        opts.no_taskpolicy,
        Some(SlotEnv {
            slot_id,
            role: role_str,
            task_epoch_ms: Some(resolved_epoch_ms),
            extra_env,
        }),
        held_stream.as_mut(),
    )?;
    // Explicitly keep the Unix socket open until the child exits so SIGKILL releases immediately.
    drop(held_stream);
    Ok(status_code)
}

enum IdleAcquireOutcome {
    Granted(UnixStream, u64, QosTier),
    Denied(String),
}

fn try_acquire_idle_slot(
    socket_path: &Path,
    command_summary: &str,
    idle_req: &IdleAdmissionRequest,
) -> io::Result<IdleAcquireOutcome> {
    let mut stream = UnixStream::connect(socket_path)?;
    let req = ClientRequest::TryAcquireIdle {
        pid: std::process::id(),
        command: command_summary.to_string(),
        min_human_idle_ms: idle_req.min_human_idle_ms,
        require_ac: idle_req.require_ac,
        headless_is_idle: idle_req.headless_is_idle,
    };
    let mut encoded =
        serde_json::to_string(&req).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    encoded.push('\n');
    stream.write_all(encoded.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon closed connection before replying",
        ));
    }

    let msg: ServerMessage = serde_json::from_str(line.trim())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    match msg {
        ServerMessage::Granted { slot_id, qos, .. } => {
            Ok(IdleAcquireOutcome::Granted(stream, slot_id, qos))
        }
        ServerMessage::Denied { reason } => Ok(IdleAcquireOutcome::Denied(reason)),
        ServerMessage::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!("unexpected response: {other:?}"))),
    }
}

struct AcquiredSlot {
    stream: UnixStream,
    slot_id: u64,
    role: SlotRole,
    qos: QosTier,
    jobserver_fifo: Option<PathBuf>,
    fifo_tokens: Option<usize>,
}

fn acquire_slot(
    socket_path: &Path,
    command_summary: &str,
    priority_class: PriorityClass,
    task_epoch_ms: u64,
    allow_backfill: bool,
) -> io::Result<AcquiredSlot> {
    let mut stream = UnixStream::connect(socket_path)?;
    let req = ClientRequest::Acquire {
        pid: std::process::id(),
        command: command_summary.to_string(),
        priority_class,
        task_epoch_ms: Some(task_epoch_ms),
        allow_backfill,
    };
    let mut encoded =
        serde_json::to_string(&req).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    encoded.push('\n');
    stream.write_all(encoded.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let mut last_printed = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon closed connection before granting slot",
            ));
        }

        let msg: ServerMessage = serde_json::from_str(line.trim())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        match msg {
            ServerMessage::Granted {
                slot_id,
                role,
                qos,
                jobserver_fifo,
                fifo_tokens,
                ..
            } => {
                return Ok(AcquiredSlot {
                    stream,
                    slot_id,
                    role,
                    qos,
                    jobserver_fifo: jobserver_fifo.map(PathBuf::from),
                    fifo_tokens,
                });
            }
            ServerMessage::Queued {
                position,
                active_slots,
                slot_limit,
                reason,
                memory_pressure,
                thermal_state,
            } => {
                let notice = format!(
                    "resource-gate: waiting (pos {position}, slots {active_slots}/{slot_limit}, mem {memory_pressure}, thermal {thermal_state}): {reason}"
                );
                if notice != last_printed {
                    eprintln!("{notice}");
                    last_printed = notice;
                }
            }
            ServerMessage::Denied { reason } | ServerMessage::Error { message: reason } => {
                return Err(io::Error::other(reason));
            }
            ServerMessage::CapUpdated { .. } | ServerMessage::Pong { .. } => {}
        }
    }
}

fn probe_taskpolicy(bin: &Path, args: &[&str]) -> bool {
    let probe_cmd = if Path::new("/usr/bin/true").exists() {
        "/usr/bin/true"
    } else {
        "true"
    };
    match Command::new(bin)
        .args(args)
        .arg(probe_cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

fn resolve_taskpolicy_invocation(bin: &Path, qos: QosTier) -> Option<Vec<&'static str>> {
    match qos {
        QosTier::Utility => Some(vec!["-c", "utility"]),
        QosTier::Background => {
            if probe_taskpolicy(bin, &["-b"]) {
                Some(vec!["-b"])
            } else if probe_taskpolicy(bin, &["-c", "utility"]) {
                eprintln!(
                    "resource-gate: warning: taskpolicy -b denied (exit {TASKPOLICY_EPERM_EXIT_CODE} / EPERM, likely sandboxed); falling back to taskpolicy -c utility"
                );
                Some(vec!["-c", "utility"])
            } else {
                eprintln!(
                    "resource-gate: warning: taskpolicy -b and -c utility unavailable (likely sandboxed); executing command directly"
                );
                None
            }
        }
    }
}

fn apply_slot_env(cmd: &mut Command, slot_env: Option<&SlotEnv<'_>>) {
    if let Some(env_meta) = slot_env {
        cmd.env(ENV_ACTIVE, "1");
        cmd.env(ENV_ROLE, env_meta.role);
        if let Some(slot_id) = env_meta.slot_id {
            cmd.env(ENV_SLOT_ID, slot_id.to_string());
        }
        if let Some(epoch_ms) = env_meta.task_epoch_ms {
            cmd.env(ENV_TASK_EPOCH, epoch_ms.to_string());
        }
        for (key, value) in &env_meta.extra_env {
            match value {
                Some(val) => {
                    cmd.env(key, val);
                }
                None => {
                    cmd.env_remove(key);
                }
            }
        }
    }
}

fn report_child_pid(stream: &mut UnixStream, pid: u32) {
    let req = ClientRequest::ReportChildPid { pid };
    if let Ok(mut encoded) = serde_json::to_string(&req) {
        encoded.push('\n');
        let _ = stream.write_all(encoded.as_bytes());
        let _ = stream.flush();
    }
}

fn spawn_and_forward_signals(
    command: &[String],
    arg0: Option<&str>,
    qos: QosTier,
    no_taskpolicy: bool,
    slot_env: Option<SlotEnv<'_>>,
    held_stream: Option<&mut UnixStream>,
) -> io::Result<i32> {
    let custom_taskpolicy = env::var_os(ENV_TASKPOLICY_BIN)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let use_taskpolicy = (cfg!(target_os = "macos") || custom_taskpolicy.is_some())
        && !no_taskpolicy
        && env::var_os("RESOURCE_GATE_NO_TASKPOLICY").is_none_or(|v| v != "1");

    let taskpolicy_bin = custom_taskpolicy.unwrap_or_else(|| PathBuf::from("/usr/sbin/taskpolicy"));
    let taskpolicy_args = if use_taskpolicy {
        resolve_taskpolicy_invocation(&taskpolicy_bin, qos)
    } else {
        None
    };

    let build_direct = || {
        let mut c = Command::new(&command[0]);
        if let Some(name) = arg0 {
            c.arg0(name);
        }
        c.args(&command[1..]);
        c
    };

    let mut cmd = if let Some(ref tp_args) = taskpolicy_args {
        let mut c = Command::new(&taskpolicy_bin);
        c.args(tp_args);
        c.arg(&command[0]);
        c.args(&command[1..]);
        c
    } else {
        build_direct()
    };

    apply_slot_env(&mut cmd, slot_env.as_ref());

    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err)
            if taskpolicy_args.is_some()
                && (is_permission_denied(&err) || err.kind() == io::ErrorKind::NotFound) =>
        {
            eprintln!(
                "resource-gate: warning: failed to launch taskpolicy ({err}); executing command directly"
            );
            let mut fallback = build_direct();
            apply_slot_env(&mut fallback, slot_env.as_ref());
            fallback
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .spawn()?
        }
        Err(err) => return Err(err),
    };
    let raw_child_pid = child.id();
    if let Some(stream) = held_stream {
        report_child_pid(stream, raw_child_pid);
    }
    let child_pid = Pid::from_raw(raw_child_pid as i32);

    let got_int = Arc::new(AtomicBool::new(false));
    let got_term = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, got_int.clone());
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, got_term.clone());

    loop {
        if got_int.swap(false, Ordering::SeqCst) {
            let _ = kill(child_pid, Signal::SIGINT);
        }
        if got_term.swap(false, Ordering::SeqCst) {
            let _ = kill(child_pid, Signal::SIGTERM);
        }

        if let Some(status) = child.try_wait()? {
            return Ok(status_to_exit_code(status));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn status_to_exit_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        code
    } else if let Some(sig) = status.signal() {
        128 + sig
    } else {
        1
    }
}

pub fn exit_code_from_i32(code: i32) -> ExitCode {
    ExitCode::from(code.clamp(0, 255) as u8)
}

/// Send a dynamic cap adjustment to the running daemon (used by `wave-supervisor` and CLI).
pub fn send_cap_update(
    socket_path: &Path,
    heavy_slots: Option<usize>,
    jobserver_tokens: Option<usize>,
    reset: bool,
) -> io::Result<(usize, usize)> {
    let mut stream = UnixStream::connect(socket_path)?;
    let req = ClientRequest::SetCap {
        heavy_slots,
        jobserver_tokens,
        reset,
    };
    let mut encoded =
        serde_json::to_string(&req).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    encoded.push('\n');
    stream.write_all(encoded.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let msg: ServerMessage = serde_json::from_str(line.trim())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    match msg {
        ServerMessage::CapUpdated {
            heavy_slot_limit,
            jobserver_token_target,
        } => Ok((heavy_slot_limit, jobserver_token_target)),
        ServerMessage::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!("unexpected response: {other:?}"))),
    }
}

/// Result of reading the daemon's atomic status snapshot.
#[derive(Debug, Clone)]
pub enum DaemonStatusRead {
    Online(Box<StatusSnapshot>),
    Offline,
    PermissionDenied { path: PathBuf, error: String },
}

/// Read the daemon's status snapshot and verify the recorded PID is still alive.
pub fn read_status(paths: &GatePaths) -> DaemonStatusRead {
    let raw = match fs::read_to_string(&paths.status_file) {
        Ok(raw) => raw,
        Err(err) if is_permission_denied(&err) => {
            return DaemonStatusRead::PermissionDenied {
                path: paths.status_file.clone(),
                error: err.to_string(),
            };
        }
        Err(_) => return DaemonStatusRead::Offline,
    };
    let Ok(snapshot) = serde_json::from_str::<StatusSnapshot>(&raw) else {
        return DaemonStatusRead::Offline;
    };
    if !is_pid_alive(snapshot.daemon_pid) {
        return DaemonStatusRead::Offline;
    }
    DaemonStatusRead::Online(Box::new(snapshot))
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // kill(pid, 0) checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        true
    } else {
        io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// Format status output for `resource-gate status [--json]`.
pub fn format_status(read: &DaemonStatusRead, json: bool) -> io::Result<String> {
    if json {
        let value = match read {
            DaemonStatusRead::Online(snapshot) => serde_json::json!({
                "online": true,
                "status": snapshot,
            }),
            DaemonStatusRead::Offline => serde_json::json!({
                "online": false,
                "permission_denied": false,
                "status": null,
            }),
            DaemonStatusRead::PermissionDenied { path, error } => serde_json::json!({
                "online": false,
                "permission_denied": true,
                "path": path,
                "error": error,
                "status": null,
            }),
        };
        return serde_json::to_string_pretty(&value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
    }

    match read {
        DaemonStatusRead::Offline => Ok("resource-gate: offline".to_string()),
        DaemonStatusRead::PermissionDenied { path, error } => Ok(format!(
            "resource-gate: permission denied reading {} ({error})\n  hint: likely running inside a sandbox; configure runtime_dir or RESOURCE_GATE_RUNTIME_DIR",
            path.display()
        )),
        DaemonStatusRead::Online(s) => {
            let comp_gib = s.telemetry.compressor_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let swap_gib = s.telemetry.swap_used_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
            let age_secs = s.telemetry.timestamp_ms.saturating_sub(s.pressure.since_ms) / 1000;
            let age_str = format_duration_short(age_secs);
            let avail_str = match s.pressure.signals.available_memory_pct {
                Some(pct) => format!("{pct:.0}%"),
                None => "n/a".to_string(),
            };
            let headroom_str = match s.pressure.signals.swap_headroom_gib {
                Some(h) => format!("{h:.1} GiB"),
                None => "n/a".to_string(),
            };
            let human_idle_str = match s.idle.human_idle {
                HumanIdleReading::Idle { duration_ms } => {
                    format!("human idle {}", format_duration_short(duration_ms / 1000))
                }
                HumanIdleReading::NoSession => "no interactive session".to_string(),
                HumanIdleReading::Unavailable => "telemetry unavailable".to_string(),
            };
            let idle_lease_str = match &s.idle.active_lease {
                Some(holder) => format!("active (pid {}: {})", holder.pid, holder.command),
                None => "free".to_string(),
            };
            let cpu_str = match s.telemetry.cpu_utilization {
                Some(util) => format!("{:.0}%", util * 100.0),
                None => "n/a".to_string(),
            };
            let mut out = format!(
                "resource-gate: online (pid {})\n  pressure:    {} (for {age_str}, kernel level {} [{}], avail {avail_str})\n  paging:      swap-in {:.1} MiB/s, swap-out {:.1} MiB/s, headroom {headroom_str}\n  heavy slots: {}/{} active, {} queued\n  idle:        {human_idle_str}, power {}, lease {idle_lease_str}\n  jobserver:   {}/{} in use (target {})\n  memory:      compressor {:.2} GiB, swap {:.2} GiB\n  thermal:     {} (qos {}, cpu {cpu_str}, load1m {:.2})",
                s.daemon_pid,
                s.pressure.state,
                s.telemetry.raw_pressure_level,
                s.telemetry.memory_pressure,
                s.pressure.signals.swapin_mib_per_s,
                s.pressure.signals.swapout_mib_per_s,
                s.heavy_slots.active,
                s.heavy_slots.limit,
                s.heavy_slots.queued,
                s.idle.power_source,
                s.jobserver.in_use,
                s.jobserver.pool_size,
                s.jobserver.target,
                comp_gib,
                swap_gib,
                s.telemetry.thermal_state,
                s.recommended_qos,
                s.telemetry.load_avg_1m,
            );
            if let Some(ref reason) = s.admission_blocked_reason {
                out.push_str(&format!("\n  admission:   held ({reason})"));
            } else if let Some(ref exit) = s.pressure.signals.exit_condition {
                out.push_str(&format!("\n  exit:        {exit}"));
            }
            Ok(out)
        }
    }
}

fn format_duration_short(total_secs: u64) -> String {
    if total_secs < 60 {
        format!("{total_secs}s")
    } else if total_secs < 3600 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m {secs}s")
    } else {
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        format!("{hours}h {mins}m")
    }
}
