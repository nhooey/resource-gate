use std::collections::{HashSet, VecDeque};

/// Summary of a top-down process-tree QoS sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QosSweepResult {
    pub applied_pids: Vec<u32>,
    pub skipped_pids: Vec<u32>,
}

/// Trait abstracting OS process-tree background QoS (`PRIO_DARWIN_BG`) enforcement
/// so daemon promotion/backfill logic can be tested deterministically.
pub trait ProcessTreeController: Send + Sync {
    /// Apply background QoS (`PRIO_DARWIN_BG`) top-down across `root_pid` and its descendants.
    fn apply_background_qos(&self, root_pid: u32) -> QosSweepResult;

    /// Clear background QoS (`0`) top-down across `root_pid` and its descendants.
    fn clear_background_qos(&self, root_pid: u32) -> QosSweepResult;
}

/// Pure top-down process-tree sweep (parent first, then children, followed by one re-scan to catch
/// fork races while the parent's QoS was changing).
///
/// `list_children(pid)` returns direct child PIDs of `pid`.
/// `set_qos(pid, background)` applies or clears background QoS on `pid`, returning `Err(errno)`
/// on failures such as `ESRCH` (short-lived exited process) or `EPERM` (different UID).
pub fn sweep_tree_top_down<FChildren, FSet>(
    root_pid: u32,
    background: bool,
    mut list_children: FChildren,
    mut set_qos: FSet,
) -> QosSweepResult
where
    FChildren: FnMut(u32) -> Vec<u32>,
    FSet: FnMut(u32, bool) -> Result<(), i32>,
{
    let mut result = QosSweepResult::default();
    if root_pid == 0 {
        return result;
    }

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let mut discovered_order = Vec::new();

    visited.insert(root_pid);
    queue.push_back(root_pid);

    // Pass 1: top-down BFS — update each parent BEFORE enumerating its children so
    // any child forked afterward inherits the updated QoS automatically.
    while let Some(pid) = queue.pop_front() {
        discovered_order.push(pid);
        match set_qos(pid, background) {
            Ok(()) => result.applied_pids.push(pid),
            Err(_) => result.skipped_pids.push(pid),
        }
        for child in list_children(pid) {
            if child != 0 && visited.insert(child) {
                queue.push_back(child);
            }
        }
    }

    // Pass 2: one re-scan over all discovered nodes to catch children forked during Pass 1.
    let mut rescan_queue = VecDeque::new();
    for &pid in &discovered_order {
        for child in list_children(pid) {
            if child != 0 && visited.insert(child) {
                rescan_queue.push_back(child);
            }
        }
    }
    while let Some(pid) = rescan_queue.pop_front() {
        match set_qos(pid, background) {
            Ok(()) => result.applied_pids.push(pid),
            Err(_) => result.skipped_pids.push(pid),
        }
        for child in list_children(pid) {
            if child != 0 && visited.insert(child) {
                rescan_queue.push_back(child);
            }
        }
    }

    result
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use libproc::libproc::bsd_info::BSDInfo;
    use libproc::libproc::proc_pid::pidinfo;
    use libproc::processes::{ProcFilter, pids_by_type};

    // From XNU <sys/proc_info.h> / bsd/kern/proc_info.c:
    // PROC_FLAG_DARWINBG (0x0001_0000) reflects active Darwin background policy on the task.
    const PROC_FLAG_DARWINBG: u32 = 0x0001_0000;

    /// Native macOS process-tree controller using `libproc::proc_listchildpids` and
    /// `setpriority(PRIO_DARWIN_PROCESS, pid, PRIO_DARWIN_BG | 0)`.
    #[derive(Debug, Default)]
    pub struct NativeProcessTreeController;

    fn list_child_pids(ppid: u32) -> Vec<u32> {
        pids_by_type(ProcFilter::ByParentProcess { ppid }).unwrap_or_default()
    }

    fn set_darwin_bg(pid: u32, background: bool) -> Result<(), i32> {
        let prio = if background { libc::PRIO_DARWIN_BG } else { 0 };
        let rc = unsafe { libc::setpriority(libc::PRIO_DARWIN_PROCESS, pid as libc::id_t, prio) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EPERM))
        }
    }

    /// Query whether `pid` currently has Darwin background QoS (`PRIO_DARWIN_BG`) active
    /// via `libproc` `PROC_PIDTBSDINFO` (`pbi_flags`).
    pub fn is_process_darwin_bg(pid: u32) -> Option<bool> {
        let info = pidinfo::<BSDInfo>(pid as i32, 0).ok()?;
        Some((info.pbi_flags & PROC_FLAG_DARWINBG) != 0)
    }

    impl ProcessTreeController for NativeProcessTreeController {
        fn apply_background_qos(&self, root_pid: u32) -> QosSweepResult {
            sweep_tree_top_down(root_pid, true, list_child_pids, set_darwin_bg)
        }

        fn clear_background_qos(&self, root_pid: u32) -> QosSweepResult {
            sweep_tree_top_down(root_pid, false, list_child_pids, set_darwin_bg)
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    /// No-op process-tree controller on non-macOS hosts.
    #[derive(Debug, Default)]
    pub struct NativeProcessTreeController;

    pub fn is_process_darwin_bg(_pid: u32) -> Option<bool> {
        None
    }

    impl ProcessTreeController for NativeProcessTreeController {
        fn apply_background_qos(&self, _root_pid: u32) -> QosSweepResult {
            QosSweepResult::default()
        }

        fn clear_background_qos(&self, _root_pid: u32) -> QosSweepResult {
            QosSweepResult::default()
        }
    }
}

pub use platform::{NativeProcessTreeController, is_process_darwin_bg};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn sweep_tree_top_down_visits_parents_before_children_and_catches_race_on_rescan() {
        let mut children_calls = HashMap::<u32, usize>::new();
        let mut applied_order = Vec::new();

        let res = sweep_tree_top_down(
            100,
            true,
            |pid| {
                let n = children_calls.entry(pid).or_insert(0);
                *n += 1;
                match (pid, *n) {
                    // On pass 1, pid 100 has children [101, 102].
                    (100, 1) => vec![101, 102],
                    // On pass 2 (re-scan), pid 100 forked a late child 104!
                    (100, 2) => vec![101, 102, 104],
                    (101, 1) => vec![103],
                    // Late child 104 also has a grandchild 105.
                    (104, 1) => vec![105],
                    _ => vec![],
                }
            },
            |pid, bg| {
                assert!(bg);
                applied_order.push(pid);
                if pid == 102 {
                    // Simulate short-lived exited process (ESRCH).
                    Err(libc::ESRCH)
                } else {
                    Ok(())
                }
            },
        );

        // Parent 100 before 101/102, 101 before 103, and re-scan catches 104 before 105.
        assert_eq!(applied_order, vec![100, 101, 102, 103, 104, 105]);
        assert_eq!(res.applied_pids, vec![100, 101, 103, 104, 105]);
        assert_eq!(res.skipped_pids, vec![102]);
    }

    #[test]
    fn sweep_tree_top_down_guards_against_cycles_and_zero_pid() {
        assert_eq!(
            sweep_tree_top_down(0, true, |_| vec![1], |_, _| Ok(())),
            QosSweepResult::default()
        );

        let res = sweep_tree_top_down(
            10,
            false,
            |pid| match pid {
                10 => vec![20, 0],
                20 => vec![10], // synthetic cycle
                _ => vec![],
            },
            |_, bg| {
                assert!(!bg);
                Ok(())
            },
        );
        assert_eq!(res.applied_pids, vec![10, 20]);
        assert!(res.skipped_pids.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_live_darwin_bg_set_and_clear_on_child_process() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep child");
        let pid = child.id();

        let ctrl = NativeProcessTreeController;
        let applied = ctrl.apply_background_qos(pid);
        assert!(
            applied.applied_pids.contains(&pid),
            "expected PRIO_DARWIN_BG applied to {pid}, got {applied:?}"
        );
        assert_eq!(is_process_darwin_bg(pid), Some(true));

        let cleared = ctrl.clear_background_qos(pid);
        assert!(
            cleared.applied_pids.contains(&pid),
            "expected PRIO_DARWIN_BG cleared on {pid}, got {cleared:?}"
        );
        assert_eq!(is_process_darwin_bg(pid), Some(false));

        let _ = child.kill();
        let _ = child.wait();
    }
}
