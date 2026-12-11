use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fmt;

/// macOS unified-memory pressure level (from `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    Normal,
    Warning,
    Critical,
}

impl fmt::Display for MemoryPressure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Normal => write!(f, "normal"),
            Self::Warning => write!(f, "warning"),
            Self::Critical => write!(f, "critical"),
        }
    }
}

/// Apple Silicon thermal state (from `NSProcessInfo.processInfo.thermalState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThermalState {
    Nominal,
    Fair,
    Serious,
    Critical,
}

impl fmt::Display for ThermalState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nominal => write!(f, "nominal"),
            Self::Fair => write!(f, "fair"),
            Self::Serious => write!(f, "serious"),
            Self::Critical => write!(f, "critical"),
        }
    }
}

/// macOS `taskpolicy` QoS tier recommended by the daemon for newly admitted commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QosTier {
    /// `taskpolicy -c utility`: yields interactive foreground work, may use P-cores and E-cores.
    Utility,
    /// `taskpolicy -b`: background QoS, restricted to E-cores on Apple Silicon.
    Background,
}

impl fmt::Display for QosTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Utility => write!(f, "utility"),
            Self::Background => write!(f, "background"),
        }
    }
}

/// Static host hardware topology discovered at daemon startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareTopology {
    pub perf_cores: usize,
    pub efficiency_cores: usize,
    pub total_memory_bytes: u64,
}

impl HardwareTopology {
    pub fn total_cores(&self) -> usize {
        self.perf_cores.saturating_add(self.efficiency_cores).max(1)
    }
}

/// Immutable point-in-time system telemetry snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub timestamp_ms: u64,
    pub memory_pressure: MemoryPressure,
    pub thermal_state: ThermalState,
    pub compressor_bytes: u64,
    pub internal_bytes: u64,
    pub purgeable_bytes: u64,
    pub pageouts: u64,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub load_avg_1m: f64,
}

impl TelemetrySnapshot {
    pub fn compressor_ratio(&self, total_memory_bytes: u64) -> f64 {
        if total_memory_bytes == 0 {
            0.0
        } else {
            self.compressor_bytes as f64 / total_memory_bytes as f64
        }
    }
}

/// Static policy thresholds configured on daemon startup.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PolicyConfig {
    pub default_heavy_slots: usize,
    pub interactive_pcore_reserve: usize,
    pub compressor_warn_ratio: f64,
    pub compressor_critical_ratio: f64,
    pub swap_warn_bytes: u64,
    pub swap_critical_bytes: u64,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        const GIB: u64 = 1024 * 1024 * 1024;
        Self {
            default_heavy_slots: 2,
            interactive_pcore_reserve: 2,
            compressor_warn_ratio: 0.25,
            compressor_critical_ratio: 0.40,
            swap_warn_bytes: 4 * GIB,
            swap_critical_bytes: 8 * GIB,
        }
    }
}

/// Dynamic cap overrides applied at runtime (e.g. by `wave-supervisor`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapOverride {
    pub heavy_slots: Option<usize>,
    pub jobserver_tokens: Option<usize>,
}

/// Structured explanation for why new heavy-command admissions are held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AdmissionBlockReason {
    MemoryPressure { level: MemoryPressure },
    CompressorPressure { ratio_pct: u8 },
    SwapPressure { used_mib: u64 },
    ThermalThrottling { state: ThermalState },
    SupervisorHold,
}

impl fmt::Display for AdmissionBlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MemoryPressure { level } => write!(f, "memory pressure {level}"),
            Self::CompressorPressure { ratio_pct } => {
                write!(f, "compressor usage {ratio_pct}% of RAM")
            }
            Self::SwapPressure { used_mib } => write!(f, "swap usage {used_mib} MiB"),
            Self::ThermalThrottling { state } => write!(f, "thermal state {state}"),
            Self::SupervisorHold => write!(f, "held by supervisor cap override (0 slots)"),
        }
    }
}

