# Cake architecture

This document records durable system boundaries and invariants. It deliberately does not list modules, symbols, or request fields; source search and generated documentation are more accurate authorities for implementation location.

## System shape

```text
CLI and configuration
 |
 v
Agent loop -----> API backend -----> OpenAI-compatible provider
 |
 +-----> hooks (trusted control-plane commands)
 |
 +-----> tool registry
 |
 +-----> Subagent / SubagentSession child agent (fresh conversation, narrowed ToolContext)
 |
 +-----> session-scoped subagent runtime (live and retained runs, completion notifications)
 |
 +-----> Read / ReadImage / Edit / Write path validation
 +-----> Bash external policy gate and OS sandbox
 +-----> toolbox executables (trusted extensions)
 +-----> MCP servers (trusted stdio extensions)
 |
 +-----> session transcript / stream output / telemetry
```

Cake is a binary crate. The CLI resolves configuration and run mode, builds an agent, and owns user-facing output. The agent loop owns conversation state, provider turns, tool scheduling, hooks, retries, and event fan-out. Backend adapters translate a shared conversation representation to Chat Completions or Responses wire formats. Configuration and persisted record types sit below those orchestration layers.

## Core data flow

1. The CLI resolves settings, model credentials, sandbox policy, instructions, skills, hooks, toolbox tools, MCP servers, and session mode.
2. Cake builds a stable system prompt plus mutable developer context.
3. A backend sends the typed conversation and registered tool definitions to the provider.
4. A final assistant message ends the loop. The CLI then runs the `Stop` hooks; a hook may ask for one bounded follow-up turn, which appends its context and re-enters the loop once. Tool calls are validated, hooked, scheduled, executed, recorded in issue order, and returned to the provider for another turn.
5. Conversation and lifecycle records are fanned out to the session writer, stream-json output, progress renderer, and telemetry as applicable.

## Boundaries

### CLI and agent

The CLI owns argument validation, configuration resolution, session selection, and human or machine output. The agent owns provider communication and tool orchestration. Provider and tool code must not decide how CLI errors or progress are rendered.

### Conversation and backends

`ConversationItem` is the internal conversation authority. Backends translate it at their edges; provider-specific wire shapes must not become a second conversation model.

### Agent and tools

The registry pairs provider-facing schemas with executors. Tools own argument and path validation plus their side effects. The agent owns hooks, concurrency, timeouts, result ordering, persistence, and feeding results back to the model.

The `Subagent` and `SubagentSession` built-ins are registered only for an eligible root run and delegate through the session-scoped runtime. `Subagent` starts a child agent in-process with a fresh conversation from the parent's resolved prompt inputs, a same-or-narrower sandbox and grant context, independent Bash-session, read-tracking, and tool-output state, and its own persistence, blobs, telemetry, and backend when the parent persists; a child that finishes within its yield window returns final text, while a longer foreground run or a background start returns its run ID. The runtime owns the live and retained terminal run registry for one session --- there is no process-global state --- emits parent-only `subagent_start` and `subagent_finish` lifecycle records to the parent session, stream, and telemetry, and lets `SubagentSession` report, wait on, cancel, or list this session's direct children. Terminal outcomes queue one bounded, agent-origin completion notification that the agent
loop delivers before the next parent model request; a synchronous return, successful `wait`, or `cancel` consumes it, and resume reconciles recorded runs by run ID without relaunching children. The child shares the parent's started gate processes and MCP runtime while keeping its own MCP activation state and allowlist-filtered discovery; tool hooks use child session and task IDs and lifecycle hooks do not fire for children. Children cannot delegate or control further in the single-level model. A `Subagent` call occupies one slot in the parent's tool batch while it waits up to the yield window; parent and child share one checkout without cross-agent edit serialization, and background children continue after the batch and across serve turn boundaries until they finish or interrupt or shutdown cancels them. A child result returns to the parent as an ordinary tool result and externalizes through `ReadToolOutput` like other projectable built-ins.

Built-in Edit, Write, Read, and ReadImage calls targeting the same canonical path execute sequentially in issue order when the turn mutates that path, so a read observes the mutation's effects rather than racing them. Other calls may execute concurrently, including Bash, toolbox, MCP, and synchronous `Subagent` commands that happen to mutate the same path; results remain attributable to their original calls. Independent scheduling groups, pre-tool planning operations, and hook subprocesses are each bounded to eight active operations. This fixed defense-in-depth bound does not change the model-visible scheduling or result-ordering contract.

### Host and model-generated commands

`PathGrants` is the single owner of resolved filesystem grants. It projects one view for the OS sandbox and one for the in-process file tools: `Read` and `ReadImage` accept read-write and read-only grants, `Edit` and `Write` accept only read-write grants, and a credential denylist wins over both. The OS projection lets Bash write built-in toolchain caches; the in-process projection keeps those paths read-only and excludes OS-only paths. Bash observes supported literal script references through in-process Read grants, then passes the command through the configured external command-policy gate and runs it under an operating-system filesystem sandbox: Seatbelt on macOS and Landlock on Linux. Every non-empty command passes through the gate pipeline before spawn unless an explicit bypass is recorded; Cake contains no in-process judge, rubric, provider client, or TypeSafe client. Without a recorded bypass, the no-gate rule is fail-closed: when no usable enforce gate is available, Bash and
BashSession are removed rather than run ungated. Neither a gate approval nor a recorded bypass removes the OS sandbox, which remains the filesystem boundary. Hooks, toolbox executables, and MCP servers are trusted control-plane extensions outside that sandbox. [Security](docs/security.md) defines the guarantees and limitations.

