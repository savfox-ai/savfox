use savfox_mcp_server::run_main;

fn main() -> anyhow::Result<()> {
    savfox_bootstrap::run(|savfox_linux_sandbox_exe| async move {
        run_main(savfox_linux_sandbox_exe).await?;
        Ok(())
    })
}
