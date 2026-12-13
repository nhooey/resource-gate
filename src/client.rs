use crate::core::{AdmissionClass, IdleAdmissionRequest, QosTier};
use crate::idle::HumanIdleReading;
use crate::paths::GatePaths;
use crate::protocol::{ClientRequest, ServerMessage, StatusSnapshot};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// Distinct exit code returned when `--class idle --try` is denied (sysexits `EX_TEMPFAIL`).
pub const EX_TEMPFAIL: i32 = 75;

/// Options for `resource-gate run`.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub socket_path: std::path::PathBuf,
    pub command: Vec<String>,
    pub no_taskpolicy: bool,
    pub class: AdmissionClass,
    pub try_only: bool,
    pub min_human_idle: Duration,
    pub require_ac: bool,
    pub headless_is_idle: bool,
    pub skip_exit_zero: bool,
}

/// Execute a command gated by the daemon's heavy-command admission queue or single-flight idle gate.
/// Heavy-class requests fall back gracefully to direct execution (under `taskpolicy -c utility` on
/// macOS) if the daemon is unavailable. Idle-class `--try` requests fail closed with `EX_TEMPFAIL`
/// (or `0` with `--skip-exit-zero`) whenever denied or when the daemon is unreachable.
pub fn run_gated_command(opts: &RunOptions) -> io::Result<i32> {
    if opts.command.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no command specified",
        ));
    }

    let command_summary = opts.command.join(" ");

    match opts.class {
        AdmissionClass::Heavy => {
            if opts.try_only {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--try is only supported with --class idle",
                ));
            }
            let (held_stream, qos) = match acquire_slot(&opts.socket_path, &command_summary) {
                Ok((stream, qos)) => (Some(stream), qos),
                Err(err) => {
                    eprintln!(
                        "resource-gate: warning: daemon unavailable ({err}), running directly"
                    );
                    (None, QosTier::Utility)
                }
            };

            let status_code = spawn_and_forward_signals(&opts.command, qos, opts.no_taskpolicy)?;
            // Explicitly keep the Unix socket open until the child exits so SIGKILL releases immediately.
            drop(held_stream);
            Ok(status_code)
        }
        AdmissionClass::Idle => {
            if !opts.try_only {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--class idle requires --try",
                ));
            }
            let skip_code = if opts.skip_exit_zero { 0 } else { EX_TEMPFAIL };
            let idle_req = IdleAdmissionRequest {
                min_human_idle_ms: opts.min_human_idle.as_millis().min(u64::MAX as u128) as u64,
                require_ac: opts.require_ac,
                headless_is_idle: opts.headless_is_idle,
            };
            match try_acquire_idle_slot(&opts.socket_path, &command_summary, &idle_req) {
                Ok(IdleAcquireOutcome::Granted(stream, qos)) => {
                    let status_code =
                        spawn_and_forward_signals(&opts.command, qos, opts.no_taskpolicy)?;
                    drop(stream);
                    Ok(status_code)
                }
                Ok(IdleAcquireOutcome::Denied(reason)) => {
                    eprintln!("resource-gate: idle admission denied: {reason}");
                    Ok(skip_code)
                }
                Err(err) => {
                    eprintln!("resource-gate: idle admission denied (daemon unavailable: {err})");
                    Ok(skip_code)
                }
            }
        }
    }
}

enum IdleAcquireOutcome {
    Granted(UnixStream, QosTier),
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
        ServerMessage::Granted { qos, .. } => Ok(IdleAcquireOutcome::Granted(stream, qos)),
        ServerMessage::Denied { reason } => Ok(IdleAcquireOutcome::Denied(reason)),
        ServerMessage::Error { message } => Err(io::Error::other(message)),
        other => Err(io::Error::other(format!("unexpected response: {other:?}"))),
    }
}

fn acquire_slot(socket_path: &Path, command_summary: &str) -> io::Result<(UnixStream, QosTier)> {
    let mut stream = UnixStream::connect(socket_path)?;
    let req = ClientRequest::Acquire {
        pid: std::process::id(),
        command: command_summary.to_string(),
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
            ServerMessage::Granted { qos, .. } => return Ok((stream, qos)),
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

fn spawn_and_forward_signals(
    command: &[String],
    qos: QosTier,
    no_taskpolicy: bool,
) -> io::Result<i32> {
    let use_taskpolicy = cfg!(target_os = "macos")
        && !no_taskpolicy
        && env::var_os("RESOURCE_GATE_NO_TASKPOLICY").is_none_or(|v| v != "1");

    let mut cmd = if use_taskpolicy {
        let mut c = Command::new("/usr/sbin/taskpolicy");
        match qos {
            QosTier::Utility => {
                c.args(["-c", "utility"]);
            }
            QosTier::Background => {
                c.arg("-b");
            }
        }
        c.arg(&command[0]);
        c.args(&command[1..]);
        c
    } else {
        let mut c = Command::new(&command[0]);
        c.args(&command[1..]);
        c
    };

    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut child = cmd.spawn()?;
    let child_pid = Pid::from_raw(child.id() as i32);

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
}

/// Read the daemon's status snapshot and verify the recorded PID is still alive.
pub fn read_status(paths: &GatePaths) -> DaemonStatusRead {
    let Ok(raw) = fs::read_to_string(&paths.status_file) else {
        return DaemonStatusRead::Offline;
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
                "status": null,
            }),
        };
        return serde_json::to_string_pretty(&value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
    }

    match read {
        DaemonStatusRead::Offline => Ok("resource-gate: offline".to_string()),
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
            let mut out = format!(
                "resource-gate: online (pid {})\n  pressure:    {} (for {age_str}, kernel level {} [{}], avail {avail_str})\n  paging:      swap-in {:.1} MiB/s, swap-out {:.1} MiB/s, headroom {headroom_str}\n  heavy slots: {}/{} active, {} queued\n  idle:        {human_idle_str}, power {}, lease {idle_lease_str}\n  jobserver:   {}/{} in use (target {})\n  memory:      compressor {:.2} GiB, swap {:.2} GiB\n  thermal:     {} (qos {}, load1m {:.2})",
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
