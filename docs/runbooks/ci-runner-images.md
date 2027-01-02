# CI Runner Images

Use this runbook when changing a `runs-on` label, renaming a workflow job, changing a job's `name:`, or changing a matrix that expands into job names. Runner labels decide which operating system Cake's platform-specific code is exercised on, and a rename changes the check name that appears in the GitHub UI and in `gh` output. `master` has no required-check ruleset, only a safety-only ruleset that blocks deletion and force-pushes, so a rename cannot block a pull request; keep names stable anyway so CI history stays readable.

## Job names

Job `name:` values are the check names GitHub reports. `Clippy (all-features)` comes from the Clippy job; renaming the job or changing its `name:` changes that string. `Format`, `Licenses`, `Complexity`, `Docs`, `Build`, `Static Checks`, `Linux Check`, `Linux Build`, `Release Profile`, and `Rust Tests` are likewise stable names.

`Conventional PR Title` comes from `.github/workflows/pr-title.yml`. It runs on pull request creation, pushes, reopening, and edits, so changing a title invalidates the previous result before squash merge. Keep the workflow unfiltered by base branch so stacked pull requests receive the check too.

## Runner labels and platform coverage

Cake's sandbox is platform-specific, so the runner label decides which enforcement path CI actually executes.

`Clippy (all-features)`, `Docs`, and `Build` run on `macos-15-intel`. Clippy lints all targets and features with the macOS `cfg` set, Docs runs rustdoc over the Apple `cfg` paths, and Build compiles and links the optimized macOS binary, so the Seatbelt path in `src/clients/tools/sandbox/` stays compiled and linked on macOS. `sandbox-exec` behavior and profile handling vary across macOS releases, so a macOS image change can alter sandbox behavior with no change to Cake. When investigating a sandbox failure, check whether the runner image moved before looking for a regression; use the `debugging-cake-sandbox` skill.

These jobs deliberately target the Intel image. GitHub's macOS arm64 pool is capacity-constrained; `macos-latest` is a macOS 26 arm64 image, and a job that cannot acquire an arm64 runner within 15 minutes is cancelled with `The job was not acquired by Runner of type hosted even after multiple attempts`. The Intel image has a separate pool and cross-compiles both Apple targets, so the same job still covers `x86_64-apple-darwin` and `aarch64-apple-darwin`. Do not change these labels back to `macos-latest` without checking capacity. When macOS 15 is retired, move to `macos-26-intel` rather than `macos-latest`.

A capacity cancellation happens before a job's first step, so rerunning the job is side-effect-free. The same is true for the release workflow before the release job starts; once a release exists, publish a new patch version instead of moving the tag.

`Format`, `Complexity`, `Static Checks`, and `Licenses` are platform-neutral and run on `ubuntu-latest`; they do not compile or execute platform-specific code. `Static Checks` includes the layer, Rust-toolchain-pin, comment, glossary, settings-documentation, and Markdown format/lint gates, installing the checksum-pinned Panache release binary without compiling it. `Complexity` runs `cargo-crap` on source without a Rust target cache. `Rust Tests` runs the behavioral suite with `cargo test --all-features --locked --quiet` on `ubuntu-latest` with a 10-minute timeout. The Linux side also runs `cargo check --all-features` (`Linux Check`) on `ubuntu-latest` and the optimized build plus inline SCM grant-policy check in `Linux Build` on `ubuntu-22.04`.

`Build` and `Linux Build` use `cargo build --profile optimized` on pull requests and pushes. `Release Profile` runs on pushes (including `master`) on `ubuntu-22.04` to verify the full `--release` profile and fat LTO link; PRs skip it, and tagged releases build every shipped target with `--release` in `release.yml`. In `ci.yml`, `Swatinem/rust-cache` restores caches on PRs but saves only from `master`; Build and Linux Build use profile-specific cache keys so optimized and release artifacts do not mix.

`Linux Build` runs `cake debug grants --json` against a temporary `HOME` to assert that the shared SCM paths, including existing `~/.gitconfig*` and `~/.gitignore*` siblings, are projected into the Bash sandbox; it does not execute Landlock. `Linux Check` compiles the Landlock path but does not execute it, so verify Landlock behavior by hand on Linux when a change touches that path. On Apple silicon, use the [Apple Container Landlock Probe](apple-container-landlock.md) for a disposable arm64 Linux guest; otherwise use a real Linux account. On a disposable Linux account with representative files, including a `~/.gitconfig` that includes `~/.gitconfig.local`, run `cat ~/.gitconfig`, `cat ~/.gitconfig.local`, `cat ~/.ssh/config`, and `cat ~/.ssh/known_hosts`, and run `git config --global user.name`, from a Cake Bash tool; they must succeed. `printf x >/dev/null` must also succeed, and a Git command whose pager writes to `/dev/null` (for example `git -c core.pager='cat >/dev/null' log -1`
from a terminal) must not fail on that path. `cat ~/.ssh/id_ed25519` and `cat ~/.aws/config` must fail unless an explicit grant covers them. Use `cat`, not `test -r`: Landlock does not restrict `access(2)`. `Static Checks` runs the source gates without a Rust toolchain or target cache.

## Release runners are a compatibility decision

`.github/workflows/release.yml` builds published artifacts. The Linux artifact is built on `ubuntu-22.04`, which determines the glibc version the released binary links against and therefore the oldest Linux distribution that can run it.

Changing that label is a compatibility change to a published artifact, not runner maintenance. Decide the intended glibc floor first and record it; do not adjust the release matrix as part of a mechanical runner-label pass. The macOS release targets build in one `macos-15-intel` job, which cross-compiles `x86_64-apple-darwin` and `aarch64-apple-darwin`; the Intel pool avoids the arm64 queue. The same rule applies to dropping or adding a target.

## Validation

Workflow-only changes:

```sh
git diff --check
panache format --check <changed markdown>
```

Run `actionlint` against the changed workflows if it is available, and say so in the handoff if it is not. A workflow change cannot be fully validated locally: confirm the job names the run actually produces after the first CI run.
