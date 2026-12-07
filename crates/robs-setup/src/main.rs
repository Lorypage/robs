//! Entry point for the `robs-setup` installer, hardware auto-configurator, and legacy
//! OBS Studio migration wizard.
//!
//! Dispatches CLI flags (`--help`, `--uninstall`, `--silent`, `--dry-run`) headlessly,
//! or launches the native `720×520` Yami-themed `egui` wizard ([`robs_setup::run_wizard`]).

#![warn(missing_docs)]

use std::process::ExitCode;

use robs_setup::{
    CliArgs, default_install_dir, execute_install, execute_uninstall, run_wizard,
};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .try_init();

    let args = match CliArgs::parse_env() {
        Ok(args) => args,
        Err(err) => {
            eprintln!("error: {err}\n");
            eprintln!("{}", CliArgs::usage());
            return ExitCode::from(2);
        }
    };

    if args.help {
        print!("{}", CliArgs::usage());
        return ExitCode::SUCCESS;
    }

    if args.uninstall {
        let install_dir = args.install_dir.unwrap_or_else(default_install_dir);
        return match execute_uninstall(&install_dir) {
            Ok(log) => {
                println!("=== ROBS Studio Uninstall ===");
                for line in log {
                    println!("  - {line}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Uninstall failed: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let opts = args.to_install_options();

    if args.silent || args.dry_run {
        return match execute_install(&opts) {
            Ok(report) => {
                print!("{}", report.format_summary());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Installation failed: {err}");
                ExitCode::FAILURE
            }
        };
    }

    match run_wizard(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Failed to launch ROBS Studio Setup GUI: {err}");
            ExitCode::FAILURE
        }
    }
}
