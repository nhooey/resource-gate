use std::env;
use std::path::PathBuf;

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
        let state_dir = default_state_dir();
        let runtime_dir = default_runtime_dir(&state_dir);

        let socket_path = socket_override
            .or_else(|| env_path("RESOURCE_GATE_SOCKET"))
            .unwrap_or_else(|| runtime_dir.join("daemon.sock"));

        let status_file = status_override
            .or_else(|| env_path("RESOURCE_GATE_STATUS_FILE"))
            .unwrap_or_else(|| state_dir.join("status.json"));

        let jobserver_fifo = fifo_override
            .or_else(|| env_path("RESOURCE_GATE_JOBSERVER_FIFO"))
            .unwrap_or_else(|| runtime_dir.join("jobserver.fifo"));

        Self {
            socket_path,
            status_file,
            jobserver_fifo,
        }
    }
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

fn default_runtime_dir(fallback_state_dir: &std::path::Path) -> PathBuf {
    if let Some(xdg_runtime) = env_path("XDG_RUNTIME_DIR") {
        return xdg_runtime.join("resource-gate");
    }
    fallback_state_dir.to_path_buf()
}
