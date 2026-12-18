use crate::support::{FakeTelemetry, start_test_daemon};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;
use tempfile::TempDir;

#[test]
fn shim_fast_path_passthrough_skips_daemon_and_preserves_argv0() {
    let tmp = TempDir::new().unwrap();
    let shim_dir = tmp.path().join("shims");
    let real_dir = tmp.path().join("real");
    fs::create_dir_all(&shim_dir).unwrap();
    fs::create_dir_all(&real_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let shim_link = shim_dir.join("faketool");
    symlink(bin, &shim_link).unwrap();

    let real_tool = real_dir.join("faketool");
    fs::write(&real_tool, include_str!("../fixtures/shims/faketool.sh")).unwrap();
    fs::set_permissions(&real_tool, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_path = tmp.path().join("config.yaml");
    fs::write(
        &cfg_path,
        include_str!("../fixtures/config/shims-passthrough.yaml"),
    )
    .unwrap();

    let path_env = std::env::join_paths([&shim_dir, &real_dir]).unwrap();

    // 1. RESOURCE_GATE_ACTIVE=1 bypasses config & daemon immediately.
    let active_out = Command::new(&shim_link)
        .env("PATH", &path_env)
        .env("RESOURCE_GATE_ACTIVE", "1")
        .env_remove("RESOURCE_GATE_DISABLE")
        .args(["build", "--release"])
        .output()
        .expect("run shim with RESOURCE_GATE_ACTIVE=1");
    assert!(active_out.status.success());
    assert!(
        active_out.stderr.is_empty(),
        "expected zero daemon warnings, got: {}",
        String::from_utf8_lossy(&active_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&active_out.stdout),
        format!(
            "argv0={} active=1 args=build --release",
            real_tool.display()
        )
    );

    // 2. RESOURCE_GATE_DISABLE=1 bypasses config & daemon immediately.
    let disabled_out = Command::new(&shim_link)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env("RESOURCE_GATE_DISABLE", "1")
        .args(["build"])
        .output()
        .expect("run shim with RESOURCE_GATE_DISABLE=1");
    assert!(disabled_out.status.success());
    assert!(disabled_out.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&disabled_out.stdout),
        format!("argv0={} active=unset args=build", real_tool.display())
    );

    // 3. Non-matching subcommand passes through with zero daemon IPC (no daemon running).
    let non_heavy_out = Command::new(bin)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "shim",
            "faketool",
            "--",
            "--version",
        ])
        .output()
        .expect("run non-heavy shim subcommand");
    assert!(non_heavy_out.status.success());
    assert!(
        non_heavy_out.stderr.is_empty(),
        "expected zero daemon IPC warnings, got: {}",
        String::from_utf8_lossy(&non_heavy_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&non_heavy_out.stdout),
        format!("argv0={} active=unset args=--version", real_tool.display())
    );

    // 4. Loop-safe PATH resolution returns exit 127 when only shims are in PATH.
    let loop_only_path = std::env::join_paths([&shim_dir]).unwrap();
    let loop_out = Command::new(&shim_link)
        .env("PATH", &loop_only_path)
        .env("RESOURCE_GATE_ACTIVE", "1")
        .args(["--version"])
        .output()
        .expect("run shim with loop-only PATH");
    assert_eq!(loop_out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&loop_out.stderr).contains("could not locate real executable"));
}

