# AGENTS.md

This file provides guidance to Codex and other coding agents working in this repository.

## Scope

- This is the root guide for the whole workspace.
- Directory-specific `AGENTS.md` files take precedence for their subtree.
- Today the main local override is `crates/tui/src/bottom_pane/AGENTS.md`, which adds doc-sync requirements for bottom-pane state machines.

## Source Of Truth

- Prefer `Cargo.toml`, `Justfile`, crate `README.md` files, and current source code over older prose docs when they disagree.
- Some docs still reference older names such as `codex-api` or `OpenClaw`; do not copy those names into new code or new documentation unless you are intentionally documenting compatibility behavior.

## Build And Test Commands

### Workspace-wide

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo fmt --all -- --check
```

### Common targeted test commands

```bash
cargo test -p savfox-core
cargo test -p savfox-tui
cargo test -p savfox-exec
cargo test -p savfox-app-server
cargo test -p savfox-app-server-protocol
cargo test -p savfox-server -p savfox-server-protocol -p savfox-server-manager
cargo test -p savfox-desktop --features desktop
cargo test -p savfox-ui
cargo test -p savfox-llm-client
cargo test -p savfox-mcp-server
```

### CLI install

```bash
cargo install --path crates/savfox-cli
```

### `just` shortcuts

```bash
just check
just lint
just test
just fmt
just server
just server-release
just server-backend
just ui
just web-build
just web-build-release
```

Notes:

- `just server` and `just server-release` run `scripts/build-web.ps1` before starting the gateway.
- `just server-backend` runs only the gateway server on the fixed dev port `18881` and is meant to pair with `just ui`.
- `just ui` runs `scripts/serve-web.cjs`, rebuilding Glory WASM on save and reloading the page. It proxies `/api`, `/health`, and `/ws` to the gateway backend on port `18881`.

## Workspace Architecture

Savfox is a large Rust workspace centered on `savfox-core`, with multiple product surfaces layered on top of it.

```text
savfox-cli / savfox-exec / savfox-tui
                |
            savfox-core
      _________|____________
     |         |            |
 protocol   llm-client   app-server / mcp-server
     |                        |
 server -- server-protocol -- ui (browser and Desktop WebView)
     |
  channels / cron / web / ws-rpc
