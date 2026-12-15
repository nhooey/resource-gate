use crate::config::DEFAULT_BUILD_PROCESS_NAMES;
use crate::core::{HardwareTopology, MemoryPressure, TelemetrySnapshot, ThermalState};
use std::collections::HashSet;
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

/// Trait abstracting sysctl and `statfs` reads so telemetry sampling can be unit-tested
/// without touching kernel interfaces.
pub trait SysctlReader: Send + Sync {
    fn read_u64(&self, name: &str) -> Option<u64>;
    fn read_bytes(&self, name: &str) -> Option<Vec<u8>>;
    fn statfs_available_bytes(&self, path: &str) -> Option<u64>;
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn default_build_process_set() -> HashSet<String> {
    DEFAULT_BUILD_PROCESS_NAMES
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

pub fn is_build_process_name(name: &str, allowed: &HashSet<String>) -> bool {
    allowed.contains(name)
}

pub fn pressure_from_raw_level(raw: u64) -> MemoryPressure {
    // kern.memorystatus_vm_pressure_level: 1 = Normal, 2 = Warning, 4 = Critical.
    match raw {
        4.. => MemoryPressure::Critical,
        2..=3 => MemoryPressure::Warning,
        _ => MemoryPressure::Normal,
    }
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
    use std::ffi::{CString, c_void};
    use sysctl::{Ctl, CtlValue, Sysctl};

    const PRESSURE_NORMAL: u8 = 0;
    const PRESSURE_WARNING: u8 = 1;
    const PRESSURE_CRITICAL: u8 = 2;

    /// Real macOS sysctl + `statfs` reader.
    pub struct NativeSysctlReader;

    impl SysctlReader for NativeSysctlReader {
        fn read_u64(&self, name: &str) -> Option<u64> {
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

        fn read_bytes(&self, name: &str) -> Option<Vec<u8>> {
            let ctl = Ctl::new(name).ok()?;
            match ctl.value().ok()? {
                CtlValue::Struct(bytes) => Some(bytes),
                _ => None,
            }
        }

        fn statfs_available_bytes(&self, path: &str) -> Option<u64> {
            let c_path = CString::new(path).ok()?;
            let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
            let rc = unsafe { libc::statfs(c_path.as_ptr(), &mut stat) };
            if rc != 0 {
                return None;
            }
            Some(stat.f_bavail.saturating_mul(u64::from(stat.f_bsize)))
        }
    }

    /// macOS-native telemetry backend using GCD `DISPATCH_SOURCE_TYPE_MEMORYPRESSURE`
    /// (as an immediate wake-up signal), Mach `host_statistics64(HOST_VM_INFO64)`,
    /// `NSProcessInfo.thermalState`, `sysctl`, `statfs`, and `libproc`.
    pub struct NativeTelemetry {
        topology: HardwareTopology,
        sysctl: Arc<dyn SysctlReader>,
        pressure_level: Arc<AtomicU8>,
        build_process_names: HashSet<String>,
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
        sysctl: Arc<dyn SysctlReader>,
        on_change: Option<Box<dyn Fn() + Send + Sync>>,
    }

    fn encode_pressure(level: MemoryPressure) -> u8 {
        match level {
            MemoryPressure::Normal => PRESSURE_NORMAL,
            MemoryPressure::Warning => PRESSURE_WARNING,
            MemoryPressure::Critical => PRESSURE_CRITICAL,
        }
    }

    fn decode_pressure(encoded: u8) -> MemoryPressure {
        match encoded {
            PRESSURE_CRITICAL => MemoryPressure::Critical,
            PRESSURE_WARNING => MemoryPressure::Warning,
            _ => MemoryPressure::Normal,
        }
    }

    extern "C" fn memory_pressure_handler(ctx: *mut c_void) {
        if ctx.is_null() {
            return;
        }
        // Safety: ctx points to a live PressureContext owned by MemoryPressureWatcher.
        let ctx = unsafe { &*(ctx as *const PressureContext) };
        if let Some(raw) = ctx.sysctl.read_u64("kern.memorystatus_vm_pressure_level") {
            ctx.level.store(
                encode_pressure(pressure_from_raw_level(raw)),
                Ordering::SeqCst,
            );
        }
        if let Some(ref notify) = ctx.on_change {
            notify();
        }
    }

    impl NativeTelemetry {
        pub fn new(on_pressure_change: Option<Box<dyn Fn() + Send + Sync>>) -> Self {
            let sysctl: Arc<dyn SysctlReader> = Arc::new(NativeSysctlReader);
            Self::with_sysctl_reader(sysctl, on_pressure_change, true)
        }

        pub fn with_sysctl_reader(
            sysctl: Arc<dyn SysctlReader>,
            on_pressure_change: Option<Box<dyn Fn() + Send + Sync>>,
            start_watcher: bool,
        ) -> Self {
            let topology = read_hardware_topology(sysctl.as_ref());
            let initial = sysctl
                .read_u64("kern.memorystatus_vm_pressure_level")
                .map(pressure_from_raw_level)
                .unwrap_or(MemoryPressure::Normal);
            let pressure_level = Arc::new(AtomicU8::new(encode_pressure(initial)));
            let watcher = if start_watcher {
                start_memory_pressure_watcher(
                    pressure_level.clone(),
                    sysctl.clone(),
                    on_pressure_change,
                )
            } else {
                None
            };

            Self {
                topology,
                sysctl,
                pressure_level,
                build_process_names: default_build_process_set(),
                _pressure_watcher: watcher,
            }
        }

        pub fn with_build_process_names(mut self, names: Vec<String>) -> Self {
            self.build_process_names = names.into_iter().collect();
            self
        }

        #[cfg(test)]
        pub(crate) fn set_cached_pressure_for_test(&self, level: MemoryPressure) {
            self.pressure_level
                .store(encode_pressure(level), Ordering::SeqCst);
        }
    }

    fn start_memory_pressure_watcher(
        level: Arc<AtomicU8>,
        sysctl: Arc<dyn SysctlReader>,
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

        let ctx = Box::into_raw(Box::new(PressureContext {
            level,
            sysctl,
            on_change,
        }));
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
            let (swap_used_bytes, swap_total_bytes) = read_swap_usage(self.sysctl.as_ref());
            let thermal_state = read_thermal_state();
            let load_avg_1m = read_load_avg_1m();

            // Always re-read the sysctl so a missed/coalesced GCD NORMAL event never sticks WARN.
            let (raw_pressure_level, memory_pressure) =
                match self.sysctl.read_u64("kern.memorystatus_vm_pressure_level") {
                    Some(raw) => {
                        let level = pressure_from_raw_level(raw);
                        self.pressure_level
                            .store(encode_pressure(level), Ordering::SeqCst);
                        (raw, level)
                    }
                    None => {
                        let cached = decode_pressure(self.pressure_level.load(Ordering::SeqCst));
                        let raw = match cached {
                            MemoryPressure::Normal => 1,
                            MemoryPressure::Warning => 2,
                            MemoryPressure::Critical => 4,
                        };
                        (raw, cached)
                    }
                };

            let memorystatus_level = self.sysctl.read_u64("kern.memorystatus_level");
            let swapfile_cnt = self
                .sysctl
                .read_u64("vm.compressor.swapper.swapfile_cnt")
                .unwrap_or(0);
            let swapfile_limit = self
                .sysctl
                .read_u64("vm.compressor.swapper.swapfile_limit")
                .unwrap_or(0);
            let swapfile_size_max = self
                .sysctl
                .read_u64("vm.compressor.swapper.swapfile_size_max")
                .unwrap_or(0);
            let vm_volume_free_bytes = self
                .sysctl
                .statfs_available_bytes("/System/Volumes/VM")
                .unwrap_or(0);

            TelemetrySnapshot {
                timestamp_ms: now_ms(),
                memory_pressure,
                thermal_state,
                compressor_bytes: vm.compressor_bytes,
                internal_bytes: vm.internal_bytes,
                purgeable_bytes: vm.purgeable_bytes,
                swap_used_bytes,
                swap_total_bytes,
                load_avg_1m,
                page_size_bytes: vm.page_size_bytes,
                raw_pressure_level,
                memorystatus_level,
                decompressions: vm.decompressions,
                compressions: vm.compressions,
                swapins: vm.swapins,
                swapouts: vm.swapouts,
                pageins: vm.pageins,
                total_uncompressed_pages_in_compressor: vm.total_uncompressed_pages_in_compressor,
                wire_count: vm.wire_count,
                active_count: vm.active_count,
                inactive_count: vm.inactive_count,
                free_count: vm.free_count,
                speculative_count: vm.speculative_count,
                swapfile_cnt,
                swapfile_limit,
                swapfile_size_max,
                vm_volume_free_bytes,
            }
        }

        fn count_active_build_processes(&self) -> usize {
            let Ok(pids) = pids_by_type(ProcFilter::All) else {
                return 0;
            };
            pids.into_iter()
                .filter(|&pid| {
                    proc_pid::name(pid as i32)
                        .map(|n| is_build_process_name(n.trim(), &self.build_process_names))
                        .unwrap_or(false)
                })
                .count()
        }
    }

    struct VmStats {
        page_size_bytes: u64,
        compressor_bytes: u64,
        internal_bytes: u64,
        purgeable_bytes: u64,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        pageins: u64,
        total_uncompressed_pages_in_compressor: u64,
        wire_count: u64,
        active_count: u64,
        inactive_count: u64,
        free_count: u64,
        speculative_count: u64,
    }

    fn read_vm_stats() -> VmStats {
        extern "C" {
            fn mach_host_self() -> mach2::port::mach_port_t;
        }
        let page_size = unsafe { vm_page_size } as u64;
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
                page_size_bytes: page_size.max(4096),
                compressor_bytes: 0,
                internal_bytes: 0,
                purgeable_bytes: 0,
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
            };
        }
        VmStats {
            page_size_bytes: page_size.max(4096),
            compressor_bytes: u64::from(stats.compressor_page_count) * page_size,
            internal_bytes: u64::from(stats.internal_page_count) * page_size,
            purgeable_bytes: u64::from(stats.purgeable_count) * page_size,
            decompressions: stats.decompressions,
            compressions: stats.compressions,
            swapins: stats.swapins,
            swapouts: stats.swapouts,
            pageins: stats.pageins,
            total_uncompressed_pages_in_compressor: stats.total_uncompressed_pages_in_compressor,
            wire_count: u64::from(stats.wire_count),
            active_count: u64::from(stats.active_count),
            inactive_count: u64::from(stats.inactive_count),
            free_count: u64::from(stats.free_count),
            speculative_count: u64::from(stats.speculative_count),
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

    fn read_swap_usage(sysctl: &dyn SysctlReader) -> (u64, u64) {
        let Some(bytes) = sysctl.read_bytes("vm.swapusage") else {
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

    fn read_hardware_topology(sysctl: &dyn SysctlReader) -> HardwareTopology {
        let perf_cores = sysctl
            .read_u64("hw.perflevel0.physicalcpu")
            .or_else(|| sysctl.read_u64("hw.physicalcpu"))
            .unwrap_or(4) as usize;
        let efficiency_cores = sysctl.read_u64("hw.perflevel1.physicalcpu").unwrap_or(0) as usize;
        let total_memory_bytes = sysctl
            .read_u64("hw.memsize")
            .unwrap_or(16 * 1024 * 1024 * 1024);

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

    /// Fallback no-op sysctl reader for non-macOS hosts.
    pub struct NativeSysctlReader;

    impl SysctlReader for NativeSysctlReader {
        fn read_u64(&self, _name: &str) -> Option<u64> {
            None
        }

        fn read_bytes(&self, _name: &str) -> Option<Vec<u8>> {
            None
        }

        fn statfs_available_bytes(&self, _path: &str) -> Option<u64> {
            None
        }
    }

    /// Portable fallback telemetry backend for non-macOS hosts.
    pub struct NativeTelemetry {
        topology: HardwareTopology,
        sysctl: Arc<dyn SysctlReader>,
        pressure_level: Arc<AtomicU8>,
        build_process_names: HashSet<String>,
    }

    impl NativeTelemetry {
        pub fn new(_on_pressure_change: Option<Box<dyn Fn() + Send + Sync>>) -> Self {
            Self::with_sysctl_reader(Arc::new(NativeSysctlReader), None, false)
        }

        pub fn with_sysctl_reader(
            sysctl: Arc<dyn SysctlReader>,
            _on_pressure_change: Option<Box<dyn Fn() + Send + Sync>>,
            _start_watcher: bool,
        ) -> Self {
            let cpus = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4);
            Self {
                topology: HardwareTopology {
                    perf_cores: cpus,
                    efficiency_cores: 0,
                    total_memory_bytes: 16 * 1024 * 1024 * 1024,
                },
                sysctl,
                pressure_level: Arc::new(AtomicU8::new(0)),
                build_process_names: default_build_process_set(),
            }
        }

        pub fn with_build_process_names(mut self, names: Vec<String>) -> Self {
            self.build_process_names = names.into_iter().collect();
            self
        }

        #[cfg(test)]
        pub(crate) fn set_cached_pressure_for_test(&self, level: MemoryPressure) {
            let encoded = match level {
                MemoryPressure::Normal => 0,
                MemoryPressure::Warning => 1,
                MemoryPressure::Critical => 2,
            };
            self.pressure_level.store(encoded, Ordering::SeqCst);
        }
    }

    impl TelemetrySource for NativeTelemetry {
        fn topology(&self) -> HardwareTopology {
            self.topology
        }

        fn sample(&self) -> TelemetrySnapshot {
            let mut loads = [0.0f64; 3];
            let count = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
            let raw_pressure_level = self
                .sysctl
                .read_u64("kern.memorystatus_vm_pressure_level")
                .unwrap_or(1);
            let memory_pressure = pressure_from_raw_level(raw_pressure_level);
            TelemetrySnapshot {
                timestamp_ms: now_ms(),
                memory_pressure,
                thermal_state: ThermalState::Nominal,
                load_avg_1m: if count >= 1 { loads[0] } else { 0.0 },
                raw_pressure_level,
                memorystatus_level: self.sysctl.read_u64("kern.memorystatus_level"),
                swapfile_cnt: self
                    .sysctl
                    .read_u64("vm.compressor.swapper.swapfile_cnt")
                    .unwrap_or(0),
                swapfile_limit: self
                    .sysctl
                    .read_u64("vm.compressor.swapper.swapfile_limit")
                    .unwrap_or(0),
                swapfile_size_max: self
                    .sysctl
                    .read_u64("vm.compressor.swapper.swapfile_size_max")
                    .unwrap_or(0),
                vm_volume_free_bytes: self
                    .sysctl
                    .statfs_available_bytes("/System/Volumes/VM")
                    .unwrap_or(0),
                ..TelemetrySnapshot::default()
            }
        }

        fn count_active_build_processes(&self) -> usize {
            0
        }
    }
}

pub use platform::{NativeSysctlReader, NativeTelemetry};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    struct FakeSysctlReader {
        u64s: Mutex<HashMap<String, u64>>,
        statfs_free: Mutex<HashMap<String, u64>>,
    }

    impl FakeSysctlReader {
        fn new() -> Self {
            Self {
                u64s: Mutex::new(HashMap::new()),
                statfs_free: Mutex::new(HashMap::new()),
            }
        }

        fn set_u64(&self, key: &str, val: u64) {
            self.u64s.lock().unwrap().insert(key.to_string(), val);
        }

        fn set_statfs_free(&self, path: &str, bytes: u64) {
            self.statfs_free
                .lock()
                .unwrap()
                .insert(path.to_string(), bytes);
        }
    }

    impl SysctlReader for FakeSysctlReader {
        fn read_u64(&self, name: &str) -> Option<u64> {
            self.u64s.lock().unwrap().get(name).copied()
        }

        fn read_bytes(&self, _name: &str) -> Option<Vec<u8>> {
            None
        }

        fn statfs_available_bytes(&self, path: &str) -> Option<u64> {
            self.statfs_free.lock().unwrap().get(path).copied()
        }
    }

    #[test]
    fn sample_rereads_sysctl_when_cached_warning() {
        let reader = Arc::new(FakeSysctlReader::new());
        reader.set_u64("hw.perflevel0.physicalcpu", 8);
        reader.set_u64("hw.perflevel1.physicalcpu", 4);
        reader.set_u64("hw.memsize", 32 * 1024 * 1024 * 1024);
        reader.set_u64("kern.memorystatus_vm_pressure_level", 2); // start at Warning
        reader.set_u64("kern.memorystatus_level", 36);
        reader.set_u64("vm.compressor.swapper.swapfile_cnt", 24);
        reader.set_u64("vm.compressor.swapper.swapfile_limit", 100);
        reader.set_u64(
            "vm.compressor.swapper.swapfile_size_max",
            1024 * 1024 * 1024,
        );
        reader.set_statfs_free("/System/Volumes/VM", 176 * 1024 * 1024 * 1024);

        let telemetry = NativeTelemetry::with_sysctl_reader(reader.clone(), None, false);
        telemetry.set_cached_pressure_for_test(MemoryPressure::Warning);

        // Kernel clears back to Normal (1) without a GCD callback firing:
        reader.set_u64("kern.memorystatus_vm_pressure_level", 1);

        let snap = telemetry.sample();
        assert_eq!(snap.memory_pressure, MemoryPressure::Normal);
        assert_eq!(snap.raw_pressure_level, 1);
        assert_eq!(snap.memorystatus_level, Some(36));
        assert_eq!(snap.swapfile_cnt, 24);
        assert_eq!(snap.swapfile_limit, 100);
        assert_eq!(snap.swapfile_size_max, 1024 * 1024 * 1024);
        assert_eq!(snap.vm_volume_free_bytes, 176 * 1024 * 1024 * 1024);
    }
}
