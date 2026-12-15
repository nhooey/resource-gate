use crate::idle::{HumanIdleReading, IdleTelemetrySnapshot, PowerSource};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

fn default_page_size() -> u64 {
    16_384
}

fn default_true() -> bool {
    true
}

/// Cumulative host CPU ticks across all cores for instantaneous utilization delta sampling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuTicks {
    pub user: u64,
    pub system: u64,
    pub nice: u64,
    pub idle: u64,
}

impl CpuTicks {
    pub const fn active(self) -> u64 {
        self.user
            .saturating_add(self.system)
            .saturating_add(self.nice)
    }

    pub const fn total(self) -> u64 {
        self.active().saturating_add(self.idle)
    }
}

/// Compute instantaneous CPU utilization in `[0.0, 1.0]` from two cumulative `CpuTicks` readings.
/// Returns `None` on zero elapsed ticks or counter regression/wrap.
pub fn compute_cpu_utilization(prev: CpuTicks, curr: CpuTicks) -> Option<f64> {
    if curr.user < prev.user
        || curr.system < prev.system
        || curr.nice < prev.nice
        || curr.idle < prev.idle
    {
        return None;
    }
    let d_active = (curr.user - prev.user)
        .saturating_add(curr.system - prev.system)
        .saturating_add(curr.nice - prev.nice);
    let d_idle = curr.idle - prev.idle;
    let d_total = d_active.saturating_add(d_idle);
    if d_total == 0 {
        return None;
    }
    Some((d_active as f64 / d_total as f64).clamp(0.0, 1.0))
}

/// Scheduling role assigned to an admitted slot holder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotRole {
    #[default]
    Primary,
    Backfill,
    Idle,
}

impl fmt::Display for SlotRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Primary => write!(f, "primary"),
            Self::Backfill => write!(f, "backfill"),
            Self::Idle => write!(f, "idle"),
        }
    }
}

/// macOS unified-memory pressure level (from `kern.memorystatus_vm_pressure_level` / GCD).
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

/// Four-state hysteresis controller pressure state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureState {
    Normal,
    Elevated,
    Pressured,
    Critical,
}

impl PressureState {
    /// Relax exactly one step toward `Normal`.
    pub const fn relax_one_step(self) -> Self {
        match self {
            Self::Critical => Self::Pressured,
            Self::Pressured => Self::Elevated,
            Self::Elevated => Self::Normal,
            Self::Normal => Self::Normal,
        }
    }
}

impl fmt::Display for PressureState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Normal => write!(f, "normal"),
            Self::Elevated => write!(f, "elevated"),
            Self::Pressured => write!(f, "pressured"),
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
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    pub load_avg_1m: f64,
    #[serde(default)]
    pub cpu_utilization: Option<f64>,
    #[serde(default = "default_page_size")]
    pub page_size_bytes: u64,
    #[serde(default)]
    pub raw_pressure_level: u64,
    #[serde(default)]
    pub memorystatus_level: Option<u64>,
    #[serde(default)]
    pub decompressions: u64,
    #[serde(default)]
    pub compressions: u64,
    #[serde(default)]
    pub swapins: u64,
    #[serde(default)]
    pub swapouts: u64,
    #[serde(default)]
    pub pageins: u64,
    #[serde(default)]
    pub total_uncompressed_pages_in_compressor: u64,
    #[serde(default)]
    pub wire_count: u64,
    #[serde(default)]
    pub active_count: u64,
    #[serde(default)]
    pub inactive_count: u64,
    #[serde(default)]
    pub free_count: u64,
    #[serde(default)]
    pub speculative_count: u64,
    #[serde(default)]
    pub swapfile_cnt: u64,
    #[serde(default)]
    pub swapfile_limit: u64,
    #[serde(default)]
    pub swapfile_size_max: u64,
    #[serde(default)]
    pub vm_volume_free_bytes: u64,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            timestamp_ms: 0,
            memory_pressure: MemoryPressure::Normal,
            thermal_state: ThermalState::Nominal,
            compressor_bytes: 0,
            internal_bytes: 0,
            purgeable_bytes: 0,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            load_avg_1m: 0.0,
            cpu_utilization: None,
            page_size_bytes: default_page_size(),
            raw_pressure_level: 1,
            memorystatus_level: None,
            decompressions: 0,
            compressions: 0,
            swapins: 0,
            swapouts: 0,
            pageins: 0,
            total_uncompressed_pages_in_compressor: 0,
            wire_count: 0,
            active_count: 0,
            inactive_count: 0,
            free_count: 0,
            speculative_count: 0,
            swapfile_cnt: 0,
            swapfile_limit: 0,
            swapfile_size_max: 0,
            vm_volume_free_bytes: 0,
        }
    }
}

impl TelemetrySnapshot {
    pub fn compressor_ratio(&self, total_memory_bytes: u64) -> f64 {
        if total_memory_bytes == 0 {
            0.0
        } else {
            self.compressor_bytes as f64 / total_memory_bytes as f64
        }
    }

    /// Available (uncompressed) memory percentage: prefers `kern.memorystatus_level`,
    /// falling back to `(active + inactive + free + speculative) * page_size / total_memory`.
    pub fn available_memory_pct(&self, total_memory_bytes: u64) -> Option<f64> {
        if let Some(level) = self.memorystatus_level {
            return Some((level as f64).clamp(0.0, 100.0));
        }
        let avail_pages = self
            .active_count
            .saturating_add(self.inactive_count)
            .saturating_add(self.free_count)
            .saturating_add(self.speculative_count);
        if total_memory_bytes == 0 || avail_pages == 0 {
            return None;
        }
        let page_size = self.page_size_bytes.max(4096);
        let avail_bytes = avail_pages.saturating_mul(page_size) as f64;
        Some(((avail_bytes / total_memory_bytes as f64) * 100.0).clamp(0.0, 100.0))
    }

    /// Swap headroom: `allocated - used + min(vm_volume_free, files_left * max_file_size)`.
    /// Returns `None` when swapper limits and VM volume free space are both unavailable.
    pub fn swap_headroom_bytes(&self) -> Option<u64> {
        if self.swapfile_limit == 0 && self.vm_volume_free_bytes == 0 && self.swap_total_bytes == 0
        {
            return None;
        }
        let avail_in_existing = self.swap_total_bytes.saturating_sub(self.swap_used_bytes);
        let files_left = self.swapfile_limit.saturating_sub(self.swapfile_cnt);
        let expandable = self
            .vm_volume_free_bytes
            .min(files_left.saturating_mul(self.swapfile_size_max));
        Some(avail_in_existing.saturating_add(expandable))
    }

    pub fn swap_headroom_gib(&self) -> Option<f64> {
        self.swap_headroom_bytes().map(|b| b as f64 / GIB)
    }
}

