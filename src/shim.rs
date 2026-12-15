use crate::client::{
    DaemonStatusRead, ENV_ACTIVE, ENV_CLASS, ENV_TASK_EPOCH, RoleOverrides, RunOptions,
    exit_code_from_i32, read_status, run_gated_command,
};
use crate::config::{APP_NAME, Config, RoleArgsConfig, RoleEnvConfig, ShimToolConfig};
use crate::core::PriorityClass;
use crate::paths::GatePaths;
use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

/// Environment variable that disables shim gating and forces immediate fast-path `execvp`.
pub const ENV_DISABLE: &str = "RESOURCE_GATE_DISABLE";

/// Optional environment variable specifying a shim directory to skip during `PATH` lookup.
pub const ENV_SHIM_DIR: &str = "RESOURCE_GATE_SHIM_DIR";

/// Options for explicit `resource-gate shim <tool> -- <args...>` invocations.
#[derive(Debug, Default)]
pub struct ShimInvocationOptions<'a> {
    pub config_path: Option<&'a Path>,
    pub socket: Option<PathBuf>,
    pub status_file: Option<PathBuf>,
    pub jobserver_fifo: Option<PathBuf>,
}

/// Detect whether the process was invoked via a multi-call symlink (`basename(argv[0]) != "resource-gate"`).
///
/// Returns `Some((tool_name, args))` when invoked under another name, or `None` for normal
/// `resource-gate` CLI invocations.
pub fn detect_multicall_invocation<I, S>(args: I) -> Option<(String, Vec<String>)>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter();
    let argv0 = iter.next()?.into();
    let basename = Path::new(&argv0).file_name()?.to_str()?;
    if basename.is_empty() || basename == APP_NAME {
        return None;
    }
    let rest = iter
        .map(|arg| arg.into().to_string_lossy().into_owned())
        .collect();
    Some((basename.to_string(), rest))
}

/// Evaluate whether `args` (excluding `argv[0]`) match a configured shim rule.
///
/// Supports:
/// - `match_all: true` to gate every invocation of a tool.
/// - Leading value flags (`value_flags: { "--option": 2, "-C": 1 }`) and `--flag=value` forms.
/// - Leading `+...` tokens (such as toolchain selectors like `+nightly`) when `skip_plus_prefix` is true.
/// - Unknown leading boolean flags starting with `-`.
/// - Single-word, flag-style (e.g. `"--build"`), and multi-word (e.g. `["flake", "check"]`) patterns.
pub fn matches_subcommands(args: &[String], rule: &ShimToolConfig) -> bool {
    if rule.match_all {
        return true;
    }
    if rule.subcommands.is_empty() {
        return false;
    }

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];

        if rule
            .subcommands
            .iter()
            .any(|pat| pattern_matches_at(args, i, &pat.tokens(), rule))
        {
            return true;
        }

        if arg == "--" {
            return false;
        }

        if rule.skip_plus_prefix && is_plus_prefix_arg(arg) {
            i += 1;
            continue;
        }

        if let Some(skip) = leading_flag_skip(arg, &rule.value_flags) {
            i = i.saturating_add(skip);
            continue;
        }

        // First non-flag positional token did not match any configured subcommand.
        return false;
    }

    false
}

fn pattern_matches_at(
    args: &[String],
    start: usize,
    pattern: &[&str],
    rule: &ShimToolConfig,
) -> bool {
    let Some((&first, rest)) = pattern.split_first() else {
        return false;
    };
    if args.get(start).map(String::as_str) != Some(first) {
        return false;
    }

    let mut i = start + 1;
    for &expected in rest {
        let mut matched = false;
        while i < args.len() {
            let arg = &args[i];
            if arg == expected {
                i += 1;
                matched = true;
                break;
            }
            if arg == "--" {
                return false;
            }
            if rule.skip_plus_prefix && is_plus_prefix_arg(arg) {
                i += 1;
                continue;
            }
            if let Some(skip) = leading_flag_skip(arg, &rule.value_flags) {
                i = i.saturating_add(skip);
                continue;
            }
            return false;
        }
        if !matched {
            return false;
        }
    }

    true
}

