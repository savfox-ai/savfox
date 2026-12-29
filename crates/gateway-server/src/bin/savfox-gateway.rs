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
            savfox_gateway_server::run_main(command.into_config()).await?;
        }
        Ok(())
    })
}
