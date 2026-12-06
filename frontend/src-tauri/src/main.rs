#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use env_logger;
use log;

/// Headless commands. `ctl` arrives with the admin API.
const COMMANDS: [&str; 3] = ["doctor", "daemon", "provision"];

fn main() {
    std::env::set_var("RUST_LOG", "info");
    env_logger::init();

    if let Some(command) = std::env::args().nth(1) {
        // Flags (macOS passes `-psn_...`, Tauri passes its own) keep the desktop behaviour.
        if !command.starts_with('-') {
            if COMMANDS.contains(&command.as_str()) {
                std::process::exit(run_command());
            }
            eprintln!(
                "matchwise: unknown command {command:?}; this build supports {}. Run `matchwise doctor` to check this host.",
                COMMANDS.join(", ")
            );
            std::process::exit(2);
        }
    }

    // Async logger will be initialized lazily when first needed (after Tauri runtime starts)
    log::info!("Starting application...");
    app_lib::run();
}

fn run_command() -> i32 {
    use clap::Parser;

    #[derive(Parser)]
    #[command(name = "matchwise", about = "Matchwise unattended runtime checks")]
    struct Cli {
        #[command(subcommand)]
        command: Command,
    }

    #[derive(clap::Subcommand)]
    enum Command {
        /// Check whether this host could run unattended, and say what is missing.
        Doctor {
            /// Configuration file (default: $MATCHWISE_CONFIG, then /etc/matchwise/matchwise.toml).
            #[arg(long)]
            config: Option<std::path::PathBuf>,
            /// Also ask the model, Telegram and the admin chat.
            #[arg(long)]
            deep: bool,
        },
        /// Run the agent and the Telegram bot as a service, without a window.
        Daemon {
            #[arg(long)]
            config: Option<std::path::PathBuf>,
            /// Perform exactly one scheduler tick, then exit.
            #[arg(long)]
            once: bool,
            /// Validate and open everything, start nothing, send nothing.
            #[arg(long)]
            dry_run: bool,
        },
        /// Create the database and key, seed defaults, write AI settings and the autonomy policy. Safe to repeat.
        Provision {
            #[arg(long)]
            config: Option<std::path::PathBuf>,
            /// Record cloud-processing consent (the consent text is printed first).
            #[arg(long)]
            accept_cloud_processing: bool,
            #[arg(long)]
            level: Option<String>,
        },
    }

    let args = std::env::args().skip(1);
    match Cli::try_parse_from(std::iter::once("matchwise".to_string()).chain(args)) {
        Ok(Cli {
            command: Command::Doctor { config, deep },
        }) => app_lib::runtime::doctor::run_cli(config.as_deref(), deep),
        Ok(Cli {
            command:
                Command::Daemon {
                    config,
                    once,
                    dry_run,
                },
        }) => app_lib::runtime::headless::run_headless(app_lib::runtime::headless::Options {
            config,
            once,
            dry_run,
        }),
        Ok(Cli {
            command:
                Command::Provision {
                    config,
                    accept_cloud_processing,
                    level,
                },
        }) => app_lib::runtime::provision::run_cli(
            config.as_deref(),
            accept_cloud_processing,
            level.as_deref(),
        ),
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            code
        }
    }
}
