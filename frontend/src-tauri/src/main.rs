#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use env_logger;
use log;

/// Only `doctor` exists in this build. Phase 1 adds `daemon`, `provision` and `ctl`.
const COMMANDS: [&str; 1] = ["doctor"];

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
    }

    let args = std::env::args().skip(1);
    match Cli::try_parse_from(std::iter::once("matchwise".to_string()).chain(args)) {
        Ok(Cli {
            command: Command::Doctor { config, deep },
        }) => app_lib::runtime::doctor::run_cli(config.as_deref(), deep),
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            code
        }
    }
}
