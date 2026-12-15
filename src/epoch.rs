use std::collections::HashSet;

const MAX_ANCESTOR_DEPTH: usize = 64;

/// A single process entry in an upward ancestor chain (`child -> parent -> ... -> init`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessAncestor {
    pub pid: u32,
    pub ppid: u32,
    pub comm: String,
    pub start_time_ms: Option<u64>,
}

/// Normalize a process name for stop-list matching: take basename, strip leading `-`
/// (login shells like `-zsh`), trim whitespace, and lowercase.
pub fn normalize_process_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    base.trim_start_matches('-').to_ascii_lowercase()
}

/// Return `true` if `comm` matches any entry in `stop_list` after normalization.
pub fn matches_stop_list(comm: &str, stop_list: &[String]) -> bool {
    let needle = normalize_process_name(comm);
    if needle.is_empty() {
        return false;
    }
    stop_list
        .iter()
        .any(|entry| normalize_process_name(entry) == needle)
}

/// Pure three-tier task-epoch resolution:
///
/// 1. Explicit `explicit_epoch_ms` (`--task-epoch` or `RESOURCE_GATE_TASK_EPOCH`) when `Some(ms)`
///    with `ms > 0`.
/// 2. Highest ancestor strictly below PID `<= 1` and strictly below any ancestor matching
///    `stop_list`, using that ancestor's `start_time_ms`.
/// 3. `fallback_now_ms` (enqueue timestamp fallback).
pub fn resolve_task_epoch_from_ancestors(
    explicit_epoch_ms: Option<u64>,
    ancestors: &[ProcessAncestor],
    stop_list: &[String],
    fallback_now_ms: u64,
) -> u64 {
    if let Some(ms) = explicit_epoch_ms.filter(|&ms| ms > 0) {
        return ms;
    }

    let mut chosen: Option<u64> = None;
    for ancestor in ancestors {
        if ancestor.pid <= 1 {
            break;
        }
        if matches_stop_list(&ancestor.comm, stop_list) {
            break;
        }
        if let Some(start_ms) = ancestor.start_time_ms.filter(|&ms| ms > 0) {
            chosen = Some(start_ms);
        }
    }

    chosen.unwrap_or(fallback_now_ms)
}

/// Resolve the caller's task epoch in milliseconds using the live OS process tree.
pub fn resolve_task_epoch(
    explicit_epoch_ms: Option<u64>,
    stop_list: &[String],
    fallback_now_ms: u64,
) -> u64 {
    if let Some(ms) = explicit_epoch_ms.filter(|&ms| ms > 0) {
        return ms;
    }
    let ancestors = collect_ancestors(std::process::id());
    resolve_task_epoch_from_ancestors(None, &ancestors, stop_list, fallback_now_ms)
}

/// Parse `/proc/<pid>/stat` into `(ppid, comm, start_time_ms)`.
///
/// Handles process names containing spaces or parentheses by locating the last `)`.
pub fn parse_linux_proc_stat(
    stat_contents: &str,
    boot_time_secs: u64,
    clock_ticks_per_sec: u64,
) -> Option<(u32, String, u64)> {
    if clock_ticks_per_sec == 0 {
        return None;
    }
    let open = stat_contents.find('(')?;
    let close = stat_contents.rfind(')')?;
    if close <= open {
        return None;
    }
    let comm = stat_contents[open + 1..close].to_string();
    let rest = stat_contents.get(close + 1..)?.trim();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Fields after `)`: 0 = state, 1 = ppid, ..., 19 = starttime (field 22 overall).
    let ppid: u32 = fields.get(1)?.parse().ok()?;
    let start_ticks: u64 = fields.get(19)?.parse().ok()?;
    let offset_ms = ((start_ticks as u128) * 1000 / (clock_ticks_per_sec as u128)) as u64;
    let start_time_ms = boot_time_secs
        .saturating_mul(1000)
        .saturating_add(offset_ms);
    Some((ppid, comm, start_time_ms))
}

/// Parse `btime <secs>` from `/proc/stat`.
pub fn parse_linux_boot_time_secs(proc_stat: &str) -> Option<u64> {
    proc_stat.lines().find_map(|line| {
        let rest = line.strip_prefix("btime ")?;
        rest.trim().parse::<u64>().ok()
    })
}

/// Collect the ancestor chain starting at `start_pid` and walking upward via `ppid`.
pub fn collect_ancestors(start_pid: u32) -> Vec<ProcessAncestor> {
    let mut ancestors = Vec::new();
    let mut visited = HashSet::new();
    let mut pid = start_pid;

    for _ in 0..MAX_ANCESTOR_DEPTH {
        if pid <= 1 || !visited.insert(pid) {
            break;
        }
        let Some(entry) = query_process_info(pid) else {
            break;
        };
        let next_pid = entry.ppid;
        ancestors.push(entry);
        if next_pid == 0 || next_pid == pid {
            break;
        }
        pid = next_pid;
    }

    ancestors
}

#[cfg(target_os = "macos")]
fn query_process_info(pid: u32) -> Option<ProcessAncestor> {
    use libproc::libproc::bsd_info::BSDInfo;
    use libproc::libproc::proc_pid;

    let info = proc_pid::pidinfo::<BSDInfo>(pid as i32, 0).ok()?;
    let ppid = info.pbi_ppid;
    let comm = proc_pid::name(pid as i32)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| c_char_array_to_string(&info.pbi_comm));
    let start_time_ms = if info.pbi_start_tvsec > 0 {
        Some(
            info.pbi_start_tvsec
                .saturating_mul(1000)
                .saturating_add(info.pbi_start_tvusec / 1000),
        )
    } else {
        None
    };

    Some(ProcessAncestor {
        pid,
        ppid,
        comm,
        start_time_ms,
    })
}

