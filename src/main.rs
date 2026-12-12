use clap::{Parser, Subcommand};
use resource_gate::client::{
    RunOptions, exit_code_from_i32, format_status, read_status, run_gated_command, send_cap_update,
};
use resource_gate::core::PolicyConfig;
use resource_gate::daemon::{DaemonConfig, run_daemon_foreground_with_factory};
use resource_gate::paths::GatePaths;
use resource_gate::telemetry::NativeTelemetry;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "resource-gate",
    version,
    about = "macOS-aware resource coordination daemon (GNU Make 4.4 FIFO jobserver + Unix-socket heavy-command admission queue) and CLI wrapper"
)]
struct Cli {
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

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the long-lived macOS resource-gate daemon.
    Daemon {
        /// Default maximum concurrent heavy-command slots.
        #[arg(long, default_value_t = 2)]
        heavy_slots: usize,

        /// Performance cores reserved for interactive responsiveness.
        #[arg(long, default_value_t = 2)]
        interactive_pcore_reserve: usize,

        /// Telemetry polling interval in milliseconds.
        #[arg(long, default_value_t = 1000)]
        tick_ms: u64,
    },

    /// Acquire a heavy-command slot and run a command with macOS QoS wrapping.
    Run {
        /// Skip `taskpolicy` QoS wrapping on macOS.
        #[arg(long)]
        no_taskpolicy: bool,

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
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let paths = GatePaths::resolve(cli.socket, cli.status_file, cli.jobserver_fifo);

    match cli.command {
        Commands::Daemon {
            heavy_slots,
            interactive_pcore_reserve,
            tick_ms,
        } => {
            let policy = PolicyConfig {
                default_heavy_slots: heavy_slots,
                interactive_pcore_reserve,
                ..PolicyConfig::default()
            };
            let config = DaemonConfig {
                paths,
                policy,
                tick_interval: Duration::from_millis(tick_ms.max(100)),
                leak_grace: Duration::from_secs(3),
            };
            match run_daemon_foreground_with_factory(config, |on_pressure_change| {
                Arc::new(NativeTelemetry::new(Some(on_pressure_change)))
            }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("resource-gate daemon error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Run {
            no_taskpolicy,
            command,
        } => {
            let opts = RunOptions {
                socket_path: paths.socket_path,
                command,
                no_taskpolicy,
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
        } => match send_cap_update(&paths.socket_path, heavy_slots, jobserver_tokens, reset) {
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
        },
    }
}
