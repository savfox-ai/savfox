//! Headless entry point using the same gateway arguments and sandbox bootstrap as the CLI.
use clap::Parser;
use savfox_gateway_server::GatewayCommand;

#[derive(Parser)]
enum Command {
    Gateway(GatewayCommand),
}

fn main() -> anyhow::Result<()> {
    savfox_bootstrap::run(|_| async {
        let Command::Gateway(command) = Command::parse();
        if let Some(subcommand) = command.subcommand {
            savfox_gateway_server::gateway_cli::run_subcommand(subcommand).await?;
        } else {
            let mut config = command.into_config();
            if config.host.is_loopback()
                && config.token.is_some()
                && std::env::var("SAVFOX_DESKTOP_PORT").ok().as_deref()
                    == Some(&config.port.to_string())
            {
                config.cli_overrides.insert("desktop");
            }
            savfox_gateway_server::run_main(config).await?;
        }
        Ok(())
    })
}
