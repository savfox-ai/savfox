# Interactive Mode

When you run `savfox` without a subcommand, it launches a ratatui-based terminal user interface for interactive sessions with the AI agent.

## Launching

```bash
savfox                    # start a new session
savfox resume             # pick a previous session to resume
savfox resume --last      # resume the most recent session
savfox fork               # fork from a previous session
```

## Interface Overview

The TUI provides:

- **Chat composer** — Type messages and send them to the agent
- **Markdown rendering** — Agent responses are rendered with syntax highlighting
- **Diff display** — Use `/diff` to view staged and unstaged changes across the session’s Git repository. Untracked files appear under unstaged changes
- **Approval modals** — Accept or reject commands and file edits
- **Status indicators** — Loading animations and progress feedback

In WSL, use the image-paste shortcut shown in the shortcut guide. VS Code uses `Alt+V`; Windows Terminal uses `Ctrl+Alt+V`. Savfox can read an image through Windows PowerShell even when WSL does not import the Windows PATH.

When a message is queued during a turn, Savfox copies its local images into the Savfox home directory. Moving or editing the originals leaves the queued message intact. Discarding an unsent draft releases its copies. Sent images remain available to session history.

Set `tui.max_conversation_width = 96` to wrap the conversation, transcript, and prompt at 96 columns. The setting accepts 20–65,535 columns. A narrower terminal uses its available width. Omit the setting to use the full terminal width.

Searchable lists such as the model, branch, and commit pickers accept pasted text at the cursor. Use Left and Right to edit the query, Up and Down to select a result, Enter to accept, and Esc to close.

## Session Management

### Resume

Continue a previous conversation where you left off:

```bash
savfox resume             # shows an interactive session picker
savfox resume --last      # resume the most recent session
savfox resume <SESSION_ID>
```

### Fork

Branch from a previous session to explore alternative approaches:

```bash
savfox fork               # shows a session picker, then forks
```

### Archive

Sessions are stored locally and can be archived or listed through the TUI.

## Approval Workflow

When the agent wants to execute a command or modify a file, Savfox presents an approval modal:

- **Command execution** — Review the command before it runs
- **File changes** — Review the diff before it's applied

You can approve or decline each action. The approval policy can be configured globally:

```bash
savfox --ask-for-approval unless-trusted   # default: ask unless command is trusted
savfox --ask-for-approval never            # never prompt; boundary requests are denied
savfox --ask-for-approval on-failure       # only ask when something fails
```

## Model and Personality Selection

From the TUI, you can:

- Switch between available LLM models
- Select different agent personalities / collaboration modes
- Configure via overlays accessible from the interface

Or set the model from the command line:

```bash
savfox -m gpt-4o
savfox --oss           # use local models (Ollama, LM Studio)
```

## Slash Commands

The interactive mode supports slash commands for quick actions. Type `/` in the chat composer to see available commands.

## Keyboard Shortcuts

The TUI uses standard terminal keybindings. Navigation and input follow typical terminal conventions.

On Unix terminals with enhanced keyboard input and default-color reporting, returning from the external editor refreshes the conversation colors. If the terminal does not reply in time, Savfox keeps its last known colors.

On Windows terminals that report support for bracketed paste and Win32 keys, a multiline paste stays together and Shift+Enter inserts a newline. If a paste is incomplete when you open the external editor, finish the paste and open the editor again.

## Tips

- Use `Ctrl+C` to interrupt a running agent turn
- Sessions persist automatically — you can always resume later
- Attach images to your message with `-i`:
  ```bash
  savfox -i screenshot.png
  ```

## Shell command cancellation

Interrupting a user shell command requests process-tree cleanup inside the executor before cancellation completes. Unix uses the command process group; Windows invokes the system `taskkill` utility asynchronously with a ten-second deadline for the root PID and descendants, with direct-child termination as a fallback. Cleanup permission failures are reported. Commands that deliberately detach can require separate cleanup. If a background process keeps output pipes open, the executor bounds draining to two seconds and retains the output already collected with an incomplete-output marker.

## Command output

Transcript lines preserve ANSI colors and emphasis from command output. Tabs expand to four spaces. If a line cannot be parsed, the transcript displays an escaped representation.
