#!/usr/bin/env python3
"""Triage open Dependabot pull requests with a local merge-conflict probe.

Lists open Dependabot pull requests, summarizes their CI checks, and checks
whether each pull request head merges cleanly into its base branch using
`git merge-tree --write-tree`, which leaves the index and working tree
untouched. The base branch is refreshed from origin, and a pull request head is
fetched only when its remote-tracking ref does not match the pull request head
commit.

Pass --json for a machine-readable report and --rerun to rerun failed workflow
jobs for the listed pull requests. With --json, rerun messages go to stderr so
stdout stays valid JSON. Pass --pr to limit the report to one pull request.

Usage:
    scripts/dependabot-triage.py [--json] [--pr NUMBER] [--rerun]

Exit codes: 0 report produced (including conflicts and failed checks), 1 an
operation failed or a rerun could not be triggered, 2 bad usage.
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
SCHEMA_VERSION = 1
PR_FIELDS = "number,title,headRefName,headRefOid,baseRefName,statusCheckRollup,url"
FAILED_CONCLUSIONS = {
    "ACTION_REQUIRED",
    "CANCELLED",
    "ERROR",
    "FAILURE",
    "STARTUP_FAILURE",
    "TIMED_OUT",
}
RUN_ID = re.compile(r"/actions/runs/(\d+)")
BASE_CACHE: dict[str, tuple[str | None, str | None]] = {}


def execute(command: list[str]) -> subprocess.CompletedProcess[str]:
    try:
        return subprocess.run(command, cwd=ROOT, capture_output=True, text=True, check=False)
    except OSError as error:
        raise RuntimeError(f"could not run {command[0]}: {error}") from error


def git(*args: str) -> subprocess.CompletedProcess[str]:
    return execute(["git", *args])


def ref_commit(ref: str) -> str | None:
    result = git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}")
    if result.returncode != 0:
        return None
    return result.stdout.strip()


def list_pull_requests() -> list[dict[str, Any]]:
    result = execute(
        [
            "gh",
            "pr",
            "list",
            "--author",
            "app/dependabot",
            "--state",
            "open",
            "--limit",
            "100",
            "--json",
            PR_FIELDS,
        ]
    )
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or "gh pr list failed")
    try:
        data = json.loads(result.stdout or "[]")
    except json.JSONDecodeError as error:
        raise RuntimeError(f"could not parse gh pr list output: {error}") from error
    if not isinstance(data, list):
        raise RuntimeError("gh pr list did not return a JSON list")
    return data


def refresh_base(name: str) -> tuple[str | None, str | None]:
    if name in BASE_CACHE:
        return BASE_CACHE[name]
    ref = f"refs/remotes/origin/{name}"
    result = git("fetch", "--quiet", "origin", f"+refs/heads/{name}:{ref}")
    if result.returncode != 0:
        detail = result.stderr.strip() or f"git fetch failed for {name}"
        BASE_CACHE[name] = (None, detail)
        return BASE_CACHE[name]
    BASE_CACHE[name] = (ref, None)
    return BASE_CACHE[name]


def ensure_head(name: str, expected: str) -> tuple[str | None, str | None]:
    ref = f"refs/remotes/origin/{name}"
    if ref_commit(ref) == expected:
        return ref, None
    result = git("fetch", "--quiet", "origin", f"+refs/heads/{name}:{ref}")
    if result.returncode != 0:
        detail = result.stderr.strip() or f"git fetch failed for {name}"
        return None, detail
    if ref_commit(ref) != expected:
        return None, f"fetched {name} does not match pull request head {expected[:12]}"
    return ref, None


def probe_merge(base_name: str, head_name: str, head_sha: str) -> dict[str, Any]:
    base_ref, base_error = refresh_base(base_name)
    if base_ref is None:
        return {"status": "unavailable", "files": [], "detail": base_error}
    head_ref, head_error = ensure_head(head_name, head_sha)
    if head_ref is None:
        return {"status": "unavailable", "files": [], "detail": head_error}
    result = git("merge-tree", "--write-tree", "--name-only", "--no-messages", base_ref, head_ref)
    if result.returncode == 0:
        return {"status": "clean", "files": []}
    if result.returncode == 1:
        lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
        return {"status": "conflict", "files": lines[1:]}
    detail = result.stderr.strip() or f"git merge-tree exited {result.returncode}"
    return {"status": "unavailable", "files": [], "detail": detail}


def check_result(check: dict[str, Any]) -> str:
    typename = check.get("__typename")
    if typename == "StatusContext" or ("state" in check and "status" not in check):
        state = str(check.get("state") or "").upper()
        if state == "SUCCESS":
            return "pass"
        if state in {"FAILURE", "ERROR"}:
            return "fail"
        return "pending"
    status = str(check.get("status") or "").upper()
    conclusion = str(check.get("conclusion") or "").upper()
    if status and status != "COMPLETED":
        return "pending"
    if conclusion in {"SUCCESS", "NEUTRAL", "SKIPPED"}:
        return "pass"
    if conclusion in FAILED_CONCLUSIONS:
        return "fail"
    return "pending"


def summarize_checks(rollup: list[dict[str, Any]]) -> dict[str, Any]:
    failed: list[str] = []
    pending: list[str] = []
    run_ids: set[str] = set()
    for check in rollup:
        name = str(check.get("name") or check.get("context") or "unnamed")
        outcome = check_result(check)
        if outcome == "fail":
            failed.append(name)
            url = str(check.get("detailsUrl") or check.get("targetUrl") or check.get("url") or "")
            match = RUN_ID.search(url)
            if match:
                run_ids.add(match.group(1))
        elif outcome == "pending":
            pending.append(name)
    if failed:
        status = "fail"
    elif pending:
        status = "pending"
    elif rollup:
        status = "pass"
    else:
        status = "none"
    return {
        "status": status,
        "total": len(rollup),
        "failed": sorted(failed),
        "pending": sorted(pending),
        "failed_run_ids": sorted(run_ids),
    }


def build_report(pull_requests: list[dict[str, Any]]) -> list[dict[str, Any]]:
    report: list[dict[str, Any]] = []
    for pull_request in sorted(pull_requests, key=lambda item: item["number"]):
        report.append(
            {
                "number": pull_request["number"],
                "title": pull_request["title"],
                "head_ref": pull_request["headRefName"],
                "head_sha": pull_request["headRefOid"],
                "base_ref": pull_request["baseRefName"],
                "merge": probe_merge(
                    pull_request["baseRefName"],
                    pull_request["headRefName"],
                    pull_request["headRefOid"],
                ),
                "checks": summarize_checks(pull_request.get("statusCheckRollup") or []),
                "url": pull_request.get("url", ""),
            }
        )
    return report


def print_table(report: list[dict[str, Any]]) -> None:
    if not report:
        print("No open Dependabot pull requests.")
        return
    rows: list[list[str]] = []
    for pull_request in report:
        merge = pull_request["merge"]
        merge_text = merge["status"]
        if merge["status"] == "conflict" and merge["files"]:
            merge_text = "conflict: " + ", ".join(merge["files"])
        elif merge["status"] == "unavailable" and merge.get("detail"):
            detail = merge["detail"].splitlines()[0].strip()
            merge_text = "unavailable: " + detail
        checks = pull_request["checks"]
        if checks["status"] == "fail":
            checks_text = "fail: " + ", ".join(checks["failed"])
        elif checks["status"] == "pending":
            checks_text = f"pending: {len(checks['pending'])}"
        else:
            checks_text = checks["status"]
        rows.append(
            [
                str(pull_request["number"]),
                merge_text,
                checks_text,
                pull_request["title"],
            ]
        )
    header = ["PR", "MERGE", "CHECKS", "TITLE"]
    widths = [max(len(row[index]) for row in [header, *rows]) for index in range(3)]

    def format_row(row: list[str]) -> str:
        return (
            f"{row[0]:<{widths[0]}}  {row[1]:<{widths[1]}}  "
            f"{row[2]:<{widths[2]}}  {row[3]}"
        )

    print(format_row(header))
    for row in rows:
        print(format_row(row))


def rerun_failed(report: list[dict[str, Any]], stream: Any) -> bool:
    triggered_any = False
    failed_any = False
    for pull_request in report:
        checks = pull_request["checks"]
        if checks["status"] == "fail" and not checks["failed_run_ids"]:
            print(
                f"PR #{pull_request['number']}: failed checks have no GitHub Actions run id "
                f"({', '.join(checks['failed'])})",
                file=stream,
            )
        for run_id in checks["failed_run_ids"]:
            triggered_any = True
            result = execute(["gh", "run", "rerun", run_id, "--failed"])
            if result.returncode == 0:
                print(
                    f"Rerun triggered for failed run {run_id} (PR #{pull_request['number']})",
                    file=stream,
                )
            else:
                failed_any = True
                detail = result.stderr.strip() or "gh run rerun failed"
                print(
                    f"ERROR: could not rerun run {run_id} (PR #{pull_request['number']}): {detail}",
                    file=stream,
                )
    if not triggered_any:
        print("No failed workflow runs to rerun.", file=stream)
    return failed_any


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="List open Dependabot pull requests with a local merge-conflict probe."
    )
    parser.add_argument("--json", action="store_true", help="print the report as JSON")
    parser.add_argument("--pr", type=int, metavar="NUMBER", help="limit to one pull request number")
    parser.add_argument(
        "--rerun",
        action="store_true",
        help="rerun failed workflow jobs for the listed pull requests",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        pull_requests = list_pull_requests()
        if args.pr is not None:
            pull_requests = [item for item in pull_requests if item["number"] == args.pr]
            if not pull_requests:
                raise RuntimeError(f"PR #{args.pr} is not an open Dependabot pull request")
        report = build_report(pull_requests)
    except RuntimeError as error:
        print(f"ERROR: {error}", file=sys.stderr)
        return 1
    if args.json:
        payload = {"schema_version": SCHEMA_VERSION, "pull_requests": report}
        print(json.dumps(payload, indent=2))
    else:
        print_table(report)
    rerun_failed_any = False
    if args.rerun:
        stream = sys.stderr if args.json else sys.stdout
        rerun_failed_any = rerun_failed(report, stream)
    return 1 if rerun_failed_any else 0


if __name__ == "__main__":
    sys.exit(main())
