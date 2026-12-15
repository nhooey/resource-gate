use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Resolved filesystem paths used by the daemon and CLI clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatePaths {
    pub socket_path: PathBuf,
    pub status_file: PathBuf,
    pub jobserver_fifo: PathBuf,
}

impl GatePaths {
    pub fn resolve(
        socket_override: Option<PathBuf>,
        status_override: Option<PathBuf>,
        fifo_override: Option<PathBuf>,
    ) -> Self {
        Self::resolve_with_runtime_dir(None, socket_override, status_override, fifo_override)
    }

    pub fn resolve_with_runtime_dir(
        config_runtime_dir: Option<PathBuf>,
        socket_override: Option<PathBuf>,
        status_override: Option<PathBuf>,
        fifo_override: Option<PathBuf>,
    ) -> Self {
        let explicit_runtime_dir = env_path("RESOURCE_GATE_RUNTIME_DIR").or(config_runtime_dir);
        let state_dir = default_state_dir();
        let runtime_dir = explicit_runtime_dir
            .clone()
            .unwrap_or_else(|| default_runtime_dir(&state_dir));
        let status_base_dir = explicit_runtime_dir.unwrap_or(state_dir);

        let socket_path = socket_override
            .or_else(|| env_path("RESOURCE_GATE_SOCKET"))
            .unwrap_or_else(|| runtime_dir.join("daemon.sock"));

        let status_file = status_override
            .or_else(|| env_path("RESOURCE_GATE_STATUS_FILE"))
            .unwrap_or_else(|| status_base_dir.join("status.json"));

        let jobserver_fifo = fifo_override
            .or_else(|| env_path("RESOURCE_GATE_JOBSERVER_FIFO"))
            .unwrap_or_else(|| runtime_dir.join("jobserver.fifo"));

        Self {
            socket_path,
            status_file,
            jobserver_fifo,
        }
    }

    /// Resolve the per-slot jobserver FIFO path (`slot-<id>.fifo`) in the runtime directory.
    pub fn slot_fifo_path(&self, slot_id: u64) -> PathBuf {
        self.jobserver_fifo
            .parent()
            .unwrap_or_else(|| Path::new("/tmp"))
            .join(format!("slot-{slot_id}.fifo"))
    }
}

/// Ensure a runtime directory exists with owner-only `0700` permissions.
pub fn ensure_runtime_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn env_path(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn default_state_dir() -> PathBuf {
    if let Some(xdg_state) = env_path("XDG_STATE_HOME") {
        return xdg_state.join("resource-gate");
    }
    if let Some(home) = env_path("HOME") {
        return home.join(".local/state/resource-gate");
    }
    PathBuf::from("/tmp/resource-gate")
}

fn default_runtime_dir(fallback_state_dir: &Path) -> PathBuf {
    if let Some(xdg_runtime) = env_path("XDG_RUNTIME_DIR") {
        return xdg_runtime.join("resource-gate");
    }
    fallback_state_dir.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_runtime_dir_routes_all_three_paths() {
        let dir = PathBuf::from("/tmp/resource-gate-custom-test");
        let paths = GatePaths::resolve_with_runtime_dir(Some(dir.clone()), None, None, None);
        if env_path("RESOURCE_GATE_RUNTIME_DIR").is_none()
            && env_path("RESOURCE_GATE_SOCKET").is_none()
            && env_path("RESOURCE_GATE_STATUS_FILE").is_none()
            && env_path("RESOURCE_GATE_JOBSERVER_FIFO").is_none()
        {
            assert_eq!(paths.socket_path, dir.join("daemon.sock"));
            assert_eq!(paths.status_file, dir.join("status.json"));
            assert_eq!(paths.jobserver_fifo, dir.join("jobserver.fifo"));
        }
    }

    #[test]
    fn ensure_runtime_dir_creates_0700_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("rt-dir");
        ensure_runtime_dir(&target).unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