```

### Main crates

- `crates/savfox-cli`: the `savfox` binary. It dispatches to the interactive TUI when no subcommand is given and exposes commands like `exec`, `review`, `login`, `server`, `app-server`, `mcp`, `sessions`, `skills`, `daemon`, `cron`, `doctor`, and `sandbox`.
- `crates/exec`: powers `savfox exec` and `savfox review`. In normal mode stdout is reserved for final user-facing output; in `--json` mode stdout must remain valid JSONL.
- `crates/tui`: the interactive Ratatui/Crossterm UI. This crate has extensive snapshot coverage and its style guide lives in `crates/tui/styles.md`.
- `crates/core`: the main agent engine. It owns config loading, auth, session management, tool orchestration, sandboxing, MCP integration, skills, memory, review flow, rollouts, and shared session behavior used by all frontends.
- `crates/protocol`: shared protocol and event types used across `core`, `exec`, `tui`, and app/gateway surfaces. Keep business logic light here.
- `crates/llm-client` and `crates/http-client`: typed wire/API layer for model providers and streaming responses. `core` consumes these rather than embedding HTTP protocol details directly.
- `crates/app-server` and `crates/app-server-protocol`: stdio JSON-RPC server and protocol types for IDE/editor integrations. Current exported protocol types are generated from `src/protocol/common.rs`, `src/protocol/session_history.rs`, and `src/protocol/v1.rs`.
- `crates/mcp-server` and `crates/mcp-client`: Savfox as an MCP server plus support for external MCP servers/tools.
- `crates/server`: the remote HTTP/WebSocket gateway built on Salvo. It owns ws-rpc dispatch, auth, cron jobs, channel routing, webchat, browser/voice helpers, session bridging, and gateway-side state.
- `crates/server-protocol` owns HTTP and WS-RPC wire types for the server, CLI and UI. Keep it WASM-compatible. Native domain types belong to `crates/protocol` and IDE contracts to `crates/app-server-protocol`.
- `crates/ui` provides the shared Glory/Sapid interface for browsers and Desktop. Build it into `crates/server/static`. Keep the deployed JS and WASM basename `savfox_ui`.
- `crates/server-manager` owns user process supervision, OS service adapters and optional CLI daemon commands. Keep the default build independent of Tokio, core and server.
- `crates/desktop` owns the native window, offline controls and update transaction. The standalone binary is `savfox-server`. Desktop archives contain `savfox-desktop`, `savfox-server` and `LICENSE-APACHE`.
- `crates/channels`: channel implementations for external platforms such as Discord, Telegram, Slack, Matrix, Mattermost, Feishu, IRC, Webhook, and others used by the gateway.
- `crates/memory`, `crates/skill-registry`, `crates/browser-automation`, `crates/network-proxy`, `crates/linux-sandbox`, and `crates/windows-sandbox`: supporting subsystems for long-term memory, skills, browser tooling, network policy, and platform sandboxing.
- `apps/` and `apps/shared/SavfoxKit`: Apple and Android client surfaces that talk to Savfox services rather than reimplementing the core agent stack.

## Project Conventions

- Rust edition is `2024`; workspace `rust-version` is `1.100.0`.
- Crate names are consistently prefixed with `savfox-`.
- Prefer workspace dependency declarations: add shared deps to `[workspace.dependencies]` and reference them with `{ workspace = true }`.
- Workspace lints matter here:
  - `unsafe_code = "deny"`
  - `unreachable_pub = "deny"`
  - many Clippy lints are enabled as warnings, and normal contributor workflow runs Clippy with `-D warnings`
- Many library crates deny direct stdout/stderr printing. Keep user-visible output in binaries, the TUI, or gateway/web layers; use tracing/logging elsewhere.
- Tests across the workspace commonly use `pretty_assertions::assert_eq`; prefer that style for new equality-heavy tests.
- Prefer targeted crate tests first, then broader workspace runs when touching shared behavior.

## TUI And UI Rules

- Follow `crates/tui/styles.md` for terminal color/styling choices.
- If you change TUI rendering or visible TUI text, expect to update snapshot files under `crates/tui/src/**/snapshots` or `crates/tui/src/snapshots`.
- Review snapshot diffs intentionally; do not treat them as noise.
- If you edit `crates/tui/src/bottom_pane/*`, also follow `crates/tui/src/bottom_pane/AGENTS.md`:
  - keep `chat_composer.rs` / `paste_burst.rs` module docs aligned
  - update `docs/tui-chat-composer.md` when behavior changes

## Gateway And Frontend Notes

- `scripts/build-web.ps1` is the canonical frontend build/sync script.
- That script fingerprints frontend and locked crates.io Glory/Sapid inputs, skips unnecessary rebuilds, and syncs the generated bundle from the directory reported by Cargo metadata into `crates/server/static`.
- When you change `crates/ui` or `crates/server-protocol`, verify the web build still succeeds and that the gateway can serve the updated static assets.
- `crates/server/src/ws_rpc` carries a large compatibility-heavy JSON-RPC surface. Preserve existing method names and aliases unless the change explicitly intends to break or version the protocol.

- Prefer existing Sapid widgets for controls, disclosure, menus, loading, cards and code display. Shared helpers should only adapt application state, localization or styling; retain a custom implementation only where the published widget cannot meet a concrete requirement.

### Icons

The Glory frontend uses Sapid's semantic icon widgets and SVG assets. Give icon-only controls accessible names. Do not use emoji or Unicode characters as icons, or add dependencies on another UI runtime.

### Frontend dependencies

- Glory: crates.io version `0.15.0`.
- Kartis: crates.io version `0.15.0`.
- Sapid: crates.io version `0.15.1`.
- `Cargo.toml` requires these exact versions; `Cargo.lock` pins their registry sources and checksums. Do not introduce Git dependencies, local path fallbacks or modify shared framework checkouts to make a build pass.
- `scripts/build-web.cjs` resolves Sapid CSS from Cargo metadata and verifies all three crates.io sources and versions; `.github/actions/ui-sources` reports the locked versions in CI.
- Build browser artifacts with `scripts/build-web.ps1`; it verifies Cargo's actual target directory and requires a matching wasm-bindgen CLI.

## Generated Artifacts

- If you change config schema-bearing types in `savfox-core` or `savfox-config`, regenerate `crates/core/config.schema.json`:

```bash
cargo run -p savfox-core --bin savfox-write-config-schema
```

- If you change app-server protocol shapes, validate them with:

```bash
cargo test -p savfox-app-server-protocol
```

- When you need fresh exported protocol artifacts for inspection or downstream consumers, use one of:

```bash
cargo run --bin savfox -- app-server generate-ts --out <DIR>
cargo run --bin savfox -- app-server generate-json-schema --out <DIR>
cargo run -p savfox-app-server-protocol --bin write_schema_fixtures -- --schema-root <DIR>
```

## Docs

- Update nearby docs or README files when behavior changes are user-visible or contract-visible, especially for:
  - CLI commands and flags
  - gateway HTTP/WebSocket behavior
  - app-server protocol behavior
  - config shape and config semantics
  - TUI interaction model
- The repo has both English and Chinese docs under `docs/en` and `docs/zh`. If you touch a documented public surface, keep the relevant documentation aligned rather than leaving the change implicit in code.
