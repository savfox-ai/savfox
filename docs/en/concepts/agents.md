# Multi-Agent System

Savfox supports a multi-agent architecture where a primary agent can delegate
subtasks to specialized child agents. Each agent runs in its own thread with
independent configuration, context, and (optionally) workspace isolation.

## Agent roles

Agent roles are defined in `crates/core/src/agent/role.rs`. Each role carries a
hard-coded `AgentProfile` that overrides specific configuration fields.

| Role           | Description                                                 |
|----------------|-------------------------------------------------------------|
| `default`      | Inherits the parent agent's configuration unchanged         |
| `explorer`     | Fast codebase-question agent with a specific model override |
| `worker`       | Task-executing agent for implementation and fixes           |
| `orchestrator` | Coordination-only agent that delegates to workers (planned) |

### AgentProfile fields

| Field              | Type                    | Description                              |
|--------------------|-------------------------|------------------------------------------|
| `base_instructions`| `Option<&'static str>`  | Override system prompt                   |
| `model`            | `Option<&'static str>`  | Override model ID                        |
| `reasoning_effort` | `Option<ReasoningEffort>`| Override reasoning effort (Low/Medium/High)|
| `read_only`        | `bool`                  | Force read-only sandbox policy           |
| `description`      | `&'static str`          | Description shown in tool specs          |

### Explorer role

The `Explorer` role is optimized for codebase questions:

- Uses a fast model override for quick responses.
- Sets reasoning effort to `Medium`.
- Designed to be run in parallel for independent questions.
- Results should be trusted without re-verification.

### Worker role

The `Worker` role is designed for execution tasks:

- Implements features, fixes bugs, splits refactors.
- Each worker is assigned explicit ownership of specific files.
- Workers are aware they share the codebase with other agents.

## Agent spawning

Sub-agents are spawned via the `ThreadManager`. The spawning process:

1. The parent agent requests a new thread with a specific role.
2. `AgentRole::apply_to_config()` modifies the child's `Config`:
   - Overrides the model if the role specifies one.
   - Sets base instructions from the role profile.
   - Adjusts reasoning effort.
   - Enforces read-only sandbox if required.
3. The child thread starts with its own event loop and context.

### Spawn depth limits

To prevent runaway recursion, agent spawning has a maximum depth limit defined
by `MAX_THREAD_SPAWN_DEPTH` in `crates/core/src/agent/guards.rs`. The current
depth is tracked and checked before each spawn.

## Agent status

Agent status is tracked via `AgentStatus` (from `savfox-protocol`). The status
transitions map the lifecycle of each turn:

```
Idle --> Thinking --> Executing --> Idle
                 \--> Error
```

Status can be queried per-thread through the gateway channel.

## Agent control

`AgentControl` (`crates/core/src/agent/control.rs`) provides the control
interface for each agent thread:

- `submit(Op)` -- submit an operation (user input, interrupt, shutdown).
- `agent_status()` -- query the current status.
- `next_event()` -- receive the next event from the agent.

### Operations (Op)

| Operation         | Description                                    |
|-------------------|------------------------------------------------|
| `UserInput`       | Submit user text and optional attachments       |
| `Interrupt`       | Cancel the current turn                        |
| `Shutdown`        | Gracefully stop the thread                     |
| `SetThreadName`   | Rename the thread                              |
| `ThreadRollback`  | Roll back N turns                              |
| `Review`          | Start a code review                            |

## Delegation

The gateway WS-RPC exposes delegation management methods:

| Method                      | Description                           |
|-----------------------------|---------------------------------------|
| `agent.delegation.list`     | List active delegations               |
| `agent.delegation.chain`    | Get the delegation chain for a thread |
| `agent.delegation.record`   | Record a new delegation               |
| `agent.delegation.remove`   | Remove a delegation record            |

## External Agent Runtime

