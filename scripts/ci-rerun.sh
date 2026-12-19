#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: scripts/ci-rerun.sh [<run-id-or-url>]

Rerun the failed jobs of a failed CI workflow run and watch the new attempt to
completion. With no argument, selects the latest CI run for HEAD; it must have
concluded failure or timed_out.

Set CI_RERUN_INTERVAL to change the watch polling interval in seconds (default 10).

Exit codes: 0 run passed after rerun, 1 run failed or could not be rerun, 2 bad usage.
EOF
}

run_ref=""
for arg in "$@"; do
    case "$arg" in
        -h|--help) usage; exit 0 ;;
        -*) echo "ERROR: unknown option '$arg'" >&2; usage >&2; exit 2 ;;
        *)
            if [ -n "$run_ref" ]; then
                echo "ERROR: expected at most one run ID or URL" >&2
                exit 2
            fi
            run_ref="$arg"
            ;;
    esac
done

command -v gh >/dev/null 2>&1 || { echo "ERROR: gh CLI is required" >&2; exit 1; }

run_id=""
if [ -n "$run_ref" ]; then
    if [[ "$run_ref" =~ /actions/runs/([0-9]+) ]]; then
        run_id="${BASH_REMATCH[1]}"
    elif [[ "$run_ref" =~ ^[0-9]+$ ]]; then
        run_id="$run_ref"
    else
        echo "ERROR: expected a numeric run ID or a GitHub Actions run URL: $run_ref" >&2
        exit 2
    fi
fi

if [ -z "$run_id" ]; then
    command -v git >/dev/null 2>&1 || { echo "ERROR: git is required to find the run for HEAD" >&2; exit 1; }
    head_sha=$(git rev-parse HEAD 2>/dev/null) || { echo "ERROR: not inside a Git checkout" >&2; exit 1; }
    latest=$(gh run list --commit "$head_sha" --workflow CI --limit 1 \
        --json databaseId,status,conclusion \
        --jq '.[0] // empty | [.databaseId, .status, .conclusion] | @tsv' 2>/dev/null || true)
    if [ -z "$latest" ]; then
        echo "ERROR: no CI workflow run found for $(git rev-parse --short HEAD)" >&2
        exit 1
    fi
    IFS=$'\t' read -r run_id _status _conclusion <<< "$latest"
fi

if ! info=$(gh run view "$run_id" --json attempt,status,conclusion \
    --jq '[.attempt, .status, (.conclusion // "")] | @tsv'); then
    echo "ERROR: could not read workflow run $run_id" >&2
    exit 1
fi
IFS=$'\t' read -r attempt status conclusion <<< "$info"

if [ "$status" != "completed" ]; then
    echo "ERROR: workflow run $run_id is $status; wait for it to finish before rerunning" >&2
    exit 1
fi
case "$conclusion" in
    failure | timed_out) ;;
    *)
        echo "ERROR: workflow run $run_id concluded $conclusion; only failed runs can be rerun" >&2
        exit 1
        ;;
esac

printf 'Rerunning failed jobs for CI run %s (attempt %s)...\n' "$run_id" "$attempt"
if ! gh run rerun "$run_id" --failed; then
    echo "ERROR: gh run rerun failed for run $run_id" >&2
    exit 1
fi

interval="${CI_RERUN_INTERVAL:-10}"
new_attempt="$attempt"
waited=0
while true; do
    if ! new_attempt=$(gh run view "$run_id" --json attempt --jq '.attempt' 2>/dev/null) \
        || ! [[ "$new_attempt" =~ ^[0-9]+$ ]]; then
        new_attempt="$attempt"
    fi
    if [ "$new_attempt" -gt "$attempt" ]; then
        break
    fi
    if [ "$waited" -ge 120 ]; then
        echo "ERROR: workflow run $run_id did not start a new attempt within 120 seconds" >&2
        exit 1
    fi
    sleep 2
    waited=$((waited + 2))
done

printf 'Watching CI run %s (attempt %s)...\n' "$run_id" "$new_attempt"
watch_status=0
gh run watch "$run_id" --compact --interval "$interval" --exit-status || watch_status=$?

final=$(gh run view "$run_id" --json conclusion,url \
    --jq '[(.conclusion // "unknown"), (.url // "")] | @tsv' 2>/dev/null || printf 'unknown\t')
IFS=$'\t' read -r final_conclusion run_url <<< "$final"
if [ "$watch_status" -eq 0 ] && [ "$final_conclusion" = "success" ]; then
    printf 'CI run %s passed: %s\n' "$run_id" "$run_url"
    exit 0
fi

printf 'CI run %s concluded %s: %s\n' "$run_id" "$final_conclusion" "$run_url" >&2
failed_jobs=$(gh run view "$run_id" --json jobs \
    --jq '[.jobs[] | select(.conclusion == "failure") | .name] | join(", ")' 2>/dev/null || true)
if [ -n "$failed_jobs" ]; then
    printf 'Failed jobs: %s\n' "$failed_jobs" >&2
fi
exit 1
