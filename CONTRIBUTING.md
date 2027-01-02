# Contributing to Cake

Agent operating rules are in [AGENTS.md](AGENTS.md). This document is the shared human and agent development workflow.

## Setup

Prerequisites are Git, Python 3, and either [mise](https://mise.jdx.dev/) or a manually installed Rust toolchain and `just`. The repository scripts and `just doctor` use only the Python standard library.

```bash
mise trust
mise install
just setup
```

`mise trust` marks the repository's `.mise.toml` as trusted; mise refuses to read an untrusted config, so it must run before `mise install`. It is a one-time step per clone location.

`just setup` installs the pinned Cargo utilities used by repository recipes and the git hooks declared in `prek.toml` (`pre-commit`, `pre-push`, and `commit-msg`). It verifies every pinned version after installing and exits nonzero with the tool name and install command when one is missing or broken. Re-running it is safe. Run `just --list` for the authoritative command catalog.

`just doctor` is the read-only readiness report for the commands above. It checks the Rust toolchain and `just` versions against `rust-toolchain.toml` and `.mise.toml`, the pinned Cargo utilities through `scripts/dev-tools.sh`, and the three installed hook wrappers. It never installs, runs a hook, mutates the checkout or configuration, or calls a provider. Exit 0 means the gates and hooks can run; exit 1 names each required failure with a recovery; exit 2 is a usage or configuration error.

`mise install` also provides `sccache` and points `RUSTC_WRAPPER` at it, so a newly created worktree reuses already-compiled dependencies instead of rebuilding the graph from cold. Without mise, install `sccache` and export `RUSTC_WRAPPER=sccache` yourself.

The user-facing cake skills --- `analyzing-cake-sessions`, `debugging-cake`, `debugging-cake-sandbox`, and `configuring-cake` --- ship in the separate [cake-skills](https://github.com/travisennis/cake-skills) repository, not here. [AGENTS.md](AGENTS.md) routes to them by name, so install them into your user-level skills directory once per machine:

```bash
git clone https://github.com/travisennis/cake-skills.git ~/Projects/cake-skills
mkdir -p ~/.agents/skills
cp -R ~/Projects/cake-skills/skills/. ~/.agents/skills/
```

Symlink them instead of copying (`cd ~/Projects/cake-skills && just link`) to pick up edits on the next run. Verify with `cake debug skills`.

Binary-size audits additionally require `cargo-bloat`:

```bash
cargo install cargo-bloat
```

Follow the [Auditing Binary Size runbook](docs/runbooks/auditing-binary-size.md).

## Development loop

1. Inspect `git status --short` and preserve unrelated work.
2. If the task will change repository files, work on `master` for a small or single-task change, or create a branch when the change needs isolation: `just branch <type>/<slug>`, or `just worktree <type>/<slug>` to work in a linked worktree beside other in-flight work. Read-only analysis, triage, or research that produces no repository changes can stay on the current branch.
3. Read the implementation before editing.
4. Make the smallest coherent change.
5. Run `cargo check --all-targets` while iterating. When behavior changes, run `cargo build --profile optimized` and use `target/optimized/cake` for local checks. Reserve `just build` for release verification with `target/release/cake`.
6. Format changed code and run `just check`.
7. Review the diff for compatibility, security, and unnecessary complexity.
8. Integrate the change. Maintainers push `master` when it is ready: fast-forward or squash-merge a local branch into `master`, push, and delete the branch. Do not open a GitHub pull request unless the user explicitly asks for one. External contributors push a branch and open a pull request with `just pr` when it is ready for review.

The crate has no library target.

## Tests

Cake keeps a small, deterministic, offline behavioral test suite. Tests protect invariants and compatibility surfaces that type checking and lint cannot prove: ordering, cancellation, recovery, persistence, delivery, provider equivalence, and bounded serve shutdown. This is not a coverage program: do not add a coverage percentage, broad snapshots, helper-level mock suites, or restore the historical test suite.

### Test kinds

- **Property tests** use `proptest` with a deterministic case budget (default 64) and committed regression seeds. Use them for records, projections, replay and restore, conversation-state alignment, and provider mapping. Prefer domain generators and production interfaces, and assert invariants rather than private implementation details.
- **Controlled-async tests** use Tokio `test-util` paused time, channels, barriers, or manual poll ordering for races, cancellation, notification delivery, tool-batch scheduling, and bounded serve shutdown. Do not use wall-clock sleeps or timing thresholds. Assert exactly one outcome or publication and no leaked tasks, permits, or post-terminal writes.
- **Snapshot tests** use `insta` only where the exact serialized shape is the compatibility contract: small sanitized provider wire examples for Chat Completions and Responses, and persisted record shapes where justified. Normalize UUIDs, timestamps, temporary paths, and seeds; never include secrets or user data. Review and commit `.snap` files; CI never accepts snapshots. Do not add whole-prompt, whole-session, or broad render snapshots.
- **Black-box CLI and serve tests** live under `tests/*.rs` and cover only process-observable contracts such as exit behavior, machine-readable output, session recovery, and serve shutdown. Run the built binary with an isolated temporary `HOME`, workspace, and `CAKE_DATA_DIR`, stripped ambient `GIT_*` and `CAKE_*`, and no network. Keep them few; do not recreate the old integration suite.
- **Mutation testing** uses `cargo mutants` (the pinned `cargo-mutants` developer tool) on invariant modules. Run it manually or as a time-boxed scheduled advisory job after the initial suite establishes a baseline. It is not a PR gate, has no mutation-score target, and surviving mutants are evidence of missing invariants or backlog.

### Test rules

- No network, account, or live model: tests must not use HTTP clients or servers, including loopback and wiremock, or call a provider or read credentials. Exercise wire behavior through pure request builders and decoders and sanitized fixtures.
- Every test must pass offline, repeatedly, and in parallel. Use unique temporary directories, fixed seeds and time, and no reads of the real home, session, or config state. Do not mask flakiness with retries.
- Fixing an invariant-class defect should add or extend a regression test that fails without the fix when feasible.
- Internal tests live in sibling `*_tests.rs` modules included under `#[cfg(test)]`; inline `#[cfg(test)] mod tests` is only for tiny cases. Integration tests live in `tests/*.rs`, shared helpers in `tests/support/`, sanitized fixtures in `tests/fixtures/`, and snapshots in a module `snapshots/` directory or `tests/snapshots/`. Test-only helpers stay behind `#[cfg(test)]` or in `tests/support/`; do not add test-only branches to production code.
- Test code stays under rustfmt and strict Clippy (`--all-targets`). The production-only complexity and comment ratchets exclude test files and modules; gate scripts and baselines carry that narrow exclusion.

### Commands and CI

Run `just test` (`cargo test --all-features --locked --quiet`). It is part of `just check`, so `just pre-push` runs it. During development, run a focused filter with `cargo test <filter>`; for snapshot review, `cargo insta test --review` is optional locally. Snapshot drift fails `just test` and CI.

The required `Rust Tests` CI job runs on `ubuntu-latest` for pushes to `master` and `main` and every pull request. Keep the warm local suite at or below 60 seconds and the CI job, including build, at or below 10 minutes. Mutation runs use `cargo mutants` with a 30-minute time box and are not triggered by pull requests.

Test dependencies belong in `[dev-dependencies]`: `proptest`, `insta`, and Tokio's `test-util` feature. `cargo-insta` and `cargo-mutants` are pinned in `scripts/dev-tools.sh`. Do not add `wiremock`, coverage tooling, or other broad test-support dependencies. `just check-deps` must pass after a dependency change.

Prioritize behavioral coverage on seven invariants: recoverable session prefixes (property); one result per dispatched tool (controlled async); projection and restore parity (property); cancellation and terminal publication (controlled async); child delivery, including zero-time waits and resume reconciliation, with regression coverage for `src/clients/subagent.rs` (controlled async/property); provider equivalence plus sanitized wire snapshots (property/snapshot); and bounded serve shutdown (controlled async, at most one process-level test).

## Change size

Keep a change within 800 changed lines unless it is mechanical, and within 500 when it changes complex logic. Past either limit, stop extending the diff and report a staging plan instead: the smallest coherent stage to land first, based on the actual diff, its dependencies, and the affected call sites. A change that cannot be staged at all is a scope problem to raise, not a budget to raise.

## Verification

**Definition of done:** run the gate your change class routes to and report, in the handoff (or the pull request for an external contribution), which checks ran and which did not.

  | Change class                 | Command                   | What it covers                                                                                                                                                                                                         |
  | ---------------------------- | ------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
  | Rust source or control flow  | `just check`              | Toolchain pin, `cargo fmt --check`, strict Clippy over all targets and features, the behavioral tests, the per-function complexity ratchet, and the layer, module, glossary, settings-documentation, and comment lints |
  | Behavioral tests             | `just test`               | `cargo test --all-features --locked --quiet`; also inside `just check`                                                                                                                                                 |
  | Per-function complexity risk | `just cc-check`           | Production cyclomatic complexity against `ci/complexity-baseline.json`; unlisted functions use the CC 10 target, listed grandfathers use `max(target, baseline CC)`. Inside `just check`                               |
  | Markdown                     | `just docs-check`         | Formatting and lint over the Markdown git tracks                                                                                                                                                                       |
  | Dependencies                 | `just check-deps`         | `cargo deny` advisories, plus the license allowlist in `deny.toml`                                                                                                                                                     |
  | Linux-only `cfg` paths       | `just clippy-linux`       | Clippy against `x86_64-unknown-linux-gnu`, when the target and cross compiler are installed                                                                                                                            |
  | Rust-version pin             | `just rust-version-check` | The toolchain pin stays synchronized across its files. Also inside `just check`                                                                                                                                        |

Additional checks:

- Dependency changes: `just check-deps`; [Dependency and supply chain posture](docs/dependencies.md) is the authority for pin ownership and update review.
- Test or snapshot changes: the [Tests](#tests) section is the authority for permitted test kinds, isolation, snapshot review, commands, and mutation cadence. Run `just test` (also inside `just check`).
- Report or diagnostic output changes: capture the same command before and after under one `CAKE_DATA_DIR`, and normalize only volatile paths, IDs, and timestamps; temporary paths change table widths.
- Stream-json schema or fixture changes: `just schema-check` and `just release-check`.
- Documentation-only changes: `just docs-check`, plus `git diff --check`.
- Label changes: `just labels-check-file` (file validation), `just labels-check` (repo drift vs `.github/labels.yml`), `just labels` (apply), `just labels-prune` (delete unlisted labels).
- Instruction changes (AGENTS.md, guardrails, runbooks): no size cap applies; [Agent-facing instructions](docs/guardrails/agent-instructions.md) is the authority for what an added instruction must justify.

If an applicable check cannot run, report the exact reason and the narrower checks that did run.

## Code conventions

- Use `thiserror` for typed domain errors and `anyhow` for application context.
- Prefer `?` over manual propagation.
- Delete dead code. Do not hide it behind `#[allow]`.
- Use `#[expect(..., reason = "...")]` only for intentional, explained lint exceptions.
- Keep imports at module scope unless conditional compilation makes that impossible.
- Use absolute `crate::` imports in production code, and do not let a relative path cross a top-level module boundary; `just lint-layers` rejects relative module imports, cross-module relative paths, and enforces the declared top-level edge matrix in `ci/layer-edges.json`.
- Do not add ordinary comments to Rust production sources. Put the rationale in the commit message, pull request body, or existing authority document for the surface; do not create an ADR or other new durable record. `just lint-comments` enforces the ban against `ci/comment-baseline.json`; `*_tests.rs` files are outside the production ratchet. Doc comments and `// SAFETY:` blocks are exempt because clap and clippy consume them. Lower the ratchet after a cleanup rather than raising it.
- Preserve public behavior during refactors unless the task explicitly changes it.
- Spawn `git` through `config::git::command`. Git exports `GIT_DIR` and its siblings into hooks and everything they spawn, so a command that inherits them operates on the exporting repository rather than the directory it was given.

Add documentation only when the change affects a user workflow, external contract, security boundary, durable architectural invariant, or contributor workflow.

## Module size

`just lint-module-size` reports every `src/` file over 800 lines. It is a report, not a gate: `scripts/lint-module-size.py` counts raw lines, including blank lines and comments, so treat the report as a direction rather than a threshold to cross --- new functionality goes in a new module, and a change to a file already over the line should not make it longer.

The files already over the threshold attract unrelated changes. Add to one only when the change belongs to what the file already does. `just lint-module-size` prints the current list and counts; do not copy them here, where they would drift.

## Git and commits

Commit and push freely, and commit often --- uncommitted work is the fragile state. Stage the paths you changed rather than `git add -A`, so unrelated in-flight edits stay out of your change. Ask first before force-pushing (it discards history). Push `master` when the work is ready; external contributors push a branch and open a pull request.

Repository changes may land directly on `master` or on a branch. A branch is useful for isolation or worktrees: names use the commit type as a prefix, such as `feat/turn-limits` or `fix/sandbox-read-only`. Maintainers integrate locally and push `master`; a branch is not a required review step. There is no remote ruleset requiring pull requests and no local branch guard. [Working on branches and worktrees](docs/runbooks/parallel-worktrees.md) covers the mechanics, including running several branches at once in linked worktrees.

Commits use [Conventional Commits](https://www.conventionalcommits.org/):

```text
feat(cli): add a flag
fix(sandbox): preserve read-only paths
docs: simplify contributor guidance
```

Common types are `feat`, `fix`, `docs`, `refactor`, `perf`, `build`, `ci`, `chore`, and `revert`. Keep a commit focused and ensure required hooks and checks pass before pushing.

Scopes are optional and at most one, from the `scopes` allowlist in `cog.toml`, enforced by the commit-msg hook:

```text
agent  cli  config  extensions  prompts  providers  sandbox  session  tools
```

The vocabulary names the architecture domain that owns the change; the file or tool belongs in the subject. It is coarser than the PR `area:*` labels, and cross-cutting changes stay unscoped. Adding a scope is a vocabulary change proposed in the change that updates the allowlist; history predates the allowlist, so `cog check` is not a gate, and amended messages must comply.

## Release

`.github/workflows/release.yml` runs on a `v*` tag. It builds `x86_64-unknown-linux-gnu` on Ubuntu 22.04 (glibc 2.35+), `x86_64-apple-darwin`, and `aarch64-apple-darwin`, smoke-tests the Linux binary with `--version` and `--help`, then packages each binary with `LICENSE` and `README.md` into `cake_<version>_<os>_<arch>.tar.gz`, publishes `stream-json-1.schema.json` and `stream-json-1.fixtures.tar.gz`, writes `checksums.txt` covering every release artifact, smoke-tests the Linux archive, and publishes the assets. Bump `Cargo.toml` before tagging; `cake --version` reads the crate version. `workflow_dispatch` builds the artifacts but does not publish, because the release job is tag-gated. The workflow asks GitHub to generate release notes; `just changelog <previous>..HEAD` prints the project's conventional-commit view. Verify a published release from the assets, not the workflow: download one archive, check it against `checksums.txt`, and run `cake --version`. `just release-check` runs
`just schema-check` and verifies the packaging and checksums locally with the current release binary.

## Integration and pull requests

Maintainers integrate locally. Commit on `master` for a small change, or use a local branch for isolation, then fast-forward or squash-merge it into `master`, push, and delete the branch. Do not open a GitHub pull request unless the user explicitly asks for one.

External contributors push a branch and open a pull request when the change is ready for review: acceptance notes, verification, and documentation assessment must already be complete. Explain the user-visible or maintainer-visible outcome, notable design choices, compatibility or security impact, and exact verification. Use `just pr` with `labels=`, `body=`, and `title=`; the recipe applies labels from `.github/labels.yml` and fills the body from commits when none is given. Do not merge, enable auto-merge, close the PR, or delete the remote branch without explicit user approval.

Use a Conventional Commit subject for the pull request title too, for example `feat(session): show timing breakdown`. Cake configures GitHub to use the PR title as the default squash-commit subject, including for one-commit pull requests. The `Conventional PR Title` check reruns when a title changes; review any manually edited squash message in the merge dialog as well.
