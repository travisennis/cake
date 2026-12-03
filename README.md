# cake

cake is a headless AI coding assistant for the terminal. It behaves like a Unix filter: provide a task, let the model inspect and modify the working tree, receive the result, and exit.

Cake supports OpenAI-compatible Chat Completions and Responses APIs, sandboxed tool execution, persisted conversations, machine-readable output, project instructions, hooks, skills, user-defined tools, and Model Context Protocol servers over stdio.

## Install

Prebuilt binaries are published on the [releases page](https://github.com/travisennis/cake/releases). Each `v*` release ships macOS archives for `amd64` and `arm64`, and a Linux archive for `amd64`, plus `checksums.txt`. The Linux binary is built on Ubuntu 22.04 and requires glibc 2.35 or newer.

```bash
version=v0.1.3
os=$(uname -s | tr '[:upper:]' '[:lower:]')
arch=$(uname -m)
[ "$arch" = x86_64 ] && arch=amd64
[ "$arch" = aarch64 ] && arch=arm64
if [ "$os" = linux ] && [ "$arch" != amd64 ]; then
  echo "no prebuilt Linux $arch binary; build from source" >&2
  exit 1
fi
base="https://github.com/travisennis/cake/releases/download/$version"
archive="cake_${version#v}_${os}_${arch}.tar.gz"
curl -fsSLO "$base/$archive"
curl -fsSLO "$base/checksums.txt"
grep -F "  $archive" checksums.txt | shasum -a 256 -c -   # macOS
# Linux: grep -F "  $archive" checksums.txt | sha256sum -c -
mkdir -p "$HOME/.local/bin"
tar -xzf "$archive"
install -m 755 cake "$HOME/.local/bin/cake"
```

From source, with a current Rust toolchain:

```bash
git clone https://github.com/travisennis/cake.git
cd cake
cargo build --release
```

The binary is written to `target/release/cake`. Contributors should follow [CONTRIBUTING.md](CONTRIBUTING.md) instead.

## Configure a model

Create the global settings file with the onboarding command:

```bash
cake init --global
```

The command prompts for the model entry name, provider model ID, base URL, API key environment variable, and API type, then writes `$XDG_CONFIG_HOME/cake/settings.toml` (or `~/.config/cake/settings.toml` when `XDG_CONFIG_HOME` is unset). `cake init --global --template` writes a commented reference instead, and the same options can be passed as flags (`--name`, `--model-id`, `--base-url`, `--api-key-env`, `--api-type`) for scripted setup.

Or create the file manually:

```toml
default_model = "openrouter"

[[models]]
name = "openrouter"
model = "openai/gpt-5"
base_url = "https://openrouter.ai/api/v1/"
api_key_env = "OPENROUTER_API_KEY"
api_type = "chat_completions"
```

Then export the API key named by `api_key_env`:

```bash
export OPENROUTER_API_KEY="..."
```

Every base model definition generates every reasoning-effort level as a selectable `<name>-<level>` variant by default; set `reasoning_efforts = []` to disable variants for an entry or list a subset such as `["low", "high"]`. Provider certificates are verified against the operating-system trust store. If the endpoint uses a private or self-signed CA, set `CAKE_CA_BUNDLE` to a PEM bundle containing its root certificate before running Cake.

Model definitions are global-only. Project settings may be placed in `.cake/settings.toml`, but a project may only select a global model by name; a project `[[models]]` entry is rejected. Low-authority project settings load without a trust record; authority-bearing settings (sandbox grants, gates, `system_prompt`, `skills.path`), project hooks, project toolbox executables, and project MCP servers require `cake trust`. Run `cake trust` after reviewing a checkout, or use `--trust-project` for one CI invocation and `--no-project-config` to ignore project `.cake/` configuration. See [Configuration](docs/configuration.md#project-trust) for the trust classes, model fields, precedence, profiles, skills, prompts, hooks, toolbox tools, and MCP servers.

## Use cake

```bash
# Prompt argument
cake "Explain the architecture"

# Pipe context while keeping the task separate
git diff --staged | cake "Review this change"

# Read the complete prompt from stdin
cake - < prompt.md

# Select a configured model
cake --model openrouter "Fix the failing build"
```

Run `cake --help` for the authoritative flag list.

### Transcript-only subcalls

`--no-runtime-context` omits the per-invocation Developer message that reports the working directory, effective sandbox policy, date, platform, architecture, shell, and terminal. The system prompt, `AGENTS.md` context, skill catalog, tool list, and session behavior are unchanged. Use it for tool-less or transcript-only subcalls; it is not a sandbox or security control and does not remove environment variables from tool execution.

### Sessions

Runs are persisted by default:

```bash
cake "Start the refactor"
cake sessions list
cake --resume <UUID> "Finish it or try another approach"
cake --fork <UUID> "Explore this without changing the original session"
```

Use `--no-session` for an ephemeral run. A resume rebuilds project context and runs tools from the session's recorded working directory; if you start it elsewhere, Cake exits `3` unless `--allow-session-cwd-change` accepts the current directory for that run. Resume with `--read-only` to load a session for one invocation without appending records, writing telemetry, taking the writer lock, or running hooks; pair it with `--tool-choice none` for a transcript-only subcall that keeps the tool schemas but forbids tool calls. After a successful task, Cake also caches the next request body; `--resume <UUID> --reuse-last-request` sends it with your prompt appended, preserving the captured tool choice and the provider cache prefix instead of rebuilding project context. Reuse does not accept `--tool-choice`; use a read-only resume with `--tool-choice none` when you need to forbid tool calls. A normal resume also compares the rebuilt context with the session's snapshot. A preflight runs before
toolbox and MCP startup: a changed working directory, system-prompt source, sandbox, or profile definition exits `3`, while `AGENTS.md`, skill-content, and MCP-config changes warn. The full comparison after startup adds the tool surface, built-in prompt content, and MCP capabilities. Add `--strict-context-drift` to make warnings errors. When the comparison matches, a resume or fork reuses the stored leading prompt prefix and rebuilds only the runtime-context message; add `--refresh-context` to force a full rebuild. Session and output compatibility contracts are documented in [Integrations](docs/integrations.md).

### Worktrees

`--worktree [NAME]` runs the task in an isolated Git worktree. Files matching patterns in a repository-root `.worktreeinclude` are copied into a newly created worktree. Symlinks are never followed: symlinked directories and files are skipped, which bounds traversal against symlink cycles and keeps collection inside the repository.

```bash
cake --worktree experiment "Implement the change"
```

Cake removes an unchanged worktree when the task finishes and retains one with uncommitted changes or new commits.

### Machine-readable output

```bash
cake --output-format json "Summarize this repository" | jq '.result'
cake --output-format stream-json "Explain the parser" | jq -c '.type'
cake --fail-on-error --output-format stream-json "Summarize this change" | jq -c '.type'
cake --output-schema result.schema.json "Return structured findings"
```

`json` emits one completion object. `stream-json` emits newline-delimited task events as they happen, including `message_delta` records for assistant text as the provider streams it. `--output-schema` constrains only the final model response. `--fail-on-error` makes a `stream-json` run exit nonzero when the task failed, so a pipeline can act on `$?` alone; see [Integrations](docs/integrations.md).

### Sandboxing

Model-generated Bash commands use `workspace-write` sandboxing by default. Select `read-only`, `workspace-write`, `workspace-write-interactive` (macOS app launching and automation), or `danger-full-access` with `--sandbox`.

The sandbox is a filesystem boundary, not a network boundary. Trusted hooks, toolbox executables, and MCP servers run outside the Bash sandbox; project hooks, project toolbox executables, and project MCP servers require an explicit trust record. Read [Security](docs/security.md) before changing permissions or enabling extensions.

## Project instructions and extensions

- `AGENTS.md` supplies project-specific agent instructions.
- `SKILL.md` files provide instructions loaded on demand.
- `hooks.json` files run local commands at lifecycle events.
- Toolbox executables register additional `tb__*` tools.
- `mcp.json` files register tools from Model Context Protocol servers as `mcp__*` tools.
- `system.md` can replace the built-in system prompt.

Configuration and precedence are in [Configuration](docs/configuration.md); extension protocols are in [Integrations](docs/integrations.md).

## Documentation

  | Need                                                       | Authority                              |
  | ---------------------------------------------------------- | -------------------------------------- |
  | Configure and operate cake                                 | [Configuration](docs/configuration.md) |
  | Consume sessions, JSON output, hooks, or toolbox protocols | [Integrations](docs/integrations.md)   |
  | Understand permissions and trust boundaries                | [Security](docs/security.md)           |
  | Understand durable system boundaries                       | [Architecture](ARCHITECTURE.md)        |
  | Contribute changes                                         | [Contributing](CONTRIBUTING.md)        |

## Platform support

Cake is developed and primarily validated on macOS. Linux x86_64 release builds include Landlock support and are built and smoke-tested in CI; macOS remains the primary development and validation platform.

## License

Cake is licensed under the [MIT License](LICENSE).
