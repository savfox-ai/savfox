# Configuration

Savfox uses a layered configuration system with support for profiles, CLI overrides, and feature flags.

## Streaming requests

For HTTP model streams, each attempt has one `stream_idle_timeout_ms` budget for uploading the request, waiting for headers and reading an error body. After successful headers the timeout applies to idle periods between events. Active streams can run longer.

## Config File Location

```
~/.savfox/config.toml
```

Alternative primary formats are also supported:

```
~/.savfox/config.yaml
~/.savfox/config.yml
```

On Windows:

```
%USERPROFILE%\.savfox\config.toml
%USERPROFILE%\.savfox\config.yaml
%USERPROFILE%\.savfox\config.yml
```

Startup auto-detect order is:

1. `config.toml`
2. `config.yaml`
3. `config.yml`

If multiple files exist, the highest-priority file above is used.

## MCP tool output

Set `features.mcp_mixed_output = true` to send structured JSON followed by additional content from the same MCP result. Savfox skips duplicate plain JSON fallback text on success and omits accompanying image blocks for text-only models. This option is off by default. Additional content uses context space.

## YAML Format

Savfox accepts native YAML config files with the same schema as TOML:

```yaml
model: gpt-4o

sandbox_mode: workspace-write

gateway:
  host: 127.0.0.1
  port: 18881
```

Use the CLI to migrate from TOML to YAML:

```bash
savfox config convert --to yaml --output ~/.savfox/config.yaml
```

When converting from TOML, Savfox preserves the leading comment block when possible.

## Environment Variable Substitution

String values support environment-variable expansion before validation:

- `${VAR}`: use `VAR`, empty string when unset.
- `${VAR:-default}`: use `default` when `VAR` is unset or empty.
- `${VAR:?error message}`: fail config loading if `VAR` is unset or empty.

Examples:

```toml
model = "${SAVFOX_MODEL:-gpt-4o}"
gateway_token = "${SAVFOX_GATEWAY_TOKEN:?SAVFOX_GATEWAY_TOKEN is required}"
```

```yaml
model: ${SAVFOX_MODEL:-gpt-4o}
gateway_token: ${SAVFOX_GATEWAY_TOKEN:?SAVFOX_GATEWAY_TOKEN is required}
```

Supported variables:

- Any environment variable available to the running Savfox process is supported.
- Common examples in config files: `SAVFOX_MODEL`, `SAVFOX_GATEWAY_TOKEN`, `SAVFOX_HOME`, `PATH`, `HOME`/`USERPROFILE`.

## Config Sections

### Authentication

```toml
[auth]
provider = "openai"        # or "chatgpt", "ollama", "lmstudio", etc.
api_key = "sk-..."         # API key (if using API key auth)
```

For ChatGPT-managed authentication (recommended), use `savfox login` instead of setting API keys manually.

### Model Selection

When several provider accounts offer the same model name, Savfox resolves the default model and its capabilities using the selected account. Refreshing a provider catalog preserves the imported catalogs of other accounts.

```toml
[model]
provider_id = "openai"
model = "gpt-4o"
```

### Subagent token budget

Subagent tools can send input, interrupt, wait for, and close children spawned in the same root session. A child from another root appears unavailable.

Set `agents.max_reported_tokens` to limit new subagent work in a live parent session. For example, a limit of `50000` stops new spawns, model requests and queued tool launches from existing children once their providers have reported 50,000 total tokens across those children. Running tools can finish. Children can still wait for results and close agents. The parent can continue and completed results remain available. Zero disables spawning; the default is unlimited.

Requests already in flight can exceed the threshold. Only completed responses with provider-reported usage count. Estimates, missing usage and parent requests are excluded. Starting or resuming a parent session starts a fresh counter.

### Sandbox Policy

```toml
[sandbox]
mode = "workspace-write"   # "read-only", "workspace-write", "full-access"
```

### Gateway Server

```toml
[gateway]
port = 18881
host = "127.0.0.1"
token = "my-secret-token"  # omit for auto-generated
```

### Chat Bridges

```toml
[gateway.bridges.discord]
enabled = true
bot_token = "..."

[gateway.bridges.telegram]
enabled = true
bot_token = "..."

[gateway.bridges.slack]
enabled = true
bot_token = "..."
signing_secret = "..."
```

### MCP Servers

```toml
[mcp.servers.my-server]
command = "node"
args = ["server.js"]
```

`startup_timeout_sec` defaults to 30 seconds and covers the handshake and all pages of the initial tool list combined. `tool_timeout_sec` applies separately to subsequent tool calls.

### Skills

```toml
[skills]
enabled = true
# paths = ["./custom-skills/"]
```

### Shell Preferences

```toml
[shell]
# Terminal/shell preferences
```

### Git Integration

```toml
[git]
# Git-related settings
```

## Discovery time limits

Project instructions have a shared ten-second deadline. A timeout stops session setup and reports the working directory. Optional skill discovery allows up to sixty seconds per root including queueing. A timed-out root is skipped for this lookup. Savfox retries incomplete lookups and disables skill loading when it cannot determine the policy in time.

## CLI Overrides

Override any config value from the command line with `-c`:

```bash
savfox -c model.model=gpt-4o exec "Hello"
savfox -c sandbox.mode=read-only exec "Read this file"
savfox -c gateway.port=9090 gateway
```

Multiple overrides can be stacked:

```bash
savfox -c model.model=gpt-4o -c sandbox.mode=full-access exec "Do something"
```

## Feature Flags

Feature flags control access to experimental and in-development functionality.

### Stages

- **under-development** — Not yet ready for general use
- **experimental** — Available but may change
- **stable** — Production-ready
- **deprecated** — Will be removed in a future version

### Managing Feature Flags

From the CLI:

```bash
savfox features              # list all flags and their status
savfox features enable <F>   # enable a feature
savfox features disable <F>  # disable a feature
```

Or via command-line flags:

```bash
savfox --enable my-feature exec "Use new feature"
savfox --disable some-feature exec "Without this feature"
```

## Config Layer Priority

Configuration is resolved in this order (later overrides earlier):

1. **System defaults** — Built-in defaults
2. **User config** — `~/.savfox/config.toml`
3. **Workspace config** — Project-level `.savfox/config.toml`
5. **CLI overrides** — `-c key=value` flags
6. **Cloud requirements** — Enterprise/managed settings (if applicable)

## WebSocket recovery

After a WebSocket failure, the current sampling request stays on HTTP. After five minutes or the server’s longer Retry-After delay, one subsequent request can probe WebSocket availability. HTTP 426 disables probes for the session.

## JSON Schema

Export the config schema for editor integration:

```bash
savfox app-server generate-json-schema -o ./schema
```

This produces a JSON Schema file that editors can use for autocompletion and validation of `config.toml`.

## Local session privacy

On Unix, the session recorder creates new session directories with mode `0700` and new conversation logs and the session name index with mode `0600`. A stricter umask can reduce these permissions. Opening or resuming a session leaves existing permissions unchanged.
