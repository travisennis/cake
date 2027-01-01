# Serve control protocol

`cake serve` is a long-lived owner for one session. It accepts prompts, runs one task at a time, and returns to idle instead of exiting. The first protocol version is newline-delimited JSON (NDJSON) over stdio. Prompts are text by default; a vision-capable model also accepts optional image attachments.

```bash
cake serve --session new --stdio
cake serve --session 550e8400-e29b-41d4-a716-446655440000 --stdio
```

The command requires `--stdio`; no other transport exists in v1. Start a fresh conversation with `--session new`. Resume an existing session by UUID. One process owns one session and its exclusive append lock for its entire lifetime, so `cake --resume <UUID>` fails while the owner runs. `cake replay <UUID>` remains read-only and available.

Startup inputs are fixed for the owner's lifetime: the working directory, environment, model, profile, `--output-schema`, directory grants, tool and skill selection, MCP configuration, and hooks. The startup flags shared with one-shot runs are accepted before `serve`; `--session`, `--stdio`, `--no-tools`, `--no-skills`, `--output-schema`, and `--add-dir` are also accepted on the subcommand. Restart the owner to change any fixed input. An explicit `mcp_reconnect` is the narrow exception: it retries one known failed visible enabled server with the preserved startup definition, not a re-read of configuration or the environment. There is no approval protocol and no in-process session reset.

## Transport

stdout carries exactly one JSON object per line: serve control frames and the same task-scoped stream-json records a one-shot run emits. stderr carries diagnostics. Control frames are wire-only and are never written to the session file. Consumers must process records by `type`, preserve order, tolerate unknown optional fields and unknown frame types, and use prompt and task IDs for correlation. MCP status and reconnect frames are control frames like any other and may appear while a task is running, so dispatch every line by `type` rather than assuming only stream-json records occur between `task_start` and `task_complete`. Subagent lifecycle stream records follow the same rule: a child owned by the session may start inside a task, and its `subagent_finish` may also arrive while the owner is idle or during a later task, outside any task record sequence.

A single control frame is limited to 64 MiB (excluding its newline); a line that exceeds that ceiling is a fatal input error (`input_failed`). The owner also bounds raw stdin buffering. The frame being read, raw frames waiting to be parsed, and the raw frame currently being admitted share a 64 MiB raw-input budget and a limit of 64 live raw frames, plus the stdin reader's fixed-size read buffer. The budget is at least one maximum-size frame, so any valid frame can be read. When the byte budget or live-frame limit is full, the owner stops reading stdin and applies backpressure to the client's writes until it drains buffered input. Buffered raw frames are discarded when the owner shuts down or the transport closes.

