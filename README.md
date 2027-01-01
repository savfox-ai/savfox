# Savfox

[![CI](https://github.com/savfox-ai/savfox/workflows/CI/badge.svg)](https://github.com/savfox-ai/savfox/actions)
[![codecov](https://codecov.io/gh/savfox-ai/savfox/graph/badge.svg)](https://codecov.io/gh/savfox-ai/savfox)

Savfox is a Rust-based AI coding assistant forked from [Codex](https://github.com/openai/codex). It connects to LLM providers (OpenAI, Ollama, LM Studio, and more) to help you write, review, and refactor code through an interactive TUI or non-interactive CLI. Savfox extends the original with a full gateway server layer, editor/app-server integration, MCP support, and a web frontend for remote operation.

[Documentation](docs/en/getting-started.md)

## Features

- **[Savfox Desktop](docs/en/desktop.md)** — Run the local workspace in a desktop window with update checks and parallel downloads. [中文说明](docs/zh/desktop.md)
- **Interactive TUI** — Chat with an AI agent in a rich terminal interface with markdown rendering, diff preview, and approval workflows
- **Non-interactive CLI** — Run one-shot tasks with `savfox exec`, pipe results, and integrate into scripts
- **Gateway Server** — Remote HTTP/WebSocket access with OpenAI-compatible API, session management, and cron scheduling
- **Chat Channels** — Connect to Discord, Telegram, Slack, Matrix, Mattermost, Google Chat, Line, Feishu, IRC, and Webhook
- **Multi-layer Sandbox** — Platform-native sandboxing (macOS Seatbelt, Linux Landlock, Windows restricted token) plus configurable approval policies
- **MCP Support** — Run as an MCP server for integration with Claude Desktop and other MCP clients, or connect to external MCP servers as tools
- **Session Management** — Resume, fork, and archive conversations across sessions
- **Cloud Tasks** — (Experimental) Submit and manage tasks in the cloud

## Quick Start

### Install

Start from an empty parent directory. The [source preparation step](CONTRIBUTING.md#setup) uses Git and Bash to create pinned dependencies in the sibling `arkret-org` directory.

```bash
git clone https://github.com/savfox-ai/savfox.git savfox-ai/savfox
cd savfox-ai/savfox
bash scripts/prepare-arkret.sh
cargo install --locked --path crates/savfox-cli
```

### Login

```bash
savfox login
```

### Run

```bash
# Interactive mode
savfox

# Non-interactive
savfox exec "Add error handling to src/main.rs"

# With auto-approval and workspace sandbox
savfox --full-auto exec "Refactor the auth module"
```

### Gateway Development

Use `savfox server` or the standalone `savfox-server` executable for [Savfox Server](docs/en/gateway.md). Browsers and [Desktop](docs/en/desktop.md) use the same Glory/Sapid UI.

Build the UI and start the server with [just](https://github.com/casey/just).

The frontend uses Glory `0.15.0`, Kartis `0.15.0` and Sapid `0.15.1` from crates.io, pinned in
`Cargo.lock`; shared local checkouts are not required. Install Node.js, the Rust WASM target
and wasm-bindgen CLI matching `Cargo.lock`; see the
[web build guide](docs/en/gateway/web-build-release.md). Build output is resolved through Cargo metadata, and the scripts inherit the calling environment.

```bash
# Build frontend + start gateway (debug, default port 18881)
just server

# Override defaults
just port=9000 server

# Release build
just server-release
```

`just server` reuses the last Glory web build when `crates/ui/`,
`crates/server-protocol/`, and the relevant shared frontend inputs have not changed.

For automatic frontend rebuild and page reload during UI development, run two terminals:

```bash
# Terminal 1 — watches and rebuilds WASM on every save
just ui

# Terminal 2 — runs the gateway backend
just server-backend
```


Other available recipes:

```bash
just check         # cargo check --workspace
just lint          # cargo clippy --workspace
just test          # cargo test --workspace
just test-core     # targeted core/runtime tests
just test-protocol # targeted protocol/app-server/MCP tests
just test-tui      # targeted TUI tests
just test-gateway  # targeted gateway/channels tests
just fmt           # cargo fmt --all
just help          # list all recipes
```

> **How it works:** `build.rs` in `server` declares the `static/` folder as
> a Cargo dependency, so the backend automatically re-embeds the fresh frontend after
> each synced Glory WASM build. `scripts/build-web.ps1` skips the web rebuild and static
> copy when the tracked frontend inputs have not changed.

## Container images

Build images locally with `scripts/docker/build.sh`. The default tag is `:local`.
To publish manually, specify `--registry`, `--tag` and `--push`.

## Documentation

### English

| Guide | Description |
| ----- | ----------- |
| [Getting Started](docs/en/getting-started.md) | Installation, login, first run |
| [Interactive Mode](docs/en/interactive-mode.md) | TUI features, sessions, approvals |
| [CLI Reference](docs/en/cli-reference.md) | All commands, flags, and examples |
| [Gateway Server](docs/en/gateway.md) | Remote access, API, chat bridges |
| [Configuration](docs/en/configuration.md) | Config file, profiles, feature flags |
| [Sandbox & Security](docs/en/sandbox.md) | Sandbox modes, platform security |
| [MCP Server](docs/en/mcp-server.md) | MCP integration and usage |

### Architecture & Governance

- [System Architecture](docs/en/concepts/architecture.md)
- [Crate Boundaries](docs/en/concepts/crate-boundaries.md)
- [Protocol Ownership](docs/en/concepts/protocol-ownership.md)
- [Testing Matrix](docs/en/concepts/testing-matrix.md)
- [Shared UI Build and Release](docs/en/gateway/web-build-release.md)

## License

Dual-licensed under your choice of:

- [MIT License](LICENSE-MIT)
- [Apache License 2.0](LICENSE-APACHE)