TypeSafe is not a Cake evaluation stage. When no explicit gate list is selected, a present legacy `[tools.bash.judge]` table configures the implicit `safety` gate: its `typesafe` subtable is translated into that gate's configuration, and `TYPESAFE_AI_API_KEY` is added to the gate's environment. Cake sends no TypeSafe request and stores no TypeSafe probability, usage, or failure metadata. The external gate owns any shadow or cascade behavior; Cake enforces only the composed gate decision, so no TypeSafe outcome reaches Cake as authorization.

### Persistence and integrations

Persisted sessions are append-only, versioned JSONL logs plus an optional adjacent per-session payload blob directory. A `cake serve` process is one long-lived session owner: it resolves the fixed startup context once, holds the session's append lock for its process lifetime, and runs sequential tasks from newline-delimited control frames. Tools, MCP connections, hooks, and the leading prompt prefix are reused across tasks; task IDs, counters, telemetry invocation IDs, permission denials, and queue state are per task. A prompt frame may carry optional images as absolute session paths, inline base64 bytes, or session blob references; the owner validates access, media type, source size, and the request image budget before accepting the prompt, and accepted images join the user message under the same persistence and request-planning path as tool images. `SessionStart` and `SessionEnd` are process-scoped, while `UserPromptSubmit` and `Stop` are task-scoped. Serve control frames are
wire-only and never enter the session file; task records reuse the existing stream and session vocabulary. Subagent children are owned by the session runtime rather than by one task: under serve they survive turn boundaries until interrupt, shutdown, EOF, or signal cancels them with terminal records, so a `subagent_finish` may be emitted while idle or during a later task while keeping the originating task ID; parent lifecycle records and delivery markers reconcile recorded runs on resume. MCP server status changes are published as control frames, and an explicit `mcp_reconnect` can replace one failed visible enabled server's connection with its preserved startup definition and update tool inventory at a safe turn boundary; it never rewrites a prompt, replays a tool call, or re-reads fixed startup inputs. See [Serve control](docs/serve.md). Payload blobs hold externalized image bytes and large UTF-8 tool-output text, content-addressed by SHA-256, published before the record that
references them, and verified before use; a record stores the digest instead of the payload. Main-agent provider turns request streaming responses unless the model's `stream = false`, and decode SSE incrementally when streamed; assistant text may be emitted as transient `message_delta` records while the completed `message` remains the durable unit. Hydration materializes the existing data URL or tool-output text, a request may then apply the documented tool-output projection from a summary cached at append or restore, and replay emits the pre-blob inline shape. The provider wire format and stream-json shape otherwise remain compatible. A session copied for backup or transfer must carry its blob directory. Stream-json is a current-task event stream, not a resumable session file. Public record shapes, configuration, exit codes, hook input/output, and toolbox and MCP protocols are compatibility contracts described in [Integrations](docs/integrations.md).

## Invariants

- Production imports use absolute `crate::` paths, and relative paths may not cross a top-level module boundary. Top-level module dependencies follow the declared matrix in `ci/layer-edges.json`; `just lint-layers` rejects relative module imports, cross-module relative paths, and new or stale edges.
- Production code does not use `unwrap` or `expect`; verified by clippy.
- Conversation state has one typed internal representation.
- Within one invocation, conversation growth is tail-only: each provider request's message sequence is an exact prefix-extension of the previous request's. A committed context checkpoint is the one sanctioned exception: the next request starts a new projection from the prompt prefix, marked summary, retained tail, and current invocation context, and every later request extends that projection exactly; provider prompt caches depend on it. Compaction lifecycle records are audit metadata: they never enter model context or change the projection.
- Filesystem tools validate paths before side effects.
- Sandboxing is default-on and availability failures fail closed, except for the documented recognized nested-Seatbelt fallback.
- Session files are append-only and versioned; older records are never silently rewritten.
- A served session has exactly one owner for its process lifetime. Concurrent resume fails while it runs; replay and other read-only readers do not take the lock.
- Session payload blobs, including image bytes and tool-output text, are content-addressed per session, verified before use, and never substituted when missing or corrupt; a copied session without its blob directory is incomplete.
- Machine-readable stdout contains only its declared JSON format.
- Provider-specific behavior remains at provider/backend boundaries.
- Untrusted model actions never acquire the authority of trusted hooks, toolbox executables, or MCP servers implicitly.
- Project configuration authority requires an explicit trust decision: low-authority project settings load without a record, authority-bearing settings and extensions require a matching snapshot record, and project `[[models]]` definitions are global-only.

## Authorities

Use `src/main.rs` and `cake --help` for CLI shape, `src/config/` for configuration and sessions, `src/types/` for internal and serialized records, `src/clients/` for providers and the agent loop, `src/clients/tools/` for tool and sandbox behavior, `src/clients/mcp/` for the MCP process and protocol client and `justfile` for repository commands. Architecture changes only when the boundaries or invariants above change.
