use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

/// Observed human-idle state from the host OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HumanIdleReading {
    /// Host reports `duration_ms` milliseconds since the last human input event.
    Idle { duration_ms: u64 },
    /// No interactive/graphical/TTY user session is present (e.g. headless host).
    NoSession,
    /// Platform idle telemetry is unavailable or could not be queried.
    Unavailable,
}

/// Host AC/battery power source state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSource {
    Ac,
    Battery,
    Unknown,
}

impl fmt::Display for PowerSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ac => write!(f, "ac"),
            Self::Battery => write!(f, "battery"),
            Self::Unknown => write!(f, "unknown"),
        }
    }
}

/// Point-in-time snapshot of human-idle and power-source telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleTelemetrySnapshot {
    pub human_idle: HumanIdleReading,
    pub power_source: PowerSource,
}

impl Default for IdleTelemetrySnapshot {
    fn default() -> Self {
        Self {
            human_idle: HumanIdleReading::Unavailable,
            power_source: PowerSource::Unknown,
        }
    }
}

/// Platform-abstracted human-idle and AC-power telemetry source.
pub trait IdleTelemetry: Send + Sync {
    fn sample_idle(&self) -> IdleTelemetrySnapshot;
}

/// Deterministic mock `IdleTelemetry` implementation for unit and integration tests.
#[derive(Debug)]
pub struct MockIdleTelemetry {
    snapshot: Mutex<IdleTelemetrySnapshot>,
}

impl MockIdleTelemetry {
    pub fn new(snapshot: IdleTelemetrySnapshot) -> Self {
        Self {
            snapshot: Mutex::new(snapshot),
        }
    }

    pub fn idle(duration_ms: u64, power_source: PowerSource) -> Self {
        Self::new(IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::Idle { duration_ms },
            power_source,
        })
    }

    pub fn no_session(power_source: PowerSource) -> Self {
        Self::new(IdleTelemetrySnapshot {
            human_idle: HumanIdleReading::NoSession,
            power_source,
        })
    }

    pub fn set_snapshot(&self, snapshot: IdleTelemetrySnapshot) {
        *self.snapshot.lock().unwrap() = snapshot;
    }

    pub fn set_human_idle(&self, human_idle: HumanIdleReading) {
        self.snapshot.lock().unwrap().human_idle = human_idle;
    }

    pub fn set_power_source(&self, power_source: PowerSource) {
        self.snapshot.lock().unwrap().power_source = power_source;
    }
}

impl IdleTelemetry for MockIdleTelemetry {
    fn sample_idle(&self) -> IdleTelemetrySnapshot {
        *self.snapshot.lock().unwrap()
    }
}

/// Evaluate `systemd-logind` manager state (`ListSessions` count, `IdleHint`, `IdleSinceHint`)
/// into a `HumanIdleReading`. Pure function so it is unit-tested on all platforms.
pub fn evaluate_logind_idle(
    active_session_count: usize,
    idle_hint: bool,
    idle_since_hint_us: u64,
    now_us: u64,
) -> HumanIdleReading {
    if active_session_count == 0 {
        return HumanIdleReading::NoSession;
    }
    if !idle_hint {
        return HumanIdleReading::Idle { duration_ms: 0 };
    }
    if idle_since_hint_us == 0 {
        return HumanIdleReading::NoSession;
    }
    let elapsed_us = now_us.saturating_sub(idle_since_hint_us);
    HumanIdleReading::Idle {
        duration_ms: elapsed_us / 1_000,
    }
}

/// Parse Linux `/sys/class/power_supply` directory entries into a `PowerSource`.
/// Pure filesystem helper so it is unit-tested on all platforms.
pub fn read_power_source_from_sysfs(dir: &Path) -> PowerSource {
    let Ok(entries) = fs::read_dir(dir) else {
        return PowerSource::Unknown;
    };

    let mut saw_online_supply = false;
    let mut saw_battery_discharging = false;
    let mut saw_battery_charging_or_full = false;

    for entry in entries.flatten() {
        let path = entry.path();
        let supply_type = fs::read_to_string(path.join("type"))
            .ok()
            .map(|s| s.trim().to_string());

        if supply_type.as_deref() == Some("Battery") {
            if let Ok(status) = fs::read_to_string(path.join("status")) {
                match status.trim() {
                    "Discharging" => saw_battery_discharging = true,
                    "Charging" | "Full" | "Not charging" => saw_battery_charging_or_full = true,
                    _ => {}
                }
            }
            continue;
        }

        if let Ok(online) = fs::read_to_string(path.join("online")) {
            saw_online_supply = true;
            if online.trim() == "1" {
                return PowerSource::Ac;
            }
        }
    }

    if saw_online_supply || saw_battery_discharging {
        PowerSource::Battery
    } else if saw_battery_charging_or_full {
        PowerSource::Ac
    } else {
        PowerSource::Unknown
    }
}

