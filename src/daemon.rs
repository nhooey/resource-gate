use crate::core::{
    CapOverride, ControllerState, GateEvent, GateState, IdleAdmissionRequest, PolicyConfig,
    PriorityClass, QueuedRequest, ResourceBudget, SlotRole, TelemetrySnapshot, compute_budget,
    step,
};
use crate::idle::{IdleTelemetry, IdleTelemetrySnapshot, NativeIdleTelemetry};
use crate::jobserver::FifoJobserver;
use crate::paths::{GatePaths, ensure_runtime_dir};
use crate::process_tree::{NativeProcessTreeController, ProcessTreeController};
use crate::protocol::{
    ClientRequest, HeavySlotsStatus, IdleStatus, PressureStatus, STATUS_SCHEMA_VERSION,
    ServerMessage, StatusSnapshot,
};
use crate::telemetry::{TelemetrySource, now_ms};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug)]
enum DaemonCommand {
    Acquire {
        client_id: u64,
        pid: u32,
        command: String,
        priority_class: PriorityClass,
        task_epoch_ms: Option<u64>,
        allow_backfill: bool,
        reply: Sender<ServerMessage>,
    },
    ReportChildPid {
        client_id: u64,
        child_pid: u32,
    },
    TryAcquireIdle {
        client_id: u64,
        pid: u32,
        command: String,
        idle_req: IdleAdmissionRequest,
        reply: Sender<ServerMessage>,
    },
    Release {
        client_id: u64,
    },
    SetCap {
        heavy_slots: Option<usize>,
        jobserver_tokens: Option<usize>,
        reset: bool,
        reply: Sender<ServerMessage>,
    },
    TelemetryTick,
    Shutdown,
}

type StatusSignal = Arc<(Mutex<u64>, Condvar)>;

struct DaemonChannels {
    shutdown: Arc<AtomicBool>,
    tx: Sender<DaemonCommand>,
    rx: Receiver<DaemonCommand>,
    ready: Option<mpsc::SyncSender<io::Result<()>>>,
    status_signal: Option<StatusSignal>,
}

/// Handle returned when running the daemon in background (used by integration tests).
pub struct DaemonHandle {
    shutdown: Arc<AtomicBool>,
    tx: Sender<DaemonCommand>,
    status_signal: StatusSignal,
    join: Option<thread::JoinHandle<io::Result<()>>>,
}

