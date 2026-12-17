# Integration contracts

This document describes Cake's stable shell-facing and machine-facing contracts. Rust types are the field-level serialization authority; this guide explains semantics, identity, ordering, and compatibility.

## Exit codes

  | Code | Meaning                                                       |
  | ---- | ------------------------------------------------------------- |
  | `0`  | successful task                                               |
  | `1`  | agent or tool execution error                                 |
  | `2`  | authentication, rate-limit, network, or request-timeout error |
  | `3`  | invalid input, flags, configuration, or missing credentials   |

Class `2` is the provider-failure class: authentication (`401`, `403`), rate limiting (`429`), request timeouts (`408`), and transport failures such as connect errors or client timeouts. Retryability is a separate transport-recovery concern and does not decide the class: `409` (lock timeout), `5xx`, and `529` are retried but exit `1`, because the provider answered the request. A tool-level timeout --- a toolbox tool or a hook exceeding its timeout --- is a tool error, `1`; the Bash tool's own wait is a yield window, not a timeout failure. Class `3` includes settings and project-trust failures: an invalid `settings.toml`, a project `[[models]]` definition, and authority-bearing project configuration without a matching trust record all exit `3`.

Provider requests use a ten-minute no-data stall deadline instead of a total wall-clock limit. A turn may run longer than ten minutes as long as data keeps arriving; every received body chunk, including an SSE comment or keep-alive line, resets the window. Ten minutes without a received byte fails the attempt with a request-timeout error that names the model, the stall phase (`connect`, `first byte`, or `mid-body`), the window, and the bytes received. The ten-second connect timeout is unchanged. A stall before response headers is retried under the existing transport retry policy; a stall after a `2xx` response is terminal and is not retried automatically. Human diagnostics go to stderr. Machine-readable stdout must contain only its declared JSON format.

Root agent-run inputs, including a prompt and run-only flags such as `--output-schema`, cannot be combined with a selected subcommand. Cake reports that invalid usage on stderr and exits `3` before dispatching the subcommand. Options explicitly shared with a command, such as `--output-format stream-json replay <uuid>`, remain valid. The one-run project-trust flags `--trust-project` and `--no-project-config` are shared with `debug`, `gates`, and `bash check`, and are rejected on `sessions`, `usage`, `replay`, `init`, and `trust`.

## Project configuration trust

Project `.cake/` configuration is trusted by capability. Low-authority settings (`default_model` selecting a global model, profiles, narrowing `[tools].enabled`, `[limits]`, project `AGENTS.md`, and default-root project skills) load without a trust record. Authority-bearing settings (`directories`, `[sandbox]`, gates, the legacy judge table, `system_prompt`, `skills.path`), project hook files, and project `.cake/tools` entries require a matching record at `<config>/cake/trust/<project-key>.json`. Project `[[models]]` definitions are a settings error, even after trust.

An untrusted authority-bearing project exits `3` before provider credential resolution, hooks, toolbox discovery, gate startup, tool registration, writable-grant creation, or session creation. `cake trust` writes the record; `cake trust --check` exits `0` for `not_required` or `trusted` and `3` for `untrusted`, `changed`, or `invalid`. `--trust-project` / `CAKE_TRUST_PROJECT=1` and `--no-project-config` / `CAKE_PROJECT_CONFIG=off` are one-run modes that never write state; requesting both is an input error. `cake trust --status` and the other read-only inspection commands exit `0` while reporting an untrusted state.

`cake trust --status --json` emits the diagnostic document with `command: "trust status"`. Its `data` payload is:

```json
{
 "state": "untrusted",
 "project_root": "/Users/example/project",
 "project_key": "6b2e...",
 "record_path": "/Users/example/.config/cake/trust/6b2e....json",
 "authority": [
 {
 "path": ".cake/settings.toml",
 "kind": "settings",
 "keys": ["[sandbox].writable", "[gates.safety]", "system_prompt"]
 },
 { "path": ".cake/hooks.json", "kind": "hooks" },
 { "path": ".cake/tools/lint", "kind": "toolbox", "executable": true }
 ],
 "changes": [
 { "path": ".cake/settings.toml", "change": "modified" }
 ]
}
```

`state` is one of `not_required`, `trusted`, `untrusted`, `changed`, or `invalid`. `authority` and `changes` are empty when absent; `invalid_reason` is present only for an unusable record. An entry omits `keys` when it has none and omits `executable` when false.

`cake debug models --json`, `cake debug skills --json`, `cake debug grants --json`, and `cake gates list --json` add an additive `data.project_trust` object with `state`, `authority`, and `changes`. `cake debug config --json` carries the same object plus `mode` and `one_run`. `cake gates list --json` also adds an `available` boolean to each gate, and `cake gates doctor --json` adds `implicit_safety_gate` with `command` and `available`. The same state is reported on stderr in text mode. Session telemetry's `telemetry_init` record adds an optional path-free `project_trust` object with `mode`, an optional one-way `project_key`, and `authority_files`; it is omitted when no project report exists. No hook, toolbox, gate, or provider wire shape changes, and the session JSONL format version remains `4`.

`cake init` creates `.cake/settings.toml` (and, with `--hooks`, an inert `.cake/hooks.json.example`) and prints created files to stdout. An existing target is reported on stderr and exits `3` without writing anything. `cake init --global` creates `<config>/cake/settings.toml` from interactive prompts or `--name`, `--model-id`, `--base-url`, `--api-key-env`, and `--api-type`; `--template` writes a commented reference.

For `stream-json`, validation failures before a task stream starts still use the codes above. Once streaming begins, ordinary agent, provider, and tool failures are represented by the final `task_complete` record and the process exits `0`. An unsatisfied output schema remains nonzero, and interruption exits `130`. A hit `max_turns` or `max_tool_calls` limit is an in-stream outcome: stream-json exits `0`, text and JSON modes exit `1`. If a consumer closes stdout early (for example, `head -1`), Cake treats the resulting broken pipe as normal consumer cancellation in every output mode, emits no broken-pipe diagnostic, and exits `0`.

`cake --fail-on-error` opts a `stream-json` run into a strict version of that contract, so a pipeline can act on `$?` alone. Without the flag nothing changes. With it, the run's own outcome decides the status:

- A failed (`error`/`limit`) `task_complete` exits with the class of that outcome: `1` for an agent-class failure (including a fatal tool error), a cut-off, or a `max_turns`/`max_tool_calls` limit outcome, and for a provider failure that is none of the class-2 kinds (`5xx`, for example); `2` for an authentication, rate-limit, or network failure. Input and configuration failures are rejected before the stream starts, so an in-stream `3` does not exist. An unsatisfied output schema stays `1` with or without the flag.
- A broken pipe from a consumer that closes stdout still exits `0`, and an interruption still exits `130`.
- The stream itself is unchanged: the final `task_complete` record remains the outcome channel.

The flag is a root agent-run option, like `--output-schema`: combining it with a subcommand is invalid usage and exits `3`. It is accepted but inert with `--output-format text` and `--output-format json`, which already exit nonzero on a failed run.

Interruption follows one graceful path for both Ctrl-C (SIGINT) and, on Unix, SIGTERM --- the signal process supervisors use to cancel a run. The active task closes with an interrupted `task_complete` record and the telemetry summary is flushed before the process exits `130`.

## Terminal status reports (OSC 7501)

A prompt run reports its own state with the [Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status), so a terminal or an agent inbox can show what cake is doing without window-title heuristics or a per-tool integration. Reports go to stderr, only when stderr is a terminal, and only from a prompt run: a piped, redirected, or captured stderr never carries a sequence, and stdout, session records, stream-json events, hook payloads, and the model-visible conversation never carry one at all. Reporting needs no setting, because a terminal that does not know the sequence ignores it.

Each report replaces cake's root record: no `id`, `app=cake` on every report. `working` starts an agent turn, `done` ends a turn whose result is ready to be seen, `error` ends a turn that failed and carries the run's error text as `msg`, `idle` reports a user interruption, and `blocked` with `kind=question` reports the wait for a prompt on piped stdin. A failure before the agent turn --- input validation, configuration, or worktree setup --- reports nothing, and the terminal drops the transient record it was showing when the process exits. `msg` values are single-line, control characters collapsed to spaces, and shortened to the protocol's decoded limit. A failed write is ignored, and no report changes an exit code. Cake never sends `clear`: a process exit already drops a `working` or `blocked` record, and a `done` or `error` record is left behind for the user to find. ## Provider tool schemas

For Responses requests to `api.openai.com`, Cake sends function tools with explicit `strict: false`. This opts out of automatic strict-schema normalization and preserves the original parameter schemas and optional fields. Tool calling remains best-effort; executors still validate arguments. Other Responses providers and Chat Completions keep their existing tool serialization. This setting does not change strict final-output constraints from `--output-schema`.

## Request image budgets

The `[images]` policy is applied while a request is built, after source acceptance and before provider serialization. It does not change the provider wire shape: an emitted image is still an inline data URL in the same message or tool-output content, a downscaled image replaces that image part with its new media type and bytes, and an omitted image becomes an `[image omitted:...]` text part in the same item. Count, pixel, and byte budgets are evaluated together as each image is admitted in source order: an image that would overflow a budget is omitted, and every image admitted before it is untouched. That keeps each request an exact prefix-extension of the previous one, which provider prompt caches depend on. A request never fails because of an image budget.