The [cake-serve/1 schema](schemas/cake-serve-1.schema.json) defines the known control frames in both directions. Dispatch on `type` first and validate a known frame against its definition; ignore unknown frame types and optional fields so additive frames stay forward-compatible. Task records emitted between `task_start` and `task_complete` follow the [stream-json contract](integrations.md#stream-json) and its [schema](schemas/stream-json-1.schema.json); they are versioned there, not by this schema. The empty-prompt rejection below is intentionally invalid and is not a valid client frame.

## Startup

The owner emits one `ready` frame after it has resolved configuration, loaded tools, MCP servers, skills, and hooks, and acquired the session lock.

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":false,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled","mcp_reconnect","subagent_lifecycle"]}
```

- `session_id` is the session the owner will write.
- `resumed` is true for `--session <UUID>` and false for `--session new`.
- `cwd` is the session's working directory, not necessarily the process's original directory.
- `features` lists additive capabilities. A client must ignore features it does not know and must not send a frame that needs a feature the owner omits. Known features are `prompt_queue` (the owner accepts a prompt while another is outstanding and reports it with `queued`), `keep_queue` (`interrupt.keep_queue: true` preserves accepted queued prompts), `prompt_cancelled` (the owner reports `prompt_cancelled` for an accepted prompt that never starts, including `setup_failed`), `mcp_reconnect` (the owner accepts `mcp_reconnect` for one known failed visible enabled MCP server and always answers with one `mcp_reconnect_result`), `subagent_lifecycle` (the owner emits additive `subagent_start` and `subagent_finish` stream records for children owned by the session, including finishes while idle or during a later task), and `image_attachments` (present only when the selected model accepts image input; required to send `prompt.images`). The baseline `cake-serve/1` single-turn lifecycle ---
  `ready`, `prompt_accepted`, `task_start`, `task_complete`, `idle`, `serve_error`, `interrupt`, and `shutdown` --- does not require `prompt_queue`, `keep_queue`, or `prompt_cancelled` to connect; a client that does not queue prompts must not require those features to be present, but must still handle `prompt_cancelled` when the owner advertises it.

After `ready`, the owner publishes one `mcp_server_status` frame for each visible enabled MCP server, then is idle. Publishing status never starts a deferred server. The owner does not emit an initial `idle` frame.

## Client frames

### `prompt`

```json
{"type":"prompt","id":"p1","content":"Explain the failing test."}
```

`id` is required, unique among outstanding prompts, and at most 128 bytes. `content` is required, non-empty, and at most 10 MiB. A valid prompt receives `prompt_accepted` with the same `id`, followed by `queued` when it cannot start immediately. An invalid prompt is rejected with a nonfatal `serve_error`; it is not accepted and has no outcome. [Prompt admission](#prompt-admission) defines the reserved, accepted, queued, and terminal states, including cancellation before acceptance.

#### Image attachments

A prompt may also carry an optional `images` array. `content` remains required; the array adds images to the same user message.

```json
{"type":"prompt","id":"p2","content":"What is wrong in this screenshot?","images":[{"type":"path","path":"/work/shot.png"}]}
```

Each entry has a `type` and one source field:

- `path` reads an absolute file path under the session's existing read grants, credential policy, and regular-file checks. The source cap is the lower of `[limits].read_image_max_bytes` and 32 MiB.
- `base64` carries standard base64 image bytes in `data_base64`, with no `data:` URL prefix.
- `blob` names a lowercase 64-character SHA-256 `content_id` in this session's blob store.

Every entry may declare `media_type`. When present it must be `image/png`, `image/jpeg`, `image/gif`, or `image/webp` and must match the type detected from the bytes. The owner detects the type when it is absent. A prompt may carry at most the configured `[images].max_images` and at most 256 entries; at most 32 MiB of source image bytes are read across the prompt. Admission plans the projected request in source order: retained history (including the active task's images when one is running), any earlier queued prompts, then this prompt's images. The prompt is rejected if any of its own images would be omitted from the request; an image that is downscaled to fit is accepted. A prompt whose images fit on their own can therefore be rejected because retained history or earlier queued prompts already consume the count, byte, or pixel budget.

Queue admission uses the history snapshot taken when the active task started, so it cannot see tool images that the task adds later. When a queued prompt starts, the owner plans its images against the exact current projection before appending the prompt. If any of its images would be omitted, no request is sent: the prompt is recorded once as an audit-only `message` with `undelivered: true`, it never enters conversation history, and the task closes with an error `task_complete`; `task_start.prompt_id` identifies the prompt. Replay shows the audit record, while resume, later requests, checkpoints, and summaries ignore it. Request-side omission markers remain for history and tool images, not for an accepted serve attachment.

A text-only model does not advertise `image_attachments`, and a prompt that carries images is rejected with `invalid_image`. An accepted image becomes part of the user `message` record's `images` array, is externalized to the session blob store, and follows the same request budget and downscale path as a tool image. Non-image documents stay as explicit file references in `content` and are subject to the same read grants when the model opens them.

An invalid image is rejected before `prompt_accepted` with a nonfatal `serve_error` whose `code` is `invalid_image` and whose `prompt_id` names the frame. The prompt is not accepted and has no outcome.

### `interrupt`

```json
{"type":"interrupt","keep_queue":false}
```

`interrupt` cancels the active task and returns the owner to idle. It cancels every live subagent child owned by the session, waiting for each terminal `subagent_finish` record within a bounded drain window, then cancels the active task. It clears queued prompts unless `keep_queue` is true. Reserved admissions that were never accepted are always cancelled at the interrupt boundary; `keep_queue` applies only to already accepted queued prompts. The owner remains usable.

### `mcp_reconnect`

```json
{"type":"mcp_reconnect","server":"xapi"}
```

`server` names one configured server and must match an exact visible enabled server name of 1..=32 characters from `A-Za-z0-9_-`. The frame requires the `mcp_reconnect` feature and is valid only when the owner knows the server and its current state is `unavailable`. A server the owner does not track --- unknown, hidden, a deferred server skipped by tool selection, or skipped under the read-only policy --- is rejected with `unknown_mcp_server`; a tracked server whose state is not `unavailable` is rejected with `mcp_server_not_failed`; and a server already reconnecting is rejected with `mcp_reconnect_busy`. All rejections are nonfatal `serve_error` frames with `request_type: "mcp_reconnect"`.

An accepted request runs off the input loop with the server's preserved startup definition. At most one attempt per server runs at a time; attempts for different servers may run concurrently. Input remains responsive, and further requests for the same server while it runs receive `mcp_reconnect_busy` instead of queueing. The attempt uses the same probe (10 s), initialize (30 s), and per-request (`timeout_secs`) timeouts as startup. Shutdown, EOF, a signal, or a closed transport aborts in-flight attempts and stops their child processes.

Every accepted request receives exactly one terminal `mcp_reconnect_result` on a healthy connection, even when the failure is unchanged; there is no client handshake and no intermediate accepted frame. Reconnect never infers authentication, runs a login command, retries a turn, replays a tool call, rewrites the prompt, or automatically retries a failed server. Configuration, environment, trust, selection, sandbox, and working directory are the fixed startup values; restart the owner to change them. A successful reconnect updates tool inventory at the next safe turn boundary using the existing registration and refresh rules, so a subsequent provider request can use the restored tools without repeating earlier model work.

### `shutdown`

```json
{"type":"shutdown"}
```

`shutdown` cancels active work, live subagent children, reserved admissions, and queued prompts, and exits cleanly. End of stdin is equivalent to `shutdown`; in a terminal, Ctrl-D sends EOF. Ctrl-C sends SIGINT: active work is interrupted with an interrupted `task_complete`, and the process exits `130`.

Unknown or malformed frames are nonfatal. The owner reports `serve_error` with `fatal: false` and keeps the connection open.

## Server frames

### `prompt_accepted`

```json
{"type":"prompt_accepted","id":"p1"}
```

Every accepted prompt gets exactly one outcome on a healthy connection:

- `task_start` followed by one `task_complete` when the task starts, or
- one `prompt_cancelled` when the prompt is discarded before `task_start`.

A reserved admission cancelled before acceptance receives `prompt_cancelled` without a preceding `prompt_accepted`; that frame is terminal for the ID. A broken transport leaves any outstanding outcome unknown. The owner never silently replays a prompt.

### `queued`

```json
{"type":"queued","id":"p2","position":1,"queue_depth":1}
```

`position` is 1-based. The queue is FIFO and bounded to 32 prompts and 64 MiB of prompt text plus encoded image bytes. Pending admissions and accepted queued prompts share that 32-prompt and 64 MiB payload bound; a prompt that would exceed either bound is rejected with a nonfatal `serve_error` whose `code` is `queue_full` before acceptance, and capacity is committed in FIFO admission order. The owner may reject an admission with `queue_full` as soon as the failure is certain, before expensive image work. A duplicate outstanding ID (reserved, accepted, queued, or active) is rejected with `duplicate_prompt_id`.

### `idle`

```json
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
```

`idle` closes every task boundary and follows `task_complete` (and any queue cancellations for that boundary). `outcome` is `success`, `error`, or `interrupted`. `last_task_id` is absent when no task has started.

### `prompt_cancelled`

```json
{"type":"prompt_cancelled","id":"p2","reason":"interrupted"}
```

This is the terminal outcome for an accepted prompt that never starts, or for a reserved admission cancelled before acceptance. The reason is a human-readable string. The current set is `interrupted`, `shutdown`, `eof`, `setup_failed`, and `input_failed`; clients should tolerate additions.

### `mcp_server_status`

```json
{"type":"mcp_server_status","server":"xapi","state":"unavailable","reason":"initialize_timeout","hint":"Run xurl auth login"}
```

The owner emits one status frame after `ready` for every visible enabled server and again whenever the state, reason, or hint changes. Deferred servers are reported without starting them. Hidden servers, deferred servers skipped by tool selection, and all servers under the read-only sandbox policy have no status.

- `deferred`: configured but not started. A deferred server stays `deferred` until `ToolSearch` or a restored active tool starts it; a failed start reports `unavailable` and is eligible for `mcp_reconnect`.
- `ready`: connected with a usable tool catalog.
- `unavailable`: failed to connect, lost its connection, or failed a reconnect. `reason` is a stable safe code (`missing_executable`, `spawn_failed`, `initialize_timeout`, `initialize_failed`, `protocol_unsupported`, `protocol_failed`, `tool_list_failed`, or `connection_lost`), and `hint` is present when the server has a configured display-only hint.

A failed `tools/list` refresh that keeps a usable catalog leaves the server `ready` and emits no status change; the previous tools stay registered and the next notification retries. A lost connection is observed on the transport, transitions to `unavailable` with `connection_lost` even while the owner is idle, removes that server's tools at the next safe turn boundary, and makes it eligible for `mcp_reconnect`. Status never includes server stderr or server-supplied text.

### `mcp_reconnect_result`

```json
{"type":"mcp_reconnect_result","server":"xapi","state":"unavailable","reason":"initialize_timeout","hint":"Run xurl auth login"}
```

This is the terminal result for one accepted `mcp_reconnect` request, with the same `server`, `state`, `reason`, and `hint` fields as `mcp_server_status`. It is emitted exactly once even when the failure is unchanged. When the attempt changes state, the owner emits the changed `mcp_server_status` first and then this result; an unchanged failure emits only the result. A successful attempt reports `state: "ready"`; a failed attempt reports `state: "unavailable"` with its safe reason and optional hint.

### `serve_error`

```json
{"type":"serve_error","code":"queue_full","message":"the prompt queue is full","fatal":false,"prompt_id":"p3"}
```

`code` is a stable machine-readable string. Current codes are `invalid_json`, `invalid_frame`, `invalid_prompt`, `invalid_image`, `unsupported_frame`, `duplicate_prompt_id`, `queue_full`, `task_setup_failed`, `input_failed`, `unknown_mcp_server`, `mcp_server_not_failed`, `mcp_reconnect_busy`, `startup_failed`, and `fatal`. `prompt_id` and `request_type` are optional. `prompt_id` is present on a rejection whenever the frame carried a syntactically valid prompt ID, including content and image validation errors; it is never echoed for an invalid ID and is absent for malformed JSON, non-object frames, or a missing or non-string `type`. `request_type` is present when a string `type` was parsed. A nonfatal error never ends the owner. A fatal error is followed by process exit; startup failures are reported this way when stdout is still writable.

## Prompt admission

A prompt frame moves through four observable states under one prompt ID:

1. **Reserved**: the owner has accepted the frame for admission with a valid ID and reserved that ID and its FIFO admission position. The prompt is not yet accepted and has no promised task; image preparation and budget validation may still be running. A duplicate ID (reserved, accepted, queued, or active) is rejected with `duplicate_prompt_id`. A reservation that cannot fit the queue may be rejected early with `queue_full` before expensive image work. A reserved prompt is charged against the queue's 32-prompt and 64 MiB payload bound until it is rejected, cancelled, started, or queued; reservations and accepted queued prompts share that bound.
2. **Accepted**: the owner emits `prompt_accepted` with the same `id`. Acceptance commits the prompt on a healthy connection to exactly one terminal outcome: either `task_start` followed by one `task_complete`, or one `prompt_cancelled`. If the prompt cannot start immediately it is enqueued (`queued`) behind the active task in FIFO order; otherwise it starts.
3. **Queued**: accepted and waiting behind the active task, with a FIFO `position`. The queue holds at most 32 prompts and 64 MiB of prompt text plus encoded image bytes. Capacity is committed in FIFO admission order; a prompt that would exceed either bound is rejected with `queue_full` before acceptance and has no outcome.
4. **Terminal**: one `task_complete` for a started task, or one `prompt_cancelled` for a prompt discarded before `task_start`. After a terminal outcome the ID is no longer outstanding and may be reused.

Every reserved admission gets a definite result. A prompt rejected before acceptance receives a nonfatal `serve_error`; it is not accepted and has no outcome, and its ID is immediately reusable. A reserved prompt cancelled before acceptance receives `prompt_cancelled` with the boundary's reason without a preceding `prompt_accepted`; that frame is terminal for the ID, which becomes reusable. A client must tolerate `prompt_cancelled` without a preceding `prompt_accepted`.

An `interrupt`, `shutdown`, EOF, signal, or read failure advances a cancellation epoch and cancels every reserved admission that has not been accepted, regardless of `keep_queue`. Each cancelled reservation emits `prompt_cancelled` with the boundary's reason before that boundary's `idle` frame when one is emitted. `keep_queue` applies only to already accepted queued prompts. Admission and image-preparation results from an earlier epoch are discarded and can never emit `prompt_accepted`, start a task, or revive a cancelled prompt. Concurrent preparation may finish out of order, but acceptance and queue commits follow FIFO admission order: a later prompt cannot be accepted before an earlier reservation has a definite result.

Admission memory is bounded too. A prompt's raw frame remains charged to the raw-input budget while it is parsed and admitted, and its parsed and validated payload is bounded by the prompt limits above: 10 MiB content, 256 image entries, 32 MiB of decoded image-source bytes across the prompt, and the 64 MiB frame ceiling. Pending admissions share the 32-prompt and 64 MiB queue payload bound, so pending payloads do not multiply without bound.

## Task records

Between `task_start` and `task_complete`, the owner emits the existing stream-json task records: messages, message deltas, tool calls and outputs, hook events, usage records, and compaction lifecycle records. See [Integrations](integrations.md#stream-json). Serve adds one optional field:

- `task_start.prompt_id` names the control frame that started the task. It is absent in one-shot runs.

`task_start.task_id` and `task_complete.task_id` match for one task and change between tasks. `prompt_accepted.id` correlates the control frame; `task_start` correlates the task. `task_complete` remains the outcome channel for provider, tool, limit, output-schema, and accepted-image delivery failures. A recoverable task failure returns the owner to idle; it does not exit.

An interrupted task, a limit failure, or another failed batch can leave a recorded tool call without its output. Before the task closes and the owner returns to idle, the owner appends one synthetic failed `function_call_output` for each open call. Existing outputs are preserved and no tool is rerun; the output states that the result is unknown and that the tool may have changed files or external state. Each repair is persisted once, so the next provider request and a later resume see a complete exchange.

`subagent_start` and `subagent_finish` follow the stream-json contract. A start and a finish that occurs while the task is active are emitted between `task_start` and `task_complete`. A child owned by the session owner survives the end of the task that started it, so its `subagent_finish` may arrive while the owner is idle or during a later task; the record keeps the originating `task_id` and `parent_tool_call_id` and stays outside any task record sequence. Completing a child never synthesizes a task boundary, starts a model request, or emits usage. While idle it also leaves the run's pending completion notification queued; the next prompt's first model request receives it automatically as a developer `message` with `origin: "agent"`.

## Lifecycle

- `SessionStart` runs once, on the first prompt, with the existing `source`.
- `UserPromptSubmit` and `Stop` run for every task. The `Stop` follow-up cap of one turn per task still applies.
- `SessionEnd` runs once at process exit after the last `task_complete` and queue cancellation. Its reason is `success` for `shutdown` or EOF, `interrupted` for SIGINT or SIGTERM, and `error` for a fatal failure. The `SessionStart` and `SessionEnd` payloads carry the first and last task IDs respectively; treat them as process-scoped events, not task boundaries. A process that never started a task does not run `SessionStart` or `SessionEnd`.
- Task IDs, hook payload task IDs, telemetry invocation IDs, task counters, permission denials, and request captures reset per task. History, activated skills, MCP connections, the prompt prefix, and the last context measurement are session-scoped and persist across tasks. A measurement survives the task boundary only while its model, tool registry revision, tool availability, and output-schema attachment still match and every covered item is still projected; checkpoint activation or an incompatible change discards it.
- Tools and MCP connections are built once per owner. A configured server performs one handshake for the process, not one per task; a deferred server connects on demand and a failed connection is reused rather than retried per task. An explicit `mcp_reconnect` retries one known failed visible enabled server with its preserved startup definition and updates tool inventory at the next safe turn boundary. Reconnect never rewrites the active or queued prompt, replays a tool call, or changes configuration, environment, trust, or tool selection; restart the owner to change those.
- Hooks are loaded once. A changed hook file requires a restart.
- Subagent children are owned by the session owner rather than by one task. A child started from a task keeps running after that task completes, across idle periods and later tasks, until it finishes, is cancelled through `SubagentSession`, or an interrupt, shutdown, signal, EOF, or transport close cancels every live child and waits for each terminal `subagent_finish` record. Completion notifications are delivered automatically inside the next task before its first model request; a completion while idle is recorded and retained without waking the model.

## Interrupt, shutdown, and failure ordering

A normal task emits `task_complete` then `idle`.

An `interrupt` cancels every live subagent child first --- emitting each terminal `subagent_finish` within a bounded drain window, with any remainder recorded as interrupted --- then emits the active task's interrupted `task_complete`, then a `prompt_cancelled` for every queued prompt it clears and every cancelled reservation, then `idle`. With `keep_queue: true` it emits no queue cancellations (reserved admissions are still cancelled) and starts the next queued prompt after `idle`.

A `shutdown` frame or EOF with active work cancels every live child and emits its terminal `subagent_finish`, emits an interrupted `task_complete`, then `prompt_cancelled` for queued prompts and cancelled reservations, then `idle`, then any `SessionEnd` hook records, then exits `0`. An idle shutdown or EOF cancels live children the same way, so their terminal records precede `SessionEnd`. A signal takes the same path with `SessionEnd(interrupted)` and exits `130`. A fatal failure emits a fatal `serve_error`, attempts `SessionEnd(error)`, and exits nonzero.

Reserved admissions that were never accepted are cancelled with the boundary's reason on every interrupt, shutdown, EOF, signal, or read failure, regardless of `keep_queue`; only already accepted queued prompts observe `keep_queue: true`. Late admission results from an earlier cancellation epoch are discarded (see [Prompt admission](#prompt-admission)).

An `interrupt`, `shutdown`, EOF, or signal that arrives while optional task-end compaction is running cancels that compaction before commit instead of discarding the task. A mid-task or safety compaction is part of the active task, so those events interrupt the task itself; a recoverable mid-task failure below the safety limit never interrupts the task and continues the pending request. The task still closes successfully for a canceled optional task-end operation: a pending interrupt applies its `keep_queue` queue cancellation before the successful `idle`, shutdown or EOF cancels queued prompts with the shutdown reason before the successful `idle` and exits `0`, and a signal exits `130` after the task closes. A compaction start that was already written remains an interrupted lifecycle record with no checkpoint; once a checkpoint append begins, activation and its committed end complete before the task closes.

The process exit is the lock-release boundary. A crashed owner releases the lock with the process; the session remains resumable.

## Examples

Startup and one task:

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":false,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled","mcp_reconnect","subagent_lifecycle"]}
{"type":"prompt","id":"p1","content":"Summarize the build failure."}
{"type":"prompt_accepted","id":"p1"}
{"type":"task_start","session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","prompt_id":"p1","timestamp":"2026-12-12T12:00:00Z"}
{"type":"message","role":"assistant","content":"The build fails in the parser test."}
{"type":"task_complete","subtype":"success","duration_ms":1200,"turn_count":1,"tool_call_count":0,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120}}
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
```