The settings page distinguishes **Native Agent** (Savfox's built-in engine)
from **External Agent** (Codex, Antigravity CLI or Claude). External agents retain `kind =
"terminal"` and the `terminal` configuration branch for protocol compatibility.
For Codex App Server, the page hides the generic I/O protocol, stdin template,
terminal execution, approval bridge, and interactive-launch controls. Savfox
manages the app-server command and stdio transport; extra CLI settings and
environment variables remain available under **Advanced Codex settings**.
Saving this mode removes stale stdin/protocol values and keeps approvals
disabled. The page explains that authentication, model, and sandbox settings
come from local Codex configuration, and interactive approvals are unavailable.

Gateway agents can run as terminal agents through the top-level `terminal`
branch. A terminal agent must declare `kind = "terminal"` and
`terminal.runtime = "codex"`, `"agy"` or `"claude"`. This is a first-class runtime path
for vendor CLIs whose native process carries its own login, quota, context,
plugins, and interactive behavior.

The terminal runtime supports the existing one-shot flow: Savfox starts
the configured command, renders the prompt into arguments or stdin, captures
stdout/stderr, stores the exchange in the session rollout, and returns the
captured reply. Interactive launch through `agent.terminal.launch` remains the
operator-controlled path for logging in, using a TUI, or taking over a complex
agent session directly.

### Managed native terminals

`terminal.mode = "managed_pty"` uses the shared native PTY runtime: ConPTY on
Windows, and a Unix PTY on Linux/macOS. It starts `interactive_command` (falling
back to `command`) with `interactive_args` (empty by default). One-shot `args`
are not reused. The same `(agent_id, session_id)` keeps the same process across
chat turns. `agent.terminal.pty.start/write/read/resize/close/list` use this
runtime too. Metadata reports `native_pty: true`, backend `conpty` or `unix_pty`,
the process PID, exit code, and whether a turn is pending. stdout/stderr merge
into a single ANSI terminal stream; this is not a vendor-specific event parser.

Managed chat submits the context as a bracketed paste followed by Enter. An
explicit `stdin` template instead submits line-oriented input, for example
`"stdin": "{{user_prompt}}"` for a custom REPL. A turn ends only on a standalone
`::savfox-complete` output line, `pty.write` with `kind: "manual_complete"`, or
process exit. Codex/Claude do not emit Savfox markers automatically: use
**Complete turn** in Sessions when the agent is ready. The stop button sends
Ctrl+C; **Close terminal** terminates the process and releases the session.
**Send to terminal** writes a line directly, including while a chat turn is
running, so the user can answer the CLI's own interactive prompts.
After reconnecting or a chat timeout, **Refresh terminal output** reads the
retained transcript for the selected agent and session.
These controls require the existing terminal Admin scope. Automatic vendor
approval/status integration remains separate work.

`timeout_secs` bounds the chat wait, not the lifetime of the managed process.
After a timeout the pending turn must be completed or the terminal closed before
another prompt is submitted. `per_turn` session/cleanup policies are rejected
for managed chat. Managed worktrees are retained while the process can use them.
Changing startup command, arguments, cwd, or environment requires closing the
existing session first.

Browser/WebSocket detach leaves the managed process alive. Reconnect with the
same key and read using `since_sequence`; each session retains up to 2 MiB of
recent transcript in memory. Reads may include ANSI escapes. Input `text` and
`control_sequence` preserve bytes, while `line` and `newline` send terminal
Enter (CR). Resize changes the actual PTY. Gateway shutdown closes its terminals;
gateway restart does not reattach old processes or restore vendor conversations.
Idle collection does not terminate a pending managed chat turn.

On Windows, native executables and PowerShell scripts work directly. npm shims
use the adjacent `.ps1` script through PowerShell `-File`, preserving argv and
avoiding the extensionless Unix shim. Batch-only commands require explicitly
configuring `cmd.exe` and its arguments.

The one-shot path runs through the Terminal Supervisor. The supervisor validates
the resolved cwd, spawns the process, writes stdin, captures stdout/stderr with a
bounded reader, kills timed-out processes, and normalizes `spawn`, `invalid cwd`,
`timeout`, `non-zero exit`, and output-read failures into terminal metadata and
user-facing errors. stdout and stderr are capped at 1 MiB per stream; truncated
streams include a truncation marker in the stored log and returned metadata.

Terminal agents execute native local commands. Savfox can record process
metadata, logs, health results, and stream events, but it does not mediate the
vendor CLI's own approvals, plugin actions, file writes, or network calls once
the command is running. Use this runtime for trusted CLIs and choose the cwd
deliberately. The permission and workspace fields below make that boundary
explicit in config, but the current one-shot runtime still starts a native
terminal process. The one-shot backend now enforces `shared`, `worktree`, and
`patch_only` workspace modes; `read_only` is accepted as a declaration but the
runtime reports a capability gap until a platform sandbox is wired in.
Workspace isolation reduces accidental repo collisions, but it is not a
replacement for the native terminal permission boundary by itself.

The `terminal` branch contains the runtime discriminator plus execution fields:

| Field                    | Purpose                                      |
|--------------------------|----------------------------------------------|
| `runtime`                | Terminal runtime. Current values: `codex`, `agy` or `claude` |
| `enabled`                | Must be `true` for terminal agents |
| `mode`                   | Runtime mode: `app_server` (Codex), `agy_stream`, `claude_stream`, `one_shot`, `managed_pty`, or `interactive_launch` |
| `session_scope`          | Whether terminal state is scoped per turn, per session, per agent, or manually |
| `io_protocol`            | How output is interpreted: plain text, JSONL, profile parser, or sentinel |
| `health_check_command` / `health_check_args` | Optional command/args used only by `agent.terminal.health` |
| `terminal_execution`     | Permission boundary declaration for the command: `native_terminal`, `managed_workspace`, or `disabled` |
| `savfox_approval_bridge` | Whether Savfox should bridge vendor CLI approvals: `disabled`, `prompt`, or `required` |
| `workspace`              | Workspace declaration with `mode`, `base`, and `cleanup_policy` |
| `command`, `args`, `stdin`, `cwd`, `env`, `timeout_secs` | Native CLI invocation settings |

When these fields are omitted, the runtime treats the agent as
`runtime = "codex"`, `mode = "one_shot"`, `session_scope = "per_session"`,
`io_protocol = "plain_text"`, `terminal_execution = "native_terminal"`,
`savfox_approval_bridge = "disabled"`, and `workspace.mode = "shared"`.
`workspace.base` is optional and defaults to the resolved terminal cwd; the
default `workspace.cleanup_policy` is `per_session`. Old top-level
`terminal_delegate` configs are no longer part of the supported agent shape.

The `workspace` block is:

| Field            | Values / meaning |
|------------------|------------------|
| `mode`           | `shared` uses the configured cwd directly; `worktree` creates a detached git worktree per terminal session; `patch_only` runs in an isolated worktree and writes `workspace.patch` plus `workspace-diff-summary.txt` under `log_dir`; `read_only` currently returns a clear unsupported-capability error |
| `base`           | Optional base path or template used when a managed workspace is created |
| `cleanup_policy` | `per_session`/`manual` preserve the isolated workspace; `per_turn`/`delete_on_success` removes it after a successful run; `delete_always` also removes it after failures |

For `worktree` and `patch_only`, recovery starts from `metadata.json`: inspect
`workspace_path`, `workspace_cleanup_status`, `workspace_patch_path`, and
`workspace_diff_summary_path`. If cleanup fails, remove the detached worktree
manually with `git worktree remove --force <workspace_path>` from the recorded
`workspace_base` git root. If `patch_only` generated a patch, review
`workspace-diff-summary.txt` before applying `workspace.patch` to the main
working tree.

`savfox_approval_bridge = "disabled"` means the vendor CLI keeps its own
approval prompts and Savfox does not inspect each tool/file/network action
inside that CLI. `prompt` and `required` are forward-compatible declarations for
future bridge implementations; do not rely on them as a sandbox until the
runtime explicitly reports bridge support. Likewise, `terminal_execution` is a
policy declaration in this runtime slice; switch the agent back to
`kind = "native"` instead of treating terminal execution as a secondary toggle.

For each terminal invocation, Savfox creates a session-scoped directory under
`{savfox_home}/terminal-agents/<agent_id>/sessions/<session_id>/` with `home`,
`workspace`, `logs`, and `metadata.json` entries. Terminal command templates can
reference these values with:

| Template              | Value                                  |
|-----------------------|----------------------------------------|
| `{{session_id}}`      | The Savfox session id for this agent turn |
| `{{agent_home}}`      | Isolated home/config directory for the terminal agent |
| `{{workspace_dir}}`   | Session workspace directory reserved for terminal runtime use |
| `{{log_dir}}`         | Directory where terminal stdout/stderr logs are written |
| `{{conversation_context}}` | Recent user/assistant turns from the current Savfox session |
| `{{attachment_manifest}}` | Current-turn attachment manifest with filename, MIME type, size, and local path |
| `{{terminal_input_json}}` | Structured input JSON with session, agent, current request, history, and attachments |

`{{prompt}}` now renders as a complete terminal input package containing the
system prompt, session identifiers, recent conversation, current user request,
attachment manifest, and structured JSON. Use `{{user_prompt}}` when a command
needs only the raw user text. Image attachments sent from the Sessions UI are
written under `logs/attachments/`, and their local file paths are exposed to
Codex, Antigravity CLI or Claude through the attachment manifest. Large base64
image payloads are not inserted directly into shell arguments.

`metadata.json` records the terminal profile, mode, session scope, I/O protocol,
resolved paths, command, cwd, workspace mode/base/path, cleanup status, patch
path, diff summary path, process id, status, start/completion timestamps, exit
code, errors, and the Savfox rollout path when one is persisted. Session ids
passed into the terminal runtime must be UUID v7 values.

During WS-RPC session turns, terminal agents emit the same user-facing stream
topics as model agents plus terminal-specific markers: `started`, `delta`,
`log`, `status`, `message`, `completed`, and `error`. While a one-shot process
is running, stdout/stderr are broadcast as they are read: stdout deltas are
assistant text stream chunks and stderr deltas are terminal logs. The complete
payload still carries the parsed terminal event list so clients can build a
more detailed timeline. The Sessions UI updates the current terminal-agent
reply from live stdout deltas and reconciles with the final parsed response on
completion.

For output parsing, `io_protocol = "plain_text"` treats stdout as the reply and
stderr as logs. `io_protocol = "jsonl"` accepts line-delimited events with
`event`/`type`/`kind` values such as `message`, `status`, `log`, `error`, and
`completed`; unknown JSONL lines are preserved as raw stdout logs.
`io_protocol = "sentinel"` recognizes lines such as `::savfox-message ...`,
`::savfox-status ...`, `::savfox-error ...`, and `::savfox-complete`.
`io_protocol = "profile"` currently falls back to the plain-text parser unless
a later profile implementation supplies a more specific parser.

Administrators can run `agent.terminal.health` to check whether the configured CLI is
available, whether its version command works, and whether the current cwd and
terminal runtime root are usable. Agent configs can override the health probe
with `health_check_command` and `health_check_args`; explicit RPC parameters
still take precedence. `agent.terminal.metrics` returns runtime counters such as
spawn count, duration, timeout count, and exit-reason totals.
`agent.terminal.cleanup` removes terminal session directories under
`{savfox_home}/terminal-agents` and supports `dry_run` for inspection. The
Agents UI exposes health checks next to the interactive launch action. The
create/edit UI exposes the agent type first, then either native provider/model
fields or Codex/Antigravity/Claude terminal runtime settings.

Managed PTY sessions are available through WS-RPC for clients that need a
long-lived terminal process: `agent.terminal.pty.start`, `write`, `read`,
`resize`, `close`, `list`, and `close_idle`. Start accepts an explicit command
or resolves the configured `terminal.interactive_command` / `command`;
write supports text, line, newline, interrupt, control sequence, and manual
completion messages; read can return the transcript since a sequence number or
wait for text with a timeout. Mutating PTY methods require Admin scope, while
`read` and `list` require Read scope.

The session Options panel shows terminal controls only after a session exists
and its agent has `managed_pty` mode or an explicit `interactive_command`.
Opening the panel checks for an existing process without starting one. Start
the terminal explicitly, then send input to that configured process, inspect
the incrementally updated text transcript, interrupt it, or close it. Closing
the options panel stops output polling and leaves the process running. Native
agents and protocol adapters without an interactive command show an explanation
instead of a command input.

Reasoning display has three labeled choices: Hidden, After reply, and Live.
This controls returned reasoning in the conversation; the composer separately
sets reasoning effort. Session context queries display their own results.
Arkret checkpoint publishing is available only on task-delivery-bound sessions:
write a public summary, inspect the rendered preview, then confirm publication.
Editing the summary invalidates its preview, and publishing requires a fresh
preview before another publication.

### Antigravity CLI and protocol sessions

Install Google Antigravity CLI (tested with 1.6.7), sign in, and select Antigravity CLI as the terminal runtime. An absolute executable path is supported. Administrators can use Check executable to inspect the gateway executable, version and working directory.

```json
{"kind":"terminal","terminal":{"enabled":true,"runtime":"agy","mode":"agy_stream","command":"agy","session_scope":"per_session","workspace":{"mode":"shared","cleanup_policy":"per_session"}}}
```

Each turn starts a separate process, sends the prompt on stdin and reads stream-json. Leave args and stdin unset. The adapter owns the conversation ID and disables slash command expansion. CLI permission settings apply. Savfox never automatically grants a tool request. For authentication errors run `agy login` under the gateway account.

Codex app_server and agy_stream support per_turn and per_session. The latter retains bindings by agent and session and requires retained directories. Failed resumes never silently switch threads. Administrators can restart a CLI conversation in session options or call `agent.terminal.cleanup` with `agent`, `session_id` and `reset_binding` (codex or agy). This clears only the local binding. Vendor threads and Savfox history remain intact. The next turn includes recent Savfox context. Create a new Savfox session for a blank context.

The Codex preset uses `app_server` mode and runs `codex app-server --listen
stdio://`. Install Codex and authenticate it before using this runtime. The
gateway performs the initialization handshake, starts a thread, streams agent
messages, and checks the final turn status. It saves the Codex thread ID in the
terminal session directory and resumes it on subsequent messages. `per_turn`
starts a fresh thread each time. The child process is stopped after each turn
or timeout; Codex retains the conversation history. Resumed turns send only the
new prompt and attachment manifest, rather than replaying Savfox history.
The gateway requires a turn ID in the start response. It buffers early output
within the configured limit and ignores notifications tagged with another turn.
Older notifications without turn IDs remain supported.

Codex uses its own authentication, model, sandbox, and approval configuration.
Use app-server CLI configuration arguments to override these settings. The default
`savfox_approval_bridge = "disabled"` declines requests. Set `prompt` to forward
eligible command and file requests to an authorized client of the same owner,
or `required` to also require that client before launching. Only single-use
approval is supported. Disconnect, expiry (60 seconds) and cancellation deny
pending requests. Additional permissions and network grants remain disabled.
Unsupported server requests produce an explicit error.

Codex and agy use owner-scoped `chat.send`, `chat.abort` and `chat.run.get`.
On reconnect, query the original request ID without resending the prompt.
Codex attempts `turn/interrupt` before terminating. Terminal events report
tool status, available change counts and per-turn token totals. The snapshot
retains the latest usage and summaries without raw tool arguments or diffs.

`stdin` must be unset and `io_protocol` is ignored in this mode. To migrate an existing
Codex agent, change both `mode` and `args` as shown below. Existing `one_shot`
agents with `exec` arguments continue using the legacy path.

Example Codex app-server terminal agent:

```json
{
  "kind": "terminal",
  "terminal": {
    "runtime": "codex",
    "enabled": true,
    "mode": "app_server",
    "session_scope": "per_session",
    "io_protocol": "plain_text",
    "terminal_execution": "native_terminal",
    "savfox_approval_bridge": "disabled",
    "workspace": {
      "mode": "shared",
      "cleanup_policy": "per_session"
    },
    "command": "codex",
    "args": ["app-server", "--listen", "stdio://"],
    "interactive_command": "codex"
  }
}
```

Example Claude one-shot terminal agent:

```json
{
  "kind": "terminal",
  "terminal": {
    "runtime": "claude",
    "enabled": true,
    "mode": "one_shot",
    "session_scope": "per_session",
    "io_protocol": "plain_text",
    "terminal_execution": "native_terminal",
    "savfox_approval_bridge": "disabled",
    "workspace": {
      "mode": "shared",
      "cleanup_policy": "per_session"
    },
    "command": "claude",
    "args": ["-p", "{{prompt}}"],
    "interactive_command": "claude"
  }
}
```

These paths establish the context boundary used by one-shot and managed PTY
terminal sessions while preserving the current one-shot command behavior.

### Managed PTY platform status

Managed PTY uses the shared native terminal backend and a gateway-owned session
registry. Both managed chat and public WS-RPC use the same processes. The web
chat displays a terminal transcript; it is not a full terminal screen emulator.

| Platform | Current backend | Status |
|----------|-----------------|--------|
| Windows  | Shared ConPTY runtime | Native input/output, resize and process lifecycle |
| macOS    | Shared Unix PTY runtime | Native backend wired; verify on macOS before release |
| Linux    | Shared Unix PTY runtime | Native backend wired; verify on Linux before release |

Native PTY support does not imply a Codex/Claude semantic adapter or an approval
bridge. Use explicit turn completion and direct terminal input for interactive
prompts; vendor-specific automatic state detection is not implemented.

## Gateway agent management

### REST API

| Endpoint                         | Method | Description              |
|----------------------------------|--------|--------------------------|
| `/api/agents`                    | GET    | List configured agents   |
| `/api/agents`                    | POST   | Create a new agent       |
| `/api/agents/<agent_id>`         | GET    | Get agent details        |
| `/api/agents/<agent_id>`         | POST   | Update agent config      |
| `/api/agents/<agent_id>`         | DELETE | Delete an agent          |

### WS-RPC methods

| Method             | Scope | Description                          |
|--------------------|-------|--------------------------------------|
| `agents.list`      | Read  | List all agents                      |
| `agents.create`    | Write | Create a new agent definition        |
| `agents.update`    | Write | Update agent configuration           |
| `agents.delete`    | Write | Delete an agent                      |
| `agents.files.list`| Read  | List agent memory files              |
| `agents.files.get` | Read  | Read an agent file                   |
| `agents.files.set` | Write | Write an agent file                  |
| `agent.terminal.health` | Read | Check terminal delegate command health |
| `agent.terminal.metrics` | Read | Inspect terminal runtime metrics |
| `agent.terminal.cleanup` | Admin | Clean terminal session directories |
| `agent.terminal.launch` | Admin | Open an interactive local terminal |
| `agent.terminal.pty.start` | Admin | Start or attach a managed PTY session |
| `agent.terminal.pty.write` | Admin | Write input/control messages to managed PTY |
| `agent.terminal.pty.read` | Read | Read managed PTY transcript entries |
| `agent.terminal.pty.resize` | Admin | Resize managed PTY session metadata/backend |
| `agent.terminal.pty.close` | Admin | Close a managed PTY session |
| `agent.terminal.pty.list` | Read | List managed PTY session metadata |
| `agent.terminal.pty.close_idle` | Admin | Close idle managed PTY sessions |

## Workspace isolation

Each agent thread operates with its own configuration context. Isolation is
enforced through:

1. **Sandbox policies** -- Each thread inherits or overrides the sandbox
   policy. Roles like `Explorer` can enforce read-only access.
2. **Separate config** -- `AgentRole::apply_to_config()` produces a modified
   `Config` for the child thread, so model, instructions, and sandbox settings
   are independent.
3. **Thread-level state** -- Each thread maintains its own message history,
   rollout file, and event stream.

## Routing

When a chat message arrives through a channel (Discord, Telegram, etc.), the
gateway routes it to the appropriate agent thread using session keys:

1. A session key is built from the agent ID, channel, group, and peer.
2. The `SessionStore` resolves the key to a session entry.
3. If a thread exists for the session, the message is routed there.
4. Otherwise, a new thread is spawned with the configured agent role.

The `DmScope` enum controls how direct-message sessions are keyed:

| DmScope          | Key pattern                          |
|------------------|--------------------------------------|
| `Main`           | `agent:{id}:main`                    |
| `PerPeer`        | `agent:{id}:peer:{peer_id}`          |
| `PerChannelPeer` | `agent:{id}:{channel}:peer:{peer_id}`|

Group sessions always include the group ID: `agent:{id}:{channel}:group:{gid}`.
