use clap::Parser;
use coordinator::{config::get_server_settings_with_cli, setup_logger, Application, Cli, Command};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut cli = Cli::parse();
    match cli.command.take() {
        Some(Command::Admin(admin)) => return coordinator::admin_cli::run(admin).await,
        Some(Command::SyncSatellite(args)) => {
            setup_logger(
                cli.level.clone().unwrap_or_else(|| String::from("info")),
                vec![String::from("hyper")],
            )?;
            return coordinator::satellite_sync::run(args).await;
        }
        None => {}
    }
    let settings = get_server_settings_with_cli(cli.into())?;
    setup_logger(settings.level.clone(), vec![String::from("hyper")])?;
    let application = Application::build(settings).await?;

    application.run_until_stopped().await?;
    Ok(())
}