MCP status and reconnect:

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":false,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled","mcp_reconnect","subagent_lifecycle"]}
{"type":"mcp_server_status","server":"fixture","state":"ready"}
{"type":"mcp_server_status","server":"xapi","state":"unavailable","reason":"initialize_timeout","hint":"Run xurl auth login"}
{"type":"mcp_reconnect","server":"xapi"}
{"type":"mcp_server_status","server":"xapi","state":"ready"}
{"type":"mcp_reconnect_result","server":"xapi","state":"ready"}
```

A failed reconnect whose state, reason, and hint are unchanged emits only the terminal `mcp_reconnect_result`.

Image attachment (requires `image_attachments`):

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":false,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled","mcp_reconnect","subagent_lifecycle","image_attachments"]}
{"type":"prompt","id":"p6","content":"What is wrong in this screenshot?","images":[{"type":"path","path":"/work/shot.png"}]}
{"type":"prompt_accepted","id":"p6"}
{"type":"task_start","session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","prompt_id":"p6","timestamp":"2026-12-12T12:05:00Z"}
{"type":"message","role":"user","content":"What is wrong in this screenshot?","images":[{"media_type":"image/png","data_base64":"iVBORw0KGgo..."}]}
{"type":"message","role":"assistant","content":"The toolbar overlaps the title."}
{"type":"task_complete","subtype":"success","duration_ms":1500,"turn_count":1,"tool_call_count":0,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","usage":{"input_tokens":180,"output_tokens":20,"total_tokens":200}}
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
```