fn is_plus_prefix_arg(arg: &str) -> bool {
    arg.starts_with('+') && arg.len() > 1
}

fn leading_flag_skip(arg: &str, value_flags: &BTreeMap<String, usize>) -> Option<usize> {
    if !arg.starts_with('-') || arg == "-" {
        return None;
    }
    if arg.contains('=') {
        return Some(1);
    }
    if let Some(&arity) = value_flags.get(arg) {
        return Some(1 + arity);
    }
    Some(1)
}

/// Replace `${SLOTS}` placeholders in a template string with `slots`.
pub fn substitute_slots(template: &str, slots: usize) -> String {
    template.replace("${SLOTS}", &slots.to_string())
}

/// Expand per-role environment overrides for `role`, substituting `${SLOTS}`.
pub fn resolve_role_env(
    env_by_role: &RoleEnvConfig,
    role: &str,
    slots: usize,
) -> Vec<(String, Option<String>)> {
    let Some(map) = env_by_role.for_role(role) else {
        return Vec::new();
    };
    map.iter()
        .map(|(k, v)| (k.clone(), v.as_ref().map(|t| substitute_slots(t, slots))))
        .collect()
}

/// Expand per-role extra arguments for `role`, substituting `${SLOTS}`.
pub fn resolve_role_args(args_by_role: &RoleArgsConfig, role: &str, slots: usize) -> Vec<String> {
    let Some(args) = args_by_role.for_role(role) else {
        return Vec::new();
    };
    args.iter().map(|t| substitute_slots(t, slots)).collect()
}

/// Merge `--jobserver-auth=fifo:<path>` into an existing `MAKEFLAGS` or `CARGO_MAKEFLAGS` value
/// without duplicating an existing `--jobserver-auth=` flag.
pub fn merge_jobserver_flag(existing: Option<&str>, fifo_path: &Path) -> String {
    let flag = format!("--jobserver-auth=fifo:{}", fifo_path.display());
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(current) if current.contains("--jobserver-auth=") => current.to_string(),
        Some(current) => format!("{current} {flag}"),
        None => flag,
    }
}

/// Parse an optional `RESOURCE_GATE_CLASS` environment value, falling back to `default_class`.
pub fn parse_env_priority_class(raw: Option<&str>, default_class: PriorityClass) -> PriorityClass {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("interactive") => PriorityClass::Interactive,
        Some("normal") | Some("heavy") => PriorityClass::Normal,
        Some("batch") => PriorityClass::Batch,
        Some("idle") => PriorityClass::Idle,
        _ => default_class,
    }
}

/// Scan `path_env` for an executable named `tool`, skipping `shim_dir` and any entry whose
/// canonical path resolves to `current_exe`.
pub fn resolve_real_binary(
    tool: &str,
    path_env: &OsStr,
    current_exe: &Path,
    shim_dir: Option<&Path>,
) -> io::Result<PathBuf> {
    if tool.is_empty() || tool.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid shim tool name '{tool}'"),
        ));
    }

    let current_exe_canon =
        fs::canonicalize(current_exe).unwrap_or_else(|_| current_exe.to_path_buf());
    let shim_dir_canon = shim_dir.and_then(|dir| fs::canonicalize(dir).ok());

    for raw_dir in env::split_paths(path_env) {
        let dir = if raw_dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            raw_dir
        };

        if let Some(ref sd) = shim_dir_canon {
            if let Ok(dir_canon) = fs::canonicalize(&dir) {
                if &dir_canon == sd {
                    continue;
                }
            }
        }

        let candidate = dir.join(tool);
        let Ok(meta) = fs::metadata(&candidate) else {
            continue;
        };
        if !meta.is_file() || (meta.permissions().mode() & 0o111) == 0 {
            continue;
        }

        let Ok(canon) = fs::canonicalize(&candidate) else {
            continue;
        };
        if canon == current_exe_canon {
            continue;
        }

        return Ok(candidate);
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "could not locate real executable '{tool}' in PATH (skipping {})",
            current_exe_canon.display()
        ),
    ))
}