/// Parse `busctl get-property` output for a boolean property (e.g. `b true`).
pub fn parse_busctl_bool(output: &str) -> Option<bool> {
    let mut parts = output.split_whitespace();
    if parts.next()? != "b" {
        return None;
    }
    match parts.next()? {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Parse `busctl get-property` output for a uint64 property (e.g. `t 1700000000000000`).
pub fn parse_busctl_u64(output: &str) -> Option<u64> {
    let mut parts = output.split_whitespace();
    if parts.next()? != "t" {
        return None;
    }
    parts.next()?.parse::<u64>().ok()
}

/// Parse `busctl call ... ListSessions` plain output (e.g. `a(susso) 2 "1" 1000 ...`).
pub fn parse_busctl_session_count(output: &str) -> Option<usize> {
    let mut parts = output.split_whitespace();
    let sig = parts.next()?;
    if !sig.starts_with("a(") {
        return None;
    }
    parts.next()?.parse::<usize>().ok()
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT64_TYPE: isize = 4;
    const K_IO_MAIN_PORT_DEFAULT: u32 = 0;

    #[repr(C)]
    struct CFRange {
        location: isize,
        length: isize,
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
        fn IORegistryEntryCreateCFProperty(
            entry: u32,
            key: *const c_void,
            allocator: *const c_void,
            options: u32,
        ) -> *const c_void;
        fn IOObjectRelease(object: u32) -> i32;
        fn IOPSCopyPowerSourcesInfo() -> *const c_void;
        fn IOPSGetProvidingPowerSourceType(snapshot: *const c_void) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetLength(the_data: *const c_void) -> isize;
        fn CFDataGetBytes(the_data: *const c_void, range: CFRange, buffer: *mut u8);
        fn CFRelease(cf: *const c_void);
    }

    /// macOS-native idle telemetry using `IOKit` `IOHIDSystem` `HIDIdleTime`
    /// and `IOPSGetProvidingPowerSourceType` (works in LaunchAgent, LaunchDaemon, and SSH).
    #[derive(Debug, Default)]
    pub struct NativeIdleTelemetry;

    impl NativeIdleTelemetry {
        pub fn new() -> Self {
            Self
        }
    }

    impl IdleTelemetry for NativeIdleTelemetry {
        fn sample_idle(&self) -> IdleTelemetrySnapshot {
            IdleTelemetrySnapshot {
                human_idle: read_hid_idle_time(),
                power_source: read_power_source(),
            }
        }
    }

    fn read_hid_idle_time() -> HumanIdleReading {
        unsafe {
            let matching = IOServiceMatching(c"IOHIDSystem".as_ptr());
            if matching.is_null() {
                return HumanIdleReading::Unavailable;
            }
            // IOServiceGetMatchingService consumes one reference to `matching`.
            let service = IOServiceGetMatchingService(K_IO_MAIN_PORT_DEFAULT, matching);
            if service == 0 {
                return HumanIdleReading::Unavailable;
            }

            let key = CFStringCreateWithCString(
                ptr::null(),
                c"HIDIdleTime".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if key.is_null() {
                IOObjectRelease(service);
                return HumanIdleReading::Unavailable;
            }

            let prop = IORegistryEntryCreateCFProperty(service, key, ptr::null(), 0);
            CFRelease(key);
            IOObjectRelease(service);

            if prop.is_null() {
                return HumanIdleReading::Unavailable;
            }

            let nanos: Option<u64> = if CFGetTypeID(prop) == CFNumberGetTypeID() {
                let mut val: i64 = 0;
                if CFNumberGetValue(prop, K_CF_NUMBER_SINT64_TYPE, (&raw mut val).cast()) != 0 {
                    Some(val.max(0) as u64)
                } else {
                    None
                }
            } else if CFGetTypeID(prop) == CFDataGetTypeID() {
                if CFDataGetLength(prop) >= 8 {
                    let mut buf = [0u8; 8];
                    CFDataGetBytes(
                        prop,
                        CFRange {
                            location: 0,
                            length: 8,
                        },
                        buf.as_mut_ptr(),
                    );
                    Some(u64::from_ne_bytes(buf))
                } else {
                    None
                }
            } else {
                None
            };

            CFRelease(prop);

            match nanos {
                Some(ns) => HumanIdleReading::Idle {
                    duration_ms: ns / 1_000_000,
                },
                None => HumanIdleReading::Unavailable,
            }
        }
    }

    fn read_power_source() -> PowerSource {
        unsafe {
            let snapshot = IOPSCopyPowerSourcesInfo();
            if snapshot.is_null() {
                return PowerSource::Unknown;
            }
            // Get-rule: `source_cf` is owned by `snapshot` and must NOT be released separately.
            let source_cf = IOPSGetProvidingPowerSourceType(snapshot);
            let result = if source_cf.is_null() {
                PowerSource::Unknown
            } else {
                let mut buf = [0 as c_char; 64];
                if CFStringGetCString(
                    source_cf,
                    buf.as_mut_ptr(),
                    buf.len() as isize,
                    K_CF_STRING_ENCODING_UTF8,
                ) != 0
                {
                    match CStr::from_ptr(buf.as_ptr()).to_str().ok() {
                        Some("AC Power") => PowerSource::Ac,
                        Some("Battery Power") | Some("UPS Power") => PowerSource::Battery,
                        _ => PowerSource::Unknown,
                    }
                } else {
                    PowerSource::Unknown
                }
            };
            CFRelease(snapshot);
            result
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Linux-native idle telemetry using `systemd-logind` D-Bus (`org.freedesktop.login1`
    /// `IdleHint` / `IdleSinceHint` / `ListSessions`) and `/sys/class/power_supply/*/online`.
    #[derive(Debug, Default)]
    pub struct NativeIdleTelemetry;

    impl NativeIdleTelemetry {
        pub fn new() -> Self {
            Self
        }
    }

    impl IdleTelemetry for NativeIdleTelemetry {
        fn sample_idle(&self) -> IdleTelemetrySnapshot {
            IdleTelemetrySnapshot {
                human_idle: read_logind_idle(),
                power_source: read_power_source_from_sysfs(Path::new("/sys/class/power_supply")),
            }
        }
    }

    fn run_busctl(args: &[&str]) -> Option<String> {
        let output = Command::new("busctl").args(args).output().ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }

    fn read_logind_idle() -> HumanIdleReading {
        let sessions_out = match run_busctl(&[
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "ListSessions",
        ]) {
            Some(out) => out,
            None => return HumanIdleReading::Unavailable,
        };
        let Some(session_count) = parse_busctl_session_count(&sessions_out) else {
            return HumanIdleReading::Unavailable;
        };
        if session_count == 0 {
            return HumanIdleReading::NoSession;
        }

        let idle_hint_out = match run_busctl(&[
            "get-property",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "IdleHint",
        ]) {
            Some(out) => out,
            None => return HumanIdleReading::Unavailable,
        };
        let Some(idle_hint) = parse_busctl_bool(&idle_hint_out) else {
            return HumanIdleReading::Unavailable;
        };

        let idle_since_out = match run_busctl(&[
            "get-property",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "IdleSinceHint",
        ]) {
            Some(out) => out,
            None => return HumanIdleReading::Unavailable,
        };
        let Some(idle_since_us) = parse_busctl_u64(&idle_since_out) else {
            return HumanIdleReading::Unavailable;
        };

        let now_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64);

        evaluate_logind_idle(session_count, idle_hint, idle_since_us, now_us)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use super::*;

    /// Portable fallback idle telemetry for unsupported platforms.
    #[derive(Debug, Default)]
    pub struct NativeIdleTelemetry;

    impl NativeIdleTelemetry {
        pub fn new() -> Self {
            Self
        }
    }

    impl IdleTelemetry for NativeIdleTelemetry {
        fn sample_idle(&self) -> IdleTelemetrySnapshot {
            IdleTelemetrySnapshot::default()
        }
    }
}

pub use platform::NativeIdleTelemetry;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn logind_idle_evaluation_covers_active_idle_and_headless() {
        assert_eq!(
            evaluate_logind_idle(0, true, 0, 1_000_000),
            HumanIdleReading::NoSession
        );
        assert_eq!(
            evaluate_logind_idle(1, false, 0, 1_000_000),
            HumanIdleReading::Idle { duration_ms: 0 }
        );
        assert_eq!(
            evaluate_logind_idle(1, true, 0, 1_000_000),
            HumanIdleReading::NoSession
        );
        assert_eq!(
            evaluate_logind_idle(2, true, 1_000_000_000, 1_600_000_000),
            HumanIdleReading::Idle {
                duration_ms: 600_000
            }
        );
    }

    #[test]
    fn busctl_parsers_handle_standard_outputs() {
        assert_eq!(parse_busctl_bool("b true\n"), Some(true));
        assert_eq!(parse_busctl_bool("b false\n"), Some(false));
        assert_eq!(parse_busctl_bool("s true\n"), None);

        assert_eq!(
            parse_busctl_u64("t 1700000000123456\n"),
            Some(1_700_000_000_123_456)
        );
        assert_eq!(parse_busctl_u64("u 42\n"), None);

        assert_eq!(parse_busctl_session_count("a(susso) 0\n"), Some(0));
        assert_eq!(
            parse_busctl_session_count(
                "a(susso) 2 \"1\" 1000 \"alice\" \"seat0\" \"/org/freedesktop/login1/session/_31\" \"2\" 1000 \"alice\" \"\" \"/org/freedesktop/login1/session/_32\"\n"
            ),
            Some(2)
        );
    }

    #[test]
    fn sysfs_power_supply_detects_ac_battery_and_unknown() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(
            read_power_source_from_sysfs(tmp.path()),
            PowerSource::Unknown
        );

        let ac = tmp.path().join("AC0");
        fs::create_dir_all(&ac).unwrap();
        fs::write(ac.join("type"), "Mains\n").unwrap();
        fs::write(ac.join("online"), "1\n").unwrap();
        assert_eq!(read_power_source_from_sysfs(tmp.path()), PowerSource::Ac);

        fs::write(ac.join("online"), "0\n").unwrap();
        assert_eq!(
            read_power_source_from_sysfs(tmp.path()),
            PowerSource::Battery
        );

        let bat = tmp.path().join("BAT0");
        fs::create_dir_all(&bat).unwrap();
        fs::write(bat.join("type"), "Battery\n").unwrap();
        fs::write(bat.join("status"), "Discharging\n").unwrap();
        // Still battery because AC0 online is 0.
        assert_eq!(
            read_power_source_from_sysfs(tmp.path()),
            PowerSource::Battery
        );

        // Remove AC0; fall back to BAT0 status.
        fs::remove_dir_all(&ac).unwrap();
        assert_eq!(
            read_power_source_from_sysfs(tmp.path()),
            PowerSource::Battery
        );
        fs::write(bat.join("status"), "Charging\n").unwrap();
        assert_eq!(read_power_source_from_sysfs(tmp.path()), PowerSource::Ac);
    }

    #[test]
    fn mock_idle_telemetry_updates_deterministically() {
        let mock = MockIdleTelemetry::idle(30_000, PowerSource::Battery);
        assert_eq!(
            mock.sample_idle(),
            IdleTelemetrySnapshot {
                human_idle: HumanIdleReading::Idle {
                    duration_ms: 30_000
                },
                power_source: PowerSource::Battery,
            }
        );
        mock.set_power_source(PowerSource::Ac);
        mock.set_human_idle(HumanIdleReading::NoSession);
        assert_eq!(
            mock.sample_idle(),
            IdleTelemetrySnapshot {
                human_idle: HumanIdleReading::NoSession,
                power_source: PowerSource::Ac,
            }
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_native_idle_telemetry_reads_iokit() {
        let native = NativeIdleTelemetry::new();
        let snap = native.sample_idle();
        assert!(
            matches!(snap.human_idle, HumanIdleReading::Idle { .. }),
            "expected IOKit HIDIdleTime reading on macOS, got {:?}",
            snap.human_idle
        );
        assert_ne!(
            snap.power_source,
            PowerSource::Unknown,
            "expected IOPSGetProvidingPowerSourceType reading on macOS"
        );
    }
}
