# Cron Service

The gateway includes a built-in cron service for scheduling recurring tasks.

## Scheduling and preview

A committed change wakes the scheduler immediately. Up to four scheduled jobs can run concurrently. Before dispatch, the gateway checks that the job still exists, is enabled, is due and has the same definition. A manual run shares the per-job exclusion guard. Stopping the scheduler cancels pending work but cannot undo external effects.

The experimental Core tool `cron` only previews a schedule. Pass `{"schedule":"0 0 9 * * *"}` to see up to five UTC times. The tool rejects mutation fields and command strings. Use gateway RPC or the CLI to manage jobs.

## Persistence failures

The gateway commits changes to `cron/jobs.json` before acknowledging an add, update or removal. A storage failure returns HTTP 500 or a JSON-RPC internal error and keeps the previous snapshot. A missing file starts an empty store. If an existing file cannot be read or parsed, gateway startup fails. Restore or repair that file before restarting.

A manual run can report a storage error after the payload has already run. Check the run history and external effects before retrying.

## Schedule Types

### At (one-time)
Run once at a specific time:
```json
{"kind": "at", "at_ms": 1893456000000}
```

### Every (interval)
Run at fixed intervals:
```json
{"kind": "every", "interval_secs": 3600}
```

### Cron (expression)
Standard cron expressions:
```json
{"kind": "cron", "expression": "0 0 */6 * * *"}
```

Cron format: `second minute hour day-of-month month day-of-week`

## Payload Types

### System Event
Trigger an internal system event:
```json
{"type": "system_event", "text": "health_check"}
```

### Agent Turn
Start an agent conversation turn:
```json
{"type": "agent_turn", "message": "Check all service endpoints and report status"}
```

## Management via WS-RPC

### Create a cron job
```json
{"method": "cron.add", "params": {"name": "hourly-check", "schedule": {"kind": "every", "interval_secs": 3600}, "payload": {"type": "agent_turn", "message": "Check status"}}, "id": 1}
```

### List jobs
```json
{"method": "cron.list", "params": {}, "id": 2}
```

### Delete a job
```json
{"method": "cron.remove", "params": {"id": "job-id"}, "id": 3}
```

### Manually run a job
```json
{"method": "cron.run", "params": {"id": "job-id"}, "id": 4}
```

## Error Handling

Failed cron runs use exponential backoff:
- First retry: 60 seconds
- Second retry: 300 seconds
- Maximum backoff: 3600 seconds (1 hour)

Run history is stored in JSONL format at `{savfox_home}/cron/runs/{job_id}.jsonl`.

## CLI Management

```bash
savfox cron list
savfox cron add daily "0 0 9 * * *" --enabled --payload-type agentTurn --message "Good morning"
savfox cron remove <job-id>
```

## Failure isolation and previews

Payload panics are recorded as failed runs and use the normal error backoff. The scheduler releases the job's running marker and continues processing later jobs. Run previews retain at most 200 bytes of complete UTF-8 characters before the ellipsis, including Chinese text and emoji.
