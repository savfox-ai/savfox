# Savfox Server

The standalone `savfox-server-<tag>-<platform>` archive includes the embedded UI. Run `savfox server` from the CLI and configure it in `[server]`. Set `SAVFOX_SERVER_TOKEN` for authentication and `SAVFOX_SERVER_URL` for CLI clients supporting a remote URL. Explicit command-line flags take precedence.


The default gateway and CLI include Arkret. For a headless deployment, build with
`cargo build --locked -p savfox-server --bin savfox-server` and run
`savfox-server --host 127.0.0.1 --port 18881`. This uses the same
arguments, startup and sandbox bootstrap as `savfox server`. The gateway writes
bearer authentication outcomes to the local audit log. It records the token
label on success and omits the credential. Rotated logs are retained locally.
Managed policy conflicts block execution.

To build a gateway with only Arkret channels, run
`cargo build --locked -p savfox-server --bin savfox-server --no-default-features --features arkret`.
The default build includes `external-channels`. Disabling this feature excludes the
Discord, Telegram, DingTalk, Feishu and Matrix SDKs and disables external channel
listeners, webhooks and outbound delivery. Saved configurations remain on disk.

Protected HTTP requests wait for the audit batch to sync. If persistence fails,
authenticated requests receive HTTP 503. Graceful shutdown drains queued records.
Shared Arkret turns use separate execution rollouts. Prior messages are quoted
only after a fresh read of the visible stream and the accepted originals.
An incomplete or changing stream omits the quotes.

The gateway server provides remote HTTP/WebSocket access to Savfox, enabling web clients, chat platform integrations, and multi-device usage.

See [credential boundaries](gateway/credential-boundaries.md) for model discovery
credentials, administrator-only provider changes, authenticated WebChat bootstrap,
and provider account filename validation.

The web conversation pane uses Glory's measured virtual list: only visible messages
and a small overscan window are mounted. Streaming text and reasoning are batched
at 32 ms intervals and update only the active reply's fields. Completion, failure
and cancellation drain pending text. The pane follows new output while near the
bottom; scrolling up keeps your reading position. Virtualization applies to loaded
messages; opening a session still requests the latest 200 messages, and the server
currently reads the full rollout before applying that limit.

Web controls reuse Sapid widgets for buttons, selects, disclosures, menus,
forms, file selection and confirmation dialogs. Application helpers adapt state,
localization and styling. The sidebar uses Sapid's Burger with localized
open and close labels. Select arrows and selection marks come from Sapid;
hover styling keeps controls in place. Confirmation dialogs initially focus
Cancel, and closing a page cancels its pending confirmation. Skill ZIP uploads
use Sapid's file picker and keep the 50 MiB limit.

Chat reads selected images when you send a message. The skills picker accepts one
ZIP at a time and becomes available again when the import finishes. Custom SVG
assets cover application icons absent from Sapid's finite icon set. The markdown
renderer uses Sapid code blocks within their supported budgets and preserves
larger blocks with Glory code text.

Run `node scripts/check-web.cjs --chat-performance` after
`./scripts/build-web.ps1` to verify a 2,000-message fixture, bounded mounted rows,
reading position, streaming completion, mobile resizing and clearing the view.

The web home route `/` opens a conversation and offers model setup when no models
are connected; the operations overview is at
`/overview`. Desktop conversations start with a navigation rail and a collapsible
session list. On phones, the session list and conversation are separate views.
The composer grows with its text. Reasoning display, terminal and checkpoint
tools live in a Sapid drawer; closing it stops its polling and preserves input
drafts. “Clear current view” clears displayed messages without deleting saved
history. The header connection badge reports the gateway connection only.

Provider setup at `/models/connect-provider` offers one authentication method at
a time. Verify the connection and discover models, choose which to import and a
default, then save and enter a new conversation with that model. Credential
changes invalidate discovery results and stale replies. Endpoints without model
discovery support an explicit manual model ID. Saving updates the global default;
model IDs retain their namespaces. Mobile navigation also uses a Sapid drawer.
Configuration secondary actions are grouped
under “More actions”; phones use a section picker and a bottom save bar.

The installer lists packages by their full relative name, such as `github.com/org/repo`. A namespace directory cannot be uninstalled as a package. Bundled skills belong to the containing package unless they have their own installation manifest. Nested SKILL.md files belong to the parent skill unless independently registered. The installer skips the legacy skills/registry checkout and packages whose manifests are unreadable or disagree with their installation path.

## Starting the Gateway

```bash
savfox server
savfox server --port 8080
savfox server --port 8080 --token my-secret-token
savfox server --host 0.0.0.0 --port 443 --tls-cert cert.pem --tls-key key.pem
```

**Server options:**

