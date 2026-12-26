# Getting Started

## Prerequisites

- **Rust 1.99.0+** (if building from source; this repository selects 1.99.0 via `rust-toolchain.toml`)
- A supported LLM provider account (OpenAI, or a local provider like Ollama / LM Studio)
- Git (for session diffs and patch application)

## Installation

### From Source

Place `arkret-rust-sdk`, `garth`, and `bridges` under `arkret-org/` as shown in
[CONTRIBUTING.md](../../CONTRIBUTING.md#setup). Cargo uses the current local
sources. Run these commands from the parent directory of `arkret-org/`.

```bash
git clone https://github.com/savfox-ai/savfox.git savfox-ai/savfox
cd savfox-ai/savfox
cargo install --path crates/savfox-cli
```

### Release installer

Run `bash install.sh` from the repository root to install the CLI and gateway. Start the gateway with `savfox gateway --port 18881`.

Set `SAVFOX_DIR` to choose the installation directory. For Bash, Zsh and Fish, the installer quotes this path in the shell startup file and prints the same command for use in the current shell.

The release installer selects the same target triple used by the native release
workflow. `SAVFOX_VERSION=0.3.1` (or `v0.3.1`) pins a release; omitting it selects
the latest release. It downloads the archive and its `.sha256` file and verifies
the digest before extracting or replacing the installed binary. Missing or
invalid checksums fail installation. Resolving `latest` requires curl; pinned
downloads also support wget. Native Windows releases currently support x64.

The npm wrapper downloads the matching platform package through an exact-version
optional dependency; it no longer bundles binaries for every platform. Keep
optional dependencies enabled when installing. Supported npm platforms are Linux
x64/ARM64, macOS x64/ARM64 and Windows x64. Windows ARM64 is not currently published.

### Verify the installed binary

```bash
savfox --version
```

## Authentication

Before using Savfox, authenticate with your LLM provider:

```bash
savfox login
```

This opens an interactive flow to configure your API credentials. Savfox stores credentials securely in your system keyring.

To use an open-source local provider instead:

```bash
savfox --oss login
```

To log out:

```bash
savfox logout
```

## Your First Interactive Session

Simply run `savfox` with no arguments to launch the interactive terminal UI:

```bash
savfox
```

This opens a TUI (terminal user interface) where you can:
- Type messages and chat with the AI agent
- Review proposed file changes with diffs
- Approve or reject commands and patches
- Switch models and personalities

See [Interactive Mode](interactive-mode.md) for details.

## Your First Non-Interactive Execution

Use the `exec` subcommand (alias `e`) to run a one-shot task:

```bash
savfox exec "Add error handling to src/main.rs"
```

The agent will process your request, propose changes, and output results directly to the terminal. For JSON output (useful for scripting):

```bash
savfox exec --json "List all TODO comments in the codebase"
```

See [CLI Reference](cli-reference.md) for all available commands and options.

## Quick Tips

- Use `--model` or `-m` to specify a different LLM model:
  ```bash
  savfox -m gpt-4o exec "Explain this code"
  ```

- Use `--full-auto` for low-friction automated execution:
  ```bash
  savfox --full-auto exec "Refactor the auth module"
  ```

- Resume a previous session:
  ```bash
  savfox resume        # interactive picker
  savfox resume --last # resume the most recent session
  ```

## Next Steps

- [Interactive Mode](interactive-mode.md) — Learn the TUI features
- [CLI Reference](cli-reference.md) — All commands and flags
- [Configuration](configuration.md) — Customize Savfox behavior
- [Gateway](gateway.md) — Remote access and chat bridges