/// Pure resource budget derived from topology, telemetry, policy, and supervisor overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBudget {
    pub heavy_slot_limit: usize,
    pub jobserver_token_target: usize,
    pub recommended_qos: QosTier,
    pub admission_block_reason: Option<AdmissionBlockReason>,
}

/// Pure function computing the current resource budget from immutable inputs.
pub fn compute_budget(
    topology: &HardwareTopology,
    telemetry: &TelemetrySnapshot,
    policy: &PolicyConfig,
    cap_override: &CapOverride,
) -> ResourceBudget {
    let base_pcores = if topology.perf_cores > 0 {
        topology.perf_cores
    } else {
        topology.total_cores()
    };
    let base_tokens = base_pcores
        .saturating_sub(policy.interactive_pcore_reserve)
        .max(1);

    let comp_ratio = telemetry.compressor_ratio(topology.total_memory_bytes);
    let comp_pct = (comp_ratio * 100.0).round().clamp(0.0, 100.0) as u8;
    let swap_mib = telemetry.swap_used_bytes / (1024 * 1024);

    // Determine whether new heavy admissions must be held.
    let mut block_reason = None;
    if telemetry.memory_pressure >= MemoryPressure::Warning {
        block_reason = Some(AdmissionBlockReason::MemoryPressure {
            level: telemetry.memory_pressure,
        });
    } else if comp_ratio >= policy.compressor_critical_ratio {
        block_reason = Some(AdmissionBlockReason::CompressorPressure {
            ratio_pct: comp_pct,
        });
    } else if telemetry.swap_used_bytes >= policy.swap_critical_bytes {
        block_reason = Some(AdmissionBlockReason::SwapPressure { used_mib: swap_mib });
    } else if telemetry.thermal_state >= ThermalState::Serious {
        block_reason = Some(AdmissionBlockReason::ThermalThrottling {
            state: telemetry.thermal_state,
        });
    }

    // Compute pressure-adjusted heavy slot limit.
    let pressure_heavy_slots = if block_reason.is_some() {
        0
    } else if comp_ratio >= policy.compressor_warn_ratio
        || telemetry.swap_used_bytes >= policy.swap_warn_bytes
        || telemetry.thermal_state == ThermalState::Fair
    {
        policy.default_heavy_slots.min(1)
    } else {
        policy.default_heavy_slots
    };

    // Apply supervisor override: never weakens a hard safety hold, can tighten or adjust normal ceiling.
    let heavy_slot_limit = match cap_override.heavy_slots {
        Some(0) => {
            if block_reason.is_none() {
                block_reason = Some(AdmissionBlockReason::SupervisorHold);
            }
            0
        }
        Some(override_slots) => {
            if block_reason.is_some() {
                0
            } else {
                override_slots.min(pressure_heavy_slots.max(override_slots))
            }
        }
        None => pressure_heavy_slots,
    };

    // If pressure already reduced normal slots (e.g. warn -> 1), cap override should still respect
    // the tighter of override vs pressure warning.
    let heavy_slot_limit = match cap_override.heavy_slots {
        Some(override_slots) if block_reason.is_none() => override_slots.min(pressure_heavy_slots),
        _ => heavy_slot_limit,
    };

    // Compute pressure-adjusted jobserver token target.
    let pressure_tokens = match (telemetry.memory_pressure, telemetry.thermal_state) {
        (MemoryPressure::Critical, _) | (_, ThermalState::Critical) => 1,
        (MemoryPressure::Warning, _) | (_, ThermalState::Serious) => (base_tokens / 3).max(1),
        _ if comp_ratio >= policy.compressor_critical_ratio
            || telemetry.swap_used_bytes >= policy.swap_critical_bytes =>
        {
            1
        }
        _ if comp_ratio >= policy.compressor_warn_ratio
            || telemetry.swap_used_bytes >= policy.swap_warn_bytes
            || telemetry.thermal_state == ThermalState::Fair =>
        {
            (base_tokens / 2).max(1)
        }
        _ => base_tokens,
    };

    let jobserver_token_target = match cap_override.jobserver_tokens {
        Some(override_tokens) => override_tokens.max(1).min(pressure_tokens),
        None => pressure_tokens,
    };

    // Recommend Background (E-cores only) under thermal load, compressor/swap warning, or high 1m load.
    let load_threshold = base_pcores as f64;
    let recommended_qos = if telemetry.memory_pressure >= MemoryPressure::Warning
        || telemetry.thermal_state >= ThermalState::Fair
        || comp_ratio >= policy.compressor_warn_ratio
        || telemetry.swap_used_bytes >= policy.swap_warn_bytes
        || telemetry.load_avg_1m >= load_threshold
    {
        QosTier::Background
    } else {
        QosTier::Utility
    };

    ResourceBudget {
        heavy_slot_limit,
        jobserver_token_target,
        recommended_qos,
        admission_block_reason: block_reason,
    }
}

