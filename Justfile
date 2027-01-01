# Savfox Justfile
# Usage: just <recipe>
# Install just: winget install Casey.Just

# Use PowerShell on Windows
set windows-shell := ["pwsh", "-NoProfile", "-Command"]

# Default values - override ports with: just port=9000 server
# Optional token: set SAVFOX_SERVER_TOKEN. If unset, the gateway
# generates and persists a token at startup.
port  := "18881"
dev_backend_port := "18881"
frontend_port := "18080"

# Native window and independent local server, packaged together for releases.
desktop:
    pwsh -NoProfile -File scripts/build-web.ps1
    cargo build --locked -p savfox-server --bin savfox-server --no-default-features --features arkret
    cargo run --locked -p savfox-desktop --features desktop

# ── Gateway ─────────────────────────────────────────────────────────────────

# Build web frontend if needed + run gateway server (debug)
server:
    pwsh -NoProfile -File scripts/build-web.ps1
    cargo run --bin savfox -- server --port {{port}}

# Build web frontend if needed + run gateway server (release)
server-release:
    pwsh -NoProfile -File scripts/build-web.ps1 -Release
    cargo run --release --bin savfox -- server --port {{port}}

# Run the Arkret-enabled gateway backend on the fixed dev port expected by the frontend proxy
server-backend:
    cargo run --bin savfox --features savfox-server/arkret -- server --port {{dev_backend_port}}

# ── Web frontend ─────────────────────────────────────────────────────────────

# One-shot web build (debug)
web-build:
    pwsh -NoProfile -File scripts/build-web.ps1

# One-shot web build (release)
web-build-release:
    pwsh -NoProfile -File scripts/build-web.ps1 -Release

# Rebuild Glory WASM on save with dev-server proxying /api, /health, and /ws to the local gateway backend
ui:
    node scripts/serve-web.cjs {{frontend_port}}

# ── General Cargo ─────────────────────────────────────────────────────────────

# Check entire workspace
check:
    cargo check --workspace

# Clippy entire workspace
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Format entire workspace
fmt:
    cargo +nightly fmt --all

# Check formatting without writing changes
fmt-check:
    cargo +nightly fmt --all -- --check

# Run all tests
test:
    cargo test --workspace

# Regenerate the config JSON schema fixture
write-config-schema:
    cargo run -p savfox-core --bin savfox-write-config-schema

# Targeted tests: core/runtime crates
test-core:
    cargo test -p savfox-core -p savfox-config -p savfox-model-catalog -p savfox-http-client -p savfox-llm-client

# Targeted tests: protocol and editor-facing services
test-protocol:
    cargo test -p savfox-protocol -p savfox-app-server-protocol -p savfox-app-server -p savfox-mcp-server

# Targeted tests: interactive TUI surface
test-tui:
    cargo test -p savfox-tui

# Targeted tests: gateway, shared gateway types, and channels
test-gateway:
    cargo test -p savfox-server -p savfox-server-protocol -p savfox-server-manager -p savfox-channel-contract -p savfox-channels

# Targeted tests: channel adapters only
test-channels:
    cargo test -p savfox-channels

# Targeted build check: web frontend
test-web:
    pwsh -NoProfile -File scripts/build-web.ps1 -SkipCopy

# ── Install ─────────────────────────────────────────────────────────────────

# Build release and install savfox CLI tools to ~/bin
install:
    cargo build
    New-Item -ItemType Directory -Force -Path "$HOME/bin" | Out-Null
    Get-ChildItem "$env:CARGO_TARGET_DIR/debug" -Filter "savfox*.exe" | Copy-Item -Destination "$HOME/bin" -Force

# Build debug and copy exes to ~/bin (fast dev iteration)
dist-dev:
    cargo build
    New-Item -ItemType Directory -Force -Path "$HOME/bin" | Out-Null
    Get-ChildItem "$env:CARGO_TARGET_DIR/debug" -Filter "savfox*.exe" | Copy-Item -Destination "$HOME/bin" -Force
    Write-Host "Copied to ~/bin:" -ForegroundColor Green
    Get-ChildItem "$HOME/bin/savfox*.exe" | ForEach-Object { Write-Host "  $_" }

# ── Utilities ────────────────────────────────────────────────────────────────

# Print available recipes
help:
    @just --list