#[test]
fn shim_gated_execution_acquires_slot_expands_slots_and_injects_jobserver() {
    let tmp = TempDir::new().unwrap();
    let tel = FakeTelemetry::nominal();
    let (paths, handle) = start_test_daemon(&tmp, tel, 1);

    let shim_dir = tmp.path().join("shims");
    let real_dir = tmp.path().join("real");
    fs::create_dir_all(&shim_dir).unwrap();
    fs::create_dir_all(&real_dir).unwrap();

    let bin = env!("CARGO_BIN_EXE_resource-gate");
    let cargo_shim = shim_dir.join("fakecargo");
    symlink(bin, &cargo_shim).unwrap();

    let real_cargo = real_dir.join("fakecargo");
    fs::write(&real_cargo, include_str!("../fixtures/shims/fakecargo.sh")).unwrap();
    fs::set_permissions(&real_cargo, fs::Permissions::from_mode(0o755)).unwrap();

    let real_nix = real_dir.join("fakenix");
    fs::write(&real_nix, include_str!("../fixtures/shims/fakenix.sh")).unwrap();
    fs::set_permissions(&real_nix, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg_path = tmp.path().join("config.yaml");
    let cfg_yaml = include_str!("../fixtures/config/shims-gated.yaml")
        .replace("__SHIM_DIR__", &shim_dir.display().to_string());
    fs::write(&cfg_path, cfg_yaml).unwrap();

    let path_env = std::env::join_paths([&shim_dir, &real_dir]).unwrap();

    // 1. Explicit `resource-gate shim fakecargo -- +nightly test` gates via daemon,
    // expands ${SLOTS}, unsets CARGO_BUILD_JOBS, injects MAKEFLAGS, and appends args_by_role.
    let cargo_out = Command::new(bin)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_MAKEFLAGS")
        .env("CARGO_BUILD_JOBS", "99")
        .env("RESOURCE_GATE_NO_TASKPOLICY", "1")
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "shim",
            "fakecargo",
            "--",
            "+nightly",
            "test",
        ])
        .output()
        .expect("run gated fakecargo shim");
    assert!(
        cargo_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cargo_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&cargo_out.stdout);
    // FakeTelemetry::nominal() has 8 P-cores + 4 E-cores - 2 reserve = 10 jobserver target tokens.
    assert!(stdout.contains("role=primary"), "stdout: {stdout}");
    assert!(stdout.contains("active=1"), "stdout: {stdout}");
    assert!(stdout.contains("threads=10"), "stdout: {stdout}");
    assert!(stdout.contains("jobs=unset"), "stdout: {stdout}");
    assert!(
        stdout.contains(&format!(
            "makeflags=--jobserver-auth=fifo:{}/slot-",
            tmp.path().display()
        )),
        "expected per-slot FIFO in MAKEFLAGS, stdout: {stdout}"
    );
    assert!(
        stdout.contains("args=+nightly test --extra=10"),
        "stdout: {stdout}"
    );

    // 2. Flag-skipping multi-word match (`--option k v flake check`) with inject_jobserver: false.
    let nix_out = Command::new(bin)
        .env("PATH", &path_env)
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_MAKEFLAGS")
        .env("RESOURCE_GATE_NO_TASKPOLICY", "1")
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--socket",
            paths.socket_path.to_str().unwrap(),
            "--status-file",
            paths.status_file.to_str().unwrap(),
            "--jobserver-fifo",
            paths.jobserver_fifo.to_str().unwrap(),
            "shim",
            "fakenix",
            "--",
            "--option",
            "warn-dirty",
            "false",
            "flake",
            "check",
        ])
        .output()
        .expect("run gated fakenix shim");
    assert!(
        nix_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&nix_out.stderr)
    );
    let nix_stdout = String::from_utf8_lossy(&nix_out.stdout);
    assert_eq!(
        nix_stdout,
        "role=primary nixcfg=max-jobs = 2 makeflags=unset args=--option warn-dirty false flake check"
    );

    // 3. Multi-call symlink dispatch (`fakecargo build`) discovers config via XDG_CONFIG_HOME
    // and gates via daemon paths from RESOURCE_GATE_* env vars.
    let xdg_cfg_dir = tmp.path().join("xdg/resource-gate");
    fs::create_dir_all(&xdg_cfg_dir).unwrap();
    fs::copy(&cfg_path, xdg_cfg_dir.join("config.yaml")).unwrap();

    let symlink_out = Command::new(&cargo_shim)
        .env("PATH", &path_env)
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env("RESOURCE_GATE_SOCKET", &paths.socket_path)
        .env("RESOURCE_GATE_STATUS_FILE", &paths.status_file)
        .env("RESOURCE_GATE_JOBSERVER_FIFO", &paths.jobserver_fifo)
        .env("RESOURCE_GATE_NO_TASKPOLICY", "1")
        .env_remove("RESOURCE_GATE_ACTIVE")
        .env_remove("RESOURCE_GATE_DISABLE")
        .env_remove("MAKEFLAGS")
        .env_remove("CARGO_MAKEFLAGS")
        .args(["build"])
        .output()
        .expect("run gated fakecargo via symlink");
    assert!(
        symlink_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&symlink_out.stderr)
    );
    let symlink_stdout = String::from_utf8_lossy(&symlink_out.stdout);
    assert!(
        symlink_stdout.contains("role=primary"),
        "stdout: {symlink_stdout}"
    );
    assert!(
        symlink_stdout.contains("threads=10"),
        "stdout: {symlink_stdout}"
    );
    assert!(
        symlink_stdout.contains("args=build --extra=10"),
        "stdout: {symlink_stdout}"
    );

    handle.stop().unwrap();
}
