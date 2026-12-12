# Serve control protocol

`cake serve` is a long-lived owner for one session. It accepts prompts, runs one task at a time, and returns to idle instead of exiting. The first protocol version is text-only newline-delimited JSON (NDJSON) over stdio.

```bash
cake serve --session new --stdio
cake serve --session 550e8400-e29b-41d4-a716-446655440000 --stdio
```

The command requires `--stdio`; no other transport exists in v1. Start a fresh conversation with `--session new`. Resume an existing session by UUID. One process owns one session and its exclusive append lock for its entire lifetime, so `cake --resume <UUID>` and `cake sessions checkpoint <UUID>` fail while the owner runs. `cake replay <UUID>` remains read-only and available.

Startup inputs are fixed for the owner's lifetime: the working directory, environment, model, profile, `--output-schema`, directory grants, tool and skill selection, MCP configuration, and hooks. The startup flags shared with one-shot runs are accepted before `serve`; `--session`, `--stdio`, `--no-tools`, `--no-skills`, `--output-schema`, and `--add-dir` are also accepted on the subcommand. Restart the owner to change any fixed input. There is no approval protocol and no in-process session reset.

## Transport

stdout carries exactly one JSON object per line: serve control frames and the same task-scoped stream-json records a one-shot run emits. stderr carries diagnostics. Control frames are wire-only and are never written to the session file. Consumers must process records by `type`, preserve order, tolerate unknown optional fields and unknown frame types, and use prompt and task IDs for correlation.

The [cake-serve/1 schema](schemas/cake-serve-1.schema.json) validates every control frame in both directions. Task records emitted between `task_start` and `task_complete` follow the stream-json contract and are versioned there, not by this schema. The empty-prompt rejection below is intentionally invalid and is not a valid client frame.

## Startup

The owner emits one `ready` frame after it has resolved configuration, loaded tools, MCP servers, skills, and hooks, and acquired the session lock.

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":false,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled"]}
```

- `session_id` is the session the owner will write.
- `resumed` is true for `--session <UUID>` and false for `--session new`.
- `cwd` is the session's working directory, not necessarily the process's original directory.
- `features` lists additive capabilities. A client must ignore features it does not know and must not send a frame that needs a feature the owner omits.

After `ready`, the owner is idle. It does not emit an initial `idle` frame.

## Client frames

### `prompt`

```json
{"type":"prompt","id":"p1","content":"Explain the failing test."}
```

`id` is required, unique among outstanding prompts, and at most 128 bytes. `content` is required, non-empty, and at most 10 MiB. Each valid prompt receives `prompt_accepted` with the same `id`, followed by `queued` when it cannot start immediately. An invalid prompt is rejected with a nonfatal `serve_error`; it is not accepted and has no outcome.

### `interrupt`

```json
{"type":"interrupt","keep_queue":false}
```

`interrupt` cancels the active task and returns the owner to idle. It clears queued prompts unless `keep_queue` is true. The owner remains usable.

### `shutdown`

```json
{"type":"shutdown"}
```

`shutdown` cancels active work and exits cleanly. End of stdin is equivalent to `shutdown`; in a terminal, Ctrl-D sends EOF. Ctrl-C sends SIGINT: active work is interrupted with an interrupted `task_complete`, and the process exits `130`.

Unknown or malformed frames are nonfatal. The owner reports `serve_error` with `fatal: false` and keeps the connection open.

## Server frames

### `prompt_accepted`

```json
{"type":"prompt_accepted","id":"p1"}
```

Every accepted prompt gets exactly one outcome on a healthy connection:

- `task_start` followed by one `task_complete` when the task starts, or
- one `prompt_cancelled` when the prompt is discarded before `task_start`.

A broken transport leaves any outstanding outcome unknown. The owner never silently replays a prompt.

### `queued`

```json
{"type":"queued","id":"p2","position":1,"queue_depth":1}
```

`position` is 1-based. The queue is FIFO and bounded to 32 prompts and 10 MiB of content. A prompt that would exceed either bound is rejected with a nonfatal `serve_error` whose `code` is `queue_full`; it is not accepted. A duplicate outstanding ID is rejected with `duplicate_prompt_id`.

### `idle`

```json
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
```

`idle` closes every task boundary and follows `task_complete` (and any queue cancellations for that boundary). `outcome` is `success`, `error`, or `interrupted`. `last_task_id` is absent when no task has started.

### `prompt_cancelled`

```json
{"type":"prompt_cancelled","id":"p2","reason":"interrupted"}
```

The reason is a human-readable string. The current set is `interrupted`, `shutdown`, `eof`, and `setup_failed`; clients should tolerate additions.

### `serve_error`

```json
{"type":"serve_error","code":"queue_full","message":"the prompt queue is full","fatal":false,"prompt_id":"p3"}
```

`code` is a stable machine-readable string. Current codes are `invalid_json`, `invalid_frame`, `invalid_prompt`, `unsupported_frame`, `duplicate_prompt_id`, `queue_full`, `task_setup_failed`, `input_failed`, and `fatal`. `prompt_id` and `request_type` are optional. A nonfatal error never ends the owner. A fatal error is followed by process exit; startup failures are reported this way when stdout is still writable.

## Task records

Between `task_start` and `task_complete`, the owner emits the existing stream-json task records: messages, message deltas, tool calls and outputs, hook events, usage records, and compaction lifecycle records. See [Integrations](integrations.md#stream-json). Serve adds one optional field:

- `task_start.prompt_id` names the control frame that started the task. It is absent in one-shot runs.

`task_start.task_id` and `task_complete.task_id` match for one task and change between tasks. `prompt_accepted.id` correlates the control frame; `task_start` correlates the task. `task_complete` remains the outcome channel for provider, tool, limit, and output-schema failures. A recoverable task failure returns the owner to idle; it does not exit.

## Lifecycle

- `SessionStart` runs once, on the first prompt, with the existing `source`.
- `UserPromptSubmit` and `Stop` run for every task. The `Stop` follow-up cap of one turn per task still applies.
- `SessionEnd` runs once at process exit after the last `task_complete` and queue cancellation. Its reason is `success` for `shutdown` or EOF, `interrupted` for SIGINT or SIGTERM, and `error` for a fatal failure. The `SessionStart` and `SessionEnd` payloads carry the first and last task IDs respectively; treat them as process-scoped events, not task boundaries. A process that never started a task does not run `SessionStart` or `SessionEnd`.
- Task IDs, hook payload task IDs, telemetry invocation IDs, task counters, permission denials, and request captures reset per task. History, activated skills, MCP connections, the prompt prefix, and the last context measurement are session-scoped and persist across tasks.
- Tools and MCP connections are built once per owner. A configured server performs one handshake for the process, not one per task.
- Hooks are loaded once. A changed hook file requires a restart.

## Interrupt, shutdown, and failure ordering

A normal task emits `task_complete` then `idle`.

An `interrupt` emits the active task's interrupted `task_complete`, then a `prompt_cancelled` for every queued prompt it clears, then `idle`. With `keep_queue: true` it emits no queue cancellations and starts the next queued prompt after `idle`.

A `shutdown` frame or EOF with active work emits an interrupted `task_complete`, then `prompt_cancelled` for queued prompts, then `idle`, then any `SessionEnd` hook records, then exits `0`. A signal takes the same path with `SessionEnd(interrupted)` and exits `130`. A fatal failure emits a fatal `serve_error`, attempts `SessionEnd(error)`, and exits nonzero.

The process exit is the lock-release boundary. A crashed owner releases the lock with the process; the session remains resumable.

## Examples

Startup and one task:

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":false,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled"]}
{"type":"prompt","id":"p1","content":"Summarize the build failure."}
{"type":"prompt_accepted","id":"p1"}
{"type":"task_start","session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","prompt_id":"p1","timestamp":"2026-12-12T12:00:00Z"}
{"type":"message","role":"assistant","content":"The build fails in the parser test."}
{"type":"task_complete","subtype":"success","duration_ms":1200,"turn_count":1,"tool_call_count":0,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120}}
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
```

