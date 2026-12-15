use clap::{Parser, Subcommand, ValueEnum};
use resource_gate::client::{
    RunOptions, exit_code_from_i32, format_status, read_status, run_gated_command, send_cap_update,
};
use resource_gate::config::Config;
use resource_gate::core::{ControllerState, PriorityClass, step};
use resource_gate::daemon::{DaemonConfig, run_daemon_foreground_with_factory};
use resource_gate::paths::GatePaths;
use resource_gate::shim::{ShimInvocationOptions, detect_multicall_invocation, run_shim};
use resource_gate::telemetry::{NativeTelemetry, TelemetrySource};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(
    name = "resource-gate",
    version,
    about = "macOS-aware resource coordination daemon (GNU Make 4.4 FIFO jobserver + Unix-socket heavy-command admission queue) and CLI wrapper"
)]
struct Cli {
    /// Path to YAML configuration file (defaults to $XDG_CONFIG_HOME/resource-gate/config.yaml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Override the daemon Unix domain socket path.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Override the atomic JSON status snapshot path.
    #[arg(long, global = true)]
    status_file: Option<PathBuf>,

    /// Override the GNU Make 4.4 FIFO jobserver path.
    #[arg(long, global = true)]
    jobserver_fifo: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum CliRunClass {
    Interactive,
    #[value(alias = "heavy")]
    Normal,
    Batch,
    Idle,
}

impl From<CliRunClass> for PriorityClass {
    fn from(value: CliRunClass) -> Self {
        match value {
            CliRunClass::Interactive => PriorityClass::Interactive,
            CliRunClass::Normal => PriorityClass::Normal,
            CliRunClass::Batch => PriorityClass::Batch,
            CliRunClass::Idle => PriorityClass::Idle,
        }
    }
}

#[derive(Subcommand, Debug)]
enum ConfigCommands {
    /// Print the effective YAML configuration to stdout.
    Show,

    /// Print the default YAML configuration to stdout.
    PrintDefault,

    /// Load and validate the YAML configuration file.
    Check,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the long-lived macOS resource-gate daemon.
    Daemon {
        /// Override maximum concurrent heavy-command slots in normal state.
        #[arg(long)]
        heavy_slots: Option<usize>,

        /// Override cores reserved for interactive responsiveness.
        #[arg(long, alias = "interactive-pcore-reserve")]
        interactive_reserve: Option<usize>,

        /// Override telemetry polling interval in milliseconds.
        #[arg(long)]
        tick_ms: Option<u64>,
    },

    /// Acquire an admission slot and run a command with priority scheduling and QoS wrapping.
    Run {
        /// Priority class: `interactive`, `normal` (default, alias `heavy`), `batch`, or `idle`.
        #[arg(
            long,
            value_enum,
            env = "RESOURCE_GATE_CLASS",
            default_value_t = CliRunClass::Normal
        )]
        class: CliRunClass,

        /// Explicit task start epoch in milliseconds since Unix epoch (oldest-first within class).
        #[arg(long, env = "RESOURCE_GATE_TASK_EPOCH")]
        task_epoch: Option<u64>,

        /// Non-blocking admission check: exit immediately when denied instead of waiting (`--class idle` only).
        #[arg(long = "try")]
        try_only: bool,

        /// Minimum continuous human-idle duration required for `--class idle` (e.g. 10m, 30s).
        #[arg(long)]
        min_human_idle: Option<String>,

        /// Require AC power for `--class idle`.
        #[arg(long)]
        require_ac: bool,

        /// Treat hosts with no interactive/graphical/TTY session as idle (default: true).
        #[arg(
            long,
            num_args = 0..=1,
            default_value_t = true,
            default_missing_value = "true"
        )]
        headless_is_idle: bool,

        /// Exit with code 0 instead of 75 (EX_TEMPFAIL) when `--try` is denied.
        #[arg(long)]
        skip_exit_zero: bool,

        /// Skip `taskpolicy` QoS wrapping on macOS.
        #[arg(long)]
        no_taskpolicy: bool,

        /// Allow this command to be admitted into a background backfill slot (default: true).
        #[arg(
            long,
            num_args = 0..=1,
            default_value_t = true,
            default_missing_value = "true"
        )]
        allow_backfill: bool,

        /// Command and arguments to execute once admitted.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },

    /// Read and display the daemon's atomic JSON status snapshot.
    Status {
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },

    /// Dynamically adjust daemon heavy-slot or jobserver token caps (for wave-supervisor).
    Cap {
        /// Override maximum heavy-command slots (0 holds new admissions).
        #[arg(long)]
        heavy_slots: Option<usize>,

        /// Override maximum jobserver tokens.
        #[arg(long)]
        jobserver_tokens: Option<usize>,

        /// Clear all dynamic cap overrides and restore policy defaults.
        #[arg(long)]
        reset: bool,
    },

    /// Inspect or validate YAML configuration.
    Config {
        #[command(subcommand)]
        action: ConfigCommands,
    },

    /// Run in shim mode for a named tool (useful for testing and explicit dispatch).
    Shim {
        /// Tool name to look up in `shims:` configuration and resolve on `PATH`.
        tool: String,

        /// Arguments passed through to the target tool.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Read-only telemetry recorder for host calibration.
    Sample {
        /// Sampling interval (e.g. 1s, 500ms).
        #[arg(long, default_value = "1s")]
        interval: String,

        /// Total recording duration (e.g. 10m, 24h).
        #[arg(long, default_value = "10m")]
        duration: String,

        /// Emit one JSON object per line (JSONL).
        #[arg(long)]
        jsonl: bool,
    },
}