/// Schmitt-trigger hysteresis band for a single threshold level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub enter: f64,
    pub exit: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SwapinBands {
    pub elevated: Band,
    pub pressured: Band,
    pub critical: Band,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SwapoutBands {
    pub elevated: Band,
    pub pressured: Band,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SwapHeadroomBands {
    pub pressured: Band,
    pub critical: Band,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DecompressBands {
    pub elevated: Option<Band>,
    pub pressured: Option<Band>,
    pub critical: Option<Band>,
}

/// Opt-in legacy static thresholds (disabled by default).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LegacyStaticThresholds {
    pub elevated: f64,
    pub pressured: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LegacyStaticConfig {
    pub compressor_ratio: Option<LegacyStaticThresholds>,
    pub swap_used_gib: Option<LegacyStaticThresholds>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SamplingConfig {
    pub rate_window_ms: u64,
    pub warmup_ms: u64,
}

impl Default for SamplingConfig {
    fn default() -> Self {
        Self {
            rate_window_ms: 15_000,
            warmup_ms: 5_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MemoryPolicyConfig {
    pub kernel_warning_state: PressureState,
    pub kernel_critical_state: PressureState,
    pub swapin_mib_per_s: SwapinBands,
    pub swapout_mib_per_s: SwapoutBands,
    pub swap_headroom_gib: SwapHeadroomBands,
    pub decompress_mib_per_s: Option<DecompressBands>,
    pub legacy_static: LegacyStaticConfig,
}

impl Default for MemoryPolicyConfig {
    fn default() -> Self {
        Self {
            kernel_warning_state: PressureState::Elevated,
            kernel_critical_state: PressureState::Critical,
            swapin_mib_per_s: SwapinBands {
                elevated: Band {
                    enter: 4.0,
                    exit: 1.0,
                },
                pressured: Band {
                    enter: 32.0,
                    exit: 8.0,
                },
                critical: Band {
                    enter: 128.0,
                    exit: 32.0,
                },
            },
            swapout_mib_per_s: SwapoutBands {
                elevated: Band {
                    enter: 16.0,
                    exit: 4.0,
                },
                pressured: Band {
                    enter: 96.0,
                    exit: 24.0,
                },
            },
            swap_headroom_gib: SwapHeadroomBands {
                pressured: Band {
                    enter: 16.0,
                    exit: 24.0,
                },
                critical: Band {
                    enter: 6.0,
                    exit: 10.0,
                },
            },
            decompress_mib_per_s: None,
            legacy_static: LegacyStaticConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThermalPolicyConfig {
    pub fair: PressureState,
    pub serious: PressureState,
    pub critical: PressureState,
}

impl Default for ThermalPolicyConfig {
    fn default() -> Self {
        Self {
            fair: PressureState::Elevated,
            serious: PressureState::Pressured,
            critical: PressureState::Critical,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HysteresisDurations {
    pub elevated_ms: u64,
    pub pressured_ms: u64,
    pub critical_ms: u64,
}

impl HysteresisDurations {
    pub const fn for_state(&self, state: PressureState) -> u64 {
        match state {
            PressureState::Normal => 0,
            PressureState::Elevated => self.elevated_ms,
            PressureState::Pressured => self.pressured_ms,
            PressureState::Critical => self.critical_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HysteresisConfig {
    pub escalate_after: HysteresisDurations,
    pub relax_after: HysteresisDurations,
}

impl Default for HysteresisConfig {
    fn default() -> Self {
        Self {
            escalate_after: HysteresisDurations {
                elevated_ms: 3_000,
                pressured_ms: 5_000,
                critical_ms: 0,
            },
            relax_after: HysteresisDurations {
                elevated_ms: 30_000,
                pressured_ms: 60_000,
                critical_ms: 30_000,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StarvationConfig {
    pub max_wait_ms: u64,
    pub trickle_slots: usize,
    pub allow_in_pressured: bool,
}

impl Default for StarvationConfig {
    fn default() -> Self {
        Self {
            max_wait_ms: 10 * 60 * 1_000,
            trickle_slots: 1,
            allow_in_pressured: true,
        }
    }
}

/// Per-pressure-state runtime budget policy.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StateBudgetPolicy {
    pub heavy_slots: usize,
    pub jobserver_fraction: Option<f64>,
    pub jobserver_tokens: Option<usize>,
    pub qos: QosTier,
}

impl StateBudgetPolicy {
    /// Resolve the jobserver token target for this state from `base_tokens`.
    /// Explicit `jobserver_tokens` takes precedence over `jobserver_fraction`.
    pub fn resolve_tokens(&self, base_tokens: usize) -> usize {
        if let Some(tokens) = self.jobserver_tokens {
            tokens.max(1)
        } else if let Some(fraction) = self.jobserver_fraction {
            ((base_tokens as f64 * fraction).floor() as usize).max(1)
        } else {
            base_tokens.max(1)
        }
    }
}

/// Runtime per-state resource budget policy across all four pressure tiers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BudgetPolicyConfig {
    pub normal: StateBudgetPolicy,
    pub elevated: StateBudgetPolicy,
    pub pressured: StateBudgetPolicy,
    pub critical: StateBudgetPolicy,
}

impl BudgetPolicyConfig {
    pub fn for_state(&self, state: PressureState) -> StateBudgetPolicy {
        match state {
            PressureState::Normal => self.normal,
            PressureState::Elevated => self.elevated,
            PressureState::Pressured => self.pressured,
            PressureState::Critical => self.critical,
        }
    }
}

impl Default for BudgetPolicyConfig {
    fn default() -> Self {
        Self {
            normal: StateBudgetPolicy {
                heavy_slots: 2,
                jobserver_fraction: Some(1.0),
                jobserver_tokens: None,
                qos: QosTier::Utility,
            },
            elevated: StateBudgetPolicy {
                heavy_slots: 1,
                jobserver_fraction: Some(0.5),
                jobserver_tokens: None,
                qos: QosTier::Background,
            },
            pressured: StateBudgetPolicy {
                heavy_slots: 0,
                jobserver_fraction: Some(0.34),
                jobserver_tokens: None,
                qos: QosTier::Background,
            },
            critical: StateBudgetPolicy {
                heavy_slots: 0,
                jobserver_fraction: None,
                jobserver_tokens: Some(1),
                qos: QosTier::Background,
            },
        }
    }
}

/// Priority class for queued command admission (`interactive > normal > batch > idle`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PriorityClass {
    Interactive = 0,
    #[default]
    Normal = 1,
    Batch = 2,
    Idle = 3,
}

impl PriorityClass {
    /// Numeric scheduling rank where smaller values have higher priority.
    pub const fn rank(self) -> u8 {
        self as u8
    }
}

impl fmt::Display for PriorityClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interactive => write!(f, "interactive"),
            Self::Normal => write!(f, "normal"),
            Self::Batch => write!(f, "batch"),
            Self::Idle => write!(f, "idle"),
        }
    }
}

impl FromStr for PriorityClass {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "interactive" => Ok(Self::Interactive),
            "normal" | "heavy" => Ok(Self::Normal),
            "batch" => Ok(Self::Batch),
            "idle" => Ok(Self::Idle),
            other => Err(format!(
                "invalid priority class '{other}' (expected interactive, normal, batch, or idle)"
            )),
        }
    }
}

/// Anti-starvation aging configuration for priority-queue selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorityPolicyConfig {
    pub aging_enabled: bool,
    pub aging_interval_ms: u64,
    pub max_aging_promotions: u8,
}

impl Default for PriorityPolicyConfig {
    fn default() -> Self {
        Self {
            aging_enabled: true,
            aging_interval_ms: 120_000,
            max_aging_promotions: 2,
        }
    }
}

/// Configuration for two-role primary + hysteresis-gated backfill scheduling.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BackfillPolicyConfig {
    pub primary_slots: usize,
    pub backfill_slots: usize,
    pub max_cpu_utilization: f64,
    pub cpu_dwell_ms: u64,
    pub min_available_memory_pct: f64,
    pub min_swap_headroom_gib: f64,
}

impl Default for BackfillPolicyConfig {
    fn default() -> Self {
        Self {
            primary_slots: 1,
            backfill_slots: 1,
            max_cpu_utilization: 0.70,
            cpu_dwell_ms: 4_000,
            min_available_memory_pct: 25.0,
            min_swap_headroom_gib: 24.0,
        }
    }
}

/// Structured reason explaining why backfill admission is currently closed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackfillBlockReason {
    Disabled,
    PressureNotNormal { state: PressureState },
    Warmup,
    LowAvailableMemory { available_pct: f64, min_pct: f64 },
    LowSwapHeadroom { headroom_gib: f64, min_gib: f64 },
    HighCpuUtilization { utilization: f64, max: f64 },
    CpuDwellPending { elapsed_ms: u64, required_ms: u64 },
    CpuTelemetryUnavailable,
}

impl fmt::Display for BackfillBlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => write!(f, "backfill disabled"),
            Self::PressureNotNormal { state } => {
                write!(f, "pressure state is {state} (requires normal)")
            }
            Self::Warmup => write!(f, "warming up telemetry"),
            Self::LowAvailableMemory {
                available_pct,
                min_pct,
            } => write!(
                f,
                "available memory {available_pct:.0}% < floor {min_pct:.0}%"
            ),
            Self::LowSwapHeadroom {
                headroom_gib,
                min_gib,
            } => write!(
                f,
                "swap headroom {headroom_gib:.1} GiB < floor {min_gib:.1} GiB"
            ),
            Self::HighCpuUtilization { utilization, max } => write!(
                f,
                "cpu utilization {:.0}% > watermark {:.0}%",
                utilization * 100.0,
                max * 100.0
            ),
            Self::CpuDwellPending {
                elapsed_ms,
                required_ms,
            } => write!(
                f,
                "low cpu dwell {:.1}s / {:.1}s",
                *elapsed_ms as f64 / 1000.0,
                *required_ms as f64 / 1000.0
            ),
            Self::CpuTelemetryUnavailable => write!(f, "cpu utilization telemetry unavailable"),
        }
    }
}

/// Policy configuration for the EWMA hysteresis controller and resource budgeter.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PolicyConfig {
    pub interactive_reserve: usize,
    pub budget: BudgetPolicyConfig,
    pub sampling: SamplingConfig,
    pub memory: MemoryPolicyConfig,
    pub thermal: ThermalPolicyConfig,
    pub hysteresis: HysteresisConfig,
    pub starvation: StarvationConfig,
    pub priority: PriorityPolicyConfig,
    pub backfill: BackfillPolicyConfig,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            interactive_reserve: 2,
            budget: BudgetPolicyConfig::default(),
            sampling: SamplingConfig::default(),
            memory: MemoryPolicyConfig::default(),
            thermal: ThermalPolicyConfig::default(),
            hysteresis: HysteresisConfig::default(),
            starvation: StarvationConfig::default(),
            priority: PriorityPolicyConfig::default(),
            backfill: BackfillPolicyConfig::default(),
        }
    }
}

/// Previous monotonic counter readings for computing page-delta rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterSnapshot {
    pub timestamp_ms: u64,
    pub swapins: u64,
    pub swapouts: u64,
    pub decompressions: u64,
    pub compressions: u64,
    pub pageins: u64,
}

impl CounterSnapshot {
    fn from_telemetry(snap: &TelemetrySnapshot) -> Self {
        Self {
            timestamp_ms: snap.timestamp_ms,
            swapins: snap.swapins,
            swapouts: snap.swapouts,
            decompressions: snap.decompressions,
            compressions: snap.compressions,
            pageins: snap.pageins,
        }
    }
}

/// Exponentially weighted moving averages of VM paging rates (in MiB/s).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RateEwma {
    pub swapin_mib_per_s: f64,
    pub swapout_mib_per_s: f64,
    pub decompress_mib_per_s: f64,
    pub compress_mib_per_s: f64,
    pub pagein_mib_per_s: f64,
    pub seeded: bool,
}

impl RateEwma {
    fn update_rate(
        prev_ewma: f64,
        prev_count: u64,
        curr_count: u64,
        page_size: u64,
        dt_s: f64,
        alpha: f64,
        seeded: bool,
    ) -> f64 {
        if curr_count < prev_count {
            // Counter regression (e.g. wrap or reboot): yield 0 and reseed.
            return 0.0;
        }
        let delta_pages = curr_count - prev_count;
        let inst_mib_per_s = (delta_pages as f64 * page_size as f64) / MIB / dt_s;
        if !seeded {
            inst_mib_per_s
        } else {
            prev_ewma + alpha * (inst_mib_per_s - prev_ewma)
        }
    }

    pub fn update(
        &self,
        prev: &CounterSnapshot,
        snap: &TelemetrySnapshot,
        rate_window_ms: u64,
    ) -> Self {
        let dt_ms = snap.timestamp_ms.saturating_sub(prev.timestamp_ms);
        if dt_ms == 0 {
            return *self;
        }
        let dt_s = dt_ms as f64 / 1000.0;
        let tau_s = rate_window_ms as f64 / 1000.0;
        let alpha = if tau_s <= 0.0 {
            1.0
        } else {
            1.0 - (-dt_s / tau_s).exp()
        };
        let page_size = snap.page_size_bytes.max(4096);

        Self {
            swapin_mib_per_s: Self::update_rate(
                self.swapin_mib_per_s,
                prev.swapins,
                snap.swapins,
                page_size,
                dt_s,
                alpha,
                self.seeded,
            ),
            swapout_mib_per_s: Self::update_rate(
                self.swapout_mib_per_s,
                prev.swapouts,
                snap.swapouts,
                page_size,
                dt_s,
                alpha,
                self.seeded,
            ),
            decompress_mib_per_s: Self::update_rate(
                self.decompress_mib_per_s,
                prev.decompressions,
                snap.decompressions,
                page_size,
                dt_s,
                alpha,
                self.seeded,
            ),
            compress_mib_per_s: Self::update_rate(
                self.compress_mib_per_s,
                prev.compressions,
                snap.compressions,
                page_size,
                dt_s,
                alpha,
                self.seeded,
            ),
            pagein_mib_per_s: Self::update_rate(
                self.pagein_mib_per_s,
                prev.pageins,
                snap.pageins,
                page_size,
                dt_s,
                alpha,
                self.seeded,
            ),
            seeded: true,
        }
    }
}

/// Per-signal latched Schmitt-trigger levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalLevels {
    pub kernel: PressureState,
    pub thermal: PressureState,
    pub swapin: PressureState,
    pub swapout: PressureState,
    pub swap_headroom: PressureState,
    pub decompress: PressureState,
    pub legacy_static: PressureState,
}

impl Default for SignalLevels {
    fn default() -> Self {
        Self {
            kernel: PressureState::Normal,
            thermal: PressureState::Normal,
            swapin: PressureState::Normal,
            swapout: PressureState::Normal,
            swap_headroom: PressureState::Normal,
            decompress: PressureState::Normal,
            legacy_static: PressureState::Normal,
        }
    }
}

impl SignalLevels {
    pub fn raw_max(&self) -> PressureState {
        self.kernel
            .max(self.thermal)
            .max(self.swapin)
            .max(self.swapout)
            .max(self.swap_headroom)
            .max(self.decompress)
            .max(self.legacy_static)
    }
}

/// Structured telemetry signals exposed in `status.json` v2 under `pressure.signals`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PressureSignals {
    pub raw_state: PressureState,
    pub swapin_mib_per_s: f64,
    pub swapout_mib_per_s: f64,
    pub decompress_mib_per_s: f64,
    pub swap_headroom_gib: Option<f64>,
    pub available_memory_pct: Option<f64>,
    #[serde(default)]
    pub cpu_utilization: Option<f64>,
    pub warmed_up: bool,
    pub exit_condition: Option<String>,
}

/// Pending dwell timer state for escalation or relaxation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PendingTransition {
    None,
    Escalate {
        target: PressureState,
        since_ms: u64,
    },
    Relax {
        since_ms: u64,
    },
}

/// Stateful EWMA + hysteresis pressure controller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControllerState {
    pub state: PressureState,
    pub since_ms: u64,
    pub started_at_ms: u64,
    pub last_sample_ms: u64,
    pub raw_since_ms: Option<u64>,
    pub signal_levels: SignalLevels,
    pub ewma: RateEwma,
    pub last_counters: Option<CounterSnapshot>,
    pub last_load_avg_1m: f64,
    pub last_cpu_utilization: Option<f64>,
    pub cpu_low_since_ms: Option<u64>,
    pub last_headroom_gib: Option<f64>,
    pub last_available_pct: Option<f64>,
    pending: PendingTransition,
}

impl ControllerState {
    /// Initialize controller state from the first telemetry snapshot.
    pub fn new(snap: &TelemetrySnapshot, topology: &HardwareTopology, cfg: &PolicyConfig) -> Self {
        let mut init = Self {
            state: PressureState::Normal,
            since_ms: snap.timestamp_ms,
            started_at_ms: snap.timestamp_ms,
            last_sample_ms: snap.timestamp_ms,
            raw_since_ms: None,
            signal_levels: SignalLevels::default(),
            ewma: RateEwma::default(),
            last_counters: None,
            last_load_avg_1m: snap.load_avg_1m,
            last_cpu_utilization: snap.cpu_utilization,
            cpu_low_since_ms: None,
            last_headroom_gib: snap.swap_headroom_gib(),
            last_available_pct: snap.available_memory_pct(topology.total_memory_bytes),
            pending: PendingTransition::None,
        };
        init = step(&init, snap, topology, cfg);
        init
    }

    /// Evaluate whether the hysteresis-gated backfill admission criteria are satisfied.
    pub fn backfill_eligible(&self, cfg: &PolicyConfig) -> Result<(), BackfillBlockReason> {
        if cfg.backfill.backfill_slots == 0 {
            return Err(BackfillBlockReason::Disabled);
        }
        if self.state != PressureState::Normal {
            return Err(BackfillBlockReason::PressureNotNormal { state: self.state });
        }
        if !self.is_warmed_up(cfg) {
            return Err(BackfillBlockReason::Warmup);
        }
        if let Some(avail) = self.last_available_pct {
            if avail < cfg.backfill.min_available_memory_pct {
                return Err(BackfillBlockReason::LowAvailableMemory {
                    available_pct: avail,
                    min_pct: cfg.backfill.min_available_memory_pct,
                });
            }
        }
        if let Some(headroom) = self.last_headroom_gib {
            if headroom < cfg.backfill.min_swap_headroom_gib {
                return Err(BackfillBlockReason::LowSwapHeadroom {
                    headroom_gib: headroom,
                    min_gib: cfg.backfill.min_swap_headroom_gib,
                });
            }
        }
        if cfg.backfill.cpu_dwell_ms == 0 {
            if let Some(util) = self.last_cpu_utilization {
                if util > cfg.backfill.max_cpu_utilization {
                    return Err(BackfillBlockReason::HighCpuUtilization {
                        utilization: util,
                        max: cfg.backfill.max_cpu_utilization,
                    });
                }
            }
            return Ok(());
        }
        match (self.last_cpu_utilization, self.cpu_low_since_ms) {
            (Some(util), Some(since)) if util <= cfg.backfill.max_cpu_utilization => {
                let elapsed = self.last_sample_ms.saturating_sub(since);
                if elapsed >= cfg.backfill.cpu_dwell_ms {
                    Ok(())
                } else {
                    Err(BackfillBlockReason::CpuDwellPending {
                        elapsed_ms: elapsed,
                        required_ms: cfg.backfill.cpu_dwell_ms,
                    })
                }
            }
            (Some(util), _) => Err(BackfillBlockReason::HighCpuUtilization {
                utilization: util,
                max: cfg.backfill.max_cpu_utilization,
            }),
            (None, _) => Err(BackfillBlockReason::CpuTelemetryUnavailable),
        }
    }

    pub fn warmup_remaining_ms(&self, cfg: &PolicyConfig) -> u64 {
        let elapsed = self.last_sample_ms.saturating_sub(self.started_at_ms);
        cfg.sampling.warmup_ms.saturating_sub(elapsed)
    }

