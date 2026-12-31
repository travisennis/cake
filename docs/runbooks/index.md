# Runbooks

Runbooks own repeatable repository operations. A runbook gives an agent the branches, safety constraints, required evidence, expected interpretations, and recovery actions needed to carry an operation through. Unlike a skill, it does not primarily teach a decision frame or capability. Unlike a reference, it does not primarily record stable facts for lookup.

`AGENTS.md` routes agents to the relevant runbook.

## Runbook Catalog

The following runbooks are available here or planned for migration into this category:

### Auditing Binary Size

[Auditing Binary Size](auditing-binary-size.md)

Audit a release binary and identify its principal size contributors.

### Profiling Cake

[Profiling Cake](profiling-cake.md)

Record and compare a deterministic agent-loop CPU profile without production API calls, with optional exploratory allocation inspection on macOS.

### Working on Branches and Worktrees

[Working on Branches and Worktrees](parallel-worktrees.md)

Carry a change from a branch to `master`, or run several changes at once in linked worktrees.

### CI Runner Images

[CI Runner Images](ci-runner-images.md)

Change a runner label or a workflow job name without silently moving platform coverage or renaming a check.

### Apple Container Landlock Probe

[Apple Container Landlock Probe](apple-container-landlock.md)

Install Apple `container` on Apple silicon and verify the Landlock ABI of its Linux guest outside Cake.