/// An active heavy-command slot holder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub id: u64,
    pub pid: u32,
    pub command: String,
    pub acquired_at_ms: u64,
    pub qos: QosTier,
}

/// A queued heavy-command admission request waiting in FIFO order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedRequest {
    pub id: u64,
    pub pid: u32,
    pub command: String,
    pub enqueued_at_ms: u64,
}

/// Outbound events produced by pure state transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateEvent {
    Grant {
        id: u64,
        qos: QosTier,
        active_slots: usize,
        slot_limit: usize,
    },
    NotifyQueued {
        id: u64,
        position: usize,
        active_slots: usize,
        slot_limit: usize,
        reason: String,
    },
}

/// Immutable FIFO heavy-command admission state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateState {
    pub active_holders: Vec<Holder>,
    pub queue: VecDeque<QueuedRequest>,
    pub cap_override: CapOverride,
}

impl GateState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pure transition: enqueue a new client request and admit immediately if capacity allows.
    pub fn enqueue(&self, req: QueuedRequest, budget: &ResourceBudget) -> (Self, Vec<GateEvent>) {
        let mut next = self.clone();
        next.queue.push_back(req);
        let (admitted_state, mut events) = next.drain_admissible(budget);

        // If the newly enqueued request is still in the queue, notify it immediately.
        if let Some(pos) = admitted_state.queue.iter().position(|q| {
            !events
                .iter()
                .any(|e| matches!(e, GateEvent::Grant { id, .. } if *id == q.id))
                && q.id == admitted_state.queue.back().map_or(0, |b| b.id)
        }) {
            if let Some(q) = admitted_state.queue.get(pos) {
                let already_notified = events
                    .iter()
                    .any(|e| matches!(e, GateEvent::NotifyQueued { id, .. } if *id == q.id));
                if !already_notified {
                    events.push(GateEvent::NotifyQueued {
                        id: q.id,
                        position: pos + 1,
                        active_slots: admitted_state.active_holders.len(),
                        slot_limit: budget.heavy_slot_limit,
                        reason: format_wait_reason(
                            admitted_state.active_holders.len(),
                            budget.heavy_slot_limit,
                            budget.admission_block_reason.as_ref(),
                        ),
                    });
                }
            }
        }

        (admitted_state, events)
    }

    /// Pure transition: release a client (whether currently holding a slot or waiting in the queue).
    pub fn release(&self, id: u64, budget: &ResourceBudget) -> (Self, Vec<GateEvent>) {
        let mut next = self.clone();
        let removed_holder = if let Some(idx) = next.active_holders.iter().position(|h| h.id == id)
        {
            next.active_holders.remove(idx);
            true
        } else {
            false
        };

        let removed_queued = if let Some(idx) = next.queue.iter().position(|q| q.id == id) {
            next.queue.remove(idx);
            true
        } else {
            false
        };

        if !removed_holder && !removed_queued {
            return (next, Vec::new());
        }

        let (admitted_state, mut events) = next.drain_admissible(budget);

        // Notify remaining queued clients if their position or active slot count changed.
        if !admitted_state.queue.is_empty() {
            events.extend(admitted_state.queued_notifications(budget));
        }

        (admitted_state, events)
    }

    /// Pure transition: apply an updated resource budget (telemetry tick or pressure change).
    /// Never evicts active holders; admits queued clients in FIFO order if slots opened.
    pub fn on_budget_update(
        &self,
        prev_budget: Option<&ResourceBudget>,
        budget: &ResourceBudget,
    ) -> (Self, Vec<GateEvent>) {
        let (admitted_state, mut events) = self.clone().drain_admissible(budget);

        let budget_changed = prev_budget.is_none_or(|prev| {
            prev.heavy_slot_limit != budget.heavy_slot_limit
                || prev.admission_block_reason != budget.admission_block_reason
        });

        if (!events.is_empty() || budget_changed) && !admitted_state.queue.is_empty() {
            events.extend(admitted_state.queued_notifications(budget));
        }

        (admitted_state, events)
    }

    /// Pure transition: update dynamic cap overrides and re-evaluate admission.
    pub fn with_cap_override(&self, cap_override: CapOverride) -> Self {
        let mut next = self.clone();
        next.cap_override = cap_override;
        next
    }

    fn drain_admissible(mut self, budget: &ResourceBudget) -> (Self, Vec<GateEvent>) {
        let mut events = Vec::new();
        while self.active_holders.len() < budget.heavy_slot_limit {
            let Some(req) = self.queue.pop_front() else {
                break;
            };
            let holder = Holder {
                id: req.id,
                pid: req.pid,
                command: req.command,
                acquired_at_ms: req.enqueued_at_ms,
                qos: budget.recommended_qos,
            };
            self.active_holders.push(holder);
            events.push(GateEvent::Grant {
                id: req.id,
                qos: budget.recommended_qos,
                active_slots: self.active_holders.len(),
                slot_limit: budget.heavy_slot_limit,
            });
        }
        (self, events)
    }

    fn queued_notifications(&self, budget: &ResourceBudget) -> Vec<GateEvent> {
        let reason = format_wait_reason(
            self.active_holders.len(),
            budget.heavy_slot_limit,
            budget.admission_block_reason.as_ref(),
        );
        self.queue
            .iter()
            .enumerate()
            .map(|(idx, req)| GateEvent::NotifyQueued {
                id: req.id,
                position: idx + 1,
                active_slots: self.active_holders.len(),
                slot_limit: budget.heavy_slot_limit,
                reason: reason.clone(),
            })
            .collect()
    }
}