fn run_sample(
    config: &Config,
    interval_str: &str,
    duration_str: &str,
    jsonl: bool,
) -> Result<(), String> {
    let interval = humantime::parse_duration(interval_str)
        .map_err(|e| format!("invalid --interval '{interval_str}': {e}"))?;
    if interval.is_zero() {
        return Err("--interval must be greater than 0".to_string());
    }
    let duration = humantime::parse_duration(duration_str)
        .map_err(|e| format!("invalid --duration '{duration_str}': {e}"))?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, shutdown.clone());
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown.clone());

    let telemetry =
        NativeTelemetry::new(None).with_build_process_names(config.build_process_names.clone());
    let topology = telemetry.topology();
    let policy = config.to_policy_config();

    let first = telemetry.sample();
    let mut controller = ControllerState::new(&first, &topology, &policy);
    let start = Instant::now();
    let mut stdout = io::stdout().lock();

    let mut emit = |snap: &resource_gate::core::TelemetrySnapshot,
                    ctrl: &ControllerState|
     -> Result<(), String> {
        let signals = ctrl.signals(&policy);
        if jsonl {
            let record = serde_json::json!({
                "timestamp_ms": snap.timestamp_ms,
                "state": ctrl.state,
                "raw_state": signals.raw_state,
                "signals": signals,
                "telemetry": snap,
            });
            let line = serde_json::to_string(&record).map_err(|e| e.to_string())?;
            writeln!(stdout, "{line}").map_err(|e| e.to_string())?;
        } else {
            writeln!(
                stdout,
                "ts={} state={} raw={} kernel={} cpu={} swap_in={:.1}MiB/s swap_out={:.1}MiB/s decomp={:.1}MiB/s headroom={}",
                snap.timestamp_ms,
                ctrl.state,
                signals.raw_state,
                snap.raw_pressure_level,
                snap.cpu_utilization
                    .map_or_else(|| "n/a".to_string(), |u| format!("{:.1}%", u * 100.0)),
                signals.swapin_mib_per_s,
                signals.swapout_mib_per_s,
                signals.decompress_mib_per_s,
                signals
                    .swap_headroom_gib
                    .map_or_else(|| "n/a".to_string(), |h| format!("{h:.1}GiB")),
            )
            .map_err(|e| e.to_string())?;
        }
        stdout.flush().map_err(|e| e.to_string())
    };

    emit(&first, &controller)?;

    while !shutdown.load(Ordering::SeqCst) && start.elapsed() < duration {
        let remaining = duration.saturating_sub(start.elapsed());
        let sleep_for = interval.min(remaining);
        if sleep_for.is_zero() {
            break;
        }
        thread::sleep(sleep_for);
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let snap = telemetry.sample();
        controller = step(&controller, &snap, &topology, &policy);
        emit(&snap, &controller)?;
    }

    Ok(())
}