    pub fn is_warmed_up(&self, cfg: &PolicyConfig) -> bool {
        self.warmup_remaining_ms(cfg) == 0
    }

    /// Human-readable active reasons contributing to the current or raw pressure state.
    pub fn reasons(&self, cfg: &PolicyConfig) -> Vec<String> {
        let mut out = Vec::new();
        if self.signal_levels.kernel > PressureState::Normal {
            let label = match self.signal_levels.kernel {
                PressureState::Critical => "critical",
                _ => "warning",
            };
            out.push(format!("kernel memory pressure {label}"));
        }
        if self.signal_levels.swapin > PressureState::Normal {
            let thresh = match self.signal_levels.swapin {
                PressureState::Critical => cfg.memory.swapin_mib_per_s.critical.enter,
                PressureState::Pressured => cfg.memory.swapin_mib_per_s.pressured.enter,
                _ => cfg.memory.swapin_mib_per_s.elevated.enter,
            };
            out.push(format!(
                "swap-in {:.1} MiB/s >= {:.0}",
                self.ewma.swapin_mib_per_s, thresh
            ));
        }
        if self.signal_levels.swapout > PressureState::Normal {
            let thresh = match self.signal_levels.swapout {
                PressureState::Pressured | PressureState::Critical => {
                    cfg.memory.swapout_mib_per_s.pressured.enter
                }
                _ => cfg.memory.swapout_mib_per_s.elevated.enter,
            };
            out.push(format!(
                "swap-out {:.1} MiB/s >= {:.0}",
                self.ewma.swapout_mib_per_s, thresh
            ));
        }
        if self.signal_levels.swap_headroom > PressureState::Normal {
            if let Some(h) = self.last_headroom_gib {
                let thresh = match self.signal_levels.swap_headroom {
                    PressureState::Critical => cfg.memory.swap_headroom_gib.critical.enter,
                    _ => cfg.memory.swap_headroom_gib.pressured.enter,
                };
                out.push(format!("swap headroom {h:.1} GiB < {thresh:.0}"));
            }
        }
        if self.signal_levels.thermal > PressureState::Normal {
            out.push(format!("thermal state {}", self.signal_levels.thermal));
        }
        if self.signal_levels.decompress > PressureState::Normal {
            out.push(format!(
                "decompress {:.1} MiB/s",
                self.ewma.decompress_mib_per_s
            ));
        }
        if self.signal_levels.legacy_static > PressureState::Normal {
            out.push("legacy static threshold".to_string());
        }
        out
    }

    /// Human-readable condition explaining what must happen for the controller to relax one step.
    pub fn exit_condition(&self, cfg: &PolicyConfig) -> Option<String> {
        if self.state == PressureState::Normal {
            return None;
        }
        let relax_secs = cfg.hysteresis.relax_after.for_state(self.state) / 1000;
        let next_state = self.state.relax_one_step();

        if self.signal_levels.swapin >= self.state {
            let exit = match self.state {
                PressureState::Critical => cfg.memory.swapin_mib_per_s.critical.exit,
                PressureState::Pressured => cfg.memory.swapin_mib_per_s.pressured.exit,
                PressureState::Elevated => cfg.memory.swapin_mib_per_s.elevated.exit,
                PressureState::Normal => 0.0,
            };
            return Some(format!(
                "relaxes to {next_state} after swap-in < {exit:.0} MiB/s for {relax_secs}s"
            ));
        }
        if self.signal_levels.swapout >= self.state {
            let exit = match self.state {
                PressureState::Pressured | PressureState::Critical => {
                    cfg.memory.swapout_mib_per_s.pressured.exit
                }
                _ => cfg.memory.swapout_mib_per_s.elevated.exit,
            };
            return Some(format!(
                "relaxes to {next_state} after swap-out < {exit:.0} MiB/s for {relax_secs}s"
            ));
        }
        if self.signal_levels.swap_headroom >= self.state {
            let exit = match self.state {
                PressureState::Critical => cfg.memory.swap_headroom_gib.critical.exit,
                _ => cfg.memory.swap_headroom_gib.pressured.exit,
            };
            return Some(format!(
                "relaxes to {next_state} after headroom >= {exit:.0} GiB for {relax_secs}s"
            ));
        }
        Some(format!(
            "relaxes to {next_state} after pressure clears for {relax_secs}s"
        ))
    }

    pub fn signals(&self, cfg: &PolicyConfig) -> PressureSignals {
        PressureSignals {
            raw_state: self.signal_levels.raw_max(),
            swapin_mib_per_s: self.ewma.swapin_mib_per_s,
            swapout_mib_per_s: self.ewma.swapout_mib_per_s,
            decompress_mib_per_s: self.ewma.decompress_mib_per_s,
            swap_headroom_gib: self.last_headroom_gib,
            available_memory_pct: self.last_available_pct,
            cpu_utilization: self.last_cpu_utilization,
            warmed_up: self.is_warmed_up(cfg),
            exit_condition: self.exit_condition(cfg),
        }
    }
}