pub fn format_wait_reason(
    active_slots: usize,
    slot_limit: usize,
    block_reason: Option<&AdmissionBlockReason>,
) -> String {
    match block_reason {
        Some(reason) => format!("held: {reason}"),
        None => format!("slots full ({active_slots}/{slot_limit})"),
    }
}

/// Pure jobserver pool delta calculation: positive means add tokens, negative means drain tokens.
pub fn compute_jobserver_delta(current_pool_size: usize, target_tokens: usize) -> isize {
    target_tokens as isize - current_pool_size as isize
}

/// Pure leaked-token calculation: if no active build processes exist and fewer tokens are readable
/// in the FIFO than `pool_size`, returns how many tokens leaked and should be replenished.
pub fn compute_leaked_tokens(
    pool_size: usize,
    readable_tokens: usize,
    active_build_processes: usize,
) -> usize {
    if active_build_processes == 0 && readable_tokens < pool_size {
        pool_size - readable_tokens
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn sample_topology() -> HardwareTopology {
        HardwareTopology {
            perf_cores: 8,
            efficiency_cores: 4,
            total_memory_bytes: 32 * GIB,
        }
    }

    fn nominal_telemetry() -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_ms: 1_000,
            memory_pressure: MemoryPressure::Normal,
            thermal_state: ThermalState::Nominal,
            compressor_bytes: 2 * GIB,
            internal_bytes: 10 * GIB,
            purgeable_bytes: GIB,
            pageouts: 0,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            load_avg_1m: 2.0,
        }
    }

    #[test]
    fn nominal_budget_uses_default_slots_and_reserved_pcores() {
        let budget = compute_budget(
            &sample_topology(),
            &nominal_telemetry(),
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        assert_eq!(budget.heavy_slot_limit, 2);
        assert_eq!(budget.jobserver_token_target, 6); // 8 P-cores - 2 interactive reserve
        assert_eq!(budget.recommended_qos, QosTier::Utility);
        assert_eq!(budget.admission_block_reason, None);
    }

    #[test]
    fn warning_memory_pressure_holds_admissions_and_shrinks_tokens() {
        let mut telemetry = nominal_telemetry();
        telemetry.memory_pressure = MemoryPressure::Warning;

        let budget = compute_budget(
            &sample_topology(),
            &telemetry,
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        assert_eq!(budget.heavy_slot_limit, 0);
        assert_eq!(budget.jobserver_token_target, 2);
        assert_eq!(budget.recommended_qos, QosTier::Background);
        assert_eq!(
            budget.admission_block_reason,
            Some(AdmissionBlockReason::MemoryPressure {
                level: MemoryPressure::Warning
            })
        );
    }

    #[test]
    fn compressor_and_swap_pressure_trigger_early_backpressure() {
        let mut warn_comp = nominal_telemetry();
        warn_comp.compressor_bytes = 9 * GIB; // 28% of 32 GiB
        let b_warn = compute_budget(
            &sample_topology(),
            &warn_comp,
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        assert_eq!(b_warn.heavy_slot_limit, 1);
        assert_eq!(b_warn.jobserver_token_target, 3);
        assert_eq!(b_warn.recommended_qos, QosTier::Background);

        let mut crit_comp = nominal_telemetry();
        crit_comp.compressor_bytes = 14 * GIB; // 43.75% of 32 GiB
        let b_crit = compute_budget(
            &sample_topology(),
            &crit_comp,
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        assert_eq!(b_crit.heavy_slot_limit, 0);
        assert_eq!(b_crit.jobserver_token_target, 1);
        assert!(matches!(
            b_crit.admission_block_reason,
            Some(AdmissionBlockReason::CompressorPressure { .. })
        ));

        let mut crit_swap = nominal_telemetry();
        crit_swap.swap_used_bytes = 9 * GIB;
        let b_swap = compute_budget(
            &sample_topology(),
            &crit_swap,
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        assert_eq!(b_swap.heavy_slot_limit, 0);
        assert_eq!(b_swap.jobserver_token_target, 1);
        assert!(matches!(
            b_swap.admission_block_reason,
            Some(AdmissionBlockReason::SwapPressure { .. })
        ));
    }

    #[test]
    fn thermal_states_steer_qos_and_hold_admissions_at_serious() {
        let mut fair = nominal_telemetry();
        fair.thermal_state = ThermalState::Fair;
        let b_fair = compute_budget(
            &sample_topology(),
            &fair,
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        assert_eq!(b_fair.heavy_slot_limit, 1);
        assert_eq!(b_fair.recommended_qos, QosTier::Background);

        let mut serious = nominal_telemetry();
        serious.thermal_state = ThermalState::Serious;
        let b_serious = compute_budget(
            &sample_topology(),
            &serious,
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        assert_eq!(b_serious.heavy_slot_limit, 0);
        assert_eq!(b_serious.jobserver_token_target, 2);
        assert_eq!(
            b_serious.admission_block_reason,
            Some(AdmissionBlockReason::ThermalThrottling {
                state: ThermalState::Serious
            })
        );
    }

    #[test]
    fn supervisor_cap_override_tightens_but_cannot_bypass_safety_hold() {
        let cap = CapOverride {
            heavy_slots: Some(1),
            jobserver_tokens: Some(3),
        };
        let b_nom = compute_budget(
            &sample_topology(),
            &nominal_telemetry(),
            &PolicyConfig::default(),
            &cap,
        );
        assert_eq!(b_nom.heavy_slot_limit, 1);
        assert_eq!(b_nom.jobserver_token_target, 3);

        let mut warn = nominal_telemetry();
        warn.memory_pressure = MemoryPressure::Warning;
        let b_warn = compute_budget(&sample_topology(), &warn, &PolicyConfig::default(), &cap);
        assert_eq!(b_warn.heavy_slot_limit, 0);
        assert_eq!(b_warn.jobserver_token_target, 2);
    }

    #[test]
    fn fifo_ordering_and_no_starvation_under_pressure() {
        let nom_budget = compute_budget(
            &sample_topology(),
            &nominal_telemetry(),
            &PolicyConfig::default(),
            &CapOverride::default(),
        );
        let mut warn_tel = nominal_telemetry();
        warn_tel.memory_pressure = MemoryPressure::Warning;
        let warn_budget = compute_budget(
            &sample_topology(),
            &warn_tel,
            &PolicyConfig::default(),
            &CapOverride::default(),
        );

        let state = GateState::new();
        let req = |id: u64| QueuedRequest {
            id,
            pid: 1000 + id as u32,
            command: format!("cmd-{id}"),
            enqueued_at_ms: id * 100,
        };

        // Enqueue 4 requests with limit 2: #1 and #2 granted immediately, #3 and #4 queued.
        let (state, ev1) = state.enqueue(req(1), &nom_budget);
        assert!(matches!(ev1.as_slice(), [GateEvent::Grant { id: 1, .. }]));
        let (state, ev2) = state.enqueue(req(2), &nom_budget);
        assert!(matches!(ev2.as_slice(), [GateEvent::Grant { id: 2, .. }]));
        let (state, ev3) = state.enqueue(req(3), &nom_budget);
        assert!(matches!(
            ev3.as_slice(),
            [GateEvent::NotifyQueued {
                id: 3,
                position: 1,
                ..
            }]
        ));
        let (state, ev4) = state.enqueue(req(4), &nom_budget);
        assert!(matches!(
            ev4.as_slice(),
            [GateEvent::NotifyQueued {
                id: 4,
                position: 2,
                ..
            }]
        ));

        // Pressure hits Warning: #1 and #2 keep running (no starvation!), #3 and #4 notified.
        let (state, ev_warn) = state.on_budget_update(Some(&nom_budget), &warn_budget);
        assert_eq!(state.active_holders.len(), 2);
        assert_eq!(ev_warn.len(), 2);

        // #1 finishes while Warning is active: #3 is NOT admitted yet.
        let (state, ev_rel1) = state.release(1, &warn_budget);
        assert_eq!(state.active_holders.len(), 1);
        assert_eq!(state.active_holders[0].id, 2);
        assert!(!ev_rel1.iter().any(|e| matches!(e, GateEvent::Grant { .. })));

        // Pressure clears: #3 is admitted in FIFO order, #4 moves to pos 1.
        let (state, ev_clear) = state.on_budget_update(Some(&warn_budget), &nom_budget);
        assert_eq!(state.active_holders.len(), 2);
        assert_eq!(state.active_holders[1].id, 3);
        assert!(
            ev_clear
                .iter()
                .any(|e| matches!(e, GateEvent::Grant { id: 3, .. }))
        );
        assert!(ev_clear.iter().any(|e| matches!(
            e,
            GateEvent::NotifyQueued {
                id: 4,
                position: 1,
                ..
            }
        )));

        // #4 cancels while queued: queue becomes empty cleanly.
        let (state, _) = state.release(4, &nom_budget);
        assert!(state.queue.is_empty());
    }

    #[test]
    fn jobserver_delta_and_leak_recovery_math() {
        assert_eq!(compute_jobserver_delta(4, 6), 2);
        assert_eq!(compute_jobserver_delta(6, 2), -4);
        assert_eq!(compute_leaked_tokens(6, 3, 0), 3);
        assert_eq!(compute_leaked_tokens(6, 3, 2), 0);
        assert_eq!(compute_leaked_tokens(6, 6, 0), 0);
    }
}