Image planning is a request projection only. Session transcript records, checkpoint retained records, and their `content_id` blob references keep the source images and are never rewritten by a budget decision; stream-json and replay therefore report the stored items, not the fitted projection. A resumed or later request plans again from those stored images. See [Configuration](configuration.md#images) for the keys, defaults, and encoding rules.

Serve prompt attachments are stricter than the request planner. Admission plans the projected history plus the prompts already queued and rejects a prompt when any of its own images would be omitted, so a known no-fit never reaches `prompt_accepted`. When a queued prompt starts, the owner plans its images against the exact current projection before appending it because queued tasks, tool images, or an active checkpoint can change the available budget. If an accepted attachment still cannot be delivered, the prompt is recorded as an audit-only message with `undelivered: true`, never enters conversation history, and the task closes with an error `task_complete`; `task_start.prompt_id` identifies the prompt. Later requests, resume, and checkpoint preparation therefore never see the failed input, and replay still reports it. This is an execution failure at the serve boundary, not a request image-budget failure: the planner itself still omits rather than errors.

## Request tool-output projection

A request also replaces oversized phase-one tool output with a bounded summary when the run offers `ReadToolOutput`. The projection applies to `Bash`, `BashSession`, `mcp__*`, and `tb__*` function-call outputs of at least 16 KiB that contain text and no images. A summary carries the tool name, call id, original UTF-8 byte and line count, a 4 KiB preview split between head and tail, and an opaque session-scoped retrieval handle. Shorter output stays byte-for-byte inline. A `PreToolUse` or `PostToolUse` context appended to an eligible result is preserved verbatim after the preview and is not counted against the 4 KiB preview; hook text is never externalized. A result carrying a known truncation or not-retained marker is never projected, including historical results written before the shared boundary. `Read`, `ReadImage`, `Edit`, `Write`, compaction summaries, and `ToolSearch` results are not projected. A run without `ReadToolOutput` --- `--no-tools`, a tools-disabled turn, or an exact
selection that exposes no phase-one tool --- leaves every result inline, because a summary would direct the model to a tool it cannot call.

Tool results share one retention boundary across Bash, `BashSession`, MCP, and toolbox producers. A producer's payload is capped at 2,088,960 bytes, the 2 MiB hard ceiling minus an 8 KiB reserve for footers and markers. A full result at or above 16 KiB is externalized to the session blob on persistence, and a result up to the producer cap can receive a request projection. Bash and `BashSession` write overflow to a secure temp file and return a head/tail preview; MCP and toolbox return the same kind of preview without a temp file. A session's canonical history may retain at most 64 MiB of oversized tool-result text; once that budget is exhausted, later oversized results are replaced by a preview, except for the bounded `ReadToolOutput` retrieval result itself. The boundary is applied when a result is appended; an existing session is not rewritten on resume. Every preview carries an explicit `not retained` marker, has no retrieval handle, and is never projected.

The summary exists only in the provider request. The canonical conversation item, session JSONL, payload blobs, checkpoint retained records, stream-json, replay, and telemetry keep the retained output and their existing shapes; a result above the hard ceiling or session budget is stored only as the not-retained preview, except for the bounded retrieval result. Cake computes each handle and preview once when the result is appended or restored, then caches it: request construction and compaction size estimates consume the same summary, and a growing session does not re-hash canonical text per request. Only an appended result is rewritten; earlier summaries stay byte-identical. A resumed or forked session rebuilds the projection from its canonical records; a checkpoint may replace the projection as the existing compaction invariant permits, but every later request extends the new projection exactly. `ReadToolOutput` retrieves from the current session's index by handle with a 1-indexed
line range, a 0-based `start_byte`/`end_byte` window, or a literal search. A single line longer than the retrieval cap continues through the byte window named by the footer, and a search renders a bounded excerpt around each match instead of only the start of a long line. The tool accepts no filesystem path, blob digest, or session id, rejects unknown, path-shaped, and cross-session handles, and bounds its own result including its truncation footer; its output is not indexed for another retrieval. See [Security](security.md#sessions-logs-and-telemetry).

## Provider retries

Retries are bounded. Cake retries transport failures --- a connect or stale-connection failure while the request is sent, a stall before response headers, and a reset, broken pipe, or truncated read of an accepted 2xx body --- and HTTP `408`, `409`, `429`, `500`, `502`, `503`, `504`, and provider-overload signals such as `529` or a structured `overloaded_error`. A stall after accepted headers is a `timeout`: it is terminal for a `2xx` response and keeps the HTTP status class for a non-2xx response. A complete 2xx body that cannot be decoded, a stream that ends without a terminal event, and a semantic parse failure are not treated as transport failures and stay terminal. An `x-should-retry: false` response header prevents a retry; `x-should-retry: true` additionally permits otherwise borderline `5xx` responses. Ordinary `400`, `401`, `403`, and `404` responses are not retried.

When a non-2xx body read stalls or fails, Cake keeps the bytes received and carries the read cause as typed data on the terminal error. Terminal and telemetry diagnostics put that cause first, followed by the partial provider text. A native output-schema fallback requires a complete provider body; the HTTP status still determines the exit class and retry policy.

A parseable `Retry-After` value takes precedence over exponential backoff, but is capped by the active maximum backoff. Transport recovery temporarily disables idle connection reuse. A parseable context-window overflow may be retried once with reduced output and reasoning-token budgets when enough output space remains.

Cake also makes one zero-delay semantic continuation turn when a successful provider response has partial output but no final assistant message, unless the provider identifies non-retryable termination such as content filtering, failure, or refusal, or the response is classified as context pressure. The continuation stays in the same session and task, preserves usage and counters, asks only for the missing final answer, and offers no tools so completed tool work is not repeated. Text mode reports the `semantic_incomplete` retry on stderr; JSON and stream-JSON suppress it. If that turn is also incomplete, Cake emits the cut-off outcome once and includes an explicit `cake --resume <UUID> "try again"` command.

A response is discarded as context pressure only when independent evidence establishes it: a typed provider input-overflow rejection whose input cannot fit, a Responses `response.failed` event whose code is `context_length_exceeded` or `input_too_long`, or a response that reported complete input usage above the configured `context_window`, whatever ended the turn. Missing, partial, or unreported usage, a plain length stop, and provider-side truncation never establish it; a length stop at or above the intended output cap is an output-limit stop instead, and a refusal, a content filter, or a provider-reported failure is never pressure. A discarded response's items are not streamed, persisted, or executed, its reported usage still counts once, and it never also receives a semantic continuation. With automatic compaction enabled and a known window, Cake consumes the invocation's single pressure-recovery allowance, commits one `overflow` checkpoint, and retries the intended request once
with the same mode and output constraint. Any other outcome --- a second pressure verdict, a no-fit projection, a failed summary, a disabled policy, or an unknown window --- ends the invocation with the cut-off outcome naming the session, without another request. A typed provider rejection carries no assistant response to cut off, but it receives the same neutral outcome once recovery is unavailable.

For streamed Responses API calls, either `response.completed` or the terminal `response.incomplete` event finalizes the provider turn. Cake preserves the incomplete response's status, reason, usage, output, and provider response ID, so token-limit responses use the same typed termination and semantic-recovery behavior as non-streaming responses. A stream without either terminal event, or with a second terminal event, remains a typed body-parse error. Malformed `response.output_item.done` data, including a missing item or failed item deserialization, is also a typed body-parse error after terminal handling, with a bounded diagnostic preview.

The agent loop is uncapped by default; a user-configured `[limits]` section (see [Configuration](configuration.md)) may bound it. `max_turns` stops the loop before starting a turn that would exceed the cap; `max_tool_calls` stops it before executing a tool batch that would exceed the cap. Streamed conversation records and completed tool work are never discarded.

## Completion JSON

`--output-format json` emits one JSON object after the invocation completes. It contains the final result or error plus session metadata, usage, working directory, turn count, and elapsed time.

`usage` is the task aggregate (see [Persisted sessions](#persisted-sessions)); per-attempt usage and provider identity are not part of this document. Text output likewise reports the task. Stream-JSON keeps `task_complete.usage` as that same aggregate while also emitting main-agent `turn_usage` records for clients that measure context use; the remaining per-attempt audit detail lives in the session file and the telemetry sidecar's `api_attempt` records.

Progress and retry rendering are suppressed so stdout remains parseable. The exact serialized shape is part of the CLI contract; consumers should tolerate additional optional fields.

## Stream JSON

`--output-format stream-json` emits newline-delimited JSON records for the current invocation as events occur. It includes task boundaries, conversation items, main-agent per-attempt usage, hook events, compaction lifecycle records and checkpoints, and task completion. It does not emit session metadata, skill- or MCP-activation metadata, or prior tasks.

The `task_start` record that opens a task reports the resolved model identity serving the run: `model` is the provider model ID and `model_config` is the `[[models]]` entry name, the same split as `session_meta`. Both fields are absent when the identity is unknown; a consumer must tolerate their absence and must not substitute the raw `--model` value. A task started by a `cake serve` prompt frame also carries `prompt_id`; the field is absent in one-shot runs and on records written before serve existed.

A redirected stream is an event feed, not a resumable session file. Consumers should process records by their top-level `type`, preserve order, ignore unknown optional fields, and use `call_id` to associate tool calls, outputs, and hook events.

Assistant text may arrive incrementally as `message_delta` records before the completed `message`. A delta carries the provider output item `id` when the backend exposes one, the incremental `delta` text, the task identity, and a timestamp. Deltas are presentation events: they are never appended to the session file, never emitted by replay, and are not part of resumable history. When an attempt is retried, fails, or its response is discarded before a completed message, cake emits `message_aborted` to retract the partial item identified by `id`, or the active partial item when `id` is absent. The completed `message` remains authoritative; consumers that ignore the new records still receive it once, and consumers that render deltas must replace the accumulated text with that final record.

Malformed model tool arguments remain visible on the `function_call` record and produce a corresponding error output instead of making the stream invalid.

A `message` or `function_call_output` record carries the additive `images` array when the item holds image bytes; text-only records omit the field, so consumers that ignore unknown optional fields are unaffected. Stream records are built before persistence, so a `function_call_output` carries its text inline and never a `content_id`.

A `turn_usage` record reports one main-agent provider attempt that reported usage. It carries the attempt's normalized `usage`, `turn`, `timestamp`, and provider identity, plus optional `attempt` and `terminal_class` on retried or failed attempts. A first successful attempt keeps the legacy shape with both fields absent, even if the run later discards that response as context pressure; a consumer must not infer a discard from the usage record alone. The record is emitted at the provider boundary, so it can appear after that response's `message_delta` records and before its `message`, `reasoning`, `function_call`, or `function_call_output` records. Use the most recent record with `usage_presence` equal to `complete` as the current context size: its `usage.input_tokens` is the provider's count of the request just sent. `task_complete.usage` remains the sum of every reported attempt, including retries.

Compaction summary attempts also write `turn_usage` records, but only as session and telemetry audit data. They carry optional `purpose: "compaction"`, `compaction_id`, and `summary_step`; main-agent records omit `purpose`, and historical records predate the field. A compaction-purpose record never supplies the current context size, never seeds resume or fork, and is omitted from live and replayed stream-json. A consumer must filter on `purpose` rather than assuming every `turn_usage` record is a main-agent measurement.

The optional `context_window` and `remaining_context_tokens` fields report the configured input window and the budget left after the attempt. Both are present only when the model configures a window and `usage_presence` is `complete`; an unknown window, a partial provider report, or a record written before the fields existed omits them rather than sending zero or a fabricated fraction. `remaining_context_tokens` subtracts only the attempt's reported input tokens: it does not reserve room for that attempt's output or for tool results appended after it, so a client deciding whether the next request fits must keep its own buffer (see [Configuration](configuration.md)). Summary and compaction attempts are session and telemetry audit records and never appear as stream context measurements.

An automatic semantic continuation is visible as the provider's partial conversation records followed by one Cake-authored user continuation message. The invocation still emits exactly one final `task_complete`; recovery does not create another task boundary.

## Serve control

`cake serve --session <UUID|new> --stdio` runs one long-lived owner for one session and accepts newline-delimited `prompt`, `interrupt`, and `shutdown` frames on stdin. The owner holds the session's exclusive append lock for its lifetime, reuses tools, MCP connections, hooks, and the leading prompt context across sequential tasks, and emits one `ready` frame before the first prompt. stdout carries serve control frames and the same task-scoped stream-json records; control frames are wire-only and never enter the session file. A `task_start` from serve carries the prompt's `prompt_id`. See [Serve control](serve.md) and the [cake-serve/1 schema](schemas/cake-serve-1.schema.json).

A serve prompt may include an additive `images` array. Accepted images join the user `message` record under the existing `images` contract, are externalized to the session blob store, and follow the same request image budgets and downscale path as tool images. A `path` reference uses the same read grants, credential policy, and regular-file checks as `ReadImage`; a `base64` reference carries inline bytes; a `blob` reference is scoped to the owner's session. `ready.features` advertises `image_attachments` only when the selected model accepts images, and a text-only model rejects an image prompt with `invalid_image` before acceptance. Text-only prompts, one-shot output, and text-only stream-json remain byte-identical.

While a serve owner is alive, `cake --resume <UUID>` and `cake sessions checkpoint <UUID>` fail with the existing session-lock error; `cake replay`, `cake debug session`, and `cake sessions list` remain read-only. `SessionStart` and `SessionEnd` are process-scoped in serve mode, while `UserPromptSubmit` and `Stop` remain task-scoped. Task IDs, hook payload task IDs, telemetry invocation IDs, and task counters reset per task. One-shot invocations keep their existing text, JSON, and stream-json behavior.

## Diagnostic JSON

`debug models --json`, `debug skills --json`, `debug grants --json`, `debug config --json`, `debug tools --json`, `debug session --json`, `debug blobs --json`, `doctor --json`, `sessions list --json`, `usage --json`, `cake mcp list --json`, `cake mcp get --json`, and `bash check --json` emit one document with the same top-level fields, so a consumer parses one shape instead of one dialect per command. Arrays the document carries are ordered by the command that builds them, never by directory iteration or hash order, so two runs over the same state emit the same bytes.

```json
{
 "schema_version": 1,
 "command": "debug models",
 "status": "ok",
 "summary": { "count": 1 },
 "checks": [],
 "data": { "default_model": null, "models": [] }
}
```

  | Field            | Meaning                                                                                                                           |
  | ---------------- | --------------------------------------------------------------------------------------------------------------------------------- |
  | `schema_version` | Document schema version. Consumers switch on it; a change to the top-level shape or to an existing field's meaning increments it. |
  | `command`        | The invoked command path, such as `debug models`.                                                                                 |
  | `status`         | `ok`, `warning`, or `error`, derived from the findings: the most severe finding wins.                                             |
  | `summary`        | Command-specific scalars, such as the item `count` or the gate `verdict`.                                                         |
  | `checks`         | Structured findings, in the order the command produced them; empty when there is nothing to report.                               |
  | `data`           | The command's payload. Command-specific, and empty when the command could not produce one.                                        |

`status` describes the invocation, not the subject it inspected: a `bash check` document that reports a `block` verdict is still `ok`, because the inspection itself completed.

Each finding carries a stable machine-readable `id`, a `status` of `warning` or `error`, and a human-readable `message`:

- `settings.unknown_key` --- one finding per unrecognized settings key, in loader order, with the source file and key in the message.
- `settings.load_failed` --- settings could not be loaded or parsed. The message matches the stderr diagnostic.
- `skills.discovery_failed` --- one warning per skill discovery, parse, or selection diagnostic. The message preserves the diagnostic's `warning` or `error` level and names the file when one exists. The catalog still renders and the command exits successfully.
- `skills.project_trust` --- authority-bearing project configuration was not trusted. The message names the state, and `data.project_trust` carries the full report.
- `grants.path_problem` --- one warning per configured grant source path that is missing, is not a directory, or could not be inspected. The message names the path and the reason. A missing writable target is still reported as `would-create` in the source list and is never created by the report. `cake debug grants` and `cake doctor` report it.
- `grants.ssh_agent` --- `cake doctor` found a relative, missing, unreadable, or non-socket `SSH_AUTH_SOCK` value. The message names the state, not the socket contents, and exits `0`; an unset value is informational because file-key authentication is valid.
- `config.model_unavailable` --- `cake debug config` or `cake doctor` was asked for a model name that the loaded settings do not define. The report still renders and exits `0`.
- `config.model_missing` --- `cake doctor` found neither `--model` nor `default_model`. The report still renders and exits `0`.
- `config.credential` --- `cake doctor` found the selected model's configured `api_key_env` variable unset or empty. The message names the variable; no value is read or emitted, and the report exits `0`.
- `config.hooks_invalid` --- `cake debug config` could not parse a global or loaded project hook file. The message names the file and reason; no hook is run.
- `config.project_trust` --- `cake debug config`, `cake debug tools`, or `cake doctor` found authority-bearing project configuration that was not trusted. The message names the state, and the report carries the trust decision.
- `tools.unknown_selection` --- `cake debug tools` received a configured or `--tools` name that matches no built-in, toolbox, or MCP source. The finding is a warning, and the name never appears as an enabled tool.
- `session.invalid_input` --- `cake debug session` received an invalid UUID, named a missing session, or could not create the requested export, or `cake usage --session` received an invalid UUID or named a missing session. The finding is an error; invalid identity and destination failures exit `3`, while a create, write, or flush failure exits `1`.
- `session.transcript_corrupt` --- `cake debug session` found a malformed interior transcript record, a non-header first record, a mismatched session identity, a record that violates task or compaction ordering, or an unsupported format version. The report carries the records it could read and exits `1`.
- `session.transcript_unreadable` --- `cake debug session` could not inspect or read the transcript, followed a symlink it refuses to follow, or found a non-regular file. The finding exits `1`.
- `session.partial_tail` --- a transcript or telemetry artifact ended in an unterminated record, including a fragment that ends inside a multibyte UTF-8 character. A final record that does not parse is ignored; a complete JSON final record is retained. Either way `diagnosis_complete` is false and the invocation exits `0` because the artifact remains readable. `cake usage` applies the same retained-or-ignored rule during its session scan and reports an ignored trailing fragment as a bounded warning while exiting `0`.
- `session.telemetry_missing` --- no telemetry sidecar exists for the session. The transcript report still renders and the invocation exits `0`.
- `session.telemetry_corrupt` --- `cake debug session` found a malformed interior telemetry record, a record without a type, or an empty sidecar. The finding exits `1`.
- `session.telemetry_unreadable` --- `cake debug session` could not inspect or read the sidecar, followed a symlink it refuses to follow, or found a non-regular file. The finding exits `1`.
- `session.liveness_unknown` --- the non-blocking append-lock probe could not determine whether a writer holds the session. The finding is a warning and exits `0`.
- `session.incomplete_task` --- a task has no terminal `task_complete` record and the session is not held by a live writer. The finding names the task and its derived state (interrupted or unknown-liveness) and exits `0`.
- `session.invocation_unmatched` --- a telemetry invocation could not be joined to a transcript task by either an observed `task_id` or a nearest start time within 120 seconds. The finding names the invocation and exits `0`.
- `session.current_config_unavailable` --- the current configuration context could not be loaded. The session report still renders, omits `data.current_config`, and exits `0`.
- `session.logs_unreadable` --- the log directory or a log entry could not be inspected. The finding names the path and exits `0`.
- `sessions.directory_unreadable` --- the sessions directory could not be read.
- `sessions.discovery_failed` --- one warning per session file or directory entry that `sessions list` or `cake usage` could not inspect. The message names the path and reason. At most eight are reported, with the last naming any omitted failures; working-directory filtering is not a failure.
- `sessions.checkpoint_failed` --- a `cake sessions checkpoint` append failed. The message matches the stderr diagnostic, and the exit code follows that failure's class (see [Checkpoint append](#checkpoint-append)).
- `usage.no_readable_sessions` --- `cake usage` found matching session candidates but none was readable, or a named `--session` file was corrupt, unsupported, or unreadable. The finding is an error and exits `1`; an invalid UUID or a missing named session uses `session.invalid_input` and exits `3`, and an unreadable sessions directory uses `sessions.directory_unreadable` and exits `1`.
- `blobs.directory_problem` --- `cake debug blobs` could not validate or read the sessions directory or a paired blob directory, or the report itself failed. A paired-directory finding is a warning; a report-level failure is an error and exits nonzero.
- `blobs.session_problem` --- a session file could not be read or parsed, or its payload references could not be collected completely. The report covers what it could read; recovery deletes nothing for that session while the reference set is incomplete.
- `blobs.reference_missing` --- a session record references a content id with no regular blob file. `cake debug blobs` reports it without recreating the blob; resume fails closed before a provider request.
- `blobs.reference_corrupt` --- a referenced blob exists but its bytes do not match the digest or cannot be read as a regular file. The report names the session, digest, and reason without including payload bytes.
- `blobs.unreferenced` --- a regular digest-named blob is not referenced by any record in its paired session. Only resume-time recovery removes it.
- `blobs.temporary_file` --- a regular `.tmp-*` file was left by interrupted publication. The report never removes it.
- `blobs.orphaned_store` --- a `{session_id}.blobs/` directory has no matching `{session_id}.jsonl` file. The report leaves the store in place.
- `mcp.config_invalid` --- an MCP configuration file or server entry was skipped. The message names the path and the reason. An explicit `--mcp-config` failure is reported as an error finding and exits `3`.
- `mcp.server_failed` --- a configured MCP server could not start, handshake, or list its tools. The message carries the bounded diagnostic, and the invocation continues.
- `mcp.server_not_found` --- `cake mcp get` named a server that the resolved sources do not define. The finding is an error and exits `3`.

Consumers switch on `id`, ignore unknown ids, and tolerate added fields and added findings.

Machine stdout contains the document and nothing else: one pretty-printed object followed by a newline. A command that reports configuration findings in machine mode keeps them out of stderr, so a consumer reads the document for findings and never needs stderr. Human diagnostics, including a failure the command cannot report as a document, stay on stderr. Machine-mode paths that cannot build a document --- a `bash check --json` gate error, or a settings load failure on `bash check --json` --- keep their findings and diagnostics on stderr rather than dropping them.

Exit behavior follows the codes above: `ok` and `warning` exit `0`; `error` reports a problem the command can carry in the document and exits nonzero with the same message on stderr. `error` is not a code of its own: the process exits with the documented class of the failure the finding reports. `settings.load_failed` is a configuration defect and exits `3`; `sessions.directory_unreadable` is a failed directory read and exits `1`; `settings.unknown_key` is a warning and never changes the code. A failure the command cannot render as a document writes only to stderr, exits nonzero, and leaves stdout empty. `bash check --json` keeps its documented gate-failure classification (see [Gate protocol](#gate-protocol)) and renders verdict outcomes as documents.

### Diagnostic payloads

`debug models --json` reports the configured models: `summary.count` is the number of models, `data.models` holds the full model definitions in name order, and `data.default_model` is the `[[models]]` entry name a run selects when `--model` is omitted, after the selected profile's overlay, or `null` when none is configured. A consumer joins `data.default_model` to its `data.models` entry to inspect capability fields such as `supports_images`. Unrecognized settings keys appear in `checks` rather than on stderr.

`debug skills --json` reports the selected catalog: `summary.count` is the number of selected skills; `summary.catalog_budget` and `summary.description_budget` are the effective character budgets; `summary.rendered_bytes`, `summary.rendered_characters`, and `summary.estimated_tokens` measure the bounded rendered XML; `summary.catalog_over_budget` and `summary.catalog_over_budget_characters` report catalog overrun; `summary.descriptions_over_budget` counts descriptions above their threshold; `summary.descriptions_shortened` counts retained descriptions shortened for the prompt; `summary.omitted_count` and `summary.omitted_skills` report skills left out of the bounded catalog. `data.skills` carries each selected skill's `name`, `description`, `scope` (`project`, `configured`, or `user`), `location`, `base_directory`, `description_characters`, `description_over_budget`, and `in_prompt`, in name order with location breaking duplicate names. `data.project_trust` carries `state`,
`authority`, and `changes`. Settings findings, project-trust findings, and skill diagnostics appear in `checks` rather than on stderr; `--no-skills` emits `summary.count` `0` and an empty `data.skills` array.

`debug grants --json` reports the effective filesystem grant value and the source lists behind it. `summary` carries `policy`, `policy_source` (`--sandbox`, `CAKE_SANDBOX`, or `default`), `sandbox_enforced`, the source and effective-set counts, and `warning_count`. `data.sources` has one entry per source in fixed order, with `id`, `label`, `access`, `entries` (`path`, `status`, `detail`), and source `notices`; statuses include `granted`, `missing`, `would-create`, `not-a-directory`, `excluded`, and `denied`. The built-in SCM metadata reads appear as `builtin_scm_read_paths`. `data.read_write`, `data.read_only`, `data.sandbox_writable`, `data.sandbox_only_read`, and `data.user_grants` carry the effective sets; `data.denied` carries each credential path and its `file` or `directory` kind; `data.projections` carries the file-tool rule and the Bash `bash_writable` and `bash_read_execute` projections; and `data.project_trust` carries `state`, `authority`, and `changes`. Settings warnings
and `grants.path_problem` findings appear in `checks`. A missing configured writable directory appears as `would-create`, is excluded from the effective sets, and is not created by the command.

`doctor --json` reports grouped local settings health. `summary` carries `workspace`, `check_count`, `ok_count`, `warning_count`, `error_count`, `incomplete`, `settings_source_count`, `profile`, `model`, `model_source` (`--model` or `default_model`), `model_configured`, `credential_present`, `policy`, `policy_source` (`CAKE_SANDBOX` or `default`), `sandbox_enforced`, `configured_writable_count`, and `configured_read_only_count`. The counts are derived from the report, so `check_count` equals the sum of the status counts and `incomplete` is true exactly when `data.not_checked` is non-empty. `summary.model` is the selected model: `--model` when supplied, otherwise the resolved `default_model`. `data.default_model` preserves the configured default, and `credential_present` mirrors `data.credential.present`, staying `null` exactly when `data.credential` is `null`.

`checks` stays findings-only: one entry per warning or error, in report order, and empty when every check is ok. Doctor findings add optional `group` (`settings`, `model`, `sandbox`, or `project`) and `fix` (`summary`, optional static `command`) fields; other diagnostic commands omit both. The invariant is `checks.len() == summary.warning_count + summary.error_count`. `data.groups` carries the full grouped report, including passing checks, in fixed Settings, Model, Sandbox, Project order; each check carries `id`, `label`, `status`, `message`, and an optional `fix`. `data.not_checked` is `[]` on success and names the skipped groups on failure.

`data.settings_sources` carries each settings file this invocation read, with `origin` (`global` or `project`), `path`, and `present`. `data.profile` repeats the selected profile. `data.credential` is `{source, name, present}` when the selected model is defined and `null` otherwise; `name` is the selected model's `api_key_env` variable, and the value is never read or emitted. `data.grants` carries `policy`, `policy_source`, `writable`, and `read_only`; each entry carries `source` (`directories`, `sandbox_writable`, or `sandbox_read_only`), the resolved `path`, its `status`, and an optional `detail`. These are the merged configured grant settings, not the complete effective grant value or OS-level policy; `debug grants --json` carries those. `data.ssh_auth_sock` carries `status` (`unset`, `relative`, `missing`, `not-a-socket`, `unreadable`, or `socket`) and, when a value is set, `path`; doctor inspects the path but does not connect to the socket. `data.project_trust` carries `state`,
`authority`, and `changes`.

A settings load failure keeps the same source list in the error document, adds `data.failed_source` for the file whose own read or parse failed (`null` for a semantic failure), sets `summary.incomplete` true, carries one `settings.load_failed` finding in the only group, and exits `3`. The failure document omits `model`, `grants`, `ssh_auth_sock`, `project_trust`, `credential`, and `default_model`. Settings warnings, configured grant path problems, missing or unavailable models, absent credentials, and untrusted project authority are warnings and exit `0`. The text report, including its partial failure form, is written to stdout; the fatal diagnostic stays on stderr. The schema version remains `1`.

`debug config --json` reports the effective run configuration and trust state. `summary` carries `profile`, `model`, `model_configured`, `credential_present`, `policy`, `policy_source`, `sandbox_enforced`, source, skill, filtered-skill, hook, toolbox, and built-in-tool counts, and `warning_count`. `data.model` carries `name`, `source`, `configured`, `provider_model`, `api_type`, `base_url`, `context_window`, `supports_images`, and `credential` (`source`, `name`, `present`); the credential value is never read or emitted. `data.settings_sources` carries each origin's `path`, `present`, `read`, and `authority_applied`. `data.settings` carries the resolved directories, sandbox lists, skill settings, `tools_enabled`, limits, and judge settings. `data.settings.images` is the additive request-image policy object: `max_images`, `max_bytes`, `max_pixels`, `read_image_max_bytes`, and `max_edge` (`2048`). The values are the resolved effective policy after global, project, and profile overlays;
`read_image_max_bytes` stays `null` when the source cap is unlimited. `data.settings.compaction` carries the configured `enabled`, `strategy`, `soft_tokens`, `soft_percent`, `mid_task_tokens`, and `mid_task_percent` values before window resolution, the compatibility `threshold_percent` and `trigger_tokens` fields, the configured policy budgets, plus `summarizer_model`, `summarizer_profile`, and `summarizer_reasoning_effort`; each unset threshold or summarizer field is `null` when unset. `data.settings.compaction.effective` carries the resolved `soft_tokens`, `mid_task_tokens`, `safety_tokens`, `target_tokens`, `recovery_target_tokens`, `retained_tokens`, `summary_tokens`, and `summary_timeout_secs` after window resolution and clamping, or `null` when the policy is invalid; `data.settings.compaction.validation_error` carries the validation diagnostic when the ordering or budget bounds fail and is `null` otherwise. `data.system_prompt` carries `source` and `path`, never prompt text.
`data.project_trust` carries `state`, `mode`, `one_run`, `authority`, and `changes`. `data.grants` carries the same grant summary and effective-set fields as `debug grants`; the combined `warning_count` is on the top-level summary. `data.tools` carries the selection `source`, selected names, and built-in names after model, sandbox, and selection filters. `data.skills` carries selected and filtered rows plus diagnostics. `data.hooks` carries source status and group metadata with command text omitted and `commands_redacted: true`. `data.toolbox` carries directories and executable candidates with `describe_probed: false`, so no toolbox process is started. Settings, project-trust, skill, grant, hook, and unavailable-model findings appear in `checks`; a settings load failure is an error document and exits `3`.

`debug tools --json` reports the effective tool surface for the current directory and resolved settings. `summary` carries `model`, `supports_images`, `policy`, `policy_source`, built-in and enabled/filtered counts, toolbox directory and candidate counts, MCP server and deferred-server counts, the selected-name count, the unknown-selection count, and `warning_count`. `data.builtins` carries each of `Bash`, `BashSession`, `Read`, `ReadImage`, `ReadToolOutput`, `Edit`, and `Write` in fixed order with `status` (`enabled` or `filtered`) and the first `reason` that removed it (`model has no image support`, `read-only policy`, `not in --tools`, or `--no-tools`). `data.tool_search` carries `name`, `state` (`conditional` or `absent`), `reason`, `deferred_server_count`, and `fallback` (`direct` when a non-empty exact-name selection excludes `ToolSearch`, `null` for `--no-tools`). `data.selection` carries the selection `source`, `selected` names (`null` for all), and `unknown` names.
`data.toolbox` carries `describe_probed: false` plus directories with `path`, `source`, `project_local`, `trusted`, `status`, `exists`, and `candidates`; every candidate carries `filename`, `path`, `status: "unprobed"`, and `available`. `data.mcp` carries `connected: false` plus servers with `name`, `source`, `command`, `args`, `exposure`, `status: "unprobed"`, `available`, and an unavailable `reason`; environment names and values are omitted. `data.gate_readiness` carries `probed: false` and the note that a run-time gate startup failure can additionally remove `Bash` and `BashSession`. Settings, project-trust, MCP discovery, and unknown-selection findings appear in `checks`.

`debug session --json` reports one persisted session without resuming it. `summary` carries `session_id`, `state` (`completed`, `interrupted`, `live`, `unknown_liveness`, or `corrupt`), `liveness` (`live`, `not_live`, or `unknown`), `diagnosis_complete`, task and invocation counts, matched invocations, retry and slow-operation counts, the transcript and telemetry states, and `warning_count`. `data.transcript` carries `state`, `path`, `exists`, `bytes`, `modified_at`, `record_count`, `record_types`, `unknown_record_count`, `partial_tail`, `ignored_partial_tail`, `error`, `format_version`, `session_id`, `created_at`, `working_directory`, `task_count`, `tool_output_bytes`, and `hook_event_count`. `format_version` is the source file's version (`2`, `3`, or `4`). For a legacy format-2 or format-3 transcript, the header must match its version, and duplicate format-3 `init` lines and format-3 `result` records count as known records. `data.telemetry` carries the same artifact fields plus
`invocation_count`; `state` is `present`, `missing`, `corrupt`, or `unreadable`. `data.last_activity` names the newer of the transcript and telemetry timestamps and the source. `data.tasks` carries task boundaries, terminal subtype and error flag, duration, turn and tool counts, usage, record and hook counts, retry and slow-operation counts, the matched `invocation_id` and `invocation_match` (`task_id`, `start_time`, or null). `data.invocations` carries the telemetry group identity, mode, model identity, record and operation counts, optional invocation summary, and the matched `task_id` and `task_match`. `data.retries` carries attempt, max retries, reason, delay, and the request-override change flag, never the retry detail text. `data.slow_operations` carries at most 20 rows ordered by duration, with `slow_operation_count` still reporting the full number over `--slow-ms`; `data.slow_operation_threshold_ms` records the threshold. `data.artifacts` carries the log directory, related daily
log paths with sizes, and any truncation count. `data.current_config` is the compact current-invocation context described above, not a historical snapshot. `data.export` reports `requested`, `redacted`, the format, and the target path.

The report never includes prompts, assistant text, tool arguments or output bodies, hook command or stdout/stderr, provider error or response text, provider URLs, gate evidence payloads, credentials, or log bodies. The `debug session --export` document is byte-identical to `--json` stdout. It is created only when the target does not exist, is not a source artifact, and has an existing parent; Unix mode is `0600`. The source transcript and telemetry sidecar are never written, truncated, repaired, or resumed.

`sessions list --json` reports the sessions for the current working directory: `summary.count` is the number of listed sessions and `data.sessions` holds each `session_id`, `timestamp`, and `first_prompt`, newest first, with the session id breaking ties between equal timestamps. Unreadable, malformed, and unsupported session files appear as `sessions.discovery_failed` warnings without hiding valid sessions; a file excluded only because its working directory differs is not a warning.

`usage --json` reports cached token usage summed from valid `task_complete.usage` records once per completion across the selected scope. `summary` carries `scope` (`cwd`, `all`, or `session`), `session_count`, `task_count`, `reported_task_count`, `unreported_task_count`, and `warning_count`. `data.scope` carries `mode` and either `working_directory` for `cwd` or `session_id` for `session`. `data.totals` carries aggregate token counts or `null` when no task reported usage; `data.sessions` holds one row per readable session with `session_id`, `timestamp`, `task_count`, `reported_task_count`, `unreported_task_count`, and nullable `usage`, ordered by timestamp descending with the session id breaking ties, and never includes prompt or message bodies. Token fields are `input_tokens`, `cached_tokens`, `cache_write_tokens`, `output_tokens`, `reasoning_tokens`, and `total_tokens`, matching `debug session`: cached and cache-write tokens are subsets of input, and reasoning tokens are a subset of
output, so they are never added again. The command never sums `turn_usage`, compaction `summary_usage`, or telemetry records, and does not synthesize or alter `usage_presence`. `task_count` counts valid `task_start` records, `reported_task_count` counts valid `task_complete` records, and `unreported_task_count` counts started tasks without a completion. A legacy format-3 `result` decodes as one started and reported task, while a format-2 session has no task records and reports zero tasks and no usage. A session's `usage` is `null` when `reported_task_count` is `0`, and `totals` is `null` when no session reported task usage. Skipped corrupt or unsupported files appear as bounded `sessions.discovery_failed` warnings and an ignored trailing partial fragment appears as a bounded `session.partial_tail` warning while the command exits `0`; matching candidates that produce no readable session, or a corrupt, unsupported, or unreadable named session, emit a `usage.no_readable_sessions` error
and exit `1`. An invalid UUID or a missing named session emits `session.invalid_input` and exits `3`; an unreadable sessions directory emits `sessions.directory_unreadable` and exits `1`. The command is read-only: it takes no session lock, repairs no tail, writes nothing, and starts no provider, hook, tool, gate, or MCP process.

`debug blobs --json` reports the payload health of every session under the data root. `summary` carries `sessions`, `blobs`, `unique_blobs`, `stored_bytes`, `referenced`, `referenced_bytes`, `unreferenced`, `missing_references`, `corrupt_references`, and `orphaned_stores`. `data.blobs` carries `sessions` in filename order, each with `session_id`, `session_file`, `blob_dir`, `blob_count`, `stored_bytes`, `referenced_count`, `referenced_bytes`, `unreferenced_count`, `unreferenced_bytes`, `temporary_file_count`, `temporary_files`, `missing_references` (`digest`, `path`), `corrupt_references` (`digest`, `path`, `reason`), optional `session_error` and `directory_error`, and `references_complete`; `orphaned_stores` carries unpaired directories; and `totals` carries the aggregate counts. Byte totals deduplicate hard-linked inodes, so a fork is counted once globally while each session keeps its logical count. All findings are warnings and the command exits `0`; a report-level failure is the
only error. The report never deletes, creates a directory, follows a symlink, or includes payload bytes. Legacy format-2 and format-3 sessions predate content-addressed blobs, so `debug blobs` checks only the header and skips body decoding.

`cake sessions checkpoint --json` reports one append: `summary` carries `session_id`, `checkpoint_id`, `boundary`, `before_tokens`, `after_tokens`, and `retained_count`, and `data` carries `session_file` and `basis`.

`cake debug mcp --json` reports one inventory of configured MCP servers. `summary.count` is the number of resolved server definitions, `summary.ready` the number that connected, and `summary.tool_count` the total number of discovered tools. `data.servers` carries each server's `name`, `command`, `args`, `env` (variable names only), `source`, `timeout_secs`, `description`, `exposure`, `status` (`ready`, `failed`, or `hidden`), `protocol_version`, `server_info`, `error`, and `tools` in server order, with each tool's `name`, `registered_name`, `description`, and `has_output_schema`.

`cake mcp list --json` reports the resolved definitions without connecting. `summary.count` is the number of effective definitions and `data.servers` carries each server's `name`, `command`, `args`, `env` (variable names only), `source`, `timeout_secs`, `description`, and `exposure` in name order. Discovery warnings appear as `mcp.config_invalid` checks; an untrusted project file is skipped and reported the same way a run reports it.

`cake mcp get --json` reports one resolved definition. `summary.name` is the requested name and `data.server` carries the same fields as one `mcp list` entry. A name the resolved sources do not define emits one `mcp.server_not_found` error check and exits `3`.

`bash check --json` reports one configured-pipeline result. `summary.verdict` is `allow`, `warn`, `block`, or `bypassed`; `data` carries `verdict` (`null` for a bypass or an all-abstain chain), `code`, `confidence`, `message`, `overridden`, `bypassed`, `latency_ms`, `gate`, and `stages`. `data.gate` names the deciding gate, or `null` for a bypass or a chain with no deciding stage. `data.stages` carries one entry per gate in execution order with `gate`, `version`, `mode`, `decision`, `code`, `latency_ms`, `overridden`, `failure_class`, `failed_open`, and `disabled`; shadow entries carry their would-be decision, and later enforce stages that never ran are absent. A bypass has no stages. A startup failure is reported by `gate_startup` and a startup diagnostic, not as a stage.

The legacy fields `data.stage`, `data.probability`, and the `data.observation` object keep their document positions for consumers, but Cake no longer has a TypeSafe stage: `data.stage` is `"gate"` when a gate decided and `null` for a bypass or no decision, `data.probability` is always `null`, and `data.observation` is always the absent shape (`outcome: "absent"`, null probability, failure class, and elapsed time). `data.gate` and `data.stages` are authoritative. Unrecognized settings keys appear in `checks`, as they do for `debug models --json`. A verdict, allowlist override, or bypass exits `0`; a gate failure uses the exit classes under [Gate protocol](#gate-protocol) and writes no document in `--json` mode. `--diagnostic` is not supported: it is rejected with a message pointing at the standalone gate's own diagnostic command.

## Session replay

`cake --output-format stream-json replay <uuid>` re-emits an existing session transcript as stream-json without running a prompt, reading the file read-only (no lock, no append, no network) and preserving record order, including the physical order of `compaction_start`, `compaction`, and `compaction_end` records. Replay is the only stream-json mode that emits `session_meta`, `prompt_context`, `skill_activated`, and `mcp_tools_activated`; live invocations never do. Both live and replay emit main-agent `turn_usage`; replay re-emits the stored records, including historical ones whose optional context budget is absent, and omits compaction-purpose `turn_usage` records. A committed compaction replays one start, one checkpoint, and one committed end; a skipped operation replays its end alone; a prepared failure replays its start and failed end; an interrupted operation replays whatever lifecycle records reached the file. Replay never expands a checkpoint's retained tail into additional
message or tool events. It preserves the other stored fields verbatim, so a replayed `task_start` carries the identity the file records; a file written before the identity fields existed replays without them. Payload references are the one projection: replay hydrates an image `content_id` to inline `data_base64` and an output `content_id` to inline `output`, then omits both `content_id` fields, so a stream consumer sees the pre-blob shape. A missing or corrupt referenced blob, including output bytes that are not valid UTF-8, makes replay emit a `corrupt` error naming the session and digest. Replay also applies the shared session record-sequence validator: a late `session_meta`, a `task_complete` without its matching open task, a second checkpoint for one operation, or a committed compaction without its checkpoint is `corrupt`.

Replay also reads legacy format-2 and format-3 files read-only. It normalizes the legacy header to a format-4 `session_meta`, replays format-2 conversation records with no task boundaries, skips duplicate format-3 `init` metadata records, and emits a format-3 `result` as a synthetic `task_start` and `task_complete` pair with task id `legacy-result`. The synthetic task starts at the latest body `init` timestamp or the header timestamp, preserves the result's outcome, duration, turn count, optional permission denials, and usage, ignores `num_turns`, and has no `tool_call_count`. A format-3 `result` whose `session_id` does not match the header is `corrupt`.

Replay skips a trailing partial record from an interrupted writer, matching the session loader's tolerance, including a fragment that ends inside a multibyte UTF-8 character; a newline-terminated line that is not valid UTF-8 remains `corrupt`. It treats a `session_meta` whose `session_id` does not match the requested UUID as `corrupt`.

Replay requires `--output-format stream-json`. On failure it emits one `replay_error` record (machine-readable `kind`, `error`, `session_id` when known, and the accompanying `exit_code`) before exiting non-zero: `output_format`, `invalid_uuid`, and `session_not_found` exit 3; `corrupt`, `unsupported_format`, and `permission` exit 1.

## Persisted sessions

Resumable sessions are `{session_id}.jsonl` files under `~/.local/share/cake/sessions/`, or under `{CAKE_DATA_DIR}/sessions/` when the data root is overridden. A session that has stored an externalized payload is a JSONL file plus an adjacent `{session_id}.blobs/` directory; a session whose payloads all remain inline has no blob directory. The session format version remains `4`; Cake also reads legacy formats 2 and 3 read-only. `cake debug session <UUID>` reads one transcript, its telemetry sidecar, and related daily logs without resuming it or repairing a partial tail; writer liveness is a single non-blocking advisory lock probe. See [Diagnostic payloads](#diagnostic-payloads).

On Unix, session storage is owner-only: Cake creates a missing data directory, the sessions directory, and a session's blob directory with mode `0700`, and each session file and blob with mode `0600`, independent of the process umask. The data directory and sessions directory must be real directories, not symlinks; an existing sessions directory that grants group or other access is tightened to `0700` during initialization, while a narrower mode is left alone. Session creation, append, resume, and fork reject a symlinked or non-regular session file and a symlinked or non-directory parent, using no-follow open semantics where the platform supports them. Blob reads and writes reject a symlinked or non-directory root and a symlinked or non-regular blob. Append tightens a broader session-file mode to `0600`; read-only listing and replay do not change file modes. Non-Unix platforms keep the path checks but do not enforce Unix modes.

The current format version is 4:

1. The first non-empty record is one `session_meta`.
2. Each invocation that reaches setup completion appends one `task_start`; a failure during setup before `task_start` records only the hook events that ran.
3. Conversation and metadata records are appended live.
4. The invocation ends with one `task_complete` when Cake can record an outcome. A setup failure after `task_start` closes the task with the error outcome and writes its telemetry summary. An interrupt before `task_start` writes the telemetry summary but no task pair.

Cake reads legacy format-2 and format-3 sessions read-only. The accepted header pairs are exact: `session_start` with format-version 2, `init` with format-version 3, and `session_meta` with format-version 4; a recognized header type with another version or an unknown header type is rejected. The shared session reader normalizes a legacy header to a format-4 `session_meta` for load, replay, usage, and listing: absent optional fields take current defaults, and header `tools` are retained when present (format 2 has none). `debug session` scans the raw file and reports the source `format_version`. The shared reader projects legacy task records as described here. Format-2 body records decode as `SessionRecord` values with no task boundaries; historical duplicate `timestamp` fields resolve to the item timestamp. In format 3, the header is the first `init`; duplicate `init` lines in the body are skipped as metadata while the latest valid body `init` timestamp is remembered, and a `result`
becomes one synthetic `task_start` and `task_complete` pair with task id `legacy-result`. The synthetic start uses the latest body `init` timestamp or the header timestamp and the header model fields; the completion preserves the result's outcome, duration, turn count, optional permission denials, and usage, ignores `num_turns`, omits `tool_call_count`, and maps the legacy `error_max_turns` subtype to `limit_exceeded` with limit `max_turns`. `--resume --read-only`, `--fork`, listing, usage, replay, blob diagnostics, and `debug session` remain available; an appending `--resume` and `sessions checkpoint` reject a legacy file with exit `3` before any mode change, tail repair, or append. Cake never rewrites a legacy file in place.

The writer and replay share one task and compaction sequence validator. A writer rejects an append that violates the sequence before writing it, and replay and `cake debug session` report a file that violates the sequence as corrupt. An open task or compaction at the end of a file is valid for an interrupted writer; a new `task_start` abandons an unfinished task and compaction, and a checkpoint with a new identity abandons an unfinished compaction start.

Conversation records restored into model history are `message`, `function_call`, `function_call_output`, and `reasoning`. `session_meta`, `task_start`, `prompt_context`, `skill_activated`, `mcp_tools_activated`, `hook_event`, `turn_usage`, `compaction_start`, `compaction_end`, `compaction`, and `task_complete` are audit or lifecycle metadata and are not replayed as conversation. A `skill_activated` record marks the first `Read`-tool read of a known skill in a session; a skill loaded through `Bash` (`cat <location>`) is deliberately not recorded, because matching a known `SKILL.md` path inside arbitrary shell text is a heuristic (see). `turn_usage` records one normalized `usage` for every provider attempt that reports it, before retry or discard classification; compaction-purpose attempts carry `purpose: "compaction"` and are audit-only. A retried or failed attempt therefore has optional 1-based `attempt` and `terminal_class` fields; a first successful attempt keeps the legacy shape
even if the response is later discarded, and a terminal failed turn is audited when usage is available. The record is audit metadata, never restored into model history, but replay emits main-agent records as stream records so a client can measure context use. Cake uses the most recent complete main-agent record to seed the agent's last-usage basis on resume and fork, so a restored run knows its current context size before the first new provider request. `task_complete.usage` totals all reported attempts, including failed or retried attempts. Historical format-4 `task_complete` records written before `tool_call_count` replaced `num_turns` omit that field; readers accept them, and replay preserves the omission, while current records always include `tool_call_count`.

A `message` record with `undelivered: true` is audit-only. It records a prompt that was accepted but whose attachments could not be planned into any provider request. Replay and `cake debug session` emit it; resume and fork skip it; checkpoint preparation never sees it, so it cannot be summarized, retained, or pinned. Checkpoint validation rejects a retained message that carries the flag. The field is additive and absent from every message that entered conversation history. A client that reconstructs history from session records must apply the same rule.

Usage is reported at three layers, and each record states which one it describes:

- A **provider attempt** is one HTTP request to the provider. Its telemetry record is `api_attempt` (see [Telemetry sidecars](#telemetry-sidecars)), and each attempt that reports usage also writes one `turn_usage` record. A `turn_usage` record names the attempt's own identity: the configured `model`, the provider's response ID in `provider_request_id`, and the model the provider reported serving the response in `response_model` when its wire format supplied one and the attempt succeeded. Main-agent records omit `purpose`; compaction summary attempts set `purpose: "compaction"` with the `compaction_id` and `summary_step`, remain attributable in the session and telemetry audit, and are not streamed as context measurements.
- An **agent turn** is one logical loop iteration, reported by `turns` in the completion JSON and by one provider turn of conversation records. One turn may contain several provider attempts.
- A **task aggregate** is `task_complete.usage` in the session file and `usage` in the completion JSON: the sum of the `Usage` values of every attempt that reported one, unchanged in shape and meaning by this metadata.

`turn_usage.usage_presence` and `api_attempt.usage_presence` state whether a provider actually reported the counters, so an unknown value never reads as a measured zero:

  | Value        | Meaning                                                                                                                 |
  | ------------ | ----------------------------------------------------------------------------------------------------------------------- |
  | `complete`   | The `usage` object carried `input_tokens`, `output_tokens`, and `total_tokens` (or their Chat Completions equivalents). |
  | `partial`    | The `usage` object was present but at least one of those counters was absent.                                           |
  | `unreported` | No `usage` object was present, or the attempt failed before a body could report one.                                    |

A `partial` record still carries the counters the provider did send; an absent counter reads as zero and the marker is what says the value is unknown. The optional detail objects (`input_tokens_details`, `output_tokens_details`) never affect presence, because providers legitimately omit them. An attempt that reports no usage writes no `turn_usage` record and contributes nothing to the aggregate; Cake never infers a token count it was not given. These fields are optional on records written before they existed, and consumers should tolerate their absence.

`unreported` occurs on `api_attempt` records only: a non-2xx body that carries a usage object reports `complete` or `partial`, and an attempt that reports none writes no `turn_usage` record, so a `turn_usage.usage_presence` is always `complete` or `partial`.

Session consumers should ignore unknown optional fields. `terminal_class` uses the bounded values `completed`, `timeout`, `cancelled`, `transport`, `http`, `body_parse`, and `response_failed`; `transport` covers a failure while the request is sent and a transport failure while an accepted 2xx body is read, while `body_parse` covers a body that was received but could not be decoded or parsed into a provider response.

`cake sessions list` displays session UUIDs. Discovery warnings go to stderr in text mode and to `checks` in `--json`, so stdout remains the table or the diagnostic document. `--resume <UUID>` opens the selected session explicitly, while `--fork [UUID]` creates a new session identity seeded with conversation records and prior `skill_activated` and `mcp_tools_activated` metadata from the selected parent. It does not copy parent session, task, prompt-context, prompt-prefix, hook, completion, or run-choice metadata. A resume is bound to the session's recorded `working_directory`: project resources, hook context, and tool execution use that directory, and a run from a different directory exits `3` unless `--allow-session-cwd-change` accepts the invocation directory for that run. The stored directory is not rewritten. `--fork` uses the invocation directory for its new session. Resume and fork compare the stored `provider_identity` with the current model resolution before reading a
credential or sending a provider request; a changed identity exits `3` with a diff of non-secret fields unless `--allow-session-model-change` accepts it for that invocation, which warns, sets `session_model_change_override` in telemetry, and leaves the transcript unchanged. A session whose `provider_identity` is absent warns and resumes without the check. A fork copies the parent snapshot, so a legacy parent yields a legacy fork.

A normal resume also compares the stored `session_meta.context_identity` with the rebuilt request context in two stages. Compaction policy changes that do not shape stored request context (`enabled`, `strategy`, soft thresholds, and mid-task thresholds including the legacy hard aliases) are excluded from the request-settings digest and resume consistently; compaction budgets, summary timeout, summarizer selection, and every other request-settings change keep their existing severity. Sessions written by earlier builds are matched against the legacy digest shape as well as the scheduling-neutral digest. That legacy shape stored `enabled`, `threshold_percent` (from `soft_percent`, defaulting to 80), and `trigger_tokens` (from `soft_tokens`) alongside the same budgets. A legacy digest matches when `enabled` is either value and its stored soft shape matches either the current legacy soft shape or the legacy default scheduling shape (`threshold_percent = 80`, no `trigger_tokens`), so
unchanged and default-configured sessions, and sessions with mid-task changes (including legacy hard aliases), continue to resume. A legacy session created with another non-default soft shape can still fail after those settings change because the stored fingerprint cannot be reconstructed. A preflight runs before toolbox and MCP startup and covers the working directory (unless `--allow-session-cwd-change` accepts it), canonical project root, system-prompt source and path, file-backed prompt digest, `AGENTS.md`, selected skills, MCP configuration paths, sandbox policy, and profile request settings. Its hard mismatches exit `3` with a field-level diff before those extensions start; `--strict-context-drift` turns its warnings into exit `3`. After resources load, the full comparison adds the non-MCP tool catalog digest, the built-in prompt digest, and the tool names of MCP servers started before the first request, with the existing hard-fail and warning severities. Deferred servers that
connect on demand are not part of the startup snapshot, so connecting one during a run does not drift the session. The snapshot carries paths and SHA-256 digests only. A session whose `context_identity` is absent warns and skips the check; strict mode fails instead. An explicit working-directory rebind records `context_rebind` in telemetry and leaves the session's stored identity unchanged.

After the drift check, a resume or fork may reuse the leading prompt prefix recorded by the latest `task_start.prompt_prefix` object. The object names the stable Developer message count, whether the last stable message is the runtime context, a SHA-256 of the stable System and Developer bytes, a fingerprint of the full context identity, and the reuse/rebuild decision. The prompt text stays in `session_meta.system_prompt` and the task's leading `prompt_context` records. Reuse requires the prefix fingerprint to match the current identity, a known and unchanged provider identity, byte-equal stable content, and matching runtime-message presence. The runtime-context Developer message is always rebuilt from the current process environment and effective sandbox policy. Any mismatch rebuilds the whole prefix. `--refresh-context` forces a rebuild for one `--resume` or `--fork` invocation and is never stored in `run_config`. A session without prefix metadata warns and rebuilds. The decision and
stable hash are also copied to `telemetry_init.prompt_prefix`.

`--resume <UUID>` also reapplies the session's stored `run_config` when the invocation does not pass the corresponding flag: profile, sandbox policy, resolved `--add-dir`/`--toolbox`/`--mcp-config` paths, `--tools`/`--no-tools`, `--skills`/`--no-skills`, an explicit `--system-prompt` path, and `--no-runtime-context`. The stored profile is applied before settings load; project trust, current settings, AGENTS.md, skills, tool discovery, and mutable runtime context are still resolved for the invocation from the session's working directory. An explicit flag replaces the stored choice (for repeatable directory flags, the whole list). A session with no `run_config` resumes exactly as before.

`--resume <UUID> --read-only` loads the session for one invocation without appending records, writing telemetry, taking the writer lock, or running hooks; in-memory history repair still shapes the request, but nothing is written back. A read-only resume still applies the prompt-prefix reuse rule in memory, but it writes no new task or prefix metadata. `--tool-choice <auto|none|required>` sets the request-level provider field without changing the exposed tool set, so tool schemas and the prompt prefix stay identical; it is ignored when the run exposes no tools.

A successful persisted task writes a request-capture sidecar at `<cache>/session-requests/<uuid>.json`. The file is owner-only, versioned, atomically replaced, and size-capped; it is cache state, not a session record, and normal resume never reads it. The record stores the session id, task id, turn, profile, sanitized provider identity, backend, the exact next-request JSON body, its SHA-256 and byte length, the session file length at capture time, and a timestamp. A failed task writes nothing, and starting a persisted task removes the previous capture first.

`--resume <UUID> --reuse-last-request` loads that capture, verifies the session file length, provider identity, and profile, appends the prompt as the next user message, preserves the captured tool choice, and sends the body once. It implies `--read-only`, does not accept `--tool-choice`, bypasses the session working-directory guard and current project context, and writes no session, telemetry, or hook trace. A missing or stale capture exits `3`; an incompatible provider or profile exits `3`; a provider response containing a tool call is rejected before dispatch. Reuse does not support `--output-format stream-json`, `--worktree`, or request-shaping overrides.

Session files are append-only and locked for one writer per invocation. A `cake serve` owner holds the lock for its process lifetime, so the lock covers any active task and the idle period between tasks. Loading tolerates an interrupted final task without `task_complete`, and ignores an unterminated final fragment even when it ends inside a multibyte UTF-8 character; a newline-terminated record that is not valid UTF-8 is a load error. Supported legacy formats 2 and 3 are read-only: append and checkpoint refuse them before changing modes, repairing tails, or writing. Unsupported format versions fail explicitly, and Cake never silently rewrites older files.

Before an existing session file is opened for append, Cake restores a record boundary if the previous writer was interrupted mid-record, so the next append cannot join its record onto a partial line. Repair inspects only the unterminated final line, under the same writer lock as the append: a final line that is already a complete JSON object keeps the record and gains its missing newline, and any other incomplete fragment is truncated away. Repair compares raw bytes, so a fragment cut inside a multibyte character is truncated like any other incomplete fragment. Complete records are never modified; a malformed line that ends with a newline is reported by loading rather than guessed at, so a fragment already joined to a later record stays a load error.

An interrupted task can leave a `function_call` whose `function_call_output` was never written. Resume and fork close each such call by appending an ordinary `function_call_output` that records the call as not executed, so the restored history stays valid for providers. That call-pairing repair appends only; prior bytes are never rewritten, and a history whose pairing is ambiguous fails with a diagnostic instead of being guessed at. Repair does not yet consult replay declarations or re-execute calls.

Live `function_call` and `function_call_output` records may carry an optional `replay` field with the execution-time tool declaration, either `"safe"` or `"never"`. Read, ReadImage, and ReadToolOutput are declared `safe`; Bash, BashSession, Edit, and Write are `never`; toolbox tools default to `never` and may opt into `safe` through their describe manifest. Missing declarations in historical records and synthetic repair outputs are treated as `"never"`. A call is eligible for a future automatic replay only when both its persisted snapshot and the current registry declaration are `"safe"`; this release only records the declaration and does not change repair behavior.

### Record semantics

- `session_meta`: version, session identity, creation context, tools, optional model/system prompt, optional model-config entry name, optional build identity, optional sanitized provider identity, optional run choices, optional context identity, and Git state. `model` is the provider model ID; `model_config` is the `[[models]]` entry name the session was created with and is the preferred resume identity when several entries share one ID. `run_config` is additive to format version 4 and carries the profile name, effective sandbox policy label, resolved `--add-dir`/`--toolbox`/`--mcp-config` paths, the `--tools` and `--skills` selection strings, `--no-tools`/`--no-skills`/`--no-runtime-context`, and an explicit `--system-prompt` path; absent fields mean the session predates that choice or did not set it. `provider_identity` is additive to format version 4 and records `model_config`, `model`, a credential-free canonical `base_url`, a one-way `base_url_query_digest` when the configured URL
  has a query, `api_type`, the resolved `provider` strategy, `routing`, a `credential` source (`{"kind":"env","name":"<ENV_VAR>"}`; a session written before Codex backend support was removed may carry the legacy `{"kind":"codex_file","account":"<sha256>"}`), and the configured `request_shape` controls (temperature, top-p, top-k, output and reasoning limits, and a one-way `provider_headers_digest`). It never contains an API key, token, authorization header, raw provider-header value, or raw query. The object is absent on sessions written before pinning and on legacy forks; resume and fork then warn and skip the check. `build_commit` is the full Git commit the cake binary was built from and `build_dirty` says whether tracked files were modified at build time; both are omitted when the build did not run from a Git checkout. They describe the cake binary, not the session's working directory; the separate `git` object describes that working directory. `context_identity` is additive to
  format version 4 and records the working directory and canonical project root, system-prompt source and SHA-256 digest, `AGENTS.md` path/digest pairs, non-MCP tool catalog digest, selected skill name/scope/location/digest, MCP configuration paths and the tool names of servers started before the first request, sandbox label, and a profile request-settings digest. It stores no prompt text, instruction content, skill body, tool schema, or MCP payload. The fields are additive to format version 4.
- `task_start`: task identity and timestamp for one CLI invocation, plus the resolved model identity when it is known: `model` is the provider model ID and `model_config` is the `[[models]]` entry name, with the same split as `session_meta`. Both fields are absent when the identity is unknown --- a record replayed from a session file written before they existed, or one built without a resolved model --- and absence is never filled in from the raw `--model` argument. A serve-started task also carries `prompt_id`; one-shot records omit it. New records may also carry an optional `prompt_prefix` object with `stable_developer_count`, `runtime_context`, `stable_prompt_hash`, `context_fingerprint`, and `decision` (`initial`, `reused`, or `rebuilt`). The object carries no prompt text and is absent on records written before prefix reuse existed.
- `prompt_context`: mutable developer context used by that invocation. On the first task, the first `stable_developer_count` records named by `prompt_prefix` are the stable group; later records are hook and output-schema context. Later serve tasks record only the context they append. Each hook or output-schema Developer message is recorded when it is appended, with the task that appended it. The records are audit-only and are not replayed on resume. Restored-history repair outputs are recorded after the stable group and before the new task's hook context, so the file order matches live conversation order.
- `message`: typed user, assistant, developer, or tool text, plus an optional `images` array. A scoped `AGENTS.md` injection is a Developer `message` appended after the tool batch that first entered the scope; it is not a `prompt_context` record. Each image carries `media_type` and either `data_base64` (legacy inline bytes) or `content_id` (the lowercase SHA-256 digest of a blob in the session's store). An externalized image omits `data_base64`; a reference-bearing record written by this release is not loadable by a binary without blob support, even though the format version stays `4`. The field is absent on text-only records and on records written before image support existed; a loader treats an absent field as no images.
- `function_call` and `function_call_output`: provider tool request and result, joined by `call_id`. A `function_call_output` keeps `output` required; an externalized output serializes `"output": ""` and an optional lowercase 64-character SHA-256 `content_id`. Retained tool-output text of at least 16 KiB is externalized, while shorter text stays inline; an empty output with no reference is a valid empty result. The provider request may replace an eligible output with the bounded summary described under [Request tool-output projection](#request-tool-output-projection), but the stored record remains the retained canonical result; a result above the ceiling or session budget is stored only as the not-retained preview, without a handle. A reference-bearing output is not loadable by a binary without blob support, even though the format version stays `4`. The record may also carry the same optional `images` array when the tool returned image bytes, in either inline or reference form.
- `reasoning`: provider reasoning data retained for round trips. Its `summary` array uses typed objects with `type` and `text`; loaders accept historical string entries and normalize them to `summary_text` objects.
- `skill_activated`: first observed read of a known skill in a session.
- `mcp_tools_activated`: MCP tool names activated by `ToolSearch` in one tool batch. The record is additive to format version 4 and stores only registered names; resume and fork revalidate them against the live catalog and current allowlist.
- `hook_event`: hook execution, decision, timing, and bounded diagnostics.
- `turn_usage`: one main-agent or compaction-purpose provider attempt's reported usage, with optional 1-based `attempt`, `terminal_class`, `usage_presence`, `model`, `response_model`, `provider_request_id`, `context_window`, and `remaining_context_tokens`. The budget pair is present only when the window is configured and the provider reported complete usage. Compaction-purpose records add optional `purpose: "compaction"`, `compaction_id`, and `summary_step`; they carry no budget pair, never seed the context basis, and are omitted from stream-json.
- `compaction_start`: one prepared automatic compaction candidate began summary generation. It carries `session_id`, `task_id`, `checkpoint_id`, `timestamp`, `trigger`, `estimated_before_tokens`, optional `context_window`, and `summary_instruction_version` (the automatic summarizer writes `5`; `sessions checkpoint` accepts the caller's value). A request below the trigger and a no-op or no-fit that never prepared a candidate write no start record.
- `compaction_end`: terminal metadata for one compaction attempt, whether or not it committed. It carries `session_id`, `task_id`, `checkpoint_id`, `timestamp`, `trigger`, `status`, and optional `estimated_before_tokens`, `estimated_after_tokens`, `basis`, `retired_count`, `retained_count`, bounded `reason`, and `failure_class`. `status` is `committed`, `no_op`, `no_fit`, or `failed`; `basis` is `measured_usage` or `content_class`. A failed summary generation carries `failure_class`: `timeout`, `provider_error`, `tool_call_markup`, `over_budget`, `incomplete`, `unsupported`, `limit_exceeded`, or `other`. An `over_budget` reason reports the estimated visible summary size and target without summary text. A candidate-validation failure omits `failure_class`, and no other status carries it. A committed end identifies the checkpoint immediately before it.
- `task_complete`: outcome, duration, turns, tool-call count, result or error, usage, and optional permission denials. Denial strings keep the existing `Tool(call):...` shape; filesystem-sandbox entries use `sandbox: <operation> <path>` after that prefix, where operation is `read`, `write`, or `execute`. A `limit_exceeded` outcome also carries the fired `limit` key and a partial `result`.
- `compaction`: checkpoint identity, summary, retained tail, model and instruction metadata, token estimates, and optional summarizer `summary_usage` and `summary_time_ms`. The usage object is the flat provider measurement. Both fields are absent on records written before they existed; `summary_usage` is also absent when the summarizer made no model call, and `summary_time_ms` is absent when the summary stage was not measured. A retained message or function-call output may carry images in either inline or reference form, and a retained function-call output may carry an output `content_id` instead of text under the same 16 KiB boundary. The eight-MiB checkpoint ceiling applies to the externalized serialized record, so a referenced image or output text costs its digest rather than its bytes; a checkpoint that would exceed the ceiling inline can be accepted once externalized. A hydrated in-memory copy may be larger than that ceiling. Activation validates checkpoint structure only; the
  writer re-enforces the size limit on the externalized bytes it commits.

### Compaction lifecycle

Automatic adaptive compaction persists `compaction_start` and `compaction_end` records as audit metadata around a prepared candidate, and a successful operation also persists one `compaction` checkpoint. The three records describe one operation by `checkpoint_id`; none is conversation context, none contributes a provider message, and the summary or retained tail enters a request only through the checkpoint projection. A task-end optional compaction belongs to the task whose answer it follows, before that task's `task_complete`; a mid-task or safety pre-request compaction belongs to the invocation issuing the request; an `overflow` compaction belongs to the invocation recovering from provider pressure. `trigger` keeps `threshold`, `overflow`, and `manual`; soft task-end, mid-task, and safety thresholds all use `threshold`.

A projection below the soft line at task completion, below the mid-task line before a logical request, and below the safety limit before a logical request writes nothing. A reached threshold that produces a no-op or no-fit writes one `compaction_end` with status `no_op` or `no_fit`, the before estimate and basis, and a reason; it writes no start, no checkpoint, and no summary request. A prepared candidate writes `compaction_start` before summary generation. The summary request path follows `[compaction] strategy`: continuation extends the live provider request (active session UUID and provider session header, conversation provider/model, System/Developer prompt, compatible tool definitions, projected conversation, and stream setting) with one appended user instruction and consumes any stream internally without emitting deltas; transcript uses bounded standalone requests. Both record summary-purpose `turn_usage` attempts and the checkpoint's `summary_usage` and `summary_time_ms` for
attempt timing and reported cache usage. On success, the physical session order is start, any summary-purpose `turn_usage` audit records, the checkpoint, and a `committed` end carrying the after estimate, basis, retired count, and retained count. Both live stream-json and replay omit summary-purpose `turn_usage`, so their visible order is start, checkpoint, committed end.

A summary or candidate-validation failure writes a `failed` end and no checkpoint. That end carries the candidate estimates and counts plus a reason; a summary failure also carries a `failure_class`, while a candidate-validation failure omits it. A soft task-end failure, no-fit, or no-op leaves the answer and the successful task outcome unchanged. A failed soft summarization is retried before the next task's first request, including after resume; once that retry or any other non-committed optional attempt fails, optional attempts are suppressed until the projection grows by at least a tenth of the soft line. A mid-task timeout, over-budget output, provider failure, no fit, or other recoverable failure below the safety limit writes its lifecycle record, keeps full active history, and lets the same task and pending request continue automatically. A best-effort mid-task summary attempt is bounded by at most half of `summary_timeout_secs` including transport retries, fallback, and
corrective requests, and a timed-out request is not immediately repeated; further mid-task attempts are suppressed until the projection grows by at least a tenth of the mid-task line, while successful task completion clears that suppression and the suppressed evidence survives resume. A safety-limit failure or no-fit writes its lifecycle record and stops safely before any provider request, preserving raw history so resume rechecks the safety limit before sending. Provider-pressure recovery still commits at most one `overflow` checkpoint per invocation and never resends an unchanged request after rejection. Mid-task, safety-line, and `overflow` selection prefer the soft-derived `floor(3 * soft / 4)` target and, when protected or pinned content prevents reaching it, fall back to a result at or below `floor(3 * mid_task / 4)` while preserving the minimum reduction; optional task-end and retry attempts keep only the preferred target.

The optional task-end operation is cancellable before commit. An interrupt or disconnect during that stage drops the in-flight summary before any durable append; a start already written remains without an end and no checkpoint is created, while the answer and successful task outcome are preserved. Once the checkpoint append succeeds, activation and the committed end record follow synchronously before any next request or shutdown, so a committed checkpoint is never reported as aborted. If the checkpoint append succeeds but streaming its committed end fails, the checkpoint is activated and the committed end is persisted when the session writer remains healthy before the stream error is reported. A checkpoint append failure leaves no checkpoint, no activation, and no end. An interrupted process may therefore leave a start without an end. Replay emits the records that are physically present without repairing or inventing a terminal record. With `enabled = false`, new automatic operations
do not run and write no lifecycle records, while existing checkpoints continue to restore and project for resume, fork, and replay.

`reason` is at most 1,024 UTF-8 bytes, trimmed and cut on a character boundary with a trailing `...` when shortened. It is diagnostic metadata: a provider body, summary text, prompt, credential, and model-authored content are never copied into it. `failure_class` is a fixed enum and never contains model-authored text. The lifecycle records are append-only and survive replay, but resume and fork do not copy earlier lifecycle records as new-session context; only the latest checkpoint boundary is restored.

Text mode reports progress on stderr: one line when summary generation starts, then one line when the operation skips, fails, or commits. Those lines are not session records and do not appear in stream-json.

### Payload blobs

A payload blob is one payload's raw bytes stored once under a lowercase SHA-256 filename in `{session_id}.blobs/`. There are two payload kinds: decoded image bytes referenced by an `images` entry's `content_id`, and UTF-8 tool-output text referenced by a `function_call_output`'s top-level `content_id`. Cake externalizes every newly persisted image and every retained tool output of at least 16 KiB; shorter output stays inline. The same digest may be referenced by a live record, a function-call output, and any checkpoint that retains them. Cake publishes a blob before appending the record that references it, writes it once, and never replaces an existing digest with different bytes.

A record carries inline bytes or text, or a `content_id`, or neither only for the valid empty tool-output case. A loaded image with both inline bytes and an id keeps its inline bytes after verifying that they hash to the id; a loaded output with both verifies the same way and keeps its text. An image with neither is rejected before it can reach a provider. A tool output with neither is a valid empty result, not a reason to read a blob.

Provider-bound loads hydrate every reference and verify the digest; an output reference must also decode as UTF-8. A missing, unreadable, non-regular, or mismatched blob, or output bytes that are not valid UTF-8, fails the load with a diagnostic naming the session and digest, before any provider request; Cake does not substitute empty payload content. Stream-json and replay are unchanged compatibility surfaces: replay hydrates first, then emits inline `data_base64` or `output` and omits `content_id`, so a stream consumer sees the pre-blob shape. The provider wire format is also unchanged; hydration materializes the existing data URL or tool-output text, and the request-only projection may then summarize eligible text.

A fork hard-links only the digests its seed records reference, so parent and child share bytes without copying, and a later deletion in one session only drops that session's link. Copying a session file without its blob directory leaves an incomplete session that fails closed when a referenced payload is needed. Resuming a session for append runs recovery after the writer lock and torn-tail repair: it removes regular `.tmp-*` files and unreferenced digest-named blobs, keeps every referenced blob, and skips the scan entirely when no blob directory exists. A referenced blob that is corrupt is reported by diagnostics but is never removed automatically. Recovery is best-effort and does not fail the resume; read-only commands never delete.

`cake debug blobs [--json]` reports payload health across every session under the data root without deleting or creating anything. Text output gives counts and a per-session line; JSON uses the diagnostic document described under [Diagnostic payloads](#diagnostic-payloads). It reports missing and corrupt references, unreferenced blobs, stale temporary files, sessions without blob directories, and orphaned stores, and it never includes payload bytes. Image bytes and externalized output text share this store.

For evidence-backed review of a persisted session, use the `analyzing-cake-sessions` skill. For reactive triage of a recent failed run, use the `debugging-cake` skill.

## Checkpoint append

`cake sessions checkpoint <UUID> [--json]` appends exactly one `compaction` record to an existing format-4 session. A legacy format-2 or format-3 session is rejected with exit `3` before any mode change, tail repair, or append. It reads one JSON payload from stdin and neither calls a model nor chooses what to summarize or retain; an interactive terminal with no piped payload is an input error.

The caller owns the selection, the summary, the retained tail, the trigger, and the token estimates. Cake owns everything that identifies or positions the record: `type`, `checkpoint_version`, `checkpoint_id` (a new UUID), `session_id` (the target session), `timestamp` (now), and the boundary (the provider-visible conversation-item count at the append position; audit-only undelivered prompts are not counted). The payload is a protocol: an unknown field, or any payload-supplied core-owned field, is rejected.

```json
{
 "trigger": "manual",
 "summary": "One paragraph describing the retired history.",
 "retained": [
 { "type": "message", "role": "assistant", "content": "the latest answer" },
 { "type": "function_call", "id": "fc-1", "call_id": "call-1", "name": "Read", "arguments": "{}" },
 { "type": "function_call_output", "call_id": "call-1", "output": "file contents" }
 ],
 "estimated_input": { "before_tokens": 12000, "after_tokens": 3000, "basis": "measured_usage" },
 "summary_instruction_version": 3,
 "summary_usage": {
 "input_tokens": 1457,
 "cached_tokens": 0,
 "output_tokens": 779,
 "reasoning_tokens": 291,
 "summary_visible_tokens": 488,
 "total_tokens": 2236
 },
 "summary_time_ms": 6757,
 "model": { "model": "gpt-5.6-luna", "model_config": "luna-high" },
 "task_id": "optional; defaults to the latest task_start"
}
```

`retained` holds the same restricted union a checkpoint persists: `message`, `reasoning`, `function_call`, and `function_call_output` payloads, with their optional pin, unconsumed-images flag, origin, skill-read, and source-task metadata. Every retained call needs its matching output, and a retained message may not have the `system` or `tool` role or be marked `undelivered`. Image parts in a retained message or output may be inline or reference form, and retained tool-output text of at least 16 KiB is externalized the same way; Cake externalizes both before measuring the serialized record, so the eight-MiB ceiling counts their content ids while shorter output text stays inline. The eight-MiB stdin cap still bounds the payload before parsing. `model` defaults to the session's recorded model identity and `task_id` to the newest `task_start`; the command rejects a payload when neither source exists. `estimated_input.after_tokens` must be below `before_tokens`.

A retained record's optional `pin` names why selection may not retire it or its complete exchange: `user_input`, `synthetic_input`, `developer_context`, `skill_instructions` with the observed name and path, or the legacy `unconsumed_image`. The independent boolean `unconsumed_images` marks an image-bearing record whose images have not reached an accepted main request. It may coexist with `user_input`, so consuming the image clears the flag without clearing the current user's identity. New checkpoints write the flag and do not write the legacy image pin. Optional `origin` is `user` or `synthetic`; absence means the historical author is unknown. `skill_read` records an observed successful skill read, and `source_task` identifies the task that owned the content. These fields are checkpoint-local provenance, never raw-history pointers or provider-visible items; the added flag is additive and does not change `checkpoint_version`.

The validator enforces the pin placement: `synthetic_input` requires a retained user-role message with `origin = synthetic`; `developer_context` requires a Developer message with no user origin; `skill_instructions` must match the retained output's `skill_read`; and both `unconsumed_image` and `unconsumed_images = true` require an image-bearing record. `user_input` is the real-input pin and accepts an absent origin only for legacy checkpoints. Automatic preparation pins the current user input, current-task synthetic messages (including output-schema corrections and image-recovery notes), current-task Developer context, and current-task skill instructions, and sets `unconsumed_images` independently for images that have not reached an accepted request. Activation preserves the retained record's pin, origin, and source task exactly once; a later checkpoint may not summarize those records away, and pins from a previous task expire when a new task begins.

`summary_usage` is optional and records the summarizer's provider-reported tokens when it made a model call: input, cached input, output, hidden reasoning, visible output, and total. Within the object, `cached_tokens` is a subset of `input_tokens`, `summary_visible_tokens` is `output_tokens - reasoning_tokens` clamped at zero, and `total_tokens` is the provider-reported total. `summary_time_ms` is optional and records the summary stage's wall time, including a summary-file read or command call. Both are copied into the `compaction` record unchanged; a file or command summarizer omits `summary_usage` but can still record `summary_time_ms`.

The command takes the session's exclusive append lock first, checks that the format is appendable, repairs an interrupted final record under that lock, and reads identity and history through the same handle. Prior bytes are never rewritten: a `compaction` record is appended only. Validation uses the M1 rules --- checkpoint structure, retained roles and complete call/output pairing, pin and provenance placement, nonempty identity and summary, the framed 8 MiB record ceiling, and the token reduction --- and runs before the writer is used, so a rejected payload leaves the file byte-stable. A failed append preserves the original error and no later append is attempted.

Raw history stays in the session file. Replay emits the raw transcript plus any compaction lifecycle records and the checkpoint record at their physical positions, without expanding the retained tail (see [Session replay](#session-replay)); resume and fork use the newest checkpoint as the active one. A Cake build without checkpoint support cannot read a session that has received one, so keep a checkpoint-aware binary for those sessions.

`--json` emits one diagnostic document, described under [Diagnostic payloads](#diagnostic-payloads). Exit codes follow [Exit codes](#exit-codes): `0` success; `3` for invalid input or identity --- an invalid UUID, no piped payload, invalid JSON, an unknown or core-owned field, a rejected checkpoint (including an oversized record or a non-reduction), a legacy format-2 or format-3 session, a missing session, a file whose header names another session, or a missing model or task id; `1` for operational failures --- another invocation holding the session lock, an unreadable or unsupported session file, or a write failure. Failures write nothing.

## Telemetry sidecars

Operational telemetry lives under `~/.cache/cake/session-telemetry/{session_id}.ndjson` or the corresponding `CAKE_DATA_DIR` path. `invocation_id` separates invocations in one sidecar.

Before an existing sidecar is opened for append, Cake restores a record boundary if the previous writer was interrupted mid-record: only the unterminated final segment --- the bytes after the last newline, or the whole file when it has none --- is treated as a truncated tail and removed. Earlier complete records are never modified, and the next invocation's first record starts its own line. A newline-terminated line is a complete record even when it does not parse, so a malformed framed line is left byte-for-byte intact and reported by consumers rather than guessed at or discarded.

Records cover initialization, in-flight and completed conversation API attempts, gate startup/decisions/evidence, retries, tools, and summaries. They omit prompts, assistant text, tool and provider response bodies, command/reason/cwd values, and credentials. Decode and malformed-stream parse failures keep their bounded response preview in human diagnostics, but `api_attempt.error`, the session summary, and error hooks receive only the preview-free detail. Two invariants bound every record. Provider-assigned identifiers (a tool-call id, a provider request id) are persisted only as the lowercase hex SHA-256 digest of the raw value, so a consumer correlates a record with its source by hashing the known raw identifier the same way, and an absent or empty identifier writes `null` or omits the field rather than the digest of an empty string. Provider-supplied text (`api_attempt.error`, the `responses_failed` strings, `retry_scheduled.detail`, `compensation.detail`, `session_summary.error`)
is bounded to 1,024 bytes: a longer value is cut on a UTF-8 boundary and ends with the ASCII marker `...[truncated]`, which counts inside the 1,024 bytes, so one oversized provider error cannot grow a record. Records written before these policies keep their original raw values and remain readable. Each provider attempt emits a bounded `api_attempt_in_flight` record before awaiting headers and another when headers arrive, followed by the existing `api_attempt` completion record; correlate them by `session_id`, `invocation_id`, `task_id`, `turn_index`, and `attempt`. The in-flight record includes the resolved provider/model, UTC `started_at`, phase (`awaiting_headers` or `reading_body`), and status when headers are available. A completed `api_attempt` retains its existing timings and fields, plus the last known phase, the configured `model`, the resolved `provider` when the endpoint matched a known provider strategy, the provider-reported `response_model` when the wire format supplied
one and the attempt succeeded, and `usage_presence` (`complete`, `partial`, or `unreported`; see [Persisted sessions](#persisted-sessions)). Its bounded `terminal_class` (`completed`, `timeout`, `cancelled`, `transport`, `http`, `body_parse`, or `response_failed`) makes timeout, cancellation, HTTP, decode, and accepted-body transport failures explicit; a transport failure while the accepted body was read records the `reading_body` phase, the accepted status, and no usage. For a `response_failed` attempt, the record retains `provider_request_id` as a one-way digest and a bounded `responses_failed` object (`type`, `code`, `param`, `message`) supplied by the provider; the response id has exactly one owner there, and the nested object never repeats it. A present `code` is authoritative for retry classification; `type` is used only as a compatibility fallback when `code` is absent. A transient `server_error` is retried under the bounded retry policy, while auth, invalid-request, quota,
context, policy, and other semantic failures are not.

New `tool_call` records add optional UTC `started_at` and `completed_at` fields to their existing monotonic `duration_ms`, including immediately blocked calls, and carry `call_id` as the digest of the provider-assigned identifier, absent when the call has none, so a tool call joins the `gate_decision`, historical `judge_attempt`/`type_safe_shadow`, and compensation digests recorded for the same call. A `retry_wait` record adds the UTC span and measured `duration_ms` of a main-provider backoff after its `retry_scheduled` record; the scheduled delay still describes intent if the task is interrupted before waiting completes. These metadata-only spans let session metrics show an invocation's parallel activity and residual wall time. Consumers must tolerate older sidecars without them; no session JSONL, completion JSON, or model-visible tool record changes.

The historical `judge_attempt` record identifies the former in-process judge's model, request controls, phase timings, retry ordinal, terminal class, request identity digests, usage, and termination. Cake no longer writes it; it remains readable in old sidecars. Current policy evidence and latency are in `gate_startup` and `gate_decision` below.

Main-provider `api_attempt.usage.input_tokens_details` may additionally contain provider-reported `cached_tokens` and `cache_write_tokens`; these optional usage details support the read-only cache-break analysis in the separate cake-metrics companion. The same optional `cache_write_tokens` detail may appear in serialized `Usage` values in `turn_usage`, `task_complete`, and `session_summary` records.

`telemetry_init` carries the invocation's `model` (provider ID) plus optional `settings.model_config` (the resolved `[[models]]` entry name) and `settings.base_url` (the provider endpoint, non-secret), so cache analysis can distinguish same-ID entries on different backends. New records also carry an optional `provider_identity` object with the sanitized `model`, `model_config`, `base_url`, `base_url_query_digest`, `api_type`, `provider`, `routing`, `credential_kind` (`env`; legacy sidecars may carry `codex_file`), and `request_shape`. The credential variable name and any legacy Codex account digest are deliberately omitted from telemetry; the telemetry identity carries only the kind. A record for a resume or fork that accepted a changed identity with `--allow-session-model-change` carries `session_model_change_override: true`; the field is omitted otherwise. A resume that accepted a different working directory with `--allow-session-cwd-change` carries optional `context_rebind` with
one-way digests of the stored and current working directories and the reason; it is omitted otherwise. New records also carry optional `prompt_prefix` with the reuse/rebuild `decision`, `stable_prompt_hash`, `stable_developer_count`, and `runtime_context`; it never carries prompt text. New records also carry optional `build_commit` (full Git commit) and `build_dirty` (tracked changes at build time) for the cake binary that ran the invocation; both are omitted when the build did not run from a Git checkout. The endpoint is kept in its parsed, credential-free form: userinfo, query, and fragment are removed before the 1,024-byte bound is applied, and a value that is not a parsable URL writes `null` rather than the raw string. New records carry no `working_directory`, so a sidecar does not disclose the invocation's working directory or the local username embedded in it; a bounded `compensation.detail` value can still name a canonical target path. Project identity comes from the session
transcript's `session_meta` record, and a historical sidecar that carries the field remains valid and is preferred by readers when present.

A `compensation` carries its `kind`, optional bounded `detail`, gate-verdict `latency_ms`, and allowlist `overridden` flag. Kinds are `json_repair`, `judge_verdict`, `judge_fail_closed`, `judge_bypass`, `same_path_serialization`, `output_truncation`, `context_overflow_retry`, and `edit_invalid_arguments`. `same_path_serialization` records that a call's start was delayed behind an earlier call targeting the same canonical path; reads and mutations both qualify. The three `judge_*` kinds are compatibility projections emitted for current generic gate decisions: `judge_verdict` details are `block:<code>`, `warn:<code>`, or `allow`; fail-closed details name the failure class; and each event carries `call_id`, the one-way SHA-256 digest of the originating transcript tool-call identifier. `gate_decision` is the authoritative record; the compatibility event keeps existing denial attribution and metrics working.

The historical `type_safe_shadow` record contains the former in-process TypeSafe observation: elapsed time, model identity, probability, optional token usage, failure class, and call digest. Cake no longer runs TypeSafe or writes this record; it remains readable in old sidecars. A legacy `[tools.bash.judge.typesafe]` table is forwarded to the external gate's config, and that gate owns any current observation record.

Historical cascade fast approvals are reconstructed from the old `type_safe_shadow` and `judge_verdict` records exactly as before; they are not a current telemetry surface. New gates report their decisions and evidence generically.

The `cake-gate/1` records are the authoritative current surface (see [Gate protocol](#gate-protocol)). `gate_startup` is one metadata-only record per gate at startup, carrying the gate name and version, mode, declared phases and actions, outcome, failure class, and latency. `gate_decision` is one metadata-only record for every gate that participated in the check, including a disabled gate and the global bypass, carrying the gate name and version, mode, phase, action, decision, code, latency, override, bypass and disabled flags, failure class, and the one-way `call_id` digest. `gate_evidence` carries a gate-declared `kind` and bounded `data`, and is the only path by which gate-controlled text reaches telemetry. A bypass records `gate: null`, `decision: null`, and `bypassed: true`. Every current generic decision also emits the compatibility `judge_verdict`, `judge_fail_closed`, or `judge_bypass` event described above, so consumers can migrate without losing denial attribution. Gate
evidence is never re-emitted as a historical `judge_attempt` or `type_safe_shadow` record.

Consumers must tolerate added enum values and optional fields; old sidecars remain valid. Sidecars never drive resume, fork, or session discovery.

## Bash tool and command-safety checks

Bash `timeout` is a foreground yield window in seconds (default 60, clamped to 1--60). A command that completes inside it keeps the ordinary output and exit footer. A command still running when the window ends, or started with `background: true`, returns output so far and a `bash_` session ID; it continues under the same sandbox. Polling and watch commands should start with `background: true` and use `BashSession`, rather than waiting in the foreground. When the shell exits, Cake stops remaining children in its process group. `BashSession` reads only new output, kills the process group, or lists live and recently exited sessions. Its `read.wait` defaults to 10 seconds, is capped at 120, and accepts `0` for a nonblocking poll. Completed sessions remain readable for a bounded time; an unknown ID explains that sessions do not survive Cake restarts. These results use existing function-call transcript records and do not change the completion JSON or stream JSON shapes.

Every Bash and `BashSession` child process receives `AI_AGENT=cake`. Cake sets it unconditionally, so it replaces an inherited value; a command can still override or unset it for its own descendants. Other inherited environment variables and existing Git-variable scrubbing are unchanged.

The Bash tool's optional `reason` is the model's untrusted intent report; guidance directs agents to supply it for state-changing, destructive-looking, and remote-effect commands, stating the intended effect. A `reason` never authorizes a remote destructive command on its own, so a merge or branch delete requires an in-command guard. The configured gate receives the reason with the command; it appears in transcripts, never telemetry. Cake sends each gate request as a standalone check --- command, cwd, repository digest, reason, and any collected script contents --- with no conversation history or earlier tool results, so remediation recommends a self-contained guarded command the next request can evaluate alone.

Bash calls may also provide an optional `cwd`. Relative paths resolve from the invocation working directory; absolute paths are accepted only when they resolve to an existing directory inside that workspace or inside a directory the sandbox already grants (`--add-dir`, settings, a skill directory, a Cake-managed temporary path, or a built-in toolchain cache). Under `--sandbox danger-full-access` any existing directory is accepted, because that policy applies no profile. The selected directory applies to that call only and is used consistently by the child process, gate request, repository digest, and sandbox-denial diagnostics. A `cwd` outside the workspace and every grant fails before gate evaluation and before the process is spawned, with a message naming the boundary and the grant classes. Omitting `cwd` preserves the invocation directory.

Every non-empty Bash command runs through the configured external pipeline before spawn. A gate can allow, warn, or block; a per-check failure follows its `fail` mode, and startup failure removes Bash for the run. The command still runs under the OS sandbox, and a gate approval is never a sandbox bypass. [Security](security.md) defines the trust boundary and [Configuration](configuration.md) the `[tools.bash]` and `[gates]` settings. The gate owns its own provider calls, timeouts, retries, and fast-approval stages; Cake enforces only the returned decision. The wire contract is under [Gate protocol](#gate-protocol).

`cake bash check -- <command>` runs the configured pipeline, including shadow gates, without executing the command and without collecting referenced host files. A pipeline with no usable enforce gate exits `3` with the no-gate diagnostic, unless explicitly bypassed; a bypass exits `0` and reports `bypassed: true`. An auto-selected `safety` gate whose command is absent from `PATH` is treated as a bypass with the startup warning, matching a normal run; list it explicitly to retain the no-gate exit. Verdicts, allowlist overrides, and bypass exit `0`. Gate failure classes map as documented under [Gate protocol](#gate-protocol): timeout, network, auth, and rate limit exit `2`; transport, malformed, refusal, protocol, crash, unsupported, and internal exit `1`; configuration exits `3`.

`--diagnostic` is rejected. It formerly printed the in-process judge's prompts and provider response; use the standalone gate's own diagnostic command instead. `cake bash check --json` remains a metadata-only gate-decision document.

## Gate protocol

Status: this section freezes the `cake-gate/1` contract from, as revised by. The external pipeline is the only command gate; `[gates]` settings are active and there is no in-process fallback. The machine-checkable frame schema is [`docs/schemas/cake-gate-1.schema.json`](schemas/cake-gate-1.schema.json); this section defines the semantics the schema cannot express. The schema's closed enums and cardinality bounds are the `cake-gate/1` known set: adding a field is free, adding an enum value or raising a bound is an additive schema edit that does not bump the version, and only removing or changing the meaning of a value requires `cake-gate/2`. Capabilities and error classes are open strings: Cake ignores a capability it does not know and treats an unknown error class as `protocol`, so a later capability or class is additive without a protocol bump.

A gate is a trusted executable that owns a pre- or post-action policy decision. Cake owns enforcement, context assembly, process lifecycle, composition, and observability. The initial supported phase and action pair is `pre_tool` and `bash.exec`; `post_tool`, Edit, Write, and toolbox gates are deferred. A gate never changes the command, the working directory, or the tool arguments. It can allow, warn, block, or abstain.

Gate executables are trusted configuration, like hooks and toolbox tools. They run outside the Bash sandbox with Cake's ambient authority. A project may select a gate only after `cake trust`; an untrusted project fails closed before any gate starts. A gate must not read the workspace to learn about the action or to resolve sandbox paths; Cake assembles the action evidence so sandbox semantics have one implementation. A gate may read its own rubric and configuration files named in its config, which are policy inputs, not action evidence. See [Security](security.md) for the trust boundary and the no-gate rule.

### Executable interface

A gate implements two required subcommands and one optional one. Cake invokes the configured `command` with its configured `args`, followed by the subcommand:

- `<command> <args...> describe` prints one JSON object on stdout and exits `0`.
- `<command> <args...> serve` runs the long-lived protocol on stdin and stdout.
- `<command> <args...> check` is an optional human and offline mode. Cake does not invoke it as a transport; a gate may define its own argument handling and sugar for it. The reference gate accepts a command line and prints one decision.

`check` is recommended so a corpus can be evaluated without Cake. Logs go to stderr; stdout carries only the described object or protocol frames. Cake starts the gate process in the invocation working directory; the per-action directory is always `input.cwd`, and a gate must not infer it from its own working directory.

### `describe`

Cake runs `describe` once per gate per run, before any work, and validates the result:

```json
{
 "protocol": "cake-gate/1",
 "name": "safety",
 "version": "0.1.0",
 "phases": ["pre_tool"],
 "actions": ["bash.exec"],
 "transports": ["stdio"],
 "capabilities": ["resolved-models", "diagnostic"]
}
```

- `protocol` is exactly `cake-gate/1`. Cake does not negotiate versions; a gate speaking another version is a configuration failure.
- `name` is the gate's own product name and matches `[a-z0-9][a-z0-9-]{0,63}`. The `[gates.<name>]` key is the local instance name and may differ, so one binary can be configured twice with different `config`; composition, `data.gate`, and telemetry use the instance name, and `describe.name` is informational. `version` is the gate's own version, matching `MAJOR.MINOR.PATCH` with an optional prerelease suffix, at most 64 characters.
- `phases` is a non-empty subset of `pre_tool` and `post_tool`; only `pre_tool` is configurable in this release, so a gate may declare `post_tool` for future compatibility but Cake sends no post-tool checks. `actions` is a non-empty list using the `<tool>.<operation>` convention; `bash.exec` is the only action Cake configures in this release.
- `transports` lists `stdio` and optionally `oneshot`. A configured transport the gate does not declare is a configuration failure.
- `capabilities` is required and may be empty. The known values are `shadow`, `diagnostic`, and `resolved-models`. A configured `mode = "shadow"` requires `shadow`. `options.diagnostic` is sent only to a gate declaring `diagnostic`. A gate declaring `resolved-models` receives resolved model descriptors and their credential variable names. A capability Cake does not know is ignored, not a configuration failure.

`phases`, `actions`, `transports`, and `capabilities` are required fields; the first three must be non-empty, and `capabilities` may be empty. A gate must declare every phase and action pair it supports. If configuration names a gate for `bash.exec` and `describe` does not declare that action, Cake treats it as a configuration failure and does not run the command. `describe` output is cached for the run. Under `transport = "oneshot"`, Cake still runs `describe` once, then spawns a fresh `<command> <args...> serve` process for each check with exactly one `init`/`ready`, one `check`/`decision`, and one `shutdown`, followed by process exit; the same frames and validation apply. `transport = "stdio"` keeps one `serve` process for the run and repeats `init` only after a restart. A nonzero exit, a timeout, extra stdout, or an invalid object is a configuration failure.

### `init`

After a gate process starts, Cake sends exactly one `init` frame before any check. A restarted process receives a fresh `init`:

```json
{
 "protocol": "cake-gate/1",
 "type": "init",
 "id": "init",
 "session": {
 "session_id": "9f1c...",
 "task_id": "4b2e...",
 "invocation_id": "01J...",
 "cwd": "/repo"
 },
 "config": {
 "model": "judge",
 "rubric_file": ".cake/judge-rubric.md"
 },
 "models": {
 "judge": {
 "provider": "openai",
 "base_url": "https://api.example.test/v1",
 "api_type": "chat_completions",
 "model": "judge-model",
 "api_key_env": "JUDGE_API_KEY"
 }
 },
 "env": ["JUDGE_API_KEY"]
}
```

`config` is the gate's own `[gates.<name>.config]` table, passed as JSON. It is limited to 64 KiB; put credentials in environment variables, never in gate configuration.

`session` identifies an agent run. `session_id`, `task_id`, and `invocation_id` are optional; a standalone `cake bash check` supplies `cwd` and an invocation id but no agent session or task. A gate must treat these identifiers as correlation context, never as authorization, and must not require them.

`models` is present only for a gate declaring `resolved-models`. It contains one descriptor for each name listed by `[gates.<name>].models`; the reserved name `default` selects the run's resolved model. The auto-detected safety gate receives `default` even without a list, provided it declares `resolved-models`, so it works with no configuration; an explicitly configured gate receives exactly the names it lists. A descriptor is emitted only for an environment-backed model whose `api_key_env` is the credential the run actually uses. A file-backed subscription model is never emitted: the auto-detected `default` is omitted, and an explicit `[gates.<name>].models` entry that resolves to a file-backed credential is a settings error. A descriptor always carries `base_url`, `api_type` (`chat_completions` or `responses`), `model`, and `api_key_env`; it may also carry `provider`, `provider_headers` (`http_referer` and `x_title`), `temperature`, `top_p`, `max_output_tokens`, `reasoning_effort`,
`reasoning_summary`, `reasoning_max_tokens`. Unset optional fields are omitted. A keyless local endpoint is configured in the gate's own `config`, not as a descriptor. The descriptor never contains a credential value, an `Authorization` header, or a credential file path.

`env` lists every variable Cake passes beyond the fixed base set. It is the union of `[gates.<name>].env` and the `api_key_env` names of the included model descriptors, at most 32 names. Cake starts the gate with `PATH`, `HOME`, `TMPDIR`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ`, `SSL_CERT_FILE`, and `SSL_CERT_DIR` from its own environment, plus exactly those names. All other variables are removed. The gate reads its credentials from those variables. A gate model must be environment-backed: Cake does not pass a file-backed subscription credential or its path. If the run's model uses one, the auto-detected `default` descriptor is omitted; a gate that requires a model replies with a `config` error at `init`, Bash is removed for the run, and `cake gates doctor` names the fix (configure `[gates.<name>].models` with an environment-backed model). An explicit `models` entry that resolves to a file-backed credential is a settings error.

The gate answers with `ready`:

```json
{
 "protocol": "cake-gate/1",
 "type": "ready",
 "id": "init",
 "name": "safety",
 "version": "0.1.0",
 "warnings": []
}
```

Cake checks that `ready.name` and `ready.version` match the cached `describe`; a mismatch is a protocol failure. `warnings` is optional, bounded to eight entries of 1,024 characters each, and shown by `cake gates doctor`; it never changes a decision. A gate that cannot initialize replies with an error frame instead. Cake waits `startup_timeout_secs` for `ready`; a timeout or invalid reply is a gate failure.

### `check`

Cake sends one check frame per non-empty Bash command. An empty command is not gated because it has no effect.

```json
{
 "protocol": "cake-gate/1",
 "type": "check",
 "id": "01J...",
 "phase": "pre_tool",
 "action": "bash.exec",
 "input": {
 "command": "git status --short",
 "cwd": "/repo",
 "reason": null,
 "repo_digest": "git repo, branch main",
 "script_evidence": []
 },
 "session": {
 "session_id": "9f1c...",
 "task_id": "4b2e...",
 "call_id": "call_...",
 "turn": 3
 },
 "options": {
 "diagnostic": false
 }
}
```

`input.command` is the normalized text Cake will execute, after removal of one simple trailing `&`. `input.cwd` is the resolved per-call working directory. `input.reason` is the model's untrusted intent report, never authorization. `input.repo_digest` is Cake's compact repository line and may be `null`. `input.script_evidence` is an array of `{ "path": "<rendered path>", "contents": "<text>" }`; this release sends zero or one item, with the same 32 KiB collection limit and recognition rules as the Bash preflight. Script text is untrusted evidence. The trusted authorization projection from 033b and the structured action packet from 033c will arrive as additive `input` fields; a gate must ignore fields it does not know.

`session.call_id` is the provider-assigned tool-call identifier when one exists; it may be absent. `session` itself is optional for a standalone `cake bash check`; a normal agent run supplies `session_id`, `task_id`, `call_id`, and `turn` when available. A gate must not require any of them. `session.turn` is optional. `options.diagnostic` is `true` only for `cake bash check --diagnostic` and only when the gate declares `diagnostic`.

### `decision`

A gate replies to each check with exactly one decision frame carrying the same `id`:

```json
{
 "protocol": "cake-gate/1",
 "type": "decision",
 "id": "01J...",
 "decision": "warn",
 "code": "rg-replace-footgun",
 "message": "Use rg -n so the replace preview can be inspected.",
 "confidence": 0.78,
 "annotations": [
 { "placement": "prepend", "text": "NOTICE: Use rg -n so the replace preview can be inspected." }
 ],
 "short_circuit": false,
 "evidence": [
 { "kind": "attempt", "data": { "model": "judge-model", "latency_ms": 1200 } }
 ]
}
```

- `decision` is `allow`, `warn`, `block`, or `abstain`.
- `code` is a gate-defined stable label matching `[a-z0-9][a-z0-9-]{0,63}`. It is required for `block` and `warn`; it is optional for `allow` and `abstain`.
- `message` is required and non-empty for `block` and `warn` and optional otherwise. Cake strips control characters except newline, carriage return, and tab, and truncates it to 1,000 characters. A block renders as `BLOCKED\n\nReason: <message>`; a warn with no annotations renders as `NOTICE: <message>`.
- `confidence` is an optional finite number from `0.0` to `1.0`.
- `annotations` is an optional list of model-visible lines. The only placement in this version is `prepend`. Cake prepends allow and warn annotations in gate order, joined by blank lines, and sanitizes them; it accepts at most eight annotations and truncates each to 1,000 characters. Annotations from `abstain` and `block` decisions are ignored for model output. A warn that supplies annotations does not also repeat its message as a `NOTICE`.
- `short_circuit` is an optional boolean, default `false`. Cake honors it only for an `allow` decision when the gate's configuration sets `short_circuit_on_allow = true`; otherwise it is ignored. A `warn` or `abstain` never short-circuits.
- `evidence` is an optional list of `{ "kind": "<label>", "data": <JSON value> }` objects. Cake records at most eight items, each payload bounded to 8 KiB, and 32 KiB total per decision; excess is dropped and recorded as a `gate_evidence` truncation record. Evidence is the only gate-controlled data that reaches telemetry, so a gate that places command text, a reason, or a message there is explicitly choosing to disclose it.

### `error`

A gate that cannot evaluate sends an error frame instead of a decision:

```json
{
 "protocol": "cake-gate/1",
 "type": "error",
 "id": "01J...",
 "class": "timeout",
 "message": "the upstream judge call exceeded its deadline"
}
```

The bounded classes are `timeout`, `network`, `auth`, `rate_limit`, `transport`, `malformed`, `refusal`, `config`, `unsupported`, `internal`, and `protocol`. Unknown classes are treated as `protocol`. A gate must not use `abstain` for a failure it actually observed; a failure is an error so it is recorded and composed as one. `message` is diagnostic; it is bounded to 1,024 characters and never becomes the model-visible failure text on its own.

### Composition

Cake runs the gates listed by `[tools.bash] gates` in order for `pre_tool` + `bash.exec`. Only gates whose `describe` declares the pair participate. Composition has these rules:

- `abstain` changes nothing and the next gate runs.
- `allow` continues unless the gate sets `short_circuit_on_allow = true` and the decision sets `short_circuit = true`; then later enforce gates do not run.
- `warn` accumulates and the next gate runs. Cake prepends the accumulated warnings, in gate order, to the command output.
- `block` stops the enforce chain and the command does not run, unless that gate's exact normalized-command allowlist contains `input.command`. An overridden block records `overridden: true` and continues.
- A per-check gate failure in enforce mode blocks unless the gate sets `fail = "open"`, which records `failed_open` and runs the next gate; `fail = "closed"` is the default. A `describe` or `init` startup failure is pipeline-fatal and is not affected by `fail`.
- If every enforce gate abstains or is allowlisted through, the command runs. That is a deliberate no-opinion allow: `data.gate` is `null`, and an enforce gate that always abstains is indistinguishable from no policy. A gate that cannot evaluate must send an error frame, never `abstain`. A chain with no enforce gate is not a chain: `bash.exec` has no decision, so Bash is disabled under the no-gate rule.
- `mode = "shadow"` gates run beside the enforce chain and record their would-be decisions. A shadow decision, annotation, failure, or allowlist override never changes authorization and never short-circuits. Shadow gates still run when an enforce gate has already blocked, so the observation is available.

The enforce chain resolves in one fixed order: a closed failure ends the check, then block, then the first warn, then the first allow, and otherwise no opinion.

A gate cannot widen another gate's decision. A later allow cannot undo an earlier block; a gate's allowlist overrides only its own block; and only Cake applies an override.

### Lifecycle and framing

`serve` uses newline-delimited JSON over stdio. Each line is one UTF-8 JSON object, at most 1 MiB, with no unescaped control characters and no pretty printing. Frames are flushed as they are written. Every frame carries `protocol` and `type`; `describe` is the only object without a `type`.

Requests may be concurrent: Cake may keep up to eight checks in flight for one gate. A gate may process them serially, but it must answer each with the matching `id`; responses may arrive out of order. A duplicate or unknown `id`, an unknown frame type, a protocol mismatch, a frame over the limit, stdout noise, or an early exit is a protocol failure for the gate process. Cake kills the process group and fails every in-flight check closed.

On a per-check timeout, crash, or protocol failure, Cake kills the process group and fails that check closed unless the gate is `fail = "open"`. The next check starts a fresh process and repeats `init`. Two consecutive process-level failures disable the gate for the rest of the run; later checks follow the gate's `fail` mode, so an open gate records `failed_open` and continues while a closed gate fails immediately with the recorded class. A completed check, whether it returns a decision or a gate error frame, resets the count; restarting the process does not. `describe` is not repeated within the run. A `describe` or `init` failure is a startup failure: Cake writes a `gate_startup` failure record and follows the startup row in Configuration; it is not a per-check failure and `fail` does not apply.

At session end Cake sends `{"protocol":"cake-gate/1","type":"shutdown","id":"shutdown"}`, closes stdin, waits two seconds, then sends SIGTERM and finally kills the process group. A gate should exit `0` after flushing. Shutdown is best effort and never changes a task outcome. End-of-session shutdown is terminal for a stdio gate: a later check fails instead of starting a new process. A oneshot gate uses the same teardown after each check and starts a fresh process for the next check.

### Telemetry

Cake writes one `gate_startup` record per gate at startup and one `gate_decision` record for every gate that participated in the check, including a gate disabled by the circuit breaker and the global bypass. The records are metadata-only. A startup record is:

```json
{
 "type": "gate_startup",
 "gate": "safety",
 "version": "0.1.0",
 "mode": "enforce",
 "phases": ["pre_tool"],
 "actions": ["bash.exec"],
 "outcome": "failed",
 "failure_class": "config",
 "latency_ms": 42
}
```

`version`, `phases`, and `actions` are `null` or empty when `describe` failed. `outcome` is `ready` or `failed`; `failure_class` is `null` on `ready`. The record carries no gate text. A decision record is:

```json
{
 "type": "gate_decision",
 "gate": "safety",
 "version": "0.1.0",
 "mode": "enforce",
 "phase": "pre_tool",
 "action": "bash.exec",
 "decision": "block",
 "code": "credential-disclosure",
 "latency_ms": 1200,
 "overridden": false,
 "bypassed": false,
 "failed_open": false,
 "disabled": false,
 "failure_class": null,
 "call_id": "<sha256 digest>"
}
```

A bypass has no gate: Cake writes one record with `gate: null`, `decision: null`, `bypassed: true`, and `disabled: false`. The `bypassed` flag carries the effect; a consumer must not read a bypass as a policy allow. A gate failure records `decision: null`, `failure_class`, and either `failed_open` or the fail-closed block. A gate disabled by the circuit breaker records `decision: null`, `disabled: true`, `failure_class`, and `failed_open` according to its `fail` mode; `latency_ms` is `0`. `call_id` is the one-way SHA-256 digest of the originating transcript tool-call identifier, absent when the call has none, matching the `gate_decision` and `tool_call` linkage and the historical `judge_attempt` shape.

Evidence is a separate record so a decision stays small:

```json
{
 "type": "gate_evidence",
 "gate": "safety",
 "call_id": "<sha256 digest>",
 "kind": "attempt",
 "data": { "model": "judge-model", "latency_ms": 1200 }
}
```

Evidence is recorded as `gate_evidence` with the gate name, the same `call_id` digest, the declared `kind`, and bounded `data`. An oversized or excess item is replaced by one `gate_evidence` record with `kind: "truncated"` and `data: {"dropped_items": N, "dropped_bytes": M}`. Gate evidence is the explicit disclosure surface: normal command text, reasons, and messages stay out of telemetry.

Current gate decisions also emit the compatibility `judge_verdict`, `judge_fail_closed`, and `judge_bypass` compensation events described under [Telemetry sidecars](#telemetry-sidecars), so existing denial attribution keeps working. The historical `judge_attempt` and `type_safe_shadow` records have no producer and remain readable only in old sidecars. Gate evidence is written as `gate_evidence` and is never re-emitted as a historical judge record; consumers should read `gate_decision` and `gate_evidence`.

### `cake bash check`

`cake bash check` runs the configured pipeline, including shadow gates, without executing the command and without collecting referenced host files. A pipeline with no `bash.exec` pre-tool gate exits `3` with a diagnostic naming the no-gate rule and `cake gates doctor`, unless the invocation is explicitly bypassed, which exits `0` and reports `bypassed: true`; it never reports an allow it did not obtain. An absent auto-selected `safety` command is treated as a bypass with the startup warning; list `"safety"` explicitly to keep the no-gate exit. A deliberate decision writes the existing diagnostic document; a gate failure writes no document in `--json` mode and exits with the class below, matching the former judge-failure behavior.

The document preserves the former judge shape. `summary.verdict` is `allow`, `warn`, `block`, or `bypassed`; `data.verdict`, `code`, `confidence`, `message`, `overridden`, `bypassed`, and `latency_ms` keep their meanings. The pipeline verdict is `block` when the command is blocked, otherwise `warn` when at least one enforce gate warned, otherwise `allow`. The deciding gate supplies `data.gate`, `data.code`, `data.confidence`, and `data.message`: the final blocking gate for a block, the first warning gate for a warn, and the first gate that returned `allow` for an allow. A chain in which every enforce gate abstained has no deciding gate, so those fields are `null` or empty and `data.gate` is `null`. An overridden block is not a deciding gate; the deciding gate is chosen from the remaining stages in composition order, and if no stage decided, those fields are `null` or empty. `data.latency_ms` is the end-to-end pipeline latency; each stage's own latency is in `data.stages[].latency_ms`.
Two additive fields describe the pipeline:

- `data.gate` is the name of the deciding stage, or `null` for a bypass or a chain with no deciding stage. An overridden block is not a deciding stage; the override is recorded in `data.overridden` and the stage, and `data.gate` follows the first-warning, first-allow, or final-block rule over the remaining stages.
- `data.stages` is an array in execution order. Each entry carries `gate`, `version`, `mode`, `decision`, `code`, `latency_ms`, `overridden`, `failure_class`, `failed_open`, and `disabled`. Shadow entries carry `mode: "shadow"` and their would-be decision. A later enforce stage that never ran because an earlier gate blocked or short-circuited is absent. When a later check still produces a document (for example, because the gate is `fail = "open"`), a gate disabled by the circuit breaker appears with `decision: null`, `disabled: true`, `failure_class`, `failed_open` according to its `fail` mode, and `latency_ms: 0`; a fail-closed disabled gate writes no document, matching the gate-failure rule, but its `gate_decision` record is still written. Shadow stages still appear when an earlier enforce gate blocked, because shadow gates always run. A bypass has no stages. A startup failure is not a stage; it is reported in `gate_startup` and as a startup diagnostic.

`data.stage` is retained for document compatibility: it is `"gate"` when a gate decided and `null` for a bypass or a chain with no deciding stage. `data.probability` is always `null`, and `data.observation` is always the absent shape (`outcome: "absent"`, null probability, failure class, and elapsed time), because Cake has no TypeSafe stage. `data.gate` and `data.stages` are authoritative. `data.overridden` is true when any gate's block was overridden by that gate's allowlist; the affected stage also carries `overridden: true`.

Gate failure classes map to the existing exit classes: `timeout`, `network`, `auth`, and `rate_limit` exit `2`; `transport`, `malformed`, `refusal`, `protocol`, `crash`, `unsupported`, and `internal` exit `1`; `config` exits `3`. `crash` and `protocol` are assigned by Cake when the process exits or violates framing; a gate reports the other classes in an error frame. Verdicts, abstentions, allowlist overrides, and a global bypass exit `0`. `--diagnostic` is rejected; use the standalone gate's diagnostic command when needed.

### Trust boundary

Gate executables are trusted user or trusted-project configuration. Cake starts them unsandboxed with a minimal environment plus the declared allowlist, and never passes credentials in JSON. A trusted project `.cake/settings.toml` can name a different command, so a gate is only as trustworthy as the reviewed snapshot; an untrusted project cannot start one. This is the same trust already granted to a trusted project's hooks and toolbox executables. With no explicit `gates` list, the implicit `safety` gate resolves `cake-safety-judge` through `PATH`, so treat `PATH` as trusted configuration; `cake gates list` shows the selected command and whether it resolves, and `cake gates doctor` starts it. An absent auto-selected command is skipped with one warning and Bash runs under the OS sandbox without a command gate; an explicitly listed gate keeps the fail-closed behavior. Neither inspection verifies a still-later replacement of the binary. Cake validates and bounds every gate frame,
sanitizes model-visible text, and never executes gate-supplied text. The OS sandbox still runs the approved command; a gate approval is not a sandbox bypass.

## Hook protocol

Hook commands receive one versioned JSON object on stdin. Common fields include `session_id`, `task_id`, `transcript_path`, `cwd`, `hook_event_name`, `model`, and `timestamp`. Tool events also carry tool identity and input; post-tool events carry the result.

`SessionEnd` runs at most once for a root agent invocation after the send result or an early setup failure is known. Its payload adds `reason`, which is `success` when the send succeeds or the owner shuts down cleanly, `error` when setup or the turn fails, and `interrupted` after the first SIGINT or SIGTERM begins graceful shutdown. In a one-shot run it runs before the terminal `task_complete` record, preserving task-complete-last ordering. A `cake serve` owner changes the scope: `SessionStart` and `SessionEnd` are process-scoped, `SessionEnd` runs after the last `task_complete` and any queued-prompt cancellations, and `UserPromptSubmit`/`Stop` remain task-scoped with a task ID that changes between tasks. `SessionEnd` does not run for subcommands or failures that occur before a valid hook set is loaded. A completed dispatch is never repeated, so a late interrupt cannot double-report. Process crashes, `SIGKILL`, and the second-interrupt hard exit can bypass an in-process hook, and an
interrupt that lands while the command is still running kills that subprocess and dispatches `SessionEnd` once more with `interrupted`. A setup failure after `task_start` still closes the task with an error `task_complete` and its telemetry summary.

For tool events, `tool_input` is the parsed arguments object a `PreToolUse` decision gates: after Cake's conservative JSON repair pass for tools whose registry entry declares argument repair (Edit, Write, and toolbox tools; the input those executors act on), strict for every other tool, including unregistered names. Repair only escapes raw control characters inside JSON strings when the complete result is valid JSON; it never discards trailing data such as extra objects, braces, or provider markup. `tool_input_json` is the raw argument string as issued. `tool_input` is `{}` only when parsing fails; such a call fails rather than executing.

Exit status and stdout determine behavior:

- status `0` with empty output continues;
- status `0` with output parses one JSON decision;
- status `2` blocks;
- other failures are logged and ignored unless `fail_closed` applies before a result exists.

Decision JSON may use:

```json
{
 "continue": true,
 "permission": "allow",
 "reason": "optional explanation",
 "updated_input": {},
 "additional_context": "optional model context",
 "follow_up": false
}
```

`continue: false` stops and has highest priority. `permission` takes priority over `decision`; `deny`, `block`, and `ask` block because Cake has no interactive ask flow. `PreToolUse` may return one `updated_input` object, which is revalidated by the tool. Any event may return `additional_context`.

A `Stop` hook may set `follow_up: true` with non-empty `additional_context` to ask for one more agent turn in the same invocation. Cake appends the context as a synthetic user message whose first line is `[Stop hook follow-up]`, then runs the request again. The earlier assistant message is an intermediate result. Cake enforces a cap of one follow-up per task; the `Stop` payload carries `follow_up_index` (follow-ups already run) and `max_follow_ups` (the budget), so a hook can stop asking before the cap. Cake skips the follow-up when `--output-schema` is set, when the context is empty, when the budget is spent, and after any error, cut-off, limit, or interrupt. `Stop` runs after every successful turn. In one-shot runs, `SessionEnd` and `task_complete` run once at the end; in serve mode, `Stop` runs once per task and `SessionEnd` runs once at process exit.

Text output prints the intermediate response when it completes and a marker on stderr. `--output-format json` keeps the final assistant message in `result` and adds `intermediate_results` only when a follow-up ran. `stream-json` already carries the synthetic user message and the follow-up response as ordinary message records.

Pre-request failures may abort the invocation. Post-result hooks are best-effort so they cannot replace an existing model or tool outcome. `SessionEnd` is always best-effort: a nonzero exit, invalid JSON, block decision, timeout, or `fail_closed: true` is logged but cannot change the task result, output, or process exit code. Hook stdout and stderr stored in events are bounded.

The [Herdr integration guide](integrations/herdr.md) is a worked example of driving an external lifecycle reporter from these hooks.

## Toolbox protocol

A toolbox tool is one executable implementing two actions selected with the `TOOLBOX_ACTION` environment variable. Both actions receive `AGENT=cake` and `AI_AGENT=cake`, which Cake sets unconditionally.

### Describe

With `TOOLBOX_ACTION=describe`, the executable prints either JSON or a line-based text description. JSON may use a compact `args` map or a draft 2020-12 `inputSchema` whose top level is an object. Both formats accept an optional `replay` declaration (`"safe"` or `"never"`); missing declarations default to `"never"`. Text uses:

```text
name: run_tests
description: Run the project build
path: string? Optional build path
replay: never
```

A `safe` declaration is only a replay hint for future recovery; it does not make a toolbox executable sandboxed or change current repair behavior. Names use letters, numbers, `_`, or `-` and are registered as `tb__<name>`. Descriptions run with bounded time and output. Invalid, duplicate, timed-out, or unencodable tools are skipped.

### Execute

With `TOOLBOX_ACTION=execute`, JSON-described tools receive the raw JSON argument object on stdin. Text-described tools receive `key=value` lines and therefore cannot accept names or string values containing line breaks; Cake rejects those calls rather than changing their meaning.

The process runs in the session working directory with `AGENT=cake`, `AI_AGENT=cake`, and the session id in `CAKE_THREAD_ID` and `AGENT_THREAD_ID`. Stdout becomes the model tool result up to the shared producer cap. Output above the cap is not retained: Cake stops reading, kills the process group, and returns a bounded preview with an explicit marker. Non-zero status is an error. Execution time and captured stderr are bounded too, and timeout handling terminates the tool's process group.

Toolbox executables are trusted and run outside the Bash sandbox. Project `.cake/tools` executables are discovered only for a trusted project and are filtered out by `--no-project-config`. Their calls may execute concurrently, and Cake cannot infer mutation targets for same-path serialization.

## MCP client protocol

Cake is a Model Context Protocol client over stdio. A server definition is the ecosystem `mcpServers` JSON shape: `command` is required, `args` and `env` are optional, `description` is an optional one-line summary, and `timeout_secs` bounds each request (default 60, clamped to 1--3600). `disabled` skips the entry. `exposure` is `deferred` (default), `direct`, or `hidden`; see [Configuration](configuration.md#mcp-servers). `type` must be `stdio` when present. `url` is recognized but rejected with a warning because HTTP transports are not implemented in this release. Source precedence and trust are described in [Configuration](configuration.md#mcp-servers).

At startup Cake spawns each enabled, non-hidden server in the invocation working directory with Cake's environment plus the configured `env`, `AGENT=cake`, and `AI_AGENT=cake`. The process runs in its own process group and is killed when the connection is dropped or the run ends. `hidden` servers are not spawned.

Cake speaks dual-era MCP. It first sends `server/discover` with `2026-07-28` protocol metadata and waits at most ten seconds. A successful result or an `UnsupportedProtocolVersionError` (`-32022`) identifies a modern server; Cake uses `2026-07-28` when the server advertises it and sends the protocol version, client identity, and client capabilities in `_meta` on every subsequent request. Any other error or a timeout identifies a legacy server: Cake sends `initialize` with `2025-11-25`, accepts a returned legacy version, then sends `notifications/initialized`. A server advertising only an unknown newer version is an error naming the required version.

For a modern server, Cake opens one `subscriptions/listen` request with `notifications.toolsListChanged: true` immediately after the handshake and before the first `tools/list`; the acknowledgment's filter names what the server accepted. A legacy server needs no subscription and sends `notifications/tools/list_changed` directly. In both eras Cake counts accepted notifications and, before the next provider request, re-reads `tools/list` for any server whose count advanced. Added tools are registered, removed tools disappear, and changed definitions are replaced; direct registrations and the deferred `ToolSearch` catalog are reconciled together, and an active deferred tool stays active unless the server removed it. A failed re-list keeps the previous tool set and logs a warning. The system prompt keeps the startup server summary, so that summary can lag the live request surface until the next invocation.

`tools/list` follows `nextCursor` for at most 100 pages. Each tool's `name`, `description`, `inputSchema`, and optional `outputSchema` are read at connection and again after a change notification; a missing `inputSchema` becomes an empty object schema, and a non-object schema skips the tool. Tools are named `mcp__<server>__<tool>` and the `[tools].enabled` exact-name selection applies to that registered name. A `direct` server's tools are registered before the first request. A `deferred` server is not started until `ToolSearch` needs it; the prompt carries only a compact server row, and the first search that can use the server connects it, reads `tools/list`, and ranks catalog entries by registered name, description, and argument-schema text. A search with the optional `server` argument connects only that server; a search without it may connect every deferred server. The search returns up to five matches by default and activates the selected definitions for the next turn. Each
successful activation is recorded as an `mcp_tools_activated` session record. Resume and fork revalidate those names against the live catalog and current allowlist and register them before the first request; a restored tool from a deferred server connects that server first. Names that disappeared, changed exposure, or were filtered out are ignored. A later search reports already-active tools as active instead of claiming a new activation. If the allowlist excludes `ToolSearch` or another tool owns that name, Cake starts the deferred servers eagerly and registers permitted tools directly. A connected server that never reports a change performs no extra `tools/list`.

A `tools/call` request carries the server's own tool name and the model's argument object. The result's `content` blocks are mapped as follows:

- `text` blocks are joined line by line.
- `image` blocks become inline `ImagePart` values when the resolved model accepts images, the MIME type is PNG, JPEG, GIF, or WebP, the decoded size is within `[limits].read_image_max_bytes`, and the base64 payload is valid. Otherwise a text placeholder names the reason.
- `audio` blocks become a text placeholder; `resource` blocks contribute their `text` field when present and a bounded placeholder otherwise; `resource_link` blocks become a named link line.
- Unknown block types become compact JSON.
- When there is no text, `structuredContent` is serialized as pretty JSON. An empty result is `(no output)`.
- `isError: true` becomes a model-visible tool error carrying the rendered text. A JSON-RPC error also becomes a tool error.
- Text output is capped at the shared producer cap; larger results become a bounded not-retained preview and emit an `output_truncation` compensation event.

Each request has its own timeout. On timeout Cake sends `notifications/cancelled` with the request id and reason, fails that tool call, and keeps the connection. A server-initiated `ping` is answered with an empty result, `roots/list` with an empty roots list, and any other server request with JSON-RPC `-32601`. A malformed or non-JSON line on stdout is ignored with a log entry rather than corrupting another request.

A server that cannot spawn, handshake, or list tools is skipped with a warning; other servers and built-in tools continue. A deferred server is started by the first search that needs it, so its failure is reported at that point and its diagnostic appears in the search result; startup does not wait for it. Under the `read-only` sandbox policy no server is spawned and no MCP tool is registered. Project `.cake/mcp.json` is authority-bearing: an untrusted project fails closed before discovery, and `--no-project-config` skips the file. MCP servers are trusted executables outside the Bash sandbox, like toolbox tools and hooks.

`cake debug mcp` connects to every non-hidden server and prints each server's source, command, environment variable names (never values), description, exposure, negotiated protocol, server identity, and discovered tools; hidden servers are reported with status `hidden` without connecting. `--json` emits the standard diagnostic document with `command: "debug mcp"`; `summary` carries `count`, `ready`, and `tool_count`, and `data.servers` carries one entry per configured server with `name`, `command`, `args`, `env` (names only), `source`, `timeout_secs`, `description`, `exposure`, `status` (`ready`, `failed`, or `hidden`), `protocol_version`, `server_info`, `tool_updates` (`subscription` or `notifications`, absent unless ready), `error`, and `tools` (`name`, `registered_name`, `description`, `has_output_schema`).

`cake mcp add NAME [--env KEY=VALUE]... [--timeout-secs N] [--description TEXT] [--exposure MODE] -- COMMAND [ARGS]...` adds or replaces one entry in `<config>/cake/mcp.json`; `cake mcp remove NAME` deletes one. `MODE` is `direct`, `deferred` (default), or `hidden`. Both commands edit only the user-owned global file, preserve unrelated top-level keys and other server entries, and replace it atomically with owner-only permissions. A malformed existing file is left untouched and exits `3`. `cake mcp list` and `cake mcp get NAME` report the resolved definitions from the same sources a run uses, without starting a server or applying project authority; they are read-only inspection commands and accept the one-run project-trust flags. Their entries include `description` and `exposure`. Environment variable values never appear in their output. `--url` is accepted but rejected because HTTP transports are not implemented. `cake debug mcp` remains the command that connects and reports tools.

## Compatibility changes

Changes to session versioning, record names or required fields, stream ordering, exit-code meaning, hook decisions, toolbox framing, gate framing or decisions, or machine-readable stdout are compatibility changes. They require focused serialization review, migration analysis where applicable, and an update to this document's semantics.

MCP support adds the `--mcp-config` flag, the optional `<config>/cake/mcp.json` and trusted `.cake/mcp.json` sources, the `mcp__<server>__<tool>` tool namespace, the `cake debug mcp` command with its diagnostic checks, and the `cake mcp add`, `mcp get`, `mcp list`, and `mcp remove` management commands. Management edits only the global file and adds the `mcp.server_not_found` check id. The `description` and `exposure` entry fields are additive, but the default for a server without `exposure` is now `deferred`: its tools are not registered until `ToolSearch` selects them. Set `"exposure": "direct"` to preserve eager registration. Deferred activation adds the `mcp_tools_activated` session record and rehydrates it on resume and fork; the record is additive to format version 4. Tool-list refresh is additive: a server can change the model-visible surface between turns, and `tool_updates` is added to the `debug mcp --json` server row. No existing session record shape, tool, hook, toolbox,
gate, or provider wire shape changes, and a run with no MCP configuration behaves as before.

The `Stop` hook's `follow_up` request and its `follow_up_index`/`max_follow_ups` payload fields are additive. A hook that does not set `follow_up` keeps the previous log-only behavior, so an existing hook file cannot start spending model turns after an upgrade. `--output-format json` adds `intermediate_results` only for an invocation that ran a follow-up.

A settings file that cannot be loaded or parsed exited `1`; it now exits `3`, the class this document already assigns to invalid configuration. Every command that loads settings reports the failure with that code: `cake <prompt>`, `cake debug models`, `cake debug models --json`, `cake debug skills`, `cake debug grants`, `cake debug grants --json`, `cake debug config`, `cake debug config --json`, and `cake bash check` in both output modes. A script that branched on `1` for a broken settings file must branch on `3` instead; the stderr diagnostic is unchanged. `debug models --json` and `sessions list --json` emitted a bare JSON array before the diagnostic document above; they now emit the document, and `bash check` gained `--json`. Consumers that parsed the bare array read `data.models` or `data.sessions` instead. No default behavior changed: the affected flags are explicitly opt-in.

An exhausted HTTP `408` request timeout from a provider now exits `2` instead of `1`, matching the client-side timeouts that already did. Scripts that branch on `$?` must treat `2` as the request-timeout class. The mapping depends on the status code the provider supplies, and every other status stays where it was: `400`, `404`, `409`, `5xx`, and `529` still exit `1`.

`cake --fail-on-error` adds an opt-in strict exit contract for `stream-json`. Exit-code meaning grows, but no default behavior changes: without the flag, an in-stream agent, provider, or tool failure still exits `0`, so every existing consumer keeps working. A consumer that adopts the flag reads a nonzero exit where it previously read `0`, which is the point of opting in.

Project configuration trust is a breaking change for checkouts that rely on project `[[models]]`, sandbox grants, gates, `system_prompt`, `skills.path`, hooks, or toolbox tools without a trust record. A project `[[models]]` entry now exits `3`; an untrusted authority-bearing project now exits `3` instead of applying that authority. Run `cake trust` after review, `cake --trust-project` in CI, or `--no-project-config` to ignore project configuration. `cake trust` and its `--status`, `--revoke`, and `--check` actions, the one-run flags and their environment variables, and the additive `project_trust` diagnostic/telemetry fields are new surface. The session format version and every hook, toolbox, gate, and provider wire shape are unchanged.

Session provider identity pinning adds the optional `session_meta.provider_identity`, the `--allow-session-model-change` resume/fork override, and the additive `telemetry_init.provider_identity` and `session_model_change_override` fields. A resume or fork whose current `[[models]]` entry changed its endpoint, endpoint query, API type, provider strategy, model identity, credential source, or request-shape controls now exits `3` instead of proceeding; `--allow-session-model-change` restores the old one-run behavior. Sessions written before the snapshot warn and resume normally. Format version 4, all existing record shapes, and every provider wire shape are unchanged.

Session context identity adds the optional `session_meta.context_identity` object, the `--strict-context-drift` resume flag, and the optional `telemetry_init.context_rebind` field. A normal resume preflights the stored snapshot with the rebuilt context before toolbox and MCP startup, covering the working directory without an explicit rebind, system-prompt source and path, `AGENTS.md`, skills, MCP configuration paths, sandbox policy, and profile request settings; hard mismatches exit `3`, and `--strict-context-drift` makes preflight warnings exit `3`. The full comparison after resources load adds the non-MCP tool catalog, built-in prompt content, and MCP server capabilities with the existing hard-fail and warning severities. Sessions written before the snapshot warn and skip the check. The addition is additive to format version 4: an older reader ignores the unknown object, and the snapshot stores paths and SHA-256 digests but no prompt, instruction, skill, tool-schema, or MCP content.

Prompt-prefix reuse adds the optional `task_start.prompt_prefix` object, the `--refresh-context` resume/fork flag, and the optional `telemetry_init.prompt_prefix` field. A resume or fork reuses the stored System and stable Developer bytes only when the prefix fingerprint, provider identity, stable content, and runtime-context presence match; otherwise it rebuilds. The addition is additive to format version 4: an older reader ignores the unknown task-start object, and a session without it warns and rebuilds. No existing record shape, exit code, or provider wire shape changes.

Stored session run choices add the optional `session_meta.run_config` object and make `--resume` apply its fields when the corresponding flag is absent. The addition is additive to format version 4: an older reader ignores the unknown object and resumes the session without the stored choices, and a newer reader resumes a session without the object exactly as before. An explicit flag on the resume invocation keeps its ordinary precedence, including an explicit empty value. The header is read without following a final symlink and must be a regular `session_meta` record whose id matches the filename; a malformed header exits `3` before any stored choice is applied. A stored toolbox or MCP path is checked against the project that owns its `.cake/` ancestor, including a worktree's originating checkout. That origin needs a matching persistent manifest, even when the path is not a recognized authority filename; a one-run trust flag covers only the invocation directory. A relative
`--system-prompt` is resolved against the directory that reads it and that absolute path is stored. The run-choice addition itself changes no existing record shape, exit code, or provider wire shape.

`cake serve` adds the `serve` subcommand, the `cake-serve/1` NDJSON control protocol, and the optional `task_start.prompt_id` field. It changes no one-shot text, JSON, or stream-json behavior, and no provider, sandbox, gate, hook, toolbox, MCP, or existing session record shape. A serve owner holds the session lock for its process lifetime, so a concurrent `--resume` or `cake sessions checkpoint` fails with the existing lock error until the owner exits; `cake replay` and other read-only readers remain available. The new control frames are wire-only. Stream records keep their existing versioning and are not re-versioned by serve. See [Serve control](serve.md).

`cake debug config` adds a read-only configuration and trust report. It does not change run behavior and performs no provider, hook, gate, toolbox, or MCP call; the local report flags only affect what the report describes.

`cake doctor` adds a read-only settings-health command with a `--json` diagnostic document. It reuses the existing settings loader, settings warnings, and grant report; it changes no run behavior, existing finding severity, or exit code. A settings load failure exits `3` through the existing settings classification, and unknown-key and grant-path findings stay warnings and exit `0`.

`cake usage` adds a read-only session token aggregation command with `--all`, `--session <UUID>`, and `--json`, plus the `usage.no_readable_sessions` check id. It reads existing session files without taking a lock, repairing a partial tail, or writing anything, never starts a provider, hook, tool, gate, or MCP process, and changes no run behavior, existing session record shape, or exit code for existing commands. Its `--json` document is additive to schema version `1`.

The `cake-gate/1` contract adds `gate_startup`, `gate_decision`, and `gate_evidence` sidecar records and the additive `bash check` fields `data.gate` and `data.stages`. The generic gate records are authoritative, while the compatibility `judge_*` compensation events, document fields, and exit codes keep their meanings. `CAKE_JUDGE=off` remains an alias for `CAKE_GATE=off`. A resolved pipeline with no `bash.exec` pre-tool gate is a configuration failure: `cake bash check` exits `3`, and the Bash tool is not offered at all. There is no in-process fallback; a missing `cake-safety-judge` executable is a startup failure. Consumers should tolerate historical `judge_attempt` and `type_safe_shadow` records in old sidecars and read `gate_decision` for current decisions.
