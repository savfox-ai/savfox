# savfox

`savfox` is a placeholder crate in the Savfox workspace.

Savfox is an AI assistant project for the terminal, including an interactive TUI, a non-interactive CLI, a Gateway server, chat bridges, sandbox capabilities, and MCP integrations.

Because the project is structurally complex and contains multiple internal crates/modules, not all crates in this repository are published to crates.io.  
This crate is published only for placeholder/compatibility purposes and is not the full distribution entrypoint.

To install the CLI from source, start in an empty directory with Git, Bash and Rust installed. Prepare the pinned sibling repositories before invoking Cargo.

```bash
git clone https://github.com/savfox-ai/savfox.git savfox-ai/savfox
cd savfox-ai/savfox
bash scripts/prepare-arkret.sh
cargo install --locked --path crates/savfox-cli
```

- Repository: <https://github.com/savfox-ai/savfox>
- Project overview: <https://github.com/savfox-ai/savfox/blob/main/README.md>
