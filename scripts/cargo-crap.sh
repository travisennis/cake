#!/usr/bin/env sh
set -eu

# Report per-function cyclomatic complexity. Test files are excluded because the
# ratchet covers production code, and the Linux sandbox module is excluded
# because its platform-only branches inflate the report.
exec cargo crap "$@" \
    --exclude 'tests/**' \
    --exclude '**/*_tests.rs' \
    --exclude 'src/clients/tools/sandbox/linux.rs'
