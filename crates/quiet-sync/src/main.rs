mod admin;
mod server;

use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use quiet_sync::config::{Config, LogFormat, LogLevel, Observability};
use tracing::{Level, error, warn};
use tracing_subscriber::{filter::Targets, fmt, prelude::*};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Read deployment settings from this TOML file.
    #[arg(
        short,
        long,
        global = true,
        value_name = "PATH",
        default_value = "config.toml"
    )]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the server (default).
    Serve,
    /// Validate configuration without creating files, taking the instance lock or contacting backends.
    CheckConfig,
    /// Apply embedded metadata migrations while the server is stopped.
    Migrate,
    /// Manage accounts on this instance.
    #[command(subcommand)]
    Account(admin::Command),
}

fn init_logging(settings: &Observability) {
    let level = match settings.log_level {
        LogLevel::Error => Level::ERROR,
        LogLevel::Warn => Level::WARN,
        LogLevel::Info => Level::INFO,
        LogLevel::Debug => Level::DEBUG,
        LogLevel::Trace => Level::TRACE,
    };
    // Dependency trace events can include HTTP headers or connection details.
    let subscriber = tracing_subscriber::registry().with(
        Targets::new()
            .with_target("quiet_sync", level)
            .with_target("config_warning", Level::WARN),
    );
    let layer = fmt::layer().with_writer(std::io::stderr).with_target(false);
    match settings.log_format {
        LogFormat::Text => subscriber.with(layer).init(),
        LogFormat::Json => subscriber.with(layer.json()).init(),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let config = match Config::load(cli.config) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Configuration error: {error}");
            return ExitCode::FAILURE;
        }
    };
    init_logging(&config.observability);
    if !config.auth.password.enabled && config.auth.password.allow_registration {
        warn!(target: "config_warning", "Ignoring auth.password.allow_registration because password login is disabled");
    }
    let result = match cli.command.unwrap_or(Command::Serve) {
        Command::CheckConfig => {
            println!("Configuration is valid.");
            return ExitCode::SUCCESS;
        }
        Command::Migrate => server::migrate(&config),
        Command::Account(command) => admin::run(config, command),
        Command::Serve => server::run(config),
    };
    if let Err(error) = result {
        error!(%error, "Command failed");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