/// Compute the effective slot count for `${SLOTS}` substitution from daemon status (if online)
/// or local CPU parallelism minus interactive reserve.
pub fn compute_effective_slots(paths: &GatePaths, config: &Config) -> usize {
    if let DaemonStatusRead::Online(snapshot) = read_status(paths) {
        return snapshot.jobserver.target.max(1);
    }
    let cpus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    cpus.saturating_sub(config.budget.effective_interactive_reserve())
        .max(1)
}

/// Execute `resource-gate` in multi-call shim mode for `tool` and `args`.
pub fn run_shim(tool: &str, args: &[String], opts: ShimInvocationOptions<'_>) -> ExitCode {
    let env_shim_dir = env::var_os(ENV_SHIM_DIR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);

    // Fast-path env bypass: zero config loading, zero daemon IPC.
    if is_truthy_env(ENV_ACTIVE) || is_truthy_env(ENV_DISABLE) {
        return resolve_and_exec_passthrough(tool, args, env_shim_dir.as_deref());
    }

    let config = Config::load(opts.config_path).unwrap_or_default();
    let effective_shim_dir = env_shim_dir.or_else(|| config.shim_dir.clone());

    let Some(rule) = config.shims.get(tool) else {
        return resolve_and_exec_passthrough(tool, args, effective_shim_dir.as_deref());
    };

    if !matches_subcommands(args, rule) {
        return resolve_and_exec_passthrough(tool, args, effective_shim_dir.as_deref());
    }

    let real_bin = match resolve_real_binary_from_env(tool, effective_shim_dir.as_deref()) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("resource-gate shim error: {err}");
            return ExitCode::from(127);
        }
    };

    let paths = GatePaths::resolve_with_runtime_dir(
        config.runtime_dir.clone(),
        opts.socket,
        opts.status_file,
        opts.jobserver_fifo,
    );

    let class = parse_env_priority_class(env::var(ENV_CLASS).ok().as_deref(), rule.class);
    let task_epoch_ms = env::var(ENV_TASK_EPOCH)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    let slots = compute_effective_slots(&paths, &config);

    let mut command = Vec::with_capacity(1 + args.len());
    command.push(real_bin.to_string_lossy().into_owned());
    command.extend(args.iter().cloned());

    let run_opts = RunOptions {
        socket_path: paths.socket_path,
        command,
        arg0: Some(tool.to_string()),
        no_taskpolicy: false,
        class,
        task_epoch_ms,
        ancestor_stop_list: config.priority.effective_ancestor_stop_list(),
        allow_backfill: rule.allow_backfill,
        role_overrides: Some(RoleOverrides {
            env_by_role: rule.env_by_role.clone(),
            args_by_role: rule.args_by_role.clone(),
            slots,
            jobserver_fifo: rule.inject_jobserver.then_some(paths.jobserver_fifo),
        }),
        try_only: false,
        min_human_idle: Duration::ZERO,
        require_ac: false,
        headless_is_idle: true,
        skip_exit_zero: false,
    };

    match run_gated_command(&run_opts) {
        Ok(code) => exit_code_from_i32(code),
        Err(err) => {
            eprintln!("resource-gate shim error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn is_truthy_env(var: &str) -> bool {
    env::var_os(var).is_some_and(|v| v == "1")
}

fn resolve_real_binary_from_env(tool: &str, shim_dir: Option<&Path>) -> io::Result<PathBuf> {
    let current_exe = env::current_exe()?;
    let path_env = env::var_os("PATH").unwrap_or_default();
    resolve_real_binary(tool, &path_env, &current_exe, shim_dir)
}

fn resolve_and_exec_passthrough(tool: &str, args: &[String], shim_dir: Option<&Path>) -> ExitCode {
    let real_bin = match resolve_real_binary_from_env(tool, shim_dir) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("resource-gate shim error: {err}");
            return ExitCode::from(127);
        }
    };

    let err = Command::new(&real_bin).arg0(tool).args(args).exec();
    eprintln!(
        "resource-gate shim error: failed to exec {} as '{tool}': {err}",
        real_bin.display()
    );
    if err.kind() == io::ErrorKind::PermissionDenied {
        ExitCode::from(126)
    } else {
        ExitCode::from(127)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SubcommandPattern;
    use std::os::unix::fs::symlink;

    fn make_executable(path: &Path) {
        fs::write(path, include_str!("../tests/fixtures/shims/noop.sh")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn detect_multicall_distinguishes_resource_gate_from_tool_symlinks() {
        assert_eq!(
            detect_multicall_invocation(["resource-gate", "status"]),
            None
        );
        assert_eq!(
            detect_multicall_invocation(["/usr/local/bin/resource-gate", "run", "--", "true"]),
            None
        );
        assert_eq!(
            detect_multicall_invocation(["/opt/shims/cargo", "+nightly", "test", "--lib"]),
            Some((
                "cargo".to_string(),
                vec![
                    "+nightly".to_string(),
                    "test".to_string(),
                    "--lib".to_string()
                ]
            ))
        );
        assert_eq!(
            detect_multicall_invocation(["nix", "--version"]),
            Some(("nix".to_string(), vec!["--version".to_string()]))
        );
    }

    #[test]
    fn matches_subcommands_skips_leading_value_flags_and_plus_prefixes() {
        let nix_rule = ShimToolConfig {
            subcommands: vec![
                SubcommandPattern::Single("build".to_string()),
                SubcommandPattern::Multi(vec!["flake".to_string(), "check".to_string()]),
            ],
            value_flags: BTreeMap::from([
                ("--option".to_string(), 2),
                ("--extra-experimental-features".to_string(), 1),
            ]),
            ..ShimToolConfig::default()
        };

        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();

        assert!(matches_subcommands(&s(&["build"]), &nix_rule));
        assert!(matches_subcommands(
            &s(&["--option", "cores", "4", "build"]),
            &nix_rule
        ));
        assert!(matches_subcommands(
            &s(&["--option", "warn-dirty", "false", "flake", "check"]),
            &nix_rule
        ));
        assert!(matches_subcommands(
            &s(&["flake", "--impure", "check"]),
            &nix_rule
        ));
        assert!(matches_subcommands(
            &s(&["--extra-experimental-features=nix-command", "build"]),
            &nix_rule
        ));
        assert!(!matches_subcommands(&s(&["--version"]), &nix_rule));
        assert!(!matches_subcommands(&s(&["flake", "metadata"]), &nix_rule));
        assert!(!matches_subcommands(&s(&["eval", "build"]), &nix_rule));
        assert!(!matches_subcommands(&s(&["--", "build"]), &nix_rule));

        let cargo_rule = ShimToolConfig {
            subcommands: vec![
                SubcommandPattern::Single("build".to_string()),
                SubcommandPattern::Single("test".to_string()),
            ],
            value_flags: BTreeMap::from([("-C".to_string(), 1)]),
            ..ShimToolConfig::default()
        };
        assert!(matches_subcommands(&s(&["+nightly", "test"]), &cargo_rule));
        assert!(matches_subcommands(
            &s(&["+stable", "--offline", "-C", "dir", "build"]),
            &cargo_rule
        ));
        assert!(!matches_subcommands(
            &s(&["+nightly", "--version"]),
            &cargo_rule
        ));
        assert!(!matches_subcommands(
            &s(&["metadata", "--filter-platform", "build"]),
            &cargo_rule
        ));

        let cmake_rule = ShimToolConfig {
            subcommands: vec![SubcommandPattern::Single("--build".to_string())],
            value_flags: BTreeMap::from([("-S".to_string(), 1), ("-B".to_string(), 1)]),
            ..ShimToolConfig::default()
        };
        assert!(matches_subcommands(&s(&["--build", "out/"]), &cmake_rule));
        assert!(matches_subcommands(
            &s(&["-S", ".", "--build", "out/"]),
            &cmake_rule
        ));
        assert!(!matches_subcommands(&s(&["-B", "out/"]), &cmake_rule));

        let match_all_rule = ShimToolConfig {
            match_all: true,
            ..ShimToolConfig::default()
        };
        assert!(matches_subcommands(&s(&[]), &match_all_rule));
        assert!(matches_subcommands(&s(&["-j4", "all"]), &match_all_rule));
    }

    #[test]
    fn substitute_slots_and_role_resolvers_expand_templates() {
        assert_eq!(substitute_slots("${SLOTS}", 8), "8");
        assert_eq!(
            substitute_slots("-j${SLOTS} --threads=${SLOTS}", 6),
            "-j6 --threads=6"
        );

        let env_cfg = RoleEnvConfig {
            primary: BTreeMap::from([
                (
                    "RUST_TEST_THREADS".to_string(),
                    Some("${SLOTS}".to_string()),
                ),
                ("CARGO_BUILD_JOBS".to_string(), None),
            ]),
            backfill: BTreeMap::from([(
                "RUST_TEST_THREADS".to_string(),
                Some("${SLOTS}".to_string()),
            )]),
            direct: BTreeMap::new(),
        };

        assert_eq!(
            resolve_role_env(&env_cfg, "primary", 10),
            vec![
                ("CARGO_BUILD_JOBS".to_string(), None),
                ("RUST_TEST_THREADS".to_string(), Some("10".to_string())),
            ]
        );
        assert_eq!(
            resolve_role_env(&env_cfg, "backfill", 4),
            vec![("RUST_TEST_THREADS".to_string(), Some("4".to_string()))]
        );
        assert!(resolve_role_env(&env_cfg, "direct", 4).is_empty());

        let args_cfg = RoleArgsConfig {
            primary: vec!["-n".to_string(), "${SLOTS}".to_string()],
            backfill: vec!["-n".to_string(), "${SLOTS}".to_string()],
            direct: Vec::new(),
        };
        assert_eq!(resolve_role_args(&args_cfg, "primary", 8), vec!["-n", "8"]);
    }

    #[test]
    fn merge_jobserver_flag_appends_without_duplicating() {
        let fifo = Path::new("/tmp/rg/jobserver.fifo");
        assert_eq!(
            merge_jobserver_flag(None, fifo),
            "--jobserver-auth=fifo:/tmp/rg/jobserver.fifo"
        );
        assert_eq!(
            merge_jobserver_flag(Some("-s"), fifo),
            "-s --jobserver-auth=fifo:/tmp/rg/jobserver.fifo"
        );
        assert_eq!(
            merge_jobserver_flag(Some("-s --jobserver-auth=fifo:/other"), fifo),
            "-s --jobserver-auth=fifo:/other"
        );
    }

    #[test]
    fn resolve_real_binary_skips_current_exe_and_shim_dir_loops() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        let shim_dir = tmp.path().join("shims");
        let extra_shim_dir = tmp.path().join("extra-shims");
        let real_dir = tmp.path().join("real");
        for d in [&bin_dir, &shim_dir, &extra_shim_dir, &real_dir] {
            fs::create_dir_all(d).unwrap();
        }

        let fake_rg = bin_dir.join("resource-gate");
        make_executable(&fake_rg);

        // Symlink to resource-gate inside shim_dir.
        symlink(&fake_rg, shim_dir.join("mytool")).unwrap();
        // Another symlink in an unconfigured dir still pointing to resource-gate.
        symlink(&fake_rg, extra_shim_dir.join("mytool")).unwrap();
        // Real binary in real_dir.
        let real_tool = real_dir.join("mytool");
        make_executable(&real_tool);

        let path_env = env::join_paths([&shim_dir, &extra_shim_dir, &real_dir]).unwrap();
        let resolved = resolve_real_binary("mytool", &path_env, &fake_rg, Some(&shim_dir)).unwrap();
        assert_eq!(
            fs::canonicalize(&resolved).unwrap(),
            fs::canonicalize(&real_tool).unwrap()
        );

        // If PATH only contains shims, returns a clear NotFound error instead of looping.
        let loop_only = env::join_paths([&shim_dir, &extra_shim_dir]).unwrap();
        let err = resolve_real_binary("mytool", &loop_only, &fake_rg, Some(&shim_dir)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