fn eval_upper_three_band(prev: PressureState, value: f64, bands: &SwapinBands) -> PressureState {
    // Check enter thresholds from highest to lowest.
    let entered = if value >= bands.critical.enter {
        PressureState::Critical
    } else if value >= bands.pressured.enter {
        PressureState::Pressured
    } else if value >= bands.elevated.enter {
        PressureState::Elevated
    } else {
        PressureState::Normal
    };

    // Check retained level via exit thresholds.
    let retained = match prev {
        PressureState::Critical => {
            if value >= bands.critical.exit {
                PressureState::Critical
            } else if value >= bands.pressured.exit {
                PressureState::Pressured
            } else if value >= bands.elevated.exit {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Pressured => {
            if value >= bands.pressured.exit {
                PressureState::Pressured
            } else if value >= bands.elevated.exit {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Elevated => {
            if value >= bands.elevated.exit {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Normal => PressureState::Normal,
    };

    entered.max(retained)
}

fn eval_upper_two_band(prev: PressureState, value: f64, bands: &SwapoutBands) -> PressureState {
    let entered = if value >= bands.pressured.enter {
        PressureState::Pressured
    } else if value >= bands.elevated.enter {
        PressureState::Elevated
    } else {
        PressureState::Normal
    };

    let retained = match prev {
        PressureState::Critical | PressureState::Pressured => {
            if value >= bands.pressured.exit {
                PressureState::Pressured
            } else if value >= bands.elevated.exit {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Elevated => {
            if value >= bands.elevated.exit {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Normal => PressureState::Normal,
    };

    entered.max(retained)
}

fn eval_headroom_band(
    prev: PressureState,
    headroom_gib: Option<f64>,
    bands: &SwapHeadroomBands,
) -> PressureState {
    let Some(h) = headroom_gib else {
        return PressureState::Normal;
    };

    let entered = if h < bands.critical.enter {
        PressureState::Critical
    } else if h < bands.pressured.enter {
        PressureState::Pressured
    } else {
        PressureState::Normal
    };

    let retained = match prev {
        PressureState::Critical => {
            if h < bands.critical.exit {
                PressureState::Critical
            } else if h < bands.pressured.exit {
                PressureState::Pressured
            } else {
                PressureState::Normal
            }
        }
        PressureState::Pressured => {
            if h < bands.pressured.exit {
                PressureState::Pressured
            } else {
                PressureState::Normal
            }
        }
        PressureState::Elevated | PressureState::Normal => PressureState::Normal,
    };

    entered.max(retained)
}

fn eval_decompress_band(
    prev: PressureState,
    value: f64,
    bands: Option<&DecompressBands>,
) -> PressureState {
    let Some(b) = bands else {
        return PressureState::Normal;
    };
    let entered = if b.critical.is_some_and(|c| value >= c.enter) {
        PressureState::Critical
    } else if b.pressured.is_some_and(|p| value >= p.enter) {
        PressureState::Pressured
    } else if b.elevated.is_some_and(|e| value >= e.enter) {
        PressureState::Elevated
    } else {
        PressureState::Normal
    };

    let retained = match prev {
        PressureState::Critical => {
            if b.critical.is_some_and(|c| value >= c.exit) {
                PressureState::Critical
            } else if b.pressured.is_some_and(|p| value >= p.exit) {
                PressureState::Pressured
            } else if b.elevated.is_some_and(|e| value >= e.exit) {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Pressured => {
            if b.pressured.is_some_and(|p| value >= p.exit) {
                PressureState::Pressured
            } else if b.elevated.is_some_and(|e| value >= e.exit) {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Elevated => {
            if b.elevated.is_some_and(|e| value >= e.exit) {
                PressureState::Elevated
            } else {
                PressureState::Normal
            }
        }
        PressureState::Normal => PressureState::Normal,
    };

    entered.max(retained)
}

fn eval_legacy_static(
    snap: &TelemetrySnapshot,
    topology: &HardwareTopology,
    legacy: &LegacyStaticConfig,
) -> PressureState {
    let mut level = PressureState::Normal;
    if let Some(comp) = legacy.compressor_ratio {
        let ratio = snap.compressor_ratio(topology.total_memory_bytes);
        if ratio >= comp.pressured {
            level = level.max(PressureState::Pressured);
        } else if ratio >= comp.elevated {
            level = level.max(PressureState::Elevated);
        }
    }
    if let Some(swap) = legacy.swap_used_gib {
        let swap_gib = snap.swap_used_bytes as f64 / GIB;
        if swap_gib >= swap.pressured {
            level = level.max(PressureState::Pressured);
        } else if swap_gib >= swap.elevated {
            level = level.max(PressureState::Elevated);
        }
    }
    level
}

/// Pure controller step: updates EWMA rates, evaluates per-signal Schmitt triggers,
/// and applies escalation/relaxation hysteresis dwell timers.
pub fn step(
    prev: &ControllerState,
    snap: &TelemetrySnapshot,
    topology: &HardwareTopology,
    cfg: &PolicyConfig,
) -> ControllerState {
    let now = snap.timestamp_ms;
    let ewma = match prev.last_counters {
        Some(ref counters) => prev
            .ewma
            .update(counters, snap, cfg.sampling.rate_window_ms),
        None => prev.ewma,
    };

    let kernel = match snap.memory_pressure {
        MemoryPressure::Normal => PressureState::Normal,
        MemoryPressure::Warning => cfg.memory.kernel_warning_state,
        MemoryPressure::Critical => cfg.memory.kernel_critical_state,
    };

    let thermal = match snap.thermal_state {
        ThermalState::Nominal => PressureState::Normal,
        ThermalState::Fair => cfg.thermal.fair,
        ThermalState::Serious => cfg.thermal.serious,
        ThermalState::Critical => cfg.thermal.critical,
    };

    let swapin = eval_upper_three_band(
        prev.signal_levels.swapin,
        ewma.swapin_mib_per_s,
        &cfg.memory.swapin_mib_per_s,
    );
    let swapout = eval_upper_two_band(
        prev.signal_levels.swapout,
        ewma.swapout_mib_per_s,
        &cfg.memory.swapout_mib_per_s,
    );
    let headroom_gib = snap.swap_headroom_gib();
    let swap_headroom = eval_headroom_band(
        prev.signal_levels.swap_headroom,
        headroom_gib,
        &cfg.memory.swap_headroom_gib,
    );
    let decompress = eval_decompress_band(
        prev.signal_levels.decompress,
        ewma.decompress_mib_per_s,
        cfg.memory.decompress_mib_per_s.as_ref(),
    );
    let legacy_static = eval_legacy_static(snap, topology, &cfg.memory.legacy_static);

    let signal_levels = SignalLevels {
        kernel,
        thermal,
        swapin,
        swapout,
        swap_headroom,
        decompress,
        legacy_static,
    };
    let raw = signal_levels.raw_max();

    let (state, since_ms, pending, raw_since_ms) = if raw > prev.state {
        let escalate_since = match prev.pending {
            PendingTransition::Escalate { target, since_ms } if raw >= target => since_ms,
            _ => now,
        };
        let required_ms = cfg.hysteresis.escalate_after.for_state(raw);
        if now.saturating_sub(escalate_since) >= required_ms {
            (raw, now, PendingTransition::None, None)
        } else {
            (
                prev.state,
                prev.since_ms,
                PendingTransition::Escalate {
                    target: raw,
                    since_ms: escalate_since,
                },
                Some(escalate_since),
            )
        }
    } else if raw < prev.state {
        let relax_since = match prev.pending {
            PendingTransition::Relax { since_ms } => since_ms,
            _ => now,
        };
        let required_ms = cfg.hysteresis.relax_after.for_state(prev.state);
        if now.saturating_sub(relax_since) >= required_ms {
            let next_state = prev.state.relax_one_step();
            if raw < next_state {
                (
                    next_state,
                    now,
                    PendingTransition::Relax { since_ms: now },
                    Some(now),
                )
            } else {
                (next_state, now, PendingTransition::None, None)
            }
        } else {
            (
                prev.state,
                prev.since_ms,
                PendingTransition::Relax {
                    since_ms: relax_since,
                },
                Some(relax_since),
            )
        }
    } else {
        (prev.state, prev.since_ms, PendingTransition::None, None)
    };

    let cpu_low_since_ms = if state == PressureState::Normal
        && snap
            .cpu_utilization
            .is_some_and(|u| u <= cfg.backfill.max_cpu_utilization)
    {
        prev.cpu_low_since_ms.or(Some(now))
    } else {
        None
    };

    ControllerState {
        state,
        since_ms,
        started_at_ms: prev.started_at_ms,
        last_sample_ms: now,
        raw_since_ms,
        signal_levels,
        ewma,
        last_counters: Some(CounterSnapshot::from_telemetry(snap)),
        last_load_avg_1m: snap.load_avg_1m,
        last_cpu_utilization: snap.cpu_utilization,
        cpu_low_since_ms,
        last_headroom_gib: headroom_gib,
        last_available_pct: snap.available_memory_pct(topology.total_memory_bytes),
        pending,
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
    Warmup {
        remaining_ms: u64,
    },
    PressureHold {
        state: PressureState,
        detail: String,
    },
    SupervisorHold,
}

impl fmt::Display for AdmissionBlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Warmup { remaining_ms } => {
                let secs = (*remaining_ms as f64 / 1000.0).ceil() as u64;
                write!(f, "warming up rate telemetry ({secs}s remaining)")
            }
            Self::PressureHold { state, detail } => {
                if detail.is_empty() {
                    write!(f, "pressure state {state}")
                } else {
                    write!(f, "{detail}")
                }
            }
            Self::SupervisorHold => write!(f, "held by supervisor cap override (0 slots)"),
        }
    }
}

/// Pure resource budget derived from topology, controller state, policy, and supervisor overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBudget {
    pub heavy_slot_limit: usize,
    pub primary_slot_limit: usize,
    pub backfill_slot_limit: usize,
    pub jobserver_token_target: usize,
    pub primary_fifo_tokens: usize,
    pub backfill_fifo_tokens: usize,
    pub recommended_qos: QosTier,
    pub admission_block_reason: Option<AdmissionBlockReason>,
    pub backfill_block_reason: Option<String>,
}

/// Pure function computing the current resource budget from controller state and policy.
pub fn compute_budget(
    topology: &HardwareTopology,
    controller: &ControllerState,
    policy: &PolicyConfig,
    cap_override: &CapOverride,
    active_holders: usize,
    queue_head_wait_ms: Option<u64>,
) -> ResourceBudget {
    let base_tokens = topology
        .total_cores()
        .saturating_sub(policy.interactive_reserve)
        .max(1);

    let warmup_remaining = controller.warmup_remaining_ms(policy);
    let state_budget = policy.budget.for_state(controller.state);
    let pressure_tokens = state_budget.resolve_tokens(base_tokens);
    let state_qos = state_budget.qos;

    let (mut pressure_heavy_slots, mut block_reason) = if warmup_remaining > 0 {
        (
            0,
            Some(AdmissionBlockReason::Warmup {
                remaining_ms: warmup_remaining,
            }),
        )
    } else if state_budget.heavy_slots == 0 && controller.state != PressureState::Normal {
        let detail = format_pressure_detail(controller, policy);
        (
            0,
            Some(AdmissionBlockReason::PressureHold {
                state: controller.state,
                detail,
            }),
        )
    } else {
        (state_budget.heavy_slots, None)
    };

    // Starvation trickle: allow 1 slot in Pressured when 0 active holders and queue head waited >= max_wait.
    // Never trickles in Critical or during warmup.
    if warmup_remaining == 0
        && controller.state == PressureState::Pressured
        && policy.starvation.allow_in_pressured
        && active_holders == 0
        && queue_head_wait_ms.is_some_and(|w| w >= policy.starvation.max_wait_ms)
    {
        pressure_heavy_slots = policy.starvation.trickle_slots.max(1);
        block_reason = None;
    }

    // Apply supervisor override: never weakens a safety hold, can tighten ceiling.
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
                override_slots.min(pressure_heavy_slots)
            }
        }
        None => pressure_heavy_slots,
    };

    let jobserver_token_target = match cap_override.jobserver_tokens {
        Some(override_tokens) => override_tokens.max(1).min(pressure_tokens),
        None => pressure_tokens,
    };

    let recommended_qos = state_qos;

    let primary_slot_limit = if heavy_slot_limit == 0 {
        0
    } else if controller.state == PressureState::Normal {
        policy.backfill.primary_slots.min(heavy_slot_limit).max(1)
    } else {
        heavy_slot_limit
    };

    let backfill_capacity = heavy_slot_limit.saturating_sub(primary_slot_limit);
    let (backfill_slot_limit, backfill_block_reason) =
        if backfill_capacity == 0 || policy.backfill.backfill_slots == 0 {
            (0, None)
        } else {
            match controller.backfill_eligible(policy) {
                Ok(()) => (policy.backfill.backfill_slots.min(backfill_capacity), None),
                Err(reason) => (0, Some(reason.to_string())),
            }
        };

    let primary_fifo_tokens = jobserver_token_target.saturating_sub(1).max(1);
    let backfill_fifo_tokens = if controller.state == PressureState::Normal {
        let e_base = topology.efficiency_cores.saturating_sub(1).max(1);
        match cap_override.jobserver_tokens {
            Some(override_tokens) => override_tokens.saturating_sub(1).max(1).min(e_base),
            None => e_base,
        }
    } else {
        1
    };

    ResourceBudget {
        heavy_slot_limit,
        primary_slot_limit,
        backfill_slot_limit,
        jobserver_token_target,
        primary_fifo_tokens,
        backfill_fifo_tokens,
        recommended_qos,
        admission_block_reason: block_reason,
        backfill_block_reason,
    }
}

fn format_pressure_detail(controller: &ControllerState, cfg: &PolicyConfig) -> String {
    let reasons = controller.reasons(cfg);
    let reason_part = if reasons.is_empty() {
        format!("pressure state {}", controller.state)
    } else {
        reasons.join(", ")
    };
    match controller.exit_condition(cfg) {
        Some(exit) => format!("{reason_part}; {exit}"),
        None => reason_part,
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
    #[serde(default)]
    pub role: SlotRole,
    #[serde(default)]
    pub priority_class: PriorityClass,
    #[serde(default)]
    pub task_epoch_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fifo_path: Option<String>,
}

/// A queued command admission request ordered by priority class, task epoch, enqueue time, and ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedRequest {
    pub id: u64,
    pub pid: u32,
    pub command: String,
    pub enqueued_at_ms: u64,
    #[serde(default)]
    pub priority_class: PriorityClass,
    #[serde(default)]
    pub task_epoch_ms: u64,
    #[serde(default = "default_true")]
    pub allow_backfill: bool,
}

/// Effective priority rank after applying configurable anti-starvation aging.
pub fn effective_priority_rank(
    req: &QueuedRequest,
    now_ms: u64,
    policy: &PriorityPolicyConfig,
) -> u8 {
    let base_rank = req.priority_class.rank();
    if !policy.aging_enabled || policy.aging_interval_ms == 0 || policy.max_aging_promotions == 0 {
        return base_rank;
    }
    let wait_ms = now_ms.saturating_sub(req.enqueued_at_ms);
    let promotions =
        (wait_ms / policy.aging_interval_ms).min(u64::from(policy.max_aging_promotions)) as u8;
    base_rank.saturating_sub(promotions)
}

/// Deterministic priority queue sort key: `(effective_class_rank, task_epoch_ms, enqueued_at_ms, id)`.
pub fn queue_sort_key(
    req: &QueuedRequest,
    now_ms: u64,
    policy: &PriorityPolicyConfig,
) -> (u8, u64, u64, u64) {
    (
        effective_priority_rank(req, now_ms, policy),
        req.task_epoch_ms,
        req.enqueued_at_ms,
        req.id,
    )
}

/// Outbound events produced by pure state transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateEvent {
    Grant {
        id: u64,
        role: SlotRole,
        qos: QosTier,
        active_slots: usize,
        slot_limit: usize,
        fifo_tokens: usize,
    },
    Promote {
        id: u64,
        pid: u32,
        child_pid: Option<u32>,
        qos: QosTier,
        fifo_tokens: usize,
    },
    NotifyQueued {
        id: u64,
        position: usize,
        active_slots: usize,
        slot_limit: usize,
        reason: String,
    },
}

/// Admission class for `resource-gate run`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionClass {
    #[default]
    Heavy,
    Idle,
}

impl fmt::Display for AdmissionClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Heavy => write!(f, "heavy"),
            Self::Idle => write!(f, "idle"),
        }
    }
}

/// Criteria for evaluating an `--class idle` admission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleAdmissionRequest {
    pub min_human_idle_ms: u64,
    pub require_ac: bool,
    pub headless_is_idle: bool,
}

/// Structured denial reason for an idle-class admission request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IdleDenialReason {
    PressureNotNormal {
        state: PressureState,
    },
    AdmissionHeld {
        reason: String,
    },
    HeavySlotsActive {
        active_heavy_slots: usize,
    },
    IdleLeaseActive {
        holder_pid: u32,
        holder_command: String,
    },
    HumanNotIdle {
        observed_ms: u64,
        required_ms: u64,
    },
    NoInteractiveSession,
    IdleTelemetryUnavailable,
    NotOnAcPower {
        power_source: PowerSource,
    },
}

impl fmt::Display for IdleDenialReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PressureNotNormal { state } => {
                write!(f, "pressure state is {state} (requires normal)")
            }
            Self::AdmissionHeld { reason } => write!(f, "admission held: {reason}"),
            Self::HeavySlotsActive { active_heavy_slots } => {
                write!(f, "{active_heavy_slots} heavy slot(s) active")
            }
            Self::IdleLeaseActive {
                holder_pid,
                holder_command,
            } => write!(
                f,
                "idle lease already held by pid {holder_pid} ({holder_command})"
            ),
            Self::HumanNotIdle {
                observed_ms,
                required_ms,
            } => write!(
                f,
                "human idle {}s < required {}s",
                observed_ms / 1000,
                required_ms / 1000
            ),
            Self::NoInteractiveSession => {
                write!(f, "no interactive session (--headless-is-idle=false)")
            }
            Self::IdleTelemetryUnavailable => write!(f, "human-idle telemetry unavailable"),
            Self::NotOnAcPower { power_source } => {
                write!(f, "power source is {power_source} (requires ac)")
            }
        }
    }
}

/// Pure admission predicate for `--class idle --try`.
/// Admits only when pressure is `Normal`, no admission hold is active,
/// `active_heavy_slots == 0`, no other idle lease is active, human idle meets
/// `min_human_idle_ms` (or headless fallback applies), and AC power holds if required.
pub fn evaluate_idle_admission(
    pressure_state: PressureState,
    admission_block_reason: Option<&AdmissionBlockReason>,
    active_heavy_slots: usize,
    active_idle_holder: Option<&Holder>,
    idle_telemetry: &IdleTelemetrySnapshot,
    req: &IdleAdmissionRequest,
) -> Result<(), IdleDenialReason> {
    if pressure_state != PressureState::Normal {
        return Err(IdleDenialReason::PressureNotNormal {
            state: pressure_state,
        });
    }
    if let Some(reason) = admission_block_reason {
        return Err(IdleDenialReason::AdmissionHeld {
            reason: reason.to_string(),
        });
    }
    if active_heavy_slots > 0 {
        return Err(IdleDenialReason::HeavySlotsActive { active_heavy_slots });
    }
    if let Some(holder) = active_idle_holder {
        return Err(IdleDenialReason::IdleLeaseActive {
            holder_pid: holder.pid,
            holder_command: holder.command.clone(),
        });
    }
    match idle_telemetry.human_idle {
        HumanIdleReading::Idle { duration_ms } => {
            if duration_ms < req.min_human_idle_ms {
                return Err(IdleDenialReason::HumanNotIdle {
                    observed_ms: duration_ms,
                    required_ms: req.min_human_idle_ms,
                });
            }
        }
        HumanIdleReading::NoSession => {
            if !req.headless_is_idle {
                return Err(IdleDenialReason::NoInteractiveSession);
            }
        }
        HumanIdleReading::Unavailable => {
            if req.min_human_idle_ms > 0 {
                return Err(IdleDenialReason::IdleTelemetryUnavailable);
            }
        }
    }
    if req.require_ac && idle_telemetry.power_source != PowerSource::Ac {
        return Err(IdleDenialReason::NotOnAcPower {
            power_source: idle_telemetry.power_source,
        });
    }
    Ok(())
}

/// Immutable priority-queued admission state and single-flight idle-class lease.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateState {
    pub active_holders: Vec<Holder>,
    pub queue: Vec<QueuedRequest>,
    pub cap_override: CapOverride,
    pub active_idle_holder: Option<Holder>,
}

