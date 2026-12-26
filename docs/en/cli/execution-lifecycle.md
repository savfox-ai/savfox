# Execution cancellation and session recovery

`savfox exec` exits with status `130` when Ctrl+C cancels execution, including before initial submission or after core becomes idle. It waits for primary and sub-agent session cleanup, including their running subprocesses. With `--json` and a [responsive output pipe](exec.md), cancellation produces one `turn.failed` terminal with `error.message` set to `Turn interrupted`; if a terminal was already delivered before the signal, it is preserved without appending another. A sub-agent being interrupted does not end the primary session.

Exec and the TUI subscribe before listing agent sessions. If notifications fall behind, each consumer drains its unclaimed agents, including those that finished while waiting. Ordinary started and resumed sessions keep their own readers.

Core combines adjacent compatible streaming deltas up to 16 KiB. Each session buffers up to 256 deltas or 1 MiB of delta payload, whichever comes first. One larger frame can enter an empty delta queue. Approvals, final results and other non-stream events bypass this budget. Exec forwards up to 64 events at a time to its output loop. On cancellation, the writer gets up to 250 ms to drain queued output and the final JSONL record. A pipe that stays blocked can prevent delivery.

`savfox exec resume <SESSION_ID_OR_NAME> <PROMPT>` resumes an existing recorded session. A missing ID or name is an error. `resume --last <PROMPT>` fails when no session matches the current directory and provider filters; `--all` disables the directory filter. History lookup failures are propagated. These failures do not create a new session. To begin a new conversation, use `savfox exec <PROMPT>`.

The app-server `turn/interrupt` request uses `sessionId` and `turnId`. It cancels only that active turn. The `{}` response acknowledges cancellation cleanup, and `turn/completed` reports `status: "interrupted"`. If the turn is already complete, absent, or replaced, the server returns an invalid-request error (`-32600`) promptly and preserves the current turn. Clients must handle this normal completion/cancellation race.

The app server associates errors and in-progress file changes with the originating turn, including when a previous turn completes late. When the gateway resumes an external Codex thread, it checks the returned thread ID before saving the binding or sending input.

## Interrupted input

If a turn is interrupted during preparation or before it consumes a follow-up message, accepted user messages stay in conversation history. Temporary context queued by tools is discarded. Restoring history does not automatically execute the interrupted request.