The user `message` record echoes the accepted images inline, as stream-json does for tool images. The session file stores the same images through the ordinary payload-blob path.

Subagent lifecycle while idle (requires `subagent_lifecycle`):

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":false,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled","mcp_reconnect","subagent_lifecycle"]}
{"type":"prompt","id":"p8","content":"Start a review in the background."}
{"type":"prompt_accepted","id":"p8"}
{"type":"task_start","session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","prompt_id":"p8","timestamp":"2026-12-12T12:00:00Z"}
{"type":"subagent_start","session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","run_id":"44444444-4444-4444-8444-444444444444","definition":"reviewer","parent_tool_call_id":"call-subagent-1","timestamp":"2026-12-12T12:00:02Z"}
{"type":"message","role":"assistant","content":"Started a background review."}
{"type":"task_complete","subtype":"success","duration_ms":900,"turn_count":2,"tool_call_count":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","usage":{"input_tokens":200,"output_tokens":30,"total_tokens":230}}
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
{"type":"subagent_finish","session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","run_id":"44444444-4444-4444-8444-444444444444","definition":"reviewer","parent_tool_call_id":"call-subagent-1","outcome":"success","duration_ms":5200,"timestamp":"2026-12-12T12:00:07Z"}
```

The finish arrives after `idle` with the originating `task_id`. No `task_start`, `task_complete`, model request, or usage record is emitted for the completion; the pending notification is delivered in the next task before its first provider request.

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
{"type":"serve_error","code":"invalid_prompt","message":"prompt content must not be empty","fatal":false,"prompt_id":"p4"}
```

Image rejection:

```json
{"type":"prompt","id":"p7","content":"Summarize this.","images":[{"type":"path","path":"/work/notes.txt"}]}
{"type":"serve_error","code":"invalid_image","message":"prompt image 1 is not a recognized image; use PNG, JPEG, GIF, or WebP","fatal":false,"prompt_id":"p7"}
```

The rejected prompt has no `prompt_accepted` and no task outcome.

Shutdown:

```json
{"type":"shutdown"}
{"type":"idle","last_task_id":"8a2b1c4d-6e7f-4a90-8b1c-2d3e4f5a6b7c","outcome":"success"}
```

Resume:

```json
{"type":"ready","protocol":"cake-serve","version":1,"session_id":"3d1f0a7e-0e5b-4f3f-9a5c-1f7e2c9d4b6a","resumed":true,"cwd":"/work/project","features":["prompt_queue","keep_queue","prompt_cancelled","mcp_reconnect","subagent_lifecycle"]}
```

Fatal failure:

```json
{"type":"serve_error","code":"fatal","message":"session writer is permanently failed","fatal":true,"prompt_id":"p5"}
```

## Fresh-session clients

To start a new conversation, retire the current owner and launch a new `cake serve --session new --stdio`. Use `ready.session_id` as the new ID. The old session remains resumable by its UUID; the old owner's queued prompts and conversation never carry over. There is no in-process reset, attach, or event subscription in v1.

## Client backpressure contract

The owner's raw-input budget is finite: once it is full, `cake serve` stops reading stdin and further client writes block. Clients must therefore follow these rules:

- **One writer, off the UI path.** Serialize every stdin write through one writer that never runs on a UI, event, or dispatch loop. A blocked write is backpressure: do not buffer an unbounded backlog of prompts behind it or start additional writers. Keep reading stdout while writing stdin, because the owner can block on a full stdout pipe while task records are streaming.
- **One outstanding prompt unless queueing.** Send the next prompt only after the current one reaches a terminal outcome (`task_complete` followed by `idle`, `prompt_cancelled`, or a rejection `serve_error`). Only a client using `prompt_queue` may send a prompt while another is outstanding; it must track every ID through `prompt_accepted`, `queued`, and its terminal outcome, and bound its own pending prompts to the owner's advertised 32 prompts and 64 MiB queue budget. Stop accepting new user input when the write queue is blocked.
- **Cancellation while a write is blocked.** Because frames share one ordered stdin pipe, an `interrupt` or `shutdown` frame behind a blocked prompt write cannot reach the owner until the write completes. To cancel while a large write is blocked, close stdin and terminate or wait for the owner process: closing the transport leaves any accepted prompt's outcome unknown, so do not automatically replay it. Otherwise let the write complete (or let the owner drain input) and then send the control frame.
- **Bounded reads and forward compatibility.** Dispatch every stdout line by `type` first, preserve order, and tolerate unknown frame types and optional fields. Read lines with a bounded buffer large enough for the largest legal owner frame: at least the 64 MiB control-frame ceiling plus framing overhead, because an accepted image prompt can echo its base64 images in a `message` record. On an oversized line, report a transport error rather than growing memory without bound or silently truncating.
- **Feature use.** Do not send `prompt.images` without `image_attachments`, `interrupt.keep_queue: true` without `keep_queue`, a pipelined prompt without `prompt_queue`, or `mcp_reconnect` without `mcp_reconnect`. Send at most one `mcp_reconnect` per server while an attempt is in flight and wait for its `mcp_reconnect_result` or a `serve_error` rejection. A single-turn client needs only the baseline lifecycle, must tolerate unknown server frames such as `mcp_server_status`, and must still handle `prompt_cancelled` when the owner advertises it.
- **Orderly retirement.** Close stdin (EOF) or send `shutdown` and wait for the owner to exit before starting another owner or `cake --resume` on the same session, so the exclusive session lock is released. A broken transport leaves outstanding outcomes unknown; never silently replay them.

## Exit codes

- `0`: `shutdown`, EOF, or a closed stdout consumer.
- `130`: SIGINT or SIGTERM graceful interruption.
- Nonzero: fatal setup, writer, input, or output failure. The exit class follows the normal [exit codes](integrations.md#exit-codes).

## Compatibility

One-shot invocations keep their text, JSON, and stream-json behavior. Serve forces NDJSON regardless of `--output-format`; control frames never enter the session file. `task_start.prompt_id` is additive and absent in one-shot runs. A text-only prompt frame is byte-identical to the earlier protocol, and a client that never sends `images` sees no change. Image support is additive: `image_attachments` advertises it, `prompt.images` is optional, and an accepted image joins the existing `message.images` record. MCP status and explicit reconnect are additive: `mcp_reconnect` is advertised in `ready.features`, the owner publishes `mcp_server_status` after `ready`, and an accepted `mcp_reconnect` receives one `mcp_reconnect_result`. Subagent lifecycle is additive: `subagent_lifecycle` is advertised in `ready.features`, and `subagent_start`/`subagent_finish` are stream-json records rather than new control frames. A completion while idle emits only the finish record and retains the pending
notification, so a client without the feature sees the same task frames and no extra model request. A client that ignores unknown features and frame types sees no change to the earlier protocol, and one-shot runs are unchanged. The stream-json record vocabulary is versioned independently from this control protocol; see [Integrations](integrations.md#stream-json) and issue #197 for the public stream schema. Admission state rules, memory budgets, and the client backpressure contract are clarifications within `cake-serve/1`; no frame shapes change.

## See also

- [Architecture](../ARCHITECTURE.md) for the one-owner lifecycle and boundaries.
- [Integrations](integrations.md) for stream-json records, hooks, sessions, and exit codes.
- [Security](security.md) for sandbox, gate, and trust guarantees. Serve adds no approval channel and does not relax any boundary.
- `cake serve --help` for the current startup flags.