Queueing while a task runs:

```json
{"type":"prompt","id":"p2","content":"Then explain the fix."}
{"type":"prompt_accepted","id":"p2"}
{"type":"queued","id":"p2","position":1,"queue_depth":1}
{"type":"prompt","id":"p3","content":"And the tradeoffs."}
{"type":"prompt_accepted","id":"p3"}
{"type":"queued","id":"p3","position":2,"queue_depth":2}
```

Interrupt and queue cancellation:

```json
{"type":"interrupt"}
{"type":"task_complete","subtype":"interrupted","is_error":true,"duration_ms":800,"turn_count":0,"tool_call_count":0,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}}
{"type":"prompt_cancelled","id":"p2","reason":"interrupted"}
{"type":"prompt_cancelled","id":"p3","reason":"interrupted"}
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"interrupted"}
```

Rejection:

```json
{"type":"prompt","id":"p4","content":""}
{"type":"serve_error","code":"invalid_prompt","message":"prompt content must not be empty","fatal":false}
```

Shutdown:

```json
{"type":"shutdown"}
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
```

Resume:

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":true,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled"]}
```

Fatal failure:

```json
{"type":"serve_error","code":"fatal","message":"session writer is permanently failed","fatal":true,"prompt_id":"p5"}
```

## Fresh-session clients

To start a new conversation, retire the current owner and launch a new `cake serve --session new --stdio`. Use `ready.session_id` as the new ID. The old session remains resumable by its UUID; the old owner's queued prompts and conversation never carry over. There is no in-process reset, attach, or event subscription in v1.

## Exit codes

- `0`: `shutdown`, EOF, or a closed stdout consumer.
- `130`: SIGINT or SIGTERM graceful interruption.
- Nonzero: fatal setup, writer, input, or output failure. The exit class follows the normal [exit codes](integrations.md#exit-codes).

## Compatibility

One-shot invocations keep their text, JSON, and stream-json behavior. Serve forces NDJSON regardless of `--output-format`; control frames never enter the session file. `task_start.prompt_id` is additive and absent in one-shot runs. The stream-json record vocabulary is versioned independently from this control protocol; see [Integrations](integrations.md#stream-json) and issue #197 for the public stream schema.

## See also

- [Architecture](../ARCHITECTURE.md) for the one-owner lifecycle and boundaries.
- [Integrations](integrations.md) for stream-json records, hooks, sessions, and exit codes.
- [Security](security.md) for sandbox, gate, and trust guarantees. Serve adds no approval channel and does not relax any boundary.
- `cake serve --help` for the current startup flags.
