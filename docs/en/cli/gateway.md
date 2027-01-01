# Server Subcommands (`savfox server`)

The `server` subcommand starts and manages the Savfox gateway server. The gateway provides HTTP/WebSocket access for web clients, chat platform bridges, and multi-device usage.

## Starting the Server

```bash
savfox server
savfox server --port 8080
savfox server --port 8080 --token my-secret-token
savfox server --host 0.0.0.0 --port 443 --tls-cert cert.pem --tls-key key.pem
```

| Flag | Default | Description |
|------|---------|-------------|
| `--host <ADDR>` | `127.0.0.1` | Bind address |
| `--port <PORT>` | `18881` | Listen port |
| `--token <TOKEN>` | Auto-generated | Bearer token for authentication |
| `--tls-cert <PATH>` | -- | TLS certificate file for HTTPS/WSS |
| `--tls-key <PATH>` | -- | TLS private key file |

If `--token` is omitted, the gateway reuses the valid token stored at
`<savfox-home>/gateway/token`. It generates and persists a new token only when
the file is missing or invalid. Startup output shows the token file path and a
fingerprint rather than the full secret.

## Management Subcommands

All management subcommands connect to a running gateway instance.

### `status`

Check whether the gateway is running and healthy:

```bash
savfox server status
```

Returns the server version, uptime, active session count, and connected client count.

### `logs`

View or stream server logs:

```bash
savfox server logs              # Show recent log entries
savfox server logs --follow     # Stream logs in real time
savfox server logs --lines 200  # Show last 200 lines
```

| Flag | Description |
|------|-------------|
| `--follow` | Tail the log stream (like `tail -f`) |
| `--lines <N>` | Number of recent lines to display |

### `models`

List all LLM models available through the configured providers:

```bash
savfox server models
```

This queries each enabled provider and returns a combined model list with provider name, model ID, and capabilities.

### `approvals`

Manage execution approval requests from remote clients. When the agent needs permission to run a command, the request appears here:

```bash
savfox server approvals list
savfox server approvals approve <REQUEST_ID>
savfox server approvals deny <REQUEST_ID> --reason "Not safe to run"
```

| Subcommand | Description |
|------------|-------------|
| `list` | Show all pending approval requests |
| `approve <ID>` | Approve a pending request |
| `deny <ID>` | Deny a request (optional `--reason`) |

### `devices`

Manage paired devices. Device pairing allows phones, tablets, or other machines to connect to the gateway:

```bash
savfox server devices list
savfox server devices pair --name "My Phone"
savfox server devices revoke <DEVICE_ID>
```

| Subcommand | Description |
|------------|-------------|
| `list` | Show all paired devices |
| `pair` | Generate a pairing token for a new device |
| `revoke <ID>` | Revoke access for a device |

### `channels`

List and manage chat bridge channel integrations:

```bash
savfox server channels
```

Displays all configured bridges (Discord, Telegram, Slack, etc.) and their connection status.

### `nodes`

Manage connected nodes in a multi-node deployment:

```bash
savfox server nodes
```

Shows each connected node's ID, role, and last heartbeat time.

## Configuration

Gateway settings live in `~/.savfox/config.toml`:

```toml
[server]
port = 18881
host = "127.0.0.1"
token = "my-secret-token"
```

Override any value from the CLI:

```bash
savfox -c server.port=9090 server
```

## Examples

```bash
# Start on a custom port with auto-generated token
savfox server --port 9090

# Start with TLS for production use
savfox server --host 0.0.0.0 --port 443 --tls-cert /etc/ssl/cert.pem --tls-key /etc/ssl/key.pem

# Check health from another terminal
savfox server status

# Watch logs while debugging a bridge
savfox server logs --follow

# Approve a pending execution
savfox server approvals list
savfox server approvals approve abc123
```