| Flag | Default | Description |
|------|---------|-------------|
| `--host <ADDR>` | `127.0.0.1` | Bind address |
| `--port <PORT>` | `18881` | Listen port |
| `--token <TOKEN>` | `SAVFOX_SERVER_TOKEN` | The flag overrides the environment, then gateway settings and stored or generated credentials. Both Compose files require a nonempty `SAVFOX_TOKEN` and pass it as `SAVFOX_SERVER_TOKEN`. |
| `--tls-cert <PATH>` | — | TLS certificate for HTTPS/WSS |
| `--tls-key <PATH>` | — | TLS private key |

If the flag, environment and configured token are all absent, the gateway reuses the valid token stored at
`<savfox-home>/gateway/token`. On the first run, or if that file is invalid, it
generates and persists a new token. Startup output shows only its fingerprint
and the token file path.

## Authentication

All API and WebSocket requests require a bearer token:

```
Authorization: Bearer <token>
```

Tokens support three scopes:
- **Operator** — Full access to all APIs and agent execution
- **Viewer** — Read-only access to status, sessions, and logs
- **Chat** — Send and receive chat messages only

Validate a token:

```bash
curl -X POST http://localhost:18881/api/token/validate \
  -H "Authorization: Bearer <token>"
```

## REST API Endpoints

| Path | Method | Description |
|------|--------|-------------|
| `/health` | GET | Health check |
| `/api/status` | GET | Server status and info |
| `/api/config` | GET | Current configuration |
| `/api/config/patch` | POST | Patch configuration |
| `/api/config/apply` | POST | Apply configuration changes |
| `/api/message` | POST | Send a message to the agent |
| `/api/sessions` | GET | List sessions |
| `/api/sessions/<id>/history` | GET | Session conversation history |
| `/api/restart` | POST | Restart the server |
| `/api/agent` | POST | Invoke the agent |
| `/api/agent/wait` | POST | Invoke and wait for completion |
| `/api/exec/approval/*` | GET/POST | Execution approval management |
| `/v1/chat/completions` | POST | OpenAI-compatible chat API |
| `/v1/responses` | POST | OpenResponses API |

### Chat completion streaming limits

Streaming chat completions buffer at most 64 data frames, each no larger than
16 KiB, plus two terminal frames. Text and reasoning deltas are split on UTF-8
boundaries; an individual incoming delta larger than 1 MiB is rejected. If the
client disconnects or exhausts the output buffer, the gateway cancels that
request's core invocation, removes its approval registrations and shuts down
its dedicated core session. Other concurrent turns are not interrupted. The
caller's logical session ID and persisted history remain available.

A connected client receives an SSE `error` object with `type: "stream_error"`
and a specific code (for example, `slow_consumer`), followed by `[DONE]`.
Failures do not emit a successful `finish_reason: "stop"`.

Terminal delegates retain their configured process and session lifecycle:
disconnecting HTTP detaches delivery but does not terminate a persistent
managed terminal. Their output uses the same bounded SSE buffer and explicit
failure result. Use the terminal/WebSocket controls to stop terminal execution.

## WebSocket JSON-RPC

Connect to the WebSocket endpoint for real-time bidirectional communication:

```
ws://localhost:18881/ws
```

The protocol uses JSON-RPC 2.0. Example request:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "status",
  "params": {}
}
```

Key method groups:
- **Agent** — `agent`, `agent.identity`, `agent.wait`
- **Chat** — `chat.send`, `chat.history`, `chat.abort`
- **Sessions** — `sessions.list`, `sessions.preview`, `sessions.patch`, `sessions.reset`, `sessions.delete`
- **Config** — `config.get`, `config.set`, `config.apply`, `config.patch`
- **Cron** — `cron.list`, `cron.add`, `cron.update`, `cron.remove`, `cron.run`, `cron.runs`
- **Models** — `models.list`
- **System** — `connect`, `health`, `status`, `wake`, `send`

### Incremental history search

Pass a search object to `chat.history` to match a case-insensitive substring of visible message text. Existing session permissions and channel filters apply. Omit `search` for the usual history response.

`{"session_id":"s1","limit":20,"search":{"query_id":"q1","text":"build failed"}}`

Results echo `query_id`. Set `search.before_index` to `next_before_index` for the next older window. Continue even after an empty window until the cursor is null. Each window looks at up to 256 indexed candidates, stopping after a record crosses 1 MiB of reads or when the requested number of matches is reached (1–128). Building a cold index may read the full file. Results within each window are chronological. Stop requesting pages to cancel and ignore late replies with a stale query ID. Restart after a history rewrite.

## Management Subcommands

### Status

```bash
savfox server status
```

### Logs

```bash
savfox server logs              # recent logs
savfox server logs --follow     # stream logs in real-time
savfox server logs --lines 100  # last 100 lines
```

### Models

```bash
savfox server models
```

### Approvals

```bash
savfox server approvals list
savfox server approvals approve <ID>
savfox server approvals deny <ID> --reason "Not safe"
```

### Devices

```bash
savfox server devices list
savfox server devices pair --name "My Phone"
savfox server devices revoke <ID>
```

### Channels

Manage chat channel channel integrations:

```bash
savfox server channels
```

Channel configuration RPCs use immutable instance IDs such as `matrix-support`. Send the platform in `channel` and the full instance ID in `id` on `channels.config.save`, including creation. For `channels.config.get`, `channels.config.delete` and `channels.arkret.unbind`, send that full ID in `channel`. Use `channels.config.list` to discover instances. A platform name alone cannot select a saved instance. Files in `channels/` must be named `<id>.json` and contain the same lowercase ID. Rename mismatched files before upgrading.

`channels.status` returns platform summaries in `channels` and per-ID health in `instances`. Dashboard totals count only saved instances. The error field is `last_error`. Missing, null and blank errors do not count. Metric keys use snake case. `last_message_time` and `last_event_time` are Unix milliseconds and `connection_uptime_ms` is a duration in milliseconds.

`channels.list` reports every platform with independent `configurable`, `receive`, `send`, `probe` and `listener` flags. Use a non-null `endpoint` to discover inbound HTTP routes. A configured webhook does not imply a running listener. Without a probe, `channels.test` only checks configuration. For `channels.login` and `channels.logout`, pass the saved instance `id` and use only instances with `runtime_capability` equal to `persistent`. Saving a configuration already reconciles that instance. Stopping a listener does not clear platform credentials.

### Nodes

Manage connected nodes in a multi-node setup:

```bash
savfox server nodes
```

## Chat Platform Bridges

The gateway can channel conversations to external chat platforms. Configure channels in your `config.toml`:

```toml
[server.channels.discord]
enabled = true
bot_token = "your-discord-bot-token"

