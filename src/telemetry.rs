use crate::core::{HardwareTopology, MemoryPressure, TelemetrySnapshot, ThermalState};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Trait abstracting OS telemetry so tests can inject deterministic synthetic snapshots
/// without making kernel calls.
pub trait TelemetrySource: Send + Sync {
    fn topology(&self) -> HardwareTopology;
    fn sample(&self) -> TelemetrySnapshot;
    fn count_active_build_processes(&self) -> usize;
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Process names recognized as potential GNU Make FIFO jobserver token holders.
const BUILD_PROCESS_NAMES: &[&str] = &[
    "cargo", "rustc", "make", "gmake", "ninja", "cc1", "cc1plus", "clang", "clang++", "ld", "lld",
];

fn is_build_process_name(name: &str) -> bool {
    BUILD_PROCESS_NAMES.contains(&name)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use dispatch2::{
        DispatchObject, DispatchQueue, DispatchQueueAttr, DispatchRetained, DispatchSource,
        dispatch_source_memorypressure_flags_t, dispatch_source_type_t,
    };
    use libproc::libproc::proc_pid;
    use libproc::processes::{ProcFilter, pids_by_type};
    use mach2::kern_return::KERN_SUCCESS;
    use mach2::message::mach_msg_type_number_t;
    use mach2::vm_page_size::vm_page_size;
    use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
    use std::ffi::c_void;
    use sysctl::{Ctl, CtlValue, Sysctl};

    const PRESSURE_NORMAL: u8 = 0;
    const PRESSURE_WARNING: u8 = 1;
    const PRESSURE_CRITICAL: u8 = 2;

    /// macOS-native telemetry backend using GCD `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`,
    /// Mach `host_statistics64(HOST_VM_INFO64)`, `NSProcessInfo.thermalState`, `sysctl`,
    /// and `libproc`.
    pub struct NativeTelemetry {
        topology: HardwareTopology,
        pressure_level: Arc<AtomicU8>,
        // Keeps the GCD queue and dispatch source alive for the daemon's lifetime.
        _pressure_watcher: Option<MemoryPressureWatcher>,
    }

    struct MemoryPressureWatcher {
        _queue: DispatchRetained<DispatchQueue>,
        source: DispatchRetained<DispatchSource>,
        context: *mut PressureContext,
    }

    // Safety: DispatchSource and AtomicU8 context are thread-safe by GCD contract.
    unsafe impl Send for MemoryPressureWatcher {}
    unsafe impl Sync for MemoryPressureWatcher {}

    impl Drop for MemoryPressureWatcher {
        fn drop(&mut self) {
            self.source.cancel();
            // Safety: context was allocated with Box::into_raw and owned by this watcher.
            unsafe {
                let _ = Box::from_raw(self.context);
            }
        }
    }

    struct PressureContext {
        level: Arc<AtomicU8>,
        on_change: Option<Box<dyn Fn() + Send + Sync>>,
    }

    extern "C" fn memory_pressure_handler(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // Safety: ctx points to a live PressureContext owned by MemoryPressureWatcher.
        let ctx = unsafe { &*(ctx as *const PressureContext) };
        let level = read_sysctl_memory_pressure().unwrap_or(MemoryPressure::Normal);
        let encoded = match level {
            MemoryPressure::Normal => PRESSURE_NORMAL,
            MemoryPressure::Warning => PRESSURE_WARNING,
            MemoryPressure::Critical => PRESSURE_CRITICAL,
        };
        ctx.level.store(encoded, Ordering::SeqCst);
        if let Some(ref notify) = ctx.on_change {
            notify();
        }
    }

    impl NativeTelemetry {
        pub fn new(on_pressure_change: Option<Box<dyn Fn() + Send + Sync>>) -> Self {
            let topology = read_hardware_topology();
            let initial = match read_sysctl_memory_pressure().unwrap_or(MemoryPressure::Normal) {
                MemoryPressure::Normal => PRESSURE_NORMAL,
                MemoryPressure::Warning => PRESSURE_WARNING,
                MemoryPressure::Critical => PRESSURE_CRITICAL,
            };
            let pressure_level = Arc::new(AtomicU8::new(initial));
            let watcher = start_memory_pressure_watcher(pressure_level.clone(), on_pressure_change);

            Self {
                topology,
                pressure_level,
                _pressure_watcher: watcher,
            }
        }
    }

    fn start_memory_pressure_watcher(
        level: Arc<AtomicU8>,
        on_change: Option<Box<dyn Fn() + Send + Sync>>,
    ) -> Option<MemoryPressureWatcher> {
        let queue = DispatchQueue::new(
            "io.nhooey.resource-gate.memorypressure",
            DispatchQueueAttr::SERIAL,
        );
        let mask = (dispatch_source_memorypressure_flags_t::DISPATCH_MEMORYPRESSURE_NORMAL.0
            | dispatch_source_memorypressure_flags_t::DISPATCH_MEMORYPRESSURE_WARN.0
            | dispatch_source_memorypressure_flags_t::DISPATCH_MEMORYPRESSURE_CRITICAL.0)
            as usize;

        let source_type =
            (&raw const dispatch2::_dispatch_source_type_memorypressure) as dispatch_source_type_t;
        let source = unsafe { DispatchSource::new(source_type, 0, mask, Some(&queue)) };

        let ctx = Box::into_raw(Box::new(PressureContext { level, on_change }));
        unsafe {
            source.set_context(ctx as *mut c_void);
        }
        source.set_event_handler_f(memory_pressure_handler);
        source.resume();

        Some(MemoryPressureWatcher {
            _queue: queue,
            source,
            context: ctx,
        })
    }

    impl TelemetrySource for NativeTelemetry {
        fn topology(&self) -> HardwareTopology {
            self.topology
        }

        fn sample(&self) -> TelemetrySnapshot {
            let vm = read_vm_stats();
            let (swap_used_bytes, swap_total_bytes) = read_swap_usage();
            let thermal_state = read_thermal_state();
            let load_avg_1m = read_load_avg_1m();
            let memory_pressure = match self.pressure_level.load(Ordering::SeqCst) {
                PRESSURE_CRITICAL => MemoryPressure::Critical,
                PRESSURE_WARNING => MemoryPressure::Warning,
                _ => read_sysctl_memory_pressure().unwrap_or(MemoryPressure::Normal),
            };

            TelemetrySnapshot {
                timestamp_ms: now_ms(),
                memory_pressure,
                thermal_state,
                compressor_bytes: vm.compressor_bytes,
                internal_bytes: vm.internal_bytes,
                purgeable_bytes: vm.purgeable_bytes,
                pageouts: vm.pageouts,
                swap_used_bytes,
                swap_total_bytes,
                load_avg_1m,
            }
        }

        fn count_active_build_processes(&self) -> usize {
            let Ok(pids) = pids_by_type(ProcFilter::All) else {
                return 0;
            };
            pids.into_iter()
                .filter(|&pid| {
                    proc_pid::name(pid as i32)
                        .map(|n| is_build_process_name(n.trim()))
                        .unwrap_or(false)
                })
                .count()
        }
    }

    struct VmStats {
        compressor_bytes: u64,
        internal_bytes: u64,
        purgeable_bytes: u64,
        pageouts: u64,
    }

    fn read_vm_stats() -> VmStats {
        extern "C" {
            fn mach_host_self() -> mach2::port::mach_port_t;
        }
        let mut stats: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count: mach_msg_type_number_t = libc::HOST_VM_INFO64_COUNT;
        let kr = unsafe {
            libc::host_statistics64(
                mach_host_self(),
                libc::HOST_VM_INFO64,
                (&mut stats as *mut libc::vm_statistics64).cast(),
                &mut count,
            )
        };
        if kr != KERN_SUCCESS {
            return VmStats {
                compressor_bytes: 0,
                internal_bytes: 0,
                purgeable_bytes: 0,
                pageouts: 0,
            };
        }
        let page_size = unsafe { vm_page_size } as u64;
        VmStats {
            compressor_bytes: u64::from(stats.compressor_page_count) * page_size,
            internal_bytes: u64::from(stats.internal_page_count) * page_size,
            purgeable_bytes: u64::from(stats.purgeable_count) * page_size,
            pageouts: stats.pageouts,
        }
    }

    #[repr(C)]
    struct XswUsage {
        xsu_total: u64,
        xsu_avail: u64,
        xsu_used: u64,
        xsu_pagesize: u32,
        xsu_encrypted: u8,
    }

    fn read_swap_usage() -> (u64, u64) {
        let Ok(ctl) = Ctl::new("vm.swapusage") else {
            return (0, 0);
        };
        let Ok(CtlValue::Struct(bytes)) = ctl.value() else {
            return (0, 0);
        };
        if bytes.len() < std::mem::size_of::<XswUsage>() {
            return (0, 0);
        }
        let usage = unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<XswUsage>()) };
        (usage.xsu_used, usage.xsu_total)
    }

    fn read_thermal_state() -> ThermalState {
        let info = NSProcessInfo::processInfo();
        match info.thermalState() {
            NSProcessInfoThermalState::Nominal => ThermalState::Nominal,
            NSProcessInfoThermalState::Fair => ThermalState::Fair,
            NSProcessInfoThermalState::Serious => ThermalState::Serious,
            NSProcessInfoThermalState::Critical => ThermalState::Critical,
            _ => ThermalState::Nominal,
        }
    }

    fn read_sysctl_u64(name: &str) -> Option<u64> {
        let ctl = Ctl::new(name).ok()?;
        match ctl.value().ok()? {
            CtlValue::Uint(v) => Some(u64::from(v)),
            CtlValue::Int(v) if v >= 0 => Some(v as u64),
            CtlValue::Ulong(v) => Some(v),
            CtlValue::Long(v) if v >= 0 => Some(v as u64),
            CtlValue::U64(v) => Some(v),
            CtlValue::S64(v) if v >= 0 => Some(v as u64),
            _ => None,
        }
    }

    fn read_sysctl_memory_pressure() -> Option<MemoryPressure> {
        // kern.memorystatus_vm_pressure_level: 1 = Normal, 2 = Warning, 4 = Critical.
        match read_sysctl_u64("kern.memorystatus_vm_pressure_level")? {
            4.. => Some(MemoryPressure::Critical),
            2..=3 => Some(MemoryPressure::Warning),
            _ => Some(MemoryPressure::Normal),
        }
    }

    fn read_hardware_topology() -> HardwareTopology {
        let perf_cores = read_sysctl_u64("hw.perflevel0.physicalcpu")
            .or_else(|| read_sysctl_u64("hw.physicalcpu"))
            .unwrap_or(4) as usize;
        let efficiency_cores = read_sysctl_u64("hw.perflevel1.physicalcpu").unwrap_or(0) as usize;
        let total_memory_bytes = read_sysctl_u64("hw.memsize").unwrap_or(16 * 1024 * 1024 * 1024);

        HardwareTopology {
            perf_cores,
            efficiency_cores,
            total_memory_bytes,
        }
    }

    fn read_load_avg_1m() -> f64 {
        let mut loads = [0.0f64; 3];
        let count = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
        if count >= 1 { loads[0] } else { 0.0 }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    /// Portable fallback telemetry backend for non-macOS hosts.
    pub struct NativeTelemetry {
        topology: HardwareTopology,
    }

    impl NativeTelemetry {
        pub fn new(_on_pressure_change: Option<Box<dyn Fn() + Send + Sync>>) -> Self {
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            Self {
                topology: HardwareTopology {
                    perf_cores: cpus,
                    efficiency_cores: 0,
                    total_memory_bytes: 16 * 1024 * 1024 * 1024,
                },
            }
        }
    }

    impl TelemetrySource for NativeTelemetry {
        fn topology(&self) -> HardwareTopology {
            self.topology
        }

        fn sample(&self) -> TelemetrySnapshot {
            let mut loads = [0.0f64; 3];
            let count = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
            TelemetrySnapshot {
                timestamp_ms: now_ms(),
                memory_pressure: MemoryPressure::Normal,
                thermal_state: ThermalState::Nominal,
                compressor_bytes: 0,
                internal_bytes: 0,
                purgeable_bytes: 0,
                pageouts: 0,
                swap_used_bytes: 0,
                swap_total_bytes: 0,
                load_avg_1m: if count >= 1 { loads[0] } else { 0.0 },
            }
        }

        fn count_active_build_processes(&self) -> usize {
            0
        }
    }
}

pub use platform::NativeTelemetry;
