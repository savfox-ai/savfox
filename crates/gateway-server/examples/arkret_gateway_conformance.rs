//! Isolated native host for the gateway recipient conformance test.
//! Separate process launches share an executable identity in the platform vault.

use anyhow::Result;
use clap::Parser as _;
use savfox_gateway_server::GatewayCommand;

#[path = "../../channels/examples/arkret_binding_worker.rs"]
mod binding_worker;

fn main() -> Result<()> {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("gateway")) {
        return binding_worker::main();
    }
    let command = GatewayCommand::parse_from(std::env::args_os().skip(1));
    anyhow::ensure!(
        command.subcommand.is_none(),
        "expected gateway server startup"
    );
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(savfox_gateway_server::run_main(command.into_config()))?;
    Ok(())
}