#[cfg(target_os = "macos")]
fn c_char_array_to_string(buf: &[std::os::raw::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(target_os = "linux")]
fn query_process_info(pid: u32) -> Option<ProcessAncestor> {
    let stat_contents = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let proc_stat = std::fs::read_to_string("/proc/stat").ok()?;
    let btime = parse_linux_boot_time_secs(&proc_stat)?;
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks <= 0 {
        return None;
    }
    let (ppid, comm, start_time_ms) = parse_linux_proc_stat(&stat_contents, btime, ticks as u64)?;
    Some(ProcessAncestor {
        pid,
        ppid,
        comm,
        start_time_ms: Some(start_time_ms),
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn query_process_info(_pid: u32) -> Option<ProcessAncestor> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stop_list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn explicit_epoch_takes_precedence_over_ancestors_and_fallback() {
        let ancestors = vec![ProcessAncestor {
            pid: 500,
            ppid: 400,
            comm: "cargo".to_string(),
            start_time_ms: Some(10_000),
        }];
        let resolved = resolve_task_epoch_from_ancestors(
            Some(5_555),
            &ancestors,
            &stop_list(&["zsh"]),
            99_999,
        );
        assert_eq!(resolved, 5_555);
    }

    #[test]
    fn ancestor_walk_stops_immediately_below_stop_list_entry() {
        let ancestors = vec![
            ProcessAncestor {
                pid: 500,
                ppid: 400,
                comm: "resource-gate".to_string(),
                start_time_ms: Some(50_000),
            },
            ProcessAncestor {
                pid: 400,
                ppid: 300,
                comm: "cargo".to_string(),
                start_time_ms: Some(40_000),
            },
            ProcessAncestor {
                pid: 300,
                ppid: 200,
                comm: "make".to_string(),
                start_time_ms: Some(30_000),
            },
            ProcessAncestor {
                pid: 200,
                ppid: 100,
                comm: "-zsh".to_string(),
                start_time_ms: Some(1_000),
            },
            ProcessAncestor {
                pid: 100,
                ppid: 1,
                comm: "tmux".to_string(),
                start_time_ms: Some(500),
            },
        ];

        // Stops immediately below `-zsh` (normalized to `zsh`), picking `make`.
        let resolved = resolve_task_epoch_from_ancestors(
            None,
            &ancestors,
            &stop_list(&["zsh", "tmux", "launchd"]),
            99_999,
        );
        assert_eq!(resolved, 30_000);
    }

    #[test]
    fn falls_back_to_enqueue_timestamp_when_no_eligible_ancestor() {
        let ancestors = vec![ProcessAncestor {
            pid: 200,
            ppid: 1,
            comm: "zsh".to_string(),
            start_time_ms: Some(1_000),
        }];
        let resolved =
            resolve_task_epoch_from_ancestors(None, &ancestors, &stop_list(&["zsh"]), 88_888);
        assert_eq!(resolved, 88_888);

        let empty = resolve_task_epoch_from_ancestors(None, &[], &stop_list(&["zsh"]), 77_777);
        assert_eq!(empty, 77_777);
    }

    #[test]
    fn stops_before_pid_one_even_with_empty_stop_list() {
        let ancestors = vec![
            ProcessAncestor {
                pid: 42,
                ppid: 1,
                comm: "build-driver".to_string(),
                start_time_ms: Some(42_000),
            },
            ProcessAncestor {
                pid: 1,
                ppid: 0,
                comm: "launchd".to_string(),
                start_time_ms: Some(100),
            },
        ];
        let resolved = resolve_task_epoch_from_ancestors(None, &ancestors, &[], 99_999);
        assert_eq!(resolved, 42_000);
    }

    #[test]
    fn parses_linux_proc_stat_with_parens_and_spaces_in_comm() {
        // Synthetic /proc/<pid>/stat with spaces and parens inside comm.
        // Fields after `)`: state(0) ppid(1) pgrp(2) session(3) tty(4) tpgid(5) flags(6)
        // minflt(7) cminflt(8) majflt(9) cmajflt(10) utime(11) stime(12) cutime(13) cstime(14)
        // priority(15) nice(16) num_threads(17) itrealvalue(18) starttime(19)
        let stat = "1234 (my (weird) proc) S 567 1 1 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 25000 0";
        let (ppid, comm, start_ms) = parse_linux_proc_stat(stat, 1_700_000_000, 100).unwrap();
        assert_eq!(ppid, 567);
        assert_eq!(comm, "my (weird) proc");
        assert_eq!(start_ms, 1_700_000_000_000 + 250_000);
    }

    #[test]
    fn parses_linux_btime_from_proc_stat() {
        let proc_stat = "cpu 1 2 3\nbtime 1700001234\nprocesses 500\n";
        assert_eq!(parse_linux_boot_time_secs(proc_stat), Some(1_700_001_234));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_live_ancestor_walk_finds_current_process_with_nonzero_start_time() {
        let chain = collect_ancestors(std::process::id());
        assert!(
            !chain.is_empty(),
            "expected at least self in ancestor chain"
        );
        assert_eq!(chain[0].pid, std::process::id());
        assert!(
            chain[0].start_time_ms.is_some_and(|ms| ms > 0),
            "expected positive start_time_ms for current process, got {:?}",
            chain[0]
        );
    }
}