impl GateState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn queue_head_wait_ms(&self, now_ms: u64) -> Option<u64> {
        self.queue
            .iter()
            .map(|req| now_ms.saturating_sub(req.enqueued_at_ms))
            .max()
    }

    /// Pure transition: enqueue a new client request using default priority aging policy.
    pub fn enqueue(&self, req: QueuedRequest, budget: &ResourceBudget) -> (Self, Vec<GateEvent>) {
        let now_ms = req.enqueued_at_ms;
        self.enqueue_with_priority(req, budget, now_ms, &PriorityPolicyConfig::default())
    }

    /// Pure transition: enqueue a new client request and admit immediately if capacity allows.
    pub fn enqueue_with_priority(
        &self,
        req: QueuedRequest,
        budget: &ResourceBudget,
        now_ms: u64,
        priority: &PriorityPolicyConfig,
    ) -> (Self, Vec<GateEvent>) {
        let req_id = req.id;
        let mut next = self.clone();
        next.queue.push(req);
        let (admitted_state, mut events) = next.drain_admissible(budget, now_ms, priority);

        if let Some(pos) = admitted_state.queue.iter().position(|q| q.id == req_id) {
            let already_notified = events
                .iter()
                .any(|e| matches!(e, GateEvent::NotifyQueued { id, .. } if *id == req_id));
            if !already_notified {
                events.push(GateEvent::NotifyQueued {
                    id: req_id,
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

        (admitted_state, events)
    }

    /// Pure transition: non-blockingly evaluate and acquire the single-flight idle-class lease.
    pub fn try_acquire_idle(
        &self,
        req: QueuedRequest,
        pressure_state: PressureState,
        budget: &ResourceBudget,
        idle_telemetry: &IdleTelemetrySnapshot,
        idle_req: &IdleAdmissionRequest,
    ) -> (Self, Result<GateEvent, IdleDenialReason>) {
        if let Err(denial) = evaluate_idle_admission(
            pressure_state,
            budget.admission_block_reason.as_ref(),
            self.active_holders.len(),
            self.active_idle_holder.as_ref(),
            idle_telemetry,
            idle_req,
        ) {
            return (self.clone(), Err(denial));
        }

        let mut next = self.clone();
        next.active_idle_holder = Some(Holder {
            id: req.id,
            pid: req.pid,
            command: req.command,
            acquired_at_ms: req.enqueued_at_ms,
            qos: QosTier::Background,
            role: SlotRole::Idle,
            priority_class: PriorityClass::Idle,
            task_epoch_ms: req.task_epoch_ms,
            child_pid: None,
            fifo_path: None,
        });
        let event = GateEvent::Grant {
            id: req.id,
            role: SlotRole::Idle,
            qos: QosTier::Background,
            active_slots: 1,
            slot_limit: 1,
            fifo_tokens: 1,
        };
        (next, Ok(event))
    }

    /// Pure transition: release a client using default priority aging policy.
    pub fn release(&self, id: u64, budget: &ResourceBudget) -> (Self, Vec<GateEvent>) {
        let now_ms = self
            .queue
            .iter()
            .map(|q| q.enqueued_at_ms)
            .max()
            .unwrap_or(0);
        self.release_with_priority(id, budget, now_ms, &PriorityPolicyConfig::default())
    }

    /// Pure transition: release a client (whether holding a heavy slot, holding the idle lease, or waiting in the queue).
    pub fn release_with_priority(
        &self,
        id: u64,
        budget: &ResourceBudget,
        now_ms: u64,
        priority: &PriorityPolicyConfig,
    ) -> (Self, Vec<GateEvent>) {
        let mut next = self.clone();
        let removed_holder = if let Some(idx) = next.active_holders.iter().position(|h| h.id == id)
        {
            next.active_holders.remove(idx);
            true
        } else {
            false
        };

        let removed_idle = if next.active_idle_holder.as_ref().is_some_and(|h| h.id == id) {
            next.active_idle_holder = None;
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

        if !removed_holder && !removed_idle && !removed_queued {
            return (next, Vec::new());
        }

        let (admitted_state, mut events) = next.drain_admissible(budget, now_ms, priority);

        if !admitted_state.queue.is_empty() {
            events.extend(admitted_state.queued_notifications(budget));
        }

        (admitted_state, events)
    }

    /// Pure transition: apply an updated resource budget using default priority aging policy.
    pub fn on_budget_update(
        &self,
        prev_budget: Option<&ResourceBudget>,
        budget: &ResourceBudget,
    ) -> (Self, Vec<GateEvent>) {
        let now_ms = self
            .queue
            .iter()
            .map(|q| q.enqueued_at_ms)
            .max()
            .unwrap_or(0);
        self.on_budget_update_with_priority(
            prev_budget,
            budget,
            now_ms,
            &PriorityPolicyConfig::default(),
        )
    }

    /// Pure transition: apply an updated resource budget (telemetry tick or pressure change).
    /// Never evicts active holders; admits queued clients in priority order if slots opened.
    pub fn on_budget_update_with_priority(
        &self,
        prev_budget: Option<&ResourceBudget>,
        budget: &ResourceBudget,
        now_ms: u64,
        priority: &PriorityPolicyConfig,
    ) -> (Self, Vec<GateEvent>) {
        let (admitted_state, mut events) = self.clone().drain_admissible(budget, now_ms, priority);

        let budget_changed = prev_budget.is_none_or(|prev| {
            prev.heavy_slot_limit != budget.heavy_slot_limit
                || prev.primary_slot_limit != budget.primary_slot_limit
                || prev.backfill_slot_limit != budget.backfill_slot_limit
                || prev.admission_block_reason != budget.admission_block_reason
                || prev.backfill_block_reason != budget.backfill_block_reason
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

    /// Pure transition: record the spawned child PID for an active holder.
    pub fn set_holder_child_pid(&self, id: u64, child_pid: u32) -> Self {
        let mut next = self.clone();
        if let Some(holder) = next.active_holders.iter_mut().find(|h| h.id == id) {
            holder.child_pid = Some(child_pid);
        }
        next
    }

    /// Pure transition: record the per-slot FIFO path for an active holder.
    pub fn set_holder_fifo_path(&self, id: u64, fifo_path: String) -> Self {
        let mut next = self.clone();
        if let Some(holder) = next.active_holders.iter_mut().find(|h| h.id == id) {
            holder.fifo_path = Some(fifo_path);
        }
        next
    }

    fn drain_admissible(
        mut self,
        budget: &ResourceBudget,
        now_ms: u64,
        priority: &PriorityPolicyConfig,
    ) -> (Self, Vec<GateEvent>) {
        self.queue
            .sort_by_key(|req| queue_sort_key(req, now_ms, priority));
        let mut events = Vec::new();

        let mut active_primary = self
            .active_holders
            .iter()
            .filter(|h| h.role == SlotRole::Primary)
            .count();
        let mut active_backfill = self
            .active_holders
            .iter()
            .filter(|h| h.role == SlotRole::Backfill)
            .count();

        // 1. Live promotion: if a primary slot opened while a backfill job is running,
        // promote the oldest backfill holder to primary immediately.
        while active_primary < budget.primary_slot_limit {
            let Some(holder) = self
                .active_holders
                .iter_mut()
                .find(|h| h.role == SlotRole::Backfill)
            else {
                break;
            };
            holder.role = SlotRole::Primary;
            holder.qos = budget.recommended_qos;
            active_primary += 1;
            active_backfill = active_backfill.saturating_sub(1);
            events.push(GateEvent::Promote {
                id: holder.id,
                pid: holder.pid,
                child_pid: holder.child_pid,
                qos: budget.recommended_qos,
                fifo_tokens: budget.primary_fifo_tokens,
            });
        }

        // 2. Admit queued jobs into available primary slots in strict priority order.
        while active_primary < budget.primary_slot_limit
            && self.active_holders.len() < budget.heavy_slot_limit
            && !self.queue.is_empty()
        {
            let req = self.queue.remove(0);
            let holder = Holder {
                id: req.id,
                pid: req.pid,
                command: req.command,
                acquired_at_ms: now_ms.max(req.enqueued_at_ms),
                qos: budget.recommended_qos,
                role: SlotRole::Primary,
                priority_class: req.priority_class,
                task_epoch_ms: req.task_epoch_ms,
                child_pid: None,
                fifo_path: None,
            };
            self.active_holders.push(holder);
            active_primary += 1;
            events.push(GateEvent::Grant {
                id: req.id,
                role: SlotRole::Primary,
                qos: budget.recommended_qos,
                active_slots: self.active_holders.len(),
                slot_limit: budget.heavy_slot_limit,
                fifo_tokens: budget.primary_fifo_tokens,
            });
        }

        // 3. Admit eligible (`allow_backfill == true`) queued jobs into available backfill slots.
        while active_backfill < budget.backfill_slot_limit
            && self.active_holders.len() < budget.heavy_slot_limit
        {
            let Some(idx) = self.queue.iter().position(|req| req.allow_backfill) else {
                break;
            };
            let req = self.queue.remove(idx);
            let holder = Holder {
                id: req.id,
                pid: req.pid,
                command: req.command,
                acquired_at_ms: now_ms.max(req.enqueued_at_ms),
                qos: QosTier::Background,
                role: SlotRole::Backfill,
                priority_class: req.priority_class,
                task_epoch_ms: req.task_epoch_ms,
                child_pid: None,
                fifo_path: None,
            };
            self.active_holders.push(holder);
            active_backfill += 1;
            events.push(GateEvent::Grant {
                id: req.id,
                role: SlotRole::Backfill,
                qos: QosTier::Background,
                active_slots: self.active_holders.len(),
                slot_limit: budget.heavy_slot_limit,
                fifo_tokens: budget.backfill_fifo_tokens,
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

    const GIB_U64: u64 = 1024 * 1024 * 1024;
    const PAGES_PER_MIB_16K: u64 = 64; // 64 * 16 KiB = 1 MiB

    fn sample_topology() -> HardwareTopology {
        HardwareTopology {
            perf_cores: 8,
            efficiency_cores: 4,
            total_memory_bytes: 32 * GIB_U64,
        }
    }

    fn nominal_telemetry(timestamp_ms: u64) -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_ms,
            memory_pressure: MemoryPressure::Normal,
            thermal_state: ThermalState::Nominal,
            compressor_bytes: 2 * GIB_U64,
            internal_bytes: 10 * GIB_U64,
            purgeable_bytes: GIB_U64,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            load_avg_1m: 2.0,
            page_size_bytes: 16_384,
            raw_pressure_level: 1,
            memorystatus_level: Some(70),
            swapfile_cnt: 0,
            swapfile_limit: 100,
            swapfile_size_max: GIB_U64,
            vm_volume_free_bytes: 176 * GIB_U64,
            ..TelemetrySnapshot::default()
        }
    }

    fn advance_seconds(
        mut ctrl: ControllerState,
        mut snap: TelemetrySnapshot,
        topo: &HardwareTopology,
        cfg: &PolicyConfig,
        seconds: u64,
        swapin_mib_per_s: u64,
        swapout_mib_per_s: u64,
    ) -> (ControllerState, TelemetrySnapshot) {
        for _ in 0..seconds {
            snap.timestamp_ms += 1_000;
            snap.swapins += swapin_mib_per_s * PAGES_PER_MIB_16K;
            snap.swapouts += swapout_mib_per_s * PAGES_PER_MIB_16K;
            ctrl = step(&ctrl, &snap, topo, cfg);
        }
        (ctrl, snap)
    }

    #[test]
    fn nominal_budget_uses_default_slots_and_total_cores_minus_reserve() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let snap0 = nominal_telemetry(0);
        let ctrl = ControllerState::new(&snap0, &topo, &cfg);
        let (ctrl, _) = advance_seconds(ctrl, snap0, &topo, &cfg, 5, 0, 0);

        let budget = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(ctrl.state, PressureState::Normal);
        assert_eq!(budget.heavy_slot_limit, 2);
        // 8 P-cores + 4 E-cores = 12 total - 2 interactive_reserve = 10 tokens.
        assert_eq!(budget.jobserver_token_target, 10);
        assert_eq!(budget.recommended_qos, QosTier::Utility);
        assert_eq!(budget.admission_block_reason, None);
    }

    #[test]
    fn warn_with_cold_swap_degrades_to_one_slot() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let mut snap = nominal_telemetry(0);
        snap.memory_pressure = MemoryPressure::Warning;
        snap.raw_pressure_level = 2;
        snap.swap_used_bytes = 23 * GIB_U64;
        snap.swap_total_bytes = 24 * GIB_U64;
        snap.compressor_bytes = 16 * GIB_U64; // 50% of 32 GiB

        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        // After 5 seconds (past 3s elevated escalate_after and 5s warmup) with 0 swap rates:
        let (ctrl, _) = advance_seconds(ctrl, snap, &topo, &cfg, 5, 0, 0);

        assert_eq!(ctrl.state, PressureState::Elevated);
        let budget = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(budget.heavy_slot_limit, 1);
        // floor(10 * 0.5) = 5 tokens.
        assert_eq!(budget.jobserver_token_target, 5);
        assert_eq!(budget.recommended_qos, QosTier::Background);
        assert_eq!(budget.admission_block_reason, None);
    }

    #[test]
    fn warn_with_active_swapin_holds_after_dwell() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let mut snap = nominal_telemetry(0);
        snap.memory_pressure = MemoryPressure::Warning;
        snap.raw_pressure_level = 2;

        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        // Active swap-in at 200 MiB/s for 5s -> pressured or critical.
        let (ctrl, _) = advance_seconds(ctrl, snap, &topo, &cfg, 5, 200, 0);

        assert!(
            ctrl.state >= PressureState::Pressured,
            "expected Pressured or Critical, got {:?}",
            ctrl.state
        );
        let budget = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(budget.heavy_slot_limit, 0);
        assert!(matches!(
            budget.admission_block_reason,
            Some(AdmissionBlockReason::PressureHold { .. })
        ));
    }

    #[test]
    fn kernel_critical_escalates_immediately() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let snap0 = nominal_telemetry(0);
        let ctrl = ControllerState::new(&snap0, &topo, &cfg);
        assert_eq!(ctrl.state, PressureState::Normal);

        let mut crit = nominal_telemetry(1_000);
        crit.memory_pressure = MemoryPressure::Critical;
        crit.raw_pressure_level = 4;
        let ctrl = step(&ctrl, &crit, &topo, &cfg);
        assert_eq!(ctrl.state, PressureState::Critical);
    }

    #[test]
    fn hysteresis_does_not_flap() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let snap0 = nominal_telemetry(0);
        let ctrl = ControllerState::new(&snap0, &topo, &cfg);

        // Drive swap-in at 40 MiB/s until we enter Pressured (5s dwell after crossing 32 MiB/s).
        let (mut ctrl, mut snap) = advance_seconds(ctrl, snap0, &topo, &cfg, 10, 40, 0);
        assert_eq!(ctrl.state, PressureState::Pressured);

        // Oscillate between 30 and 34 MiB/s for 90 seconds: must stay Pressured (exit is < 8 MiB/s).
        for i in 0..90 {
            let rate = if i % 2 == 0 { 30 } else { 34 };
            let (next_ctrl, next_snap) = advance_seconds(ctrl, snap, &topo, &cfg, 1, rate, 0);
            ctrl = next_ctrl;
            snap = next_snap;
            assert_eq!(
                ctrl.state,
                PressureState::Pressured,
                "flapped out of Pressured at iteration {i} (ewma={:.2})",
                ctrl.ewma.swapin_mib_per_s
            );
        }

        // Now drop swap-in to 0 MiB/s: EWMA decays below 8 MiB/s, then must wait 60s to relax.
        let mut secs_below_exit = 0u64;
        let mut relaxed_at_below_secs = None;
        for _ in 0..120 {
            let (next_ctrl, next_snap) = advance_seconds(ctrl, snap, &topo, &cfg, 1, 0, 0);
            ctrl = next_ctrl;
            snap = next_snap;
            if ctrl.ewma.swapin_mib_per_s < 8.0 {
                secs_below_exit += 1;
            }
            if ctrl.state == PressureState::Elevated {
                relaxed_at_below_secs = Some(secs_below_exit);
                break;
            }
        }
        assert_eq!(ctrl.state, PressureState::Elevated);
        assert!(
            relaxed_at_below_secs.is_some_and(|s| s >= 60),
            "relaxed too early: {relaxed_at_below_secs:?}s below exit"
        );
    }

    #[test]
    fn relaxes_one_step_at_a_time() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let mut snap = nominal_telemetry(0);
        snap.memory_pressure = MemoryPressure::Critical;
        snap.raw_pressure_level = 4;

        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        assert_eq!(ctrl.state, PressureState::Critical);

        // Pressure clears completely.
        snap.memory_pressure = MemoryPressure::Normal;
        snap.raw_pressure_level = 1;

        // First tick starts the 30s relax timer for Critical -> Pressured.
        let (ctrl, snap) = advance_seconds(ctrl, snap, &topo, &cfg, 30, 0, 0);
        assert_eq!(ctrl.state, PressureState::Critical);
        let (ctrl, snap) = advance_seconds(ctrl, snap, &topo, &cfg, 1, 0, 0);
        assert_eq!(ctrl.state, PressureState::Pressured);

        // Pressured -> Elevated takes 60s.
        let (ctrl, snap) = advance_seconds(ctrl, snap, &topo, &cfg, 59, 0, 0);
        assert_eq!(ctrl.state, PressureState::Pressured);
        let (ctrl, snap) = advance_seconds(ctrl, snap, &topo, &cfg, 1, 0, 0);
        assert_eq!(ctrl.state, PressureState::Elevated);

        // Elevated -> Normal takes 30s.
        let (ctrl, snap) = advance_seconds(ctrl, snap, &topo, &cfg, 29, 0, 0);
        assert_eq!(ctrl.state, PressureState::Elevated);
        let (ctrl, _) = advance_seconds(ctrl, snap, &topo, &cfg, 1, 0, 0);
        assert_eq!(ctrl.state, PressureState::Normal);
    }

    #[test]
    fn legacy_static_disabled_by_default() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let mut snap = nominal_telemetry(0);
        snap.compressor_bytes = 20 * GIB_U64; // 62.5% of RAM
        snap.swap_used_bytes = 23 * GIB_U64;
        snap.swap_total_bytes = 24 * GIB_U64;

        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        let (ctrl, _) = advance_seconds(ctrl, snap, &topo, &cfg, 10, 0, 0);
        assert_eq!(ctrl.state, PressureState::Normal);
    }

    #[test]
    fn legacy_static_enabled_holds() {
        let topo = sample_topology();
        let mut cfg = PolicyConfig::default();
        cfg.memory.legacy_static.compressor_ratio = Some(LegacyStaticThresholds {
            elevated: 0.25,
            pressured: 0.40,
        });
        cfg.memory.legacy_static.swap_used_gib = Some(LegacyStaticThresholds {
            elevated: 4.0,
            pressured: 8.0,
        });

        let mut snap = nominal_telemetry(0);
        snap.compressor_bytes = 16 * GIB_U64; // 50% >= 40%
        snap.swap_used_bytes = 10 * GIB_U64; // 10 GiB >= 8 GiB
        snap.swap_total_bytes = 12 * GIB_U64;

        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        let (ctrl, _) = advance_seconds(ctrl, snap, &topo, &cfg, 6, 0, 0);
        assert_eq!(ctrl.state, PressureState::Pressured);
        let budget = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(budget.heavy_slot_limit, 0);
    }

    #[test]
    fn starvation_trickle_after_max_wait_not_in_critical() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let mut snap = nominal_telemetry(0);
        snap.thermal_state = ThermalState::Serious; // maps to Pressured

        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        let (ctrl, _) = advance_seconds(ctrl, snap, &topo, &cfg, 6, 0, 0);
        assert_eq!(ctrl.state, PressureState::Pressured);

        // Before max_wait: held at 0 slots.
        let b_before = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, Some(60_000));
        assert_eq!(b_before.heavy_slot_limit, 0);

        // After 10m with 0 active holders: trickle 1 slot.
        let b_trickle = compute_budget(
            &topo,
            &ctrl,
            &cfg,
            &CapOverride::default(),
            0,
            Some(600_000),
        );
        assert_eq!(b_trickle.heavy_slot_limit, 1);
        assert_eq!(b_trickle.admission_block_reason, None);

        // With 1 active holder already running: back to 0 (no second trickle).
        let b_busy = compute_budget(
            &topo,
            &ctrl,
            &cfg,
            &CapOverride::default(),
            1,
            Some(600_000),
        );
        assert_eq!(b_busy.heavy_slot_limit, 0);

        // In Critical: NEVER trickles even after 10m with 0 active holders.
        let mut crit_snap = nominal_telemetry(7_000);
        crit_snap.memory_pressure = MemoryPressure::Critical;
        let crit_ctrl = step(&ctrl, &crit_snap, &topo, &cfg);
        assert_eq!(crit_ctrl.state, PressureState::Critical);
        let b_crit = compute_budget(
            &topo,
            &crit_ctrl,
            &cfg,
            &CapOverride::default(),
            0,
            Some(900_000),
        );
        assert_eq!(b_crit.heavy_slot_limit, 0);
    }

    #[test]
    fn counter_regression_yields_zero_rate() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let mut snap = nominal_telemetry(0);
        snap.swapins = 10_000;
        let ctrl = ControllerState::new(&snap, &topo, &cfg);

        snap.timestamp_ms = 1_000;
        snap.swapins = 16_400; // +6400 pages = +100 MiB/s
        let ctrl = step(&ctrl, &snap, &topo, &cfg);
        assert!((ctrl.ewma.swapin_mib_per_s - 100.0).abs() < 0.01);

        // Counter goes backwards -> rate resets to 0.0 and reseeds.
        snap.timestamp_ms = 2_000;
        snap.swapins = 500;
        let ctrl = step(&ctrl, &snap, &topo, &cfg);
        assert_eq!(ctrl.ewma.swapin_mib_per_s, 0.0);
        assert_eq!(ctrl.last_counters.unwrap().swapins, 500);
    }

    #[test]
    fn warmup_defers_admission() {
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let snap0 = nominal_telemetry(1_000);
        let ctrl = ControllerState::new(&snap0, &topo, &cfg);

        let b_cold = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b_cold.heavy_slot_limit, 0);
        assert!(matches!(
            b_cold.admission_block_reason,
            Some(AdmissionBlockReason::Warmup { remaining_ms: 5000 })
        ));

        let (ctrl, _) = advance_seconds(ctrl, snap0, &topo, &cfg, 5, 0, 0);
        let b_warm = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b_warm.heavy_slot_limit, 2);
        assert_eq!(b_warm.admission_block_reason, None);
    }

    #[test]
    fn live_fixture_2026_12_12_classifies_pressured_or_worse() {
        // Live telemetry measured 2026-12-12 on 32 GiB M2 Pro:
        // RAM 32 GiB / 16 KiB pages, kernel WARN (2), memorystatus_level 36%,
        // compressor 1,063,665 pages (16.23 GiB), swap 23,470 / 24,576 MiB (24 files, limit 100),
        // swap-in ~10,000 pages/s (~156 MiB/s), swap-out ~12,000 pages/s (~187.5 MiB/s),
        // VM volume free 176 GiB, thermal Nominal.
        let topo = sample_topology();
        let cfg = PolicyConfig::default();
        let mut snap = TelemetrySnapshot {
            timestamp_ms: 0,
            memory_pressure: MemoryPressure::Warning,
            thermal_state: ThermalState::Nominal,
            compressor_bytes: 1_063_665 * 16_384,
            internal_bytes: 12 * GIB_U64,
            purgeable_bytes: 0,
            swap_used_bytes: 23_470 * 1024 * 1024,
            swap_total_bytes: 24_576 * 1024 * 1024,
            load_avg_1m: 9.5,
            cpu_utilization: None,
            page_size_bytes: 16_384,
            raw_pressure_level: 2,
            memorystatus_level: Some(36),
            decompressions: 0,
            compressions: 0,
            swapins: 0,
            swapouts: 0,
            pageins: 0,
            total_uncompressed_pages_in_compressor: 2_146_617,
            wire_count: 238_591,
            active_count: 350_000,
            inactive_count: 350_000,
            free_count: 30_000,
            speculative_count: 12_490,
            swapfile_cnt: 24,
            swapfile_limit: 100,
            swapfile_size_max: GIB_U64,
            vm_volume_free_bytes: 176 * GIB_U64,
        };

        let mut ctrl = ControllerState::new(&snap, &topo, &cfg);
        for _ in 0..6 {
            snap.timestamp_ms += 1_000;
            snap.swapins += 10_000; // ~156.25 MiB/s
            snap.swapouts += 12_000; // ~187.5 MiB/s
            snap.decompressions += 60_000;
            snap.compressions += 65_000;
            ctrl = step(&ctrl, &snap, &topo, &cfg);
        }

        assert!(
            ctrl.state >= PressureState::Pressured,
            "live 2026-12-12 fixture should classify Pressured or worse, got {:?}",
            ctrl.state
        );
        let budget = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(budget.heavy_slot_limit, 0);
    }

    #[test]
    fn thermal_states_steer_qos_and_hold_admissions_at_serious() {
        let topo = sample_topology();
        let mut cfg = PolicyConfig::default();
        cfg.sampling.warmup_ms = 0;
        cfg.backfill.cpu_dwell_ms = 0;
        cfg.hysteresis.escalate_after = HysteresisDurations {
            elevated_ms: 0,
            pressured_ms: 0,
            critical_ms: 0,
        };

        let mut fair = nominal_telemetry(1_000);
        fair.thermal_state = ThermalState::Fair;
        let ctrl_fair = ControllerState::new(&fair, &topo, &cfg);
        let b_fair = compute_budget(&topo, &ctrl_fair, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(ctrl_fair.state, PressureState::Elevated);
        assert_eq!(b_fair.heavy_slot_limit, 1);
        assert_eq!(b_fair.recommended_qos, QosTier::Background);

        let mut serious = nominal_telemetry(1_000);
        serious.thermal_state = ThermalState::Serious;
        let ctrl_serious = ControllerState::new(&serious, &topo, &cfg);
        let b_serious =
            compute_budget(&topo, &ctrl_serious, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(ctrl_serious.state, PressureState::Pressured);
        assert_eq!(b_serious.heavy_slot_limit, 0);
        // floor(10 * 0.34) = 3 tokens.
        assert_eq!(b_serious.jobserver_token_target, 3);
        assert!(matches!(
            b_serious.admission_block_reason,
            Some(AdmissionBlockReason::PressureHold {
                state: PressureState::Pressured,
                ..
            })
        ));
    }

    #[test]
    fn supervisor_cap_override_tightens_but_cannot_bypass_safety_hold() {
        let topo = sample_topology();
        let mut cfg = PolicyConfig::default();
        cfg.sampling.warmup_ms = 0;
        cfg.backfill.cpu_dwell_ms = 0;
        cfg.hysteresis.escalate_after = HysteresisDurations {
            elevated_ms: 0,
            pressured_ms: 0,
            critical_ms: 0,
        };
        let cap = CapOverride {
            heavy_slots: Some(1),
            jobserver_tokens: Some(4),
        };

        let ctrl_nom = ControllerState::new(&nominal_telemetry(1_000), &topo, &cfg);
        let b_nom = compute_budget(&topo, &ctrl_nom, &cfg, &cap, 0, None);
        assert_eq!(b_nom.heavy_slot_limit, 1);
        assert_eq!(b_nom.jobserver_token_target, 4);

        let mut serious = nominal_telemetry(1_000);
        serious.thermal_state = ThermalState::Serious;
        let ctrl_press = ControllerState::new(&serious, &topo, &cfg);
        let b_press = compute_budget(&topo, &ctrl_press, &cfg, &cap, 0, None);
        assert_eq!(b_press.heavy_slot_limit, 0);
        assert_eq!(b_press.jobserver_token_target, 3);
    }

    #[test]
    fn high_load_avg_does_not_force_background_qos_under_normal_pressure() {
        let topo = sample_topology();
        let mut cfg = PolicyConfig::default();
        cfg.sampling.warmup_ms = 0;

        let mut snap = nominal_telemetry(1_000);
        snap.load_avg_1m = 14.5; // Well above perf_cores (8) and total_cores (12).
        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        assert_eq!(ctrl.state, PressureState::Normal);

        let budget = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(budget.recommended_qos, QosTier::Utility);
    }

    #[test]
    fn compute_budget_honors_custom_per_state_budgets() {
        let topo = sample_topology(); // 8P + 4E = 12 cores
        let mut cfg = PolicyConfig::default();
        cfg.sampling.warmup_ms = 0;
        cfg.interactive_reserve = 1; // base_tokens = 11
        cfg.hysteresis.escalate_after = HysteresisDurations {
            elevated_ms: 0,
            pressured_ms: 0,
            critical_ms: 0,
        };
        cfg.budget = BudgetPolicyConfig {
            normal: StateBudgetPolicy {
                heavy_slots: 1,
                jobserver_fraction: Some(0.9),
                jobserver_tokens: None,
                qos: QosTier::Utility,
            },
            elevated: StateBudgetPolicy {
                heavy_slots: 2,
                jobserver_fraction: Some(0.75),
                jobserver_tokens: None,
                qos: QosTier::Utility,
            },
            pressured: StateBudgetPolicy {
                heavy_slots: 0,
                jobserver_fraction: None,
                jobserver_tokens: Some(4),
                qos: QosTier::Background,
            },
            critical: StateBudgetPolicy {
                heavy_slots: 0,
                jobserver_fraction: None,
                jobserver_tokens: Some(2),
                qos: QosTier::Background,
            },
        };

        let ctrl_norm = ControllerState::new(&nominal_telemetry(1_000), &topo, &cfg);
        let b_norm = compute_budget(&topo, &ctrl_norm, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b_norm.heavy_slot_limit, 1);
        assert_eq!(b_norm.jobserver_token_target, 9); // floor(11 * 0.9)
        assert_eq!(b_norm.recommended_qos, QosTier::Utility);

        let mut fair = nominal_telemetry(1_000);
        fair.thermal_state = ThermalState::Fair;
        let ctrl_elev = ControllerState::new(&fair, &topo, &cfg);
        let b_elev = compute_budget(&topo, &ctrl_elev, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b_elev.heavy_slot_limit, 2);
        assert_eq!(b_elev.jobserver_token_target, 8); // floor(11 * 0.75)
        assert_eq!(b_elev.recommended_qos, QosTier::Utility);

        let mut serious = nominal_telemetry(1_000);
        serious.thermal_state = ThermalState::Serious;
        let ctrl_press = ControllerState::new(&serious, &topo, &cfg);
        let b_press = compute_budget(&topo, &ctrl_press, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b_press.heavy_slot_limit, 0);
        assert_eq!(b_press.jobserver_token_target, 4);
        assert_eq!(b_press.recommended_qos, QosTier::Background);

        let mut crit = nominal_telemetry(1_000);
        crit.thermal_state = ThermalState::Critical;
        let ctrl_crit = ControllerState::new(&crit, &topo, &cfg);
        let b_crit = compute_budget(&topo, &ctrl_crit, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b_crit.heavy_slot_limit, 0);
        assert_eq!(b_crit.jobserver_token_target, 2);
        assert_eq!(b_crit.recommended_qos, QosTier::Background);
    }

    #[test]
    fn fifo_ordering_and_no_starvation_under_pressure() {
        let topo = sample_topology();
        let mut cfg = PolicyConfig::default();
        cfg.sampling.warmup_ms = 0;
        cfg.backfill.cpu_dwell_ms = 0;
        cfg.hysteresis.escalate_after = HysteresisDurations {
            elevated_ms: 0,
            pressured_ms: 0,
            critical_ms: 0,
        };

        let nom_ctrl = ControllerState::new(&nominal_telemetry(1_000), &topo, &cfg);
        let nom_budget = compute_budget(&topo, &nom_ctrl, &cfg, &CapOverride::default(), 0, None);

        let mut press_tel = nominal_telemetry(2_000);
        press_tel.thermal_state = ThermalState::Serious;
        let press_ctrl = ControllerState::new(&press_tel, &topo, &cfg);
        let press_budget =
            compute_budget(&topo, &press_ctrl, &cfg, &CapOverride::default(), 0, None);

        let state = GateState::new();
        let req = |id: u64| QueuedRequest {
            id,
            pid: 1000 + id as u32,
            command: format!("cmd-{id}"),
            enqueued_at_ms: id * 100,
            priority_class: PriorityClass::Normal,
            task_epoch_ms: id * 100,
            allow_backfill: true,
        };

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

        let (state, ev_press) = state.on_budget_update(Some(&nom_budget), &press_budget);
        assert_eq!(state.active_holders.len(), 2);
        assert_eq!(ev_press.len(), 2);

        let (state, ev_rel1) = state.release(1, &press_budget);
        assert_eq!(state.active_holders.len(), 1);
        assert_eq!(state.active_holders[0].id, 2);
        assert!(!ev_rel1.iter().any(|e| matches!(e, GateEvent::Grant { .. })));

        let (state, ev_clear) = state.on_budget_update(Some(&press_budget), &nom_budget);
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

    #[test]
    fn idle_admission_predicate_gates_pressure_heavy_idle_ac_and_headless() {
        let idle_snap = IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::Idle {
                duration_ms: 600_000,
            },
            power_source: PowerSource::Ac,
        };
        let req = IdleAdmissionRequest {
            min_human_idle_ms: 600_000,
            require_ac: true,
            headless_is_idle: true,
        };

        // All gates pass.
        assert_eq!(
            evaluate_idle_admission(PressureState::Normal, None, 0, None, &idle_snap, &req),
            Ok(())
        );

        // Non-Normal pressure denies.
        assert_eq!(
            evaluate_idle_admission(PressureState::Elevated, None, 0, None, &idle_snap, &req),
            Err(IdleDenialReason::PressureNotNormal {
                state: PressureState::Elevated
            })
        );
        assert_eq!(
            evaluate_idle_admission(PressureState::Pressured, None, 0, None, &idle_snap, &req),
            Err(IdleDenialReason::PressureNotNormal {
                state: PressureState::Pressured
            })
        );

        // Admission block reason (e.g. warmup or supervisor hold) denies.
        let hold = AdmissionBlockReason::Warmup { remaining_ms: 2000 };
        assert!(matches!(
            evaluate_idle_admission(
                PressureState::Normal,
                Some(&hold),
                0,
                None,
                &idle_snap,
                &req
            ),
            Err(IdleDenialReason::AdmissionHeld { .. })
        ));

        // Active heavy slot denies.
        assert_eq!(
            evaluate_idle_admission(PressureState::Normal, None, 1, None, &idle_snap, &req),
            Err(IdleDenialReason::HeavySlotsActive {
                active_heavy_slots: 1
            })
        );

        // Existing idle lease denies.
        let holder = Holder {
            id: 99,
            pid: 4242,
            command: "bg-task".to_string(),
            acquired_at_ms: 1000,
            qos: QosTier::Background,
            role: SlotRole::Idle,
            priority_class: PriorityClass::Idle,
            task_epoch_ms: 1000,
            child_pid: None,
            fifo_path: None,
        };
        assert_eq!(
            evaluate_idle_admission(
                PressureState::Normal,
                None,
                0,
                Some(&holder),
                &idle_snap,
                &req
            ),
            Err(IdleDenialReason::IdleLeaseActive {
                holder_pid: 4242,
                holder_command: "bg-task".to_string(),
            })
        );

        // Human idle below threshold denies.
        let active_human = IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::Idle {
                duration_ms: 599_999,
            },
            power_source: PowerSource::Ac,
        };
        assert_eq!(
            evaluate_idle_admission(PressureState::Normal, None, 0, None, &active_human, &req),
            Err(IdleDenialReason::HumanNotIdle {
                observed_ms: 599_999,
                required_ms: 600_000,
            })
        );

        // Headless (NoSession) respects headless_is_idle flag.
        let headless = IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::NoSession,
            power_source: PowerSource::Ac,
        };
        assert_eq!(
            evaluate_idle_admission(PressureState::Normal, None, 0, None, &headless, &req),
            Ok(())
        );
        let strict_session_req = IdleAdmissionRequest {
            headless_is_idle: false,
            ..req
        };
        assert_eq!(
            evaluate_idle_admission(
                PressureState::Normal,
                None,
                0,
                None,
                &headless,
                &strict_session_req
            ),
            Err(IdleDenialReason::NoInteractiveSession)
        );

        // Unavailable telemetry denies when min_human_idle_ms > 0.
        let unavailable = IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::Unavailable,
            power_source: PowerSource::Ac,
        };
        assert_eq!(
            evaluate_idle_admission(PressureState::Normal, None, 0, None, &unavailable, &req),
            Err(IdleDenialReason::IdleTelemetryUnavailable)
        );

        // Battery or unknown power denies when require_ac is true, passes when false.
        let on_battery = IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::Idle {
                duration_ms: 600_000,
            },
            power_source: PowerSource::Battery,
        };
        assert_eq!(
            evaluate_idle_admission(PressureState::Normal, None, 0, None, &on_battery, &req),
            Err(IdleDenialReason::NotOnAcPower {
                power_source: PowerSource::Battery
            })
        );
        let no_ac_req = IdleAdmissionRequest {
            require_ac: false,
            ..req
        };
        assert_eq!(
            evaluate_idle_admission(
                PressureState::Normal,
                None,
                0,
                None,
                &on_battery,
                &no_ac_req
            ),
            Ok(())
        );
    }

    #[test]
    fn gate_state_single_flight_idle_acquire_and_release() {
        let budget = ResourceBudget {
            heavy_slot_limit: 2,
            primary_slot_limit: 1,
            backfill_slot_limit: 1,
            jobserver_token_target: 6,
            primary_fifo_tokens: 5,
            backfill_fifo_tokens: 3,
            recommended_qos: QosTier::Utility,
            admission_block_reason: None,
            backfill_block_reason: None,
        };
        let idle_snap = IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::Idle {
                duration_ms: 900_000,
            },
            power_source: PowerSource::Ac,
        };
        let idle_req = IdleAdmissionRequest {
            min_human_idle_ms: 600_000,
            require_ac: true,
            headless_is_idle: true,
        };

        let state = GateState::new();
        let req1 = QueuedRequest {
            id: 10,
            pid: 1001,
            command: "idle-1".to_string(),
            enqueued_at_ms: 5000,
            priority_class: PriorityClass::Idle,
            task_epoch_ms: 5000,
            allow_backfill: false,
        };
        let (state, res1) =
            state.try_acquire_idle(req1, PressureState::Normal, &budget, &idle_snap, &idle_req);
        assert!(matches!(
            res1,
            Ok(GateEvent::Grant {
                id: 10,
                role: SlotRole::Idle,
                qos: QosTier::Background,
                active_slots: 1,
                slot_limit: 1,
                fifo_tokens: 1,
            })
        ));
        assert!(state.active_idle_holder.is_some());
        assert_eq!(state.active_holders.len(), 0);

        // Second idle request denied while first holds the single-flight lock.
        let req2 = QueuedRequest {
            id: 11,
            pid: 1002,
            command: "idle-2".to_string(),
            enqueued_at_ms: 5001,
            priority_class: PriorityClass::Idle,
            task_epoch_ms: 5001,
            allow_backfill: false,
        };
        let (state, res2) = state.try_acquire_idle(
            req2.clone(),
            PressureState::Normal,
            &budget,
            &idle_snap,
            &idle_req,
        );
        assert!(matches!(
            res2,
            Err(IdleDenialReason::IdleLeaseActive {
                holder_pid: 1001,
                ..
            })
        ));

        // Release first idle lease -> second can now acquire.
        let (state, _) = state.release(10, &budget);
        assert!(state.active_idle_holder.is_none());
        let (state, res2_retry) =
            state.try_acquire_idle(req2, PressureState::Normal, &budget, &idle_snap, &idle_req);
        assert!(matches!(res2_retry, Ok(GateEvent::Grant { id: 11, .. })));
        assert_eq!(state.active_idle_holder.as_ref().unwrap().id, 11);
    }

    #[test]
    fn priority_queue_orders_by_class_then_task_epoch_then_enqueue_then_id() {
        let budget_one = ResourceBudget {
            heavy_slot_limit: 1,
            primary_slot_limit: 1,
            backfill_slot_limit: 0,
            jobserver_token_target: 6,
            primary_fifo_tokens: 5,
            backfill_fifo_tokens: 1,
            recommended_qos: QosTier::Utility,
            admission_block_reason: None,
            backfill_block_reason: None,
        };
        let policy = PriorityPolicyConfig {
            aging_enabled: false,
            aging_interval_ms: 0,
            max_aging_promotions: 0,
        };

        let make_req = |id: u64, class: PriorityClass, epoch: u64, enq: u64| QueuedRequest {
            id,
            pid: 2000 + id as u32,
            command: format!("job-{id}"),
            enqueued_at_ms: enq,
            priority_class: class,
            task_epoch_ms: epoch,
            allow_backfill: true,
        };

        // Occupy the single slot with id 1.
        let state = GateState::new();
        let (state, _) = state.enqueue_with_priority(
            make_req(1, PriorityClass::Normal, 1000, 1000),
            &budget_one,
            1000,
            &policy,
        );

        // Enqueue mixed classes and epochs in reverse order.
        let (state, _) = state.enqueue_with_priority(
            make_req(2, PriorityClass::Idle, 500, 1010),
            &budget_one,
            1010,
            &policy,
        );
        let (state, _) = state.enqueue_with_priority(
            make_req(3, PriorityClass::Batch, 600, 1020),
            &budget_one,
            1020,
            &policy,
        );
        // Newer task epoch enqueued earlier than older task epoch in Normal class.
        let (state, _) = state.enqueue_with_priority(
            make_req(4, PriorityClass::Normal, 900, 1030),
            &budget_one,
            1030,
            &policy,
        );
        let (state, _) = state.enqueue_with_priority(
            make_req(5, PriorityClass::Normal, 700, 1040),
            &budget_one,
            1040,
            &policy,
        );
        // Same class + same epoch: earlier enqueued_at_ms wins; same enqueued_at_ms: lower id wins.
        let (state, _) = state.enqueue_with_priority(
            make_req(7, PriorityClass::Normal, 700, 1050),
            &budget_one,
            1050,
            &policy,
        );
        let (state, _) = state.enqueue_with_priority(
            make_req(6, PriorityClass::Normal, 700, 1050),
            &budget_one,
            1050,
            &policy,
        );
        let (state, _) = state.enqueue_with_priority(
            make_req(8, PriorityClass::Interactive, 2000, 1060),
            &budget_one,
            1060,
            &policy,
        );

        // Release slots one by one and record grant order.
        let mut cur_state = state;
        let mut granted_order = Vec::new();
        let mut active_id = 1;
        for step_idx in 0..7 {
            let (next_state, events) =
                cur_state.release_with_priority(active_id, &budget_one, 2000 + step_idx, &policy);
            let granted = events.iter().find_map(|e| match e {
                GateEvent::Grant { id, .. } => Some(*id),
                _ => None,
            });
            let next_id = granted.expect("expected next queued job to be granted");
            granted_order.push(next_id);
            active_id = next_id;
            cur_state = next_state;
        }

        // Expected order:
        // 8 (Interactive),
        // 5 (Normal, epoch 700, enq 1040),
        // 6 (Normal, epoch 700, enq 1050, id 6),
        // 7 (Normal, epoch 700, enq 1050, id 7),
        // 4 (Normal, epoch 900),
        // 3 (Batch),
        // 2 (Idle).
        assert_eq!(granted_order, vec![8, 5, 6, 7, 4, 3, 2]);
    }

    #[test]
    fn anti_starvation_aging_promotes_waiting_batch_above_newer_normal() {
        let budget_one = ResourceBudget {
            heavy_slot_limit: 1,
            primary_slot_limit: 1,
            backfill_slot_limit: 0,
            jobserver_token_target: 6,
            primary_fifo_tokens: 5,
            backfill_fifo_tokens: 1,
            recommended_qos: QosTier::Utility,
            admission_block_reason: None,
            backfill_block_reason: None,
        };
        let policy = PriorityPolicyConfig {
            aging_enabled: true,
            aging_interval_ms: 60_000,
            max_aging_promotions: 2,
        };

        let state = GateState::new();
        let (state, _) = state.enqueue_with_priority(
            QueuedRequest {
                id: 1,
                pid: 1001,
                command: "holder".to_string(),
                enqueued_at_ms: 1_000,
                priority_class: PriorityClass::Normal,
                task_epoch_ms: 1_000,
                allow_backfill: true,
            },
            &budget_one,
            1_000,
            &policy,
        );
        // Batch job queued at t=1_000 with old epoch 1_000.
        let (state, _) = state.enqueue_with_priority(
            QueuedRequest {
                id: 2,
                pid: 1002,
                command: "old-batch".to_string(),
                enqueued_at_ms: 1_000,
                priority_class: PriorityClass::Batch,
                task_epoch_ms: 1_000,
                allow_backfill: true,
            },
            &budget_one,
            1_000,
            &policy,
        );
        // Fresh Normal job queued at t=61_000 (after one aging interval).
        let (state, _) = state.enqueue_with_priority(
            QueuedRequest {
                id: 3,
                pid: 1003,
                command: "new-normal".to_string(),
                enqueued_at_ms: 61_000,
                priority_class: PriorityClass::Normal,
                task_epoch_ms: 61_000,
                allow_backfill: true,
            },
            &budget_one,
            61_000,
            &policy,
        );

        // At t=61_000, old-batch has waited 60_000ms -> 1 promotion -> effective rank 1 (Normal),
        // and task_epoch_ms 1_000 < 61_000, so it dequeues before new-normal.
        let (state, events) = state.release_with_priority(1, &budget_one, 61_000, &policy);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, GateEvent::Grant { id: 2, .. }))
        );
        assert_eq!(state.active_holders[0].id, 2);
        assert_eq!(state.queue[0].id, 3);
    }

    #[test]
    fn cpu_utilization_delta_handles_normal_zero_and_wrap() {
        let prev = CpuTicks {
            user: 100,
            system: 50,
            nice: 10,
            idle: 840,
        };
        let curr = CpuTicks {
            user: 130,
            system: 70,
            nice: 10,
            idle: 890,
        };
        // d_active = 30 + 20 = 50, d_idle = 50, d_total = 100 -> 0.5
        let util = compute_cpu_utilization(prev, curr).expect("valid delta");
        assert!((util - 0.5).abs() < 1e-9, "got {util}");

        // Zero delta returns None.
        assert_eq!(compute_cpu_utilization(curr, curr), None);

        // Counter wrap / regression returns None.
        let wrapped = CpuTicks { user: 5, ..curr };
        assert_eq!(compute_cpu_utilization(curr, wrapped), None);

        // 100% busy and 0% busy bounds.
        let all_busy = CpuTicks { user: 230, ..curr };
        assert!((compute_cpu_utilization(curr, all_busy).unwrap() - 1.0).abs() < 1e-9);
        let all_idle = CpuTicks { idle: 990, ..curr };
        assert!((compute_cpu_utilization(curr, all_idle).unwrap() - 0.0).abs() < 1e-9);
    }

    #[test]
    fn backfill_hysteresis_requires_low_cpu_dwell_and_memory_headroom() {
        let topo = sample_topology(); // 8P + 4E = 12 cores
        let mut cfg = PolicyConfig::default();
        cfg.sampling.warmup_ms = 0;
        cfg.backfill.max_cpu_utilization = 0.70;
        cfg.backfill.cpu_dwell_ms = 4_000;
        cfg.backfill.min_available_memory_pct = 25.0;
        cfg.backfill.min_swap_headroom_gib = 24.0;

        // Start with high CPU (85%) -> backfill closed.
        let mut snap = nominal_telemetry(1_000);
        snap.cpu_utilization = Some(0.85);
        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        assert!(matches!(
            ctrl.backfill_eligible(&cfg),
            Err(BackfillBlockReason::HighCpuUtilization { .. })
        ));
        let b = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b.primary_slot_limit, 1);
        assert_eq!(b.backfill_slot_limit, 0);

        // CPU drops to 40% at t=2_000 -> dwell starts, still pending at t=4_000 (2s < 4s).
        snap.timestamp_ms = 2_000;
        snap.cpu_utilization = Some(0.40);
        let ctrl = step(&ctrl, &snap, &topo, &cfg);
        snap.timestamp_ms = 4_000;
        let ctrl = step(&ctrl, &snap, &topo, &cfg);
        assert!(matches!(
            ctrl.backfill_eligible(&cfg),
            Err(BackfillBlockReason::CpuDwellPending {
                elapsed_ms: 2_000,
                required_ms: 4_000
            })
        ));

        // Brief spike to 80% at t=5_000 resets dwell timer!
        snap.timestamp_ms = 5_000;
        snap.cpu_utilization = Some(0.80);
        let ctrl = step(&ctrl, &snap, &topo, &cfg);
        assert!(ctrl.cpu_low_since_ms.is_none());

        // Drop back to 40% at t=6_000; by t=10_000 (4s dwell) backfill opens!
        snap.timestamp_ms = 6_000;
        snap.cpu_utilization = Some(0.40);
        let ctrl = step(&ctrl, &snap, &topo, &cfg);
        snap.timestamp_ms = 10_000;
        let ctrl = step(&ctrl, &snap, &topo, &cfg);
        assert_eq!(ctrl.backfill_eligible(&cfg), Ok(()));
        let b = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b.primary_slot_limit, 1);
        assert_eq!(b.backfill_slot_limit, 1);
        assert_eq!(b.primary_fifo_tokens, 9); // 12 - 2 - 1 = 9
        assert_eq!(b.backfill_fifo_tokens, 3); // 4 E-cores - 1 = 3

        // Low available memory blocks backfill even with low CPU.
        snap.timestamp_ms = 11_000;
        snap.memorystatus_level = Some(20);
        let ctrl_low_mem = step(&ctrl, &snap, &topo, &cfg);
        assert!(matches!(
            ctrl_low_mem.backfill_eligible(&cfg),
            Err(BackfillBlockReason::LowAvailableMemory { .. })
        ));
        let b_low = compute_budget(&topo, &ctrl_low_mem, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(b_low.backfill_slot_limit, 0);
    }

    #[test]
    fn allow_backfill_false_blocks_backfill_and_promotion_resizes_fifo() {
        let topo = sample_topology();
        let mut cfg = PolicyConfig::default();
        cfg.sampling.warmup_ms = 0;
        cfg.backfill.cpu_dwell_ms = 0;
        cfg.hysteresis.escalate_after = HysteresisDurations {
            elevated_ms: 0,
            pressured_ms: 0,
            critical_ms: 0,
        };

        let mut snap = nominal_telemetry(1_000);
        snap.cpu_utilization = Some(0.30);
        let ctrl = ControllerState::new(&snap, &topo, &cfg);
        let budget = compute_budget(&topo, &ctrl, &cfg, &CapOverride::default(), 0, None);
        assert_eq!(budget.primary_slot_limit, 1);
        assert_eq!(budget.backfill_slot_limit, 1);
        assert_eq!(budget.primary_fifo_tokens, 9);
        assert_eq!(budget.backfill_fifo_tokens, 3);

        let make_req = |id: u64, cmd: &str, allow_backfill: bool| QueuedRequest {
            id,
            pid: 3000 + id as u32,
            command: cmd.to_string(),
            enqueued_at_ms: 1_000 + id,
            priority_class: PriorityClass::Normal,
            task_epoch_ms: 1_000 + id,
            allow_backfill,
        };

        // Job 1 takes primary slot.
        let state = GateState::new();
        let (state, ev1) = state.enqueue(make_req(1, "cargo build", true), &budget);
        assert!(matches!(
            ev1.as_slice(),
            [GateEvent::Grant {
                id: 1,
                role: SlotRole::Primary,
                qos: QosTier::Utility,
                fifo_tokens: 9,
                ..
            }]
        ));

        // Job 2 (`nix build`, allow_backfill = false) MUST NOT backfill; stays queued!
        let (state, ev2) = state.enqueue(make_req(2, "nix build", false), &budget);
        assert!(matches!(
            ev2.as_slice(),
            [GateEvent::NotifyQueued {
                id: 2,
                position: 1,
                ..
            }]
        ));
        assert_eq!(state.active_holders.len(), 1);

        // Job 3 (`cargo test`, allow_backfill = true) backfills on E-cores!
        let (state, ev3) = state.enqueue(make_req(3, "cargo test", true), &budget);
        assert!(matches!(
            ev3.as_slice(),
            [GateEvent::Grant {
                id: 3,
                role: SlotRole::Backfill,
                qos: QosTier::Background,
                fifo_tokens: 3,
                ..
            }]
        ));
        let state = state.set_holder_child_pid(3, 9999);

        // When primary (job 1) exits, running backfill (job 3) promotes live to Primary!
        let (state, ev_rel) = state.release(1, &budget);
        assert!(ev_rel.iter().any(|e| matches!(
            e,
            GateEvent::Promote {
                id: 3,
                pid: 3003,
                child_pid: Some(9999),
                qos: QosTier::Utility,
                fifo_tokens: 9,
            }
        )));
        assert_eq!(state.active_holders.len(), 1);
        assert_eq!(state.active_holders[0].id, 3);
        assert_eq!(state.active_holders[0].role, SlotRole::Primary);
        // Job 2 (`nix build`, allow_backfill = false) remains queued until primary exits.
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue[0].id, 2);

        // Pressure escalation shrinks backfill_fifo_tokens to 1 immediately!
        snap.timestamp_ms = 2_000;
        snap.thermal_state = ThermalState::Fair; // Elevated
        let ctrl_elev = step(&ctrl, &snap, &topo, &cfg);
        let budget_elev = compute_budget(&topo, &ctrl_elev, &cfg, &CapOverride::default(), 1, None);
        assert_eq!(budget_elev.backfill_slot_limit, 0);
        assert_eq!(budget_elev.backfill_fifo_tokens, 1);
    }
}