[server.channels.telegram]
enabled = true
bot_token = "your-telegram-bot-token"
webhook_secret_token = "optional-telegram-secret-token"

[server.channels.slack]
enabled = true
bot_token = "xoxb-your-slack-bot-token"
signing_secret = "your-signing-secret"

[server.channels.webhook]
enabled = true
secret = "shared-webhook-hmac-secret"
```

**Supported platforms:**

| Platform | Config Key | Required Fields |
|----------|-----------|-----------------|
| Discord | `channels.discord` | `bot_token` |
| Telegram | `channels.telegram` | `bot_token` |
| Slack | `channels.slack` | `bot_token`, `signing_secret` |
| Matrix | `channels.matrix` | Server URL, credentials |
| Mattermost | `channels.mattermost` | Server URL, token |
| Google Chat | `channels.google_chat` | Service account |
| Line | `channels.line` | Channel token |
| Feishu | `channels.feishu` | App credentials |
| IRC | `channels.irc` | Server, channel, nick |
| Webhook | `channels.webhook` | URL/`secret` (recommended) |

Each channel routes messages bidirectionally between the chat platform and the Savfox agent.

### Webhook Security

When security config exists, the gateway enforces request verification:

- Discord: `x-signature-ed25519` + `x-signature-timestamp`
- Slack: `x-slack-signature` + `x-slack-request-timestamp` (5-minute replay window)
- Telegram: `x-telegram-bot-api-secret-token`
- Generic webhook: `x-signature` or `x-hub-signature-256` (HMAC-SHA256)

Common failure responses:

- `401 invalid_signature` — signature/token mismatch
- `401 missing_signature` — required signature headers are absent
- `401 stale_signature` — Slack timestamp outside the replay window

## Background Services

The gateway runs several background services:

- **Session pruning** — Removes expired sessions every 5 minutes
- **Cron scheduler** — Executes scheduled tasks (checks every 60 seconds)

### Cron Service

Schedule recurring tasks via the WebSocket API:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "cron.add",
  "params": {
    "name": "daily-report",
    "schedule": { "kind": "cron", "expression": "0 0 9 * * *" },
    "payload": { "type": "agent_turn", "message": "Generate the daily status report" }
  }
}
```

Schedule types:
- `at` — One-shot execution at a specific time
- `every` — Repeat at a fixed interval
- `cron` — Standard cron expression

The gateway reports a successful cron add, update or removal after replacing
`$SAVFOX_HOME/cron/jobs.json` atomically. A storage failure returns JSON-RPC
error `-32603` or HTTP `500` and leaves the last committed jobs in memory.
If the file cannot be loaded, repair it before retrying. If the file changed
outside the running scheduler, verify its contents and restart the gateway.
A repeated trigger for a running job returns an error (HTTP `409`).

## Rate Limiting

The gateway includes a token-bucket rate limiter to prevent abuse. Rate limits are applied per-token and can be configured as needed.

## Tool invocation

The gateway no longer exposes `POST /tools/invoke` or `tools.invoke`. Use `POST /api/agent` to delegate work. An agent reply does not confirm that a particular tool executed.