impl DaemonHandle {
    /// Current monotonic counter of `status.json` snapshots written by the daemon.
    pub fn status_seq(&self) -> u64 {
        let (lock, _) = &*self.status_signal;
        *lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait until the daemon writes a `status.json` snapshot newer than `seen_seq`
    /// or `timeout` elapses. Returns `Some(new_seq)` on update, `None` on timeout.
    pub fn wait_for_status_update(&self, seen_seq: u64, timeout: Duration) -> Option<u64> {
        let (lock, cvar) = &*self.status_signal;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cvar
            .wait_timeout_while(guard, timeout, |seq| *seq == seen_seq)
            .unwrap_or_else(|e| e.into_inner());
        (*guard != seen_seq).then_some(*guard)
    }

    pub fn stop(mut self) -> io::Result<()> {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.tx.send(DaemonCommand::Shutdown);
        if let Some(handle) = self.join.take() {
            handle
                .join()
                .map_err(|_| io::Error::other("daemon thread panicked"))??;
        }
        Ok(())
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.tx.send(DaemonCommand::Shutdown);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

pub struct DaemonConfig {
    pub paths: GatePaths,
    pub policy: PolicyConfig,
    pub tick_interval: Duration,
    pub leak_grace: Duration,
}

/// Start the daemon on a background thread and return a handle once the socket is bound.
pub fn spawn_daemon(
    config: DaemonConfig,
    telemetry: Arc<dyn TelemetrySource>,
) -> io::Result<DaemonHandle> {
    spawn_daemon_with_idle_telemetry(config, telemetry, Arc::new(NativeIdleTelemetry::new()))
}

/// Start the daemon on a background thread with an explicit `IdleTelemetry` source (used by tests).
pub fn spawn_daemon_with_idle_telemetry(
    config: DaemonConfig,
    telemetry: Arc<dyn TelemetrySource>,
    idle_telemetry: Arc<dyn IdleTelemetry>,
) -> io::Result<DaemonHandle> {
    spawn_daemon_with_controllers(
        config,
        telemetry,
        idle_telemetry,
        Arc::new(NativeProcessTreeController),
    )
}

/// Start the daemon on a background thread with explicit telemetry and process-tree controllers.
pub fn spawn_daemon_with_controllers(
    config: DaemonConfig,
    telemetry: Arc<dyn TelemetrySource>,
    idle_telemetry: Arc<dyn IdleTelemetry>,
    process_tree: Arc<dyn ProcessTreeController>,
) -> io::Result<DaemonHandle> {
    let shutdown = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<()>>(1);
    let status_signal: StatusSignal = Arc::new((Mutex::new(0), Condvar::new()));

    let channels = DaemonChannels {
        shutdown: shutdown.clone(),
        tx: tx.clone(),
        rx,
        ready: Some(ready_tx),
        status_signal: Some(status_signal.clone()),
    };

    let join = thread::Builder::new()
        .name("resource-gate-daemon".to_string())
        .spawn(move || {
            run_daemon_inner(config, telemetry, idle_telemetry, process_tree, channels)
        })?;

    ready_rx
        .recv()
        .map_err(|_| io::Error::other("daemon failed before startup"))??;

    Ok(DaemonHandle {
        shutdown,
        tx,
        status_signal,
        join: Some(join),
    })
}

/// Run the daemon in the foreground until `SIGINT`/`SIGTERM` is received.
pub fn run_daemon_foreground(
    config: DaemonConfig,
    telemetry: Arc<dyn TelemetrySource>,
) -> io::Result<()> {
    run_daemon_foreground_with_factory(config, |_| telemetry)
}

/// Run the daemon in the foreground, creating the command channel before constructing
/// telemetry so GCD memory-pressure callbacks can trigger immediate `TelemetryTick` evaluations.
pub fn run_daemon_foreground_with_factory<F>(
    config: DaemonConfig,
    make_telemetry: F,
) -> io::Result<()>
where
    F: FnOnce(Box<dyn Fn() + Send + Sync>) -> Arc<dyn TelemetrySource>,
{
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGINT, shutdown.clone())?;
    signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown.clone())?;

    let (tx, rx) = mpsc::channel();
    let notify_tx = tx.clone();
    let telemetry = make_telemetry(Box::new(move || {
        let _ = notify_tx.send(DaemonCommand::TelemetryTick);
    }));
    let idle_telemetry: Arc<dyn IdleTelemetry> = Arc::new(NativeIdleTelemetry::new());
    let process_tree: Arc<dyn ProcessTreeController> = Arc::new(NativeProcessTreeController);
    run_daemon_inner(
        config,
        telemetry,
        idle_telemetry,
        process_tree,
        DaemonChannels {
            shutdown,
            tx,
            rx,
            ready: None,
            status_signal: None,
        },
    )
}

fn publish_status(
    status_file: &Path,
    snapshot: &StatusSnapshot,
    status_signal: Option<&StatusSignal>,
) {
    let _ = write_status_atomic(status_file, snapshot);
    if let Some(signal) = status_signal {
        let (lock, cvar) = &**signal;
        let mut seq = lock.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        cvar.notify_all();
    }
}

fn run_daemon_inner(
    config: DaemonConfig,
    telemetry: Arc<dyn TelemetrySource>,
    idle_telemetry: Arc<dyn IdleTelemetry>,
    process_tree: Arc<dyn ProcessTreeController>,
    channels: DaemonChannels,
) -> io::Result<()> {
    let DaemonChannels {
        shutdown,
        tx,
        rx,
        ready,
        status_signal,
    } = channels;
    if let Some(parent) = config.paths.socket_path.parent() {
        ensure_runtime_dir(parent)?;
    }
    if let Some(parent) = config.paths.status_file.parent() {
        ensure_runtime_dir(parent)?;
    }
    if config.paths.socket_path.exists() {
        let _ = fs::remove_file(&config.paths.socket_path);
    }

    let listener = match UnixListener::bind(&config.paths.socket_path) {
        Ok(l) => l,
        Err(e) => {
            if let Some(r) = ready {
                let _ = r.send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            return Err(e);
        }
    };
    listener.set_nonblocking(true)?;

    let topology = telemetry.topology();
    let mut last_sample = telemetry.sample();
    let mut last_idle_sample = idle_telemetry.sample_idle();
    let mut controller = ControllerState::new(&last_sample, &topology, &config.policy);
    let mut state = GateState::new();
    let mut budget = compute_budget(
        &topology,
        &controller,
        &config.policy,
        &state.cap_override,
        state.active_holders.len(),
        state.queue_head_wait_ms(last_sample.timestamp_ms),
    );

    let mut jobserver = match FifoJobserver::create(
        config.paths.jobserver_fifo.clone(),
        budget.jobserver_token_target,
    ) {
        Ok(js) => js.with_leak_grace(config.leak_grace),
        Err(e) => {
            let _ = fs::remove_file(&config.paths.socket_path);
            if let Some(r) = ready {
                let _ = r.send(Err(io::Error::new(e.kind(), e.to_string())));
            }
            return Err(e);
        }
    };

    let started_at_ms = now_ms();
    let daemon_pid = std::process::id();

    let snapshot = build_status_snapshot(
        daemon_pid,
        started_at_ms,
        &config.paths,
        &state,
        &controller,
        &config.policy,
        &budget,
        &jobserver,
        last_sample,
        last_idle_sample,
        topology,
    );
    publish_status(&config.paths.status_file, &snapshot, status_signal.as_ref());

    if let Some(r) = ready {
        let _ = r.send(Ok(()));
    }

    // Accept loop thread.
    let accept_shutdown = shutdown.clone();
    let accept_tx = tx.clone();
    let accept_thread = thread::Builder::new()
        .name("resource-gate-accept".to_string())
        .spawn(move || {
            let mut next_client_id: u64 = 1;
            while !accept_shutdown.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if stream.set_nonblocking(false).is_err() {
                            continue;
                        }
                        let client_id = next_client_id;
                        next_client_id += 1;
                        let conn_tx = accept_tx.clone();
                        let _ = thread::Builder::new()
                            .name(format!("rg-client-{client_id}"))
                            .spawn(move || handle_client_connection(client_id, stream, conn_tx));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        })?;

    // Periodic telemetry ticker thread.
    let tick_shutdown = shutdown.clone();
    let tick_tx = tx.clone();
    let tick_interval = config.tick_interval;
    let tick_thread = thread::Builder::new()
        .name("resource-gate-ticker".to_string())
        .spawn(move || {
            while !tick_shutdown.load(Ordering::SeqCst) {
                thread::sleep(tick_interval);
                if tick_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if tick_tx.send(DaemonCommand::TelemetryTick).is_err() {
                    break;
                }
            }
        })?;

    let mut clients: HashMap<u64, Sender<ServerMessage>> = HashMap::new();
    let mut slot_fifos: HashMap<u64, FifoJobserver> = HashMap::new();

    while !shutdown.load(Ordering::SeqCst) {
        let cmd = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(cmd) => cmd,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let (pending_events, direct_reply) = match cmd {
            DaemonCommand::Shutdown => break,
            DaemonCommand::Acquire {
                client_id,
                pid,
                command,
                priority_class,
                task_epoch_ms,
                allow_backfill,
                reply,
            } => {
                clients.insert(client_id, reply);
                let enqueued_at_ms = last_sample.timestamp_ms;
                let resolved_epoch = task_epoch_ms.filter(|&ms| ms > 0).unwrap_or(enqueued_at_ms);
                let req = QueuedRequest {
                    id: client_id,
                    pid,
                    command,
                    enqueued_at_ms,
                    priority_class,
                    task_epoch_ms: resolved_epoch,
                    allow_backfill,
                };
                let new_budget = compute_budget(
                    &topology,
                    &controller,
                    &config.policy,
                    &state.cap_override,
                    state.active_holders.len(),
                    state.queue_head_wait_ms(enqueued_at_ms),
                );
                let (next_state, events) = state.enqueue_with_priority(
                    req,
                    &new_budget,
                    enqueued_at_ms,
                    &config.policy.priority,
                );
                state = next_state;
                budget = new_budget;
                (events, None)
            }
            DaemonCommand::ReportChildPid {
                client_id,
                child_pid,
            } => {
                state = state.set_holder_child_pid(client_id, child_pid);
                if state
                    .active_holders
                    .iter()
                    .any(|h| h.id == client_id && h.role == SlotRole::Backfill)
                {
                    let _ = process_tree.apply_background_qos(child_pid);
                }
                (Vec::new(), None)
            }
            DaemonCommand::TryAcquireIdle {
                client_id,
                pid,
                command,
                idle_req,
                reply,
            } => {
                last_idle_sample = idle_telemetry.sample_idle();
                let ts_ms = now_ms();
                let req = QueuedRequest {
                    id: client_id,
                    pid,
                    command,
                    enqueued_at_ms: ts_ms,
                    priority_class: PriorityClass::Idle,
                    task_epoch_ms: ts_ms,
                    allow_backfill: false,
                };
                let new_budget = compute_budget(
                    &topology,
                    &controller,
                    &config.policy,
                    &state.cap_override,
                    state.active_holders.len(),
                    state.queue_head_wait_ms(last_sample.timestamp_ms),
                );
                let (next_state, outcome) = state.try_acquire_idle(
                    req,
                    controller.state,
                    &new_budget,
                    &last_idle_sample,
                    &idle_req,
                );
                state = next_state;
                budget = new_budget;
                let msg = match outcome {
                    Ok(GateEvent::Grant {
                        id,
                        role,
                        qos,
                        active_slots,
                        slot_limit,
                        fifo_tokens,
                    }) => ServerMessage::Granted {
                        slot_id: id,
                        role,
                        qos,
                        active_slots,
                        slot_limit,
                        jobserver_fifo: None,
                        fifo_tokens: Some(fifo_tokens),
                    },
                    Ok(GateEvent::NotifyQueued { reason, .. }) => ServerMessage::Denied { reason },
                    Ok(GateEvent::Promote { .. }) => ServerMessage::Denied {
                        reason: "unexpected promotion for idle lease".to_string(),
                    },
                    Err(denial) => ServerMessage::Denied {
                        reason: denial.to_string(),
                    },
                };
                (Vec::new(), Some((reply, msg)))
            }
            DaemonCommand::Release { client_id } => {
                clients.remove(&client_id);
                slot_fifos.remove(&client_id);
                let active_after = state
                    .active_holders
                    .iter()
                    .filter(|h| h.id != client_id)
                    .count();
                let ts_ms = last_sample.timestamp_ms;
                let new_budget = compute_budget(
                    &topology,
                    &controller,
                    &config.policy,
                    &state.cap_override,
                    active_after,
                    state.queue_head_wait_ms(ts_ms),
                );
                let (next_state, events) = state.release_with_priority(
                    client_id,
                    &new_budget,
                    ts_ms,
                    &config.policy.priority,
                );
                state = next_state;
                budget = new_budget;
                (events, None)
            }
            DaemonCommand::SetCap {
                heavy_slots,
                jobserver_tokens,
                reset,
                reply,
            } => {
                let next_override = if reset {
                    CapOverride::default()
                } else {
                    CapOverride {
                        heavy_slots: heavy_slots.or(state.cap_override.heavy_slots),
                        jobserver_tokens: jobserver_tokens.or(state.cap_override.jobserver_tokens),
                    }
                };
                let prev_budget = budget.clone();
                let updated_state = state.with_cap_override(next_override);
                let ts_ms = last_sample.timestamp_ms;
                let new_budget = compute_budget(
                    &topology,
                    &controller,
                    &config.policy,
                    &updated_state.cap_override,
                    updated_state.active_holders.len(),
                    updated_state.queue_head_wait_ms(ts_ms),
                );
                let (next_state, events) = updated_state.on_budget_update_with_priority(
                    Some(&prev_budget),
                    &new_budget,
                    ts_ms,
                    &config.policy.priority,
                );
                state = next_state;
                budget = new_budget;
                let _ = jobserver.resize(budget.jobserver_token_target);
                resize_active_slot_fifos(&mut slot_fifos, &state, &budget);
                let msg = ServerMessage::CapUpdated {
                    heavy_slot_limit: budget.heavy_slot_limit,
                    jobserver_token_target: budget.jobserver_token_target,
                };
                (events, Some((reply, msg)))
            }
            DaemonCommand::TelemetryTick => {
                let sample = telemetry.sample();
                last_idle_sample = idle_telemetry.sample_idle();
                let prev_pressure_state = controller.state;
                controller = step(&controller, &sample, &topology, &config.policy);
                if controller.state != prev_pressure_state {
                    let reasons = controller.reasons(&config.policy);
                    eprintln!(
                        "resource-gate: state {} -> {} (raw={}, kernel_level={}, swap_in={:.1} MiB/s, swap_out={:.1} MiB/s, reasons=[{}])",
                        prev_pressure_state,
                        controller.state,
                        controller.signal_levels.raw_max(),
                        sample.raw_pressure_level,
                        controller.ewma.swapin_mib_per_s,
                        controller.ewma.swapout_mib_per_s,
                        reasons.join("; "),
                    );
                }
                last_sample = sample;

                let prev_budget = budget.clone();
                let new_budget = compute_budget(
                    &topology,
                    &controller,
                    &config.policy,
                    &state.cap_override,
                    state.active_holders.len(),
                    state.queue_head_wait_ms(last_sample.timestamp_ms),
                );
                let (next_state, events) = state.on_budget_update_with_priority(
                    Some(&prev_budget),
                    &new_budget,
                    last_sample.timestamp_ms,
                    &config.policy.priority,
                );
                state = next_state;
                budget = new_budget;
                let _ = jobserver.resize(budget.jobserver_token_target);
                resize_active_slot_fifos(&mut slot_fifos, &state, &budget);
                for holder in &state.active_holders {
                    if holder.role == SlotRole::Backfill {
                        let root = holder.child_pid.unwrap_or(holder.pid);
                        let _ = process_tree.apply_background_qos(root);
                    }
                }
                let active_builds = telemetry.count_active_build_processes();
                let _ = jobserver.check_and_recover_leaks(active_builds, Instant::now());
                (events, None)
            }
        };

        // Materialize per-slot FIFOs and apply/clear PRIO_DARWIN_BG before writing status.json
        // and notifying clients so callers see ready FIFOs and consistent snapshots.
        let mut granted_fifos: HashMap<u64, String> = HashMap::new();
        for event in &pending_events {
            match event {
                GateEvent::Grant {
                    id,
                    role,
                    fifo_tokens,
                    ..
                } => {
                    let fifo_path = config.paths.slot_fifo_path(*id);
                    if let Ok(fifo) = FifoJobserver::create(fifo_path.clone(), *fifo_tokens) {
                        let fifo_str = fifo_path.to_string_lossy().into_owned();
                        slot_fifos.insert(*id, fifo.with_leak_grace(config.leak_grace));
                        state = state.set_holder_fifo_path(*id, fifo_str.clone());
                        granted_fifos.insert(*id, fifo_str);
                    }
                    if *role == SlotRole::Backfill {
                        if let Some(holder) = state.active_holders.iter().find(|h| h.id == *id) {
                            let _ = process_tree.apply_background_qos(holder.pid);
                        }
                    }
                }
                GateEvent::Promote {
                    id,
                    pid,
                    child_pid,
                    fifo_tokens,
                    ..
                } => {
                    if let Some(fifo) = slot_fifos.get_mut(id) {
                        let _ = fifo.resize(*fifo_tokens);
                    }
                    let _ = process_tree.clear_background_qos(*pid);
                    if let Some(cpid) = child_pid {
                        let _ = process_tree.clear_background_qos(*cpid);
                    }
                }
                GateEvent::NotifyQueued { .. } => {}
            }
        }

        // Write status.json before dispatching client replies so callers observe a consistent snapshot.
        let snapshot = build_status_snapshot(
            daemon_pid,
            started_at_ms,
            &config.paths,
            &state,
            &controller,
            &config.policy,
            &budget,
            &jobserver,
            last_sample,
            last_idle_sample,
            topology,
        );
        publish_status(&config.paths.status_file, &snapshot, status_signal.as_ref());

        dispatch_events(&clients, pending_events, &granted_fifos, &last_sample);
        if let Some((reply, msg)) = direct_reply {
            let _ = reply.send(msg);
        }
    }

    shutdown.store(true, Ordering::SeqCst);
    let _ = fs::remove_file(&config.paths.socket_path);
    let _ = accept_thread.join();
    let _ = tick_thread.join();
    Ok(())
}

fn resize_active_slot_fifos(
    slot_fifos: &mut HashMap<u64, FifoJobserver>,
    state: &GateState,
    budget: &ResourceBudget,
) {
    for holder in &state.active_holders {
        if let Some(fifo) = slot_fifos.get_mut(&holder.id) {
            let target = match holder.role {
                SlotRole::Primary => budget.primary_fifo_tokens,
                SlotRole::Backfill => budget.backfill_fifo_tokens,
                SlotRole::Idle => 1,
            };
            let _ = fifo.resize(target);
        }
    }
}

fn dispatch_events(
    clients: &HashMap<u64, Sender<ServerMessage>>,
    events: Vec<GateEvent>,
    granted_fifos: &HashMap<u64, String>,
    telemetry: &TelemetrySnapshot,
) {
    for event in events {
        match event {
            GateEvent::Grant {
                id,
                role,
                qos,
                active_slots,
                slot_limit,
                fifo_tokens,
            } => {
                if let Some(tx) = clients.get(&id) {
                    let _ = tx.send(ServerMessage::Granted {
                        slot_id: id,
                        role,
                        qos,
                        active_slots,
                        slot_limit,
                        jobserver_fifo: granted_fifos.get(&id).cloned(),
                        fifo_tokens: Some(fifo_tokens),
                    });
                }
            }
            GateEvent::Promote { .. } => {}
            GateEvent::NotifyQueued {
                id,
                position,
                active_slots,
                slot_limit,
                reason,
            } => {
                if let Some(tx) = clients.get(&id) {
                    let _ = tx.send(ServerMessage::Queued {
                        position,
                        active_slots,
                        slot_limit,
                        reason,
                        memory_pressure: telemetry.memory_pressure,
                        thermal_state: telemetry.thermal_state,
                    });
                }
            }
        }
    }
}

fn handle_client_connection(client_id: u64, stream: UnixStream, tx: Sender<DaemonCommand>) {
    let Ok(mut write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => return,
        Ok(_) => {}
    }

    let request: ClientRequest = match serde_json::from_str(line.trim()) {
        Ok(req) => req,
        Err(err) => {
            let _ = send_json_line(
                &mut write_stream,
                &ServerMessage::Error {
                    message: format!("invalid request: {err}"),
                },
            );
            return;
        }
    };

    match request {
        ClientRequest::Ping => {
            let _ = send_json_line(
                &mut write_stream,
                &ServerMessage::Pong {
                    pid: std::process::id(),
                },
            );
        }
        ClientRequest::SetCap {
            heavy_slots,
            jobserver_tokens,
            reset,
        } => {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx
                .send(DaemonCommand::SetCap {
                    heavy_slots,
                    jobserver_tokens,
                    reset,
                    reply: reply_tx,
                })
                .is_ok()
            {
                if let Ok(msg) = reply_rx.recv_timeout(Duration::from_secs(5)) {
                    let _ = send_json_line(&mut write_stream, &msg);
                }
            }
        }
        ClientRequest::TryAcquireIdle {
            pid,
            command,
            min_human_idle_ms,
            require_ac,
            headless_is_idle,
        } => {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx
                .send(DaemonCommand::TryAcquireIdle {
                    client_id,
                    pid,
                    command,
                    idle_req: IdleAdmissionRequest {
                        min_human_idle_ms,
                        require_ac,
                        headless_is_idle,
                    },
                    reply: reply_tx,
                })
                .is_err()
            {
                return;
            }

            let Ok(msg) = reply_rx.recv_timeout(Duration::from_secs(5)) else {
                return;
            };
            let granted = matches!(msg, ServerMessage::Granted { .. });
            if send_json_line(&mut write_stream, &msg).is_err() {
                if granted {
                    let _ = tx.send(DaemonCommand::Release { client_id });
                }
                return;
            }
            if !granted {
                return;
            }

            // Hold the single-flight idle lease until client EOF (clean exit or SIGKILL).
            let mut drain_buf = [0u8; 64];
            loop {
                match io::Read::read(&mut reader, &mut drain_buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }

            let _ = tx.send(DaemonCommand::Release { client_id });
        }
        ClientRequest::ReportChildPid { .. } => {
            let _ = send_json_line(
                &mut write_stream,
                &ServerMessage::Error {
                    message: "report_child_pid must follow acquire on the same connection"
                        .to_string(),
                },
            );
        }
        ClientRequest::Acquire {
            pid,
            command,
            priority_class,
            task_epoch_ms,
            allow_backfill,
        } => {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx
                .send(DaemonCommand::Acquire {
                    client_id,
                    pid,
                    command,
                    priority_class,
                    task_epoch_ms,
                    allow_backfill,
                    reply: reply_tx,
                })
                .is_err()
            {
                return;
            }

            // Spawn writer thread to forward Queued/Granted messages to the client socket.
            let writer_handle = thread::spawn(move || {
                while let Ok(msg) = reply_rx.recv() {
                    if send_json_line(&mut write_stream, &msg).is_err() {
                        break;
                    }
                }
            });

            // Read follow-up messages (e.g. ReportChildPid) until EOF (clean exit or SIGKILL).
            // Kernel closes the peer fd immediately on SIGKILL, guaranteeing instant slot release.
            let mut follow_up = String::new();
            loop {
                follow_up.clear();
                match reader.read_line(&mut follow_up) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(ClientRequest::ReportChildPid { pid: child_pid }) =
                            serde_json::from_str::<ClientRequest>(follow_up.trim())
                        {
                            let _ = tx.send(DaemonCommand::ReportChildPid {
                                client_id,
                                child_pid,
                            });
                        }
                    }
                }
            }

            let _ = tx.send(DaemonCommand::Release { client_id });
            let _ = writer_handle.join();
        }
    }
}

fn send_json_line(stream: &mut UnixStream, msg: &ServerMessage) -> io::Result<()> {
    let mut encoded =
        serde_json::to_string(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    encoded.push('\n');
    stream.write_all(encoded.as_bytes())?;
    stream.flush()
}

#[allow(clippy::too_many_arguments)]
fn build_status_snapshot(
    daemon_pid: u32,
    started_at_ms: u64,
    paths: &GatePaths,
    state: &GateState,
    controller: &ControllerState,
    policy: &PolicyConfig,
    budget: &ResourceBudget,
    jobserver: &FifoJobserver,
    telemetry: TelemetrySnapshot,
    idle_telemetry: IdleTelemetrySnapshot,
    topology: crate::core::HardwareTopology,
) -> StatusSnapshot {
    StatusSnapshot {
        schema_version: STATUS_SCHEMA_VERSION,
        updated_at_ms: now_ms(),
        daemon_pid,
        started_at_ms,
        socket_path: paths.socket_path.to_string_lossy().into_owned(),
        jobserver_fifo_path: paths.jobserver_fifo.to_string_lossy().into_owned(),
        heavy_slots: HeavySlotsStatus {
            active: state.active_holders.len(),
            limit: budget.heavy_slot_limit,
            primary_limit: budget.primary_slot_limit,
            backfill_limit: budget.backfill_slot_limit,
            backfill_blocked_reason: budget.backfill_block_reason.clone(),
            queued: state.queue.len(),
            cap_override: state.cap_override.heavy_slots,
            holders: state.active_holders.clone(),
            queue: state.queue.clone(),
        },
        jobserver: jobserver.status(state.cap_override.jobserver_tokens),
        pressure: PressureStatus {
            state: controller.state,
            since_ms: controller.since_ms,
            reasons: controller.reasons(policy),
            signals: controller.signals(policy),
        },
        idle: IdleStatus {
            human_idle: idle_telemetry.human_idle,
            power_source: idle_telemetry.power_source,
            active_lease: state.active_idle_holder.clone(),
        },
        telemetry,
        topology,
        recommended_qos: budget.recommended_qos,
        admission_blocked_reason: budget
            .admission_block_reason
            .as_ref()
            .map(ToString::to_string),
    }
}

/// Write `status.json` atomically via sibling temp file + rename so readers never observe partial JSON.
pub fn write_status_atomic(path: &Path, snapshot: &StatusSnapshot) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_runtime_dir(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("status.json"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    let payload = serde_json::to_vec_pretty(snapshot)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(&tmp_path, payload)?;
    fs::rename(&tmp_path, path)?;
    Ok(())
}
