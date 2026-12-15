//! Command-line entrypoints for the coordinator (`coordinator` server/admin CLI and `wallet-cli`).

pub mod admin_cli;

use clap::Parser;
use coordinator::CliSettings;

#[derive(Parser)]
#[command(name = "coordinator", author, version, about = None, long_about = None)]
pub struct Cli {
    /// Path to Settings.toml file holding configuration options
    #[arg(short, long)]
    pub config: Option<String>,

    /// Log level to run with the service (default: info)
    #[arg(short, long)]
    pub level: Option<String>,

    /// Without a command, run the coordinator.
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Drive a running coordinator through its operator listener.
    Admin(admin_cli::AdminArgs),
    /// Mirror NOAA GOES satellite loops into an S3-compatible bucket and publish manifest.json.
    SyncSatellite(coordinator::satellite_sync::SyncSatelliteArgs),
}

impl From<Cli> for CliSettings {
    fn from(cli: Cli) -> Self {
        Self {
            config: cli.config,
            level: cli.level,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_preserves_coordinator_binary_metadata() {
        let cmd = Cli::command();
        assert_eq!(cmd.get_name(), "coordinator");
        assert_eq!(cmd.get_version(), Some(env!("CARGO_PKG_VERSION")));
        assert!(cmd.get_about().is_none());
    }

    #[test]
    fn cli_converts_global_options_into_cli_settings() {
        let cli = Cli::try_parse_from([
            "coordinator",
            "--config",
            "config/local.toml",
            "--level",
            "debug",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        let settings: CliSettings = cli.into();
        assert_eq!(settings.config.as_deref(), Some("config/local.toml"));
        assert_eq!(settings.level.as_deref(), Some("debug"));
    }

    #[test]
    fn sync_satellite_subcommand_parses() {
        let cli = Cli::try_parse_from([
            "coordinator",
            "sync-satellite",
            "--endpoint",
            "https://r2.example",
            "--bucket",
            "sat",
        ])
        .unwrap();
        match cli.command {
            Some(Command::SyncSatellite(args)) => {
                assert_eq!(args.endpoint, "https://r2.example");
                assert_eq!(args.bucket, "sat");
            }
            other => panic!("expected sync-satellite command, got {other:?}"),
        }
    }
}