fn main() -> ExitCode {
    if let Some((tool, args)) = detect_multicall_invocation(std::env::args_os()) {
        return run_shim(&tool, &args, ShimInvocationOptions::default());
    }

    let cli = Cli::parse();

    match cli.command {
        Commands::Daemon {
            heavy_slots,
            interactive_reserve,
            tick_ms,
        } => {
            let mut file_cfg = match Config::load(cli.config.as_deref()) {
                Ok(cfg) => cfg,
                Err(err) => {
                    eprintln!("resource-gate config error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            file_cfg.apply_cli_overrides(heavy_slots, interactive_reserve, tick_ms);
            if let Err(err) = file_cfg.validate() {
                eprintln!("resource-gate config error: {err}");
                return ExitCode::FAILURE;
            }

            let paths = GatePaths::resolve_with_runtime_dir(
                file_cfg.runtime_dir.clone(),
                cli.socket,
                cli.status_file,
                cli.jobserver_fifo,
            );
            let build_process_names = file_cfg.build_process_names.clone();
            let config = DaemonConfig {
                paths,
                policy: file_cfg.to_policy_config(),
                tick_interval: file_cfg.sampling.tick.max(Duration::from_millis(100)),
                leak_grace: Duration::from_secs(3),
            };
            match run_daemon_foreground_with_factory(config, move |on_pressure_change| {
                Arc::new(
                    NativeTelemetry::new(Some(on_pressure_change))
                        .with_build_process_names(build_process_names.clone()),
                )
            }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("resource-gate daemon error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Run {
            class,
            task_epoch,
            try_only,
            min_human_idle,
            require_ac,
            headless_is_idle,
            skip_exit_zero,
            no_taskpolicy,
            allow_backfill,
            command,
        } => {
            let loaded_cfg = Config::load(cli.config.as_deref()).unwrap_or_default();
            let paths = GatePaths::resolve_with_runtime_dir(
                loaded_cfg.runtime_dir.clone(),
                cli.socket,
                cli.status_file,
                cli.jobserver_fifo,
            );
            let class: PriorityClass = class.into();
            if (class != PriorityClass::Idle || !try_only)
                && (min_human_idle.is_some() || require_ac || skip_exit_zero)
            {
                eprintln!(
                    "resource-gate run error: --min-human-idle, --require-ac, and --skip-exit-zero require --class idle --try"
                );
                return ExitCode::FAILURE;
            }
            let min_human_idle = match min_human_idle {
                Some(raw) => match humantime::parse_duration(&raw) {
                    Ok(dur) => dur,
                    Err(err) => {
                        eprintln!(
                            "resource-gate run error: invalid --min-human-idle '{raw}': {err}"
                        );
                        return ExitCode::FAILURE;
                    }
                },
                None => Duration::ZERO,
            };
            let opts = RunOptions {
                socket_path: paths.socket_path,
                command,
                arg0: None,
                no_taskpolicy,
                class,
                task_epoch_ms: task_epoch,
                ancestor_stop_list: loaded_cfg.priority.effective_ancestor_stop_list(),
                allow_backfill,
                role_overrides: None,
                try_only,
                min_human_idle,
                require_ac,
                headless_is_idle,
                skip_exit_zero,
            };
            match run_gated_command(&opts) {
                Ok(code) => exit_code_from_i32(code),
                Err(err) => {
                    eprintln!("resource-gate run error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Status { json } => {
            let config_runtime_dir = Config::load(cli.config.as_deref())
                .ok()
                .and_then(|c| c.runtime_dir);
            let paths = GatePaths::resolve_with_runtime_dir(
                config_runtime_dir,
                cli.socket,
                cli.status_file,
                cli.jobserver_fifo,
            );
            let read = read_status(&paths);
            match format_status(&read, json) {
                Ok(text) => {
                    println!("{text}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("resource-gate status error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Cap {
            heavy_slots,
            jobserver_tokens,
            reset,
        } => {
            let config_runtime_dir = Config::load(cli.config.as_deref())
                .ok()
                .and_then(|c| c.runtime_dir);
            let paths = GatePaths::resolve_with_runtime_dir(
                config_runtime_dir,
                cli.socket,
                cli.status_file,
                cli.jobserver_fifo,
            );
            match send_cap_update(&paths.socket_path, heavy_slots, jobserver_tokens, reset) {
                Ok((slots, tokens)) => {
                    println!(
                        "resource-gate: updated caps (heavy_slots={slots}, jobserver_tokens={tokens})"
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("resource-gate cap error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Config { action } => match action {
            ConfigCommands::Show => {
                match Config::load(cli.config.as_deref()).and_then(|cfg| cfg.to_yaml_string()) {
                    Ok(yaml) => {
                        print!("{yaml}");
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("resource-gate config error: {err}");
                        ExitCode::FAILURE
                    }
                }
            }
            ConfigCommands::PrintDefault => match Config::default().to_yaml_string() {
                Ok(yaml) => {
                    print!("{yaml}");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("resource-gate config error: {err}");
                    ExitCode::FAILURE
                }
            },
            ConfigCommands::Check => match Config::load(cli.config.as_deref()) {
                Ok(_) => {
                    println!("config ok");
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("resource-gate config check failed: {err}");
                    ExitCode::FAILURE
                }
            },
        },
        Commands::Shim { tool, args } => run_shim(
            &tool,
            &args,
            ShimInvocationOptions {
                config_path: cli.config.as_deref(),
                socket: cli.socket,
                status_file: cli.status_file,
                jobserver_fifo: cli.jobserver_fifo,
            },
        ),
        Commands::Sample {
            interval,
            duration,
            jsonl,
        } => {
            let file_cfg = match Config::load(cli.config.as_deref()) {
                Ok(cfg) => cfg,
                Err(err) => {
                    eprintln!("resource-gate config error: {err}");
                    return ExitCode::FAILURE;
                }
            };
            match run_sample(&file_cfg, &interval, &duration, jsonl) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("resource-gate sample error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_idle_run_flags_and_headless_variants() {
        let parsed = Cli::try_parse_from([
            "resource-gate",
            "run",
            "--class",
            "idle",
            "--try",
            "--min-human-idle",
            "10m",
            "--require-ac",
            "--skip-exit-zero",
            "--",
            "echo",
            "hi",
        ])
        .expect("should parse default headless_is_idle");
        match parsed.command {
            Commands::Run {
                class,
                try_only,
                min_human_idle,
                require_ac,
                headless_is_idle,
                skip_exit_zero,
                command,
                ..
            } => {
                assert_eq!(class, CliRunClass::Idle);
                assert!(try_only);
                assert_eq!(min_human_idle.as_deref(), Some("10m"));
                assert_eq!(
                    humantime::parse_duration(min_human_idle.as_deref().unwrap()).unwrap(),
                    Duration::from_secs(600)
                );
                assert!(require_ac);
                assert!(headless_is_idle);
                assert!(skip_exit_zero);
                assert_eq!(command, vec!["echo", "hi"]);
            }
            other => panic!("expected Run command, got {other:?}"),
        }

        let bare_headless = Cli::try_parse_from([
            "resource-gate",
            "run",
            "--class",
            "idle",
            "--try",
            "--headless-is-idle",
            "--",
            "true",
        ])
        .expect("bare --headless-is-idle should parse");
        assert!(matches!(
            bare_headless.command,
            Commands::Run {
                headless_is_idle: true,
                ..
            }
        ));

        let false_headless = Cli::try_parse_from([
            "resource-gate",
            "run",
            "--class",
            "idle",
            "--try",
            "--headless-is-idle=false",
            "--",
            "true",
        ])
        .expect("--headless-is-idle=false should parse");
        assert!(matches!(
            false_headless.command,
            Commands::Run {
                headless_is_idle: false,
                ..
            }
        ));
    }

    #[test]
    fn cli_parses_priority_classes_heavy_alias_and_task_epoch() {
        for (raw, expected) in [
            ("interactive", CliRunClass::Interactive),
            ("normal", CliRunClass::Normal),
            ("heavy", CliRunClass::Normal),
            ("batch", CliRunClass::Batch),
            ("idle", CliRunClass::Idle),
        ] {
            let parsed = Cli::try_parse_from([
                "resource-gate",
                "run",
                "--class",
                raw,
                "--task-epoch",
                "1700000000123",
                "--",
                "true",
            ])
            .unwrap_or_else(|e| panic!("failed to parse --class {raw}: {e}"));
            match parsed.command {
                Commands::Run {
                    class, task_epoch, ..
                } => {
                    assert_eq!(class, expected);
                    assert_eq!(task_epoch, Some(1_700_000_000_123));
                }
                other => panic!("expected Run command, got {other:?}"),
            }
        }
    }

    #[test]
    fn cli_parses_shim_subcommand_with_passthrough_args() {
        let parsed = Cli::try_parse_from([
            "resource-gate",
            "--config",
            "/tmp/test.yaml",
            "shim",
            "mytool",
            "--",
            "--option",
            "k",
            "v",
            "build",
        ])
        .expect("shim subcommand should parse");
        assert_eq!(parsed.config, Some(PathBuf::from("/tmp/test.yaml")));
        match parsed.command {
            Commands::Shim { tool, args } => {
                assert_eq!(tool, "mytool");
                assert_eq!(args, vec!["--option", "k", "v", "build"]);
            }
            other => panic!("expected Shim command, got {other:?}"),
        }
    }

    #[test]
    fn cli_parses_allow_backfill_flag_variants() {
        let default_run = Cli::try_parse_from(["resource-gate", "run", "--", "true"]).unwrap();
        assert!(matches!(
            default_run.command,
            Commands::Run {
                allow_backfill: true,
                ..
            }
        ));

        let no_backfill = Cli::try_parse_from([
            "resource-gate",
            "run",
            "--allow-backfill=false",
            "--",
            "true",
        ])
        .unwrap();
        assert!(matches!(
            no_backfill.command,
            Commands::Run {
                allow_backfill: false,
                ..
            }
        ));
    }
}
