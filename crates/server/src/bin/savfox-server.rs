//! Standalone server.
use clap::Parser;
use savfox_server::GatewayCommand;

fn main() -> anyhow::Result<()> {
    savfox_bootstrap::run(|_| async {
        let command = GatewayCommand::parse();
        if let Some(subcommand) = command.subcommand {
            savfox_server::gateway_cli::run_subcommand(subcommand).await?;
        } else {
            let mut config = command.into_config();
            if (config.host.is_loopback() || config.host.is_unspecified())
                && std::env::var("SAVFOX_DESKTOP_PORT").ok().as_deref()
                    == Some(&config.port.to_string())
            {
                config.cli_overrides.insert("desktop");
            }
            savfox_server::run_main(config).await?;
        }
        Ok(())
    })
}
