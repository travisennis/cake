#!/usr/bin/env python3
"""Verify backticked `just <recipe>` references name recipes in the justfile.

A removed or renamed recipe otherwise leaves stale commands in docs, skills,
and agent instructions until someone sweeps them by hand. This check reads the
recipe and alias names defined in the justfile and compares every tracked
file's `just <recipe>` references against that set. Inline code spans are
searched in every tracked UTF-8 file; Markdown fenced code blocks are also
searched for lines that invoke `just`. Placeholders such as `just <target>`,
flags such as `just --list`, and references embedded in a larger command are
ignored.

Usage:
    scripts/lint-recipe-refs.py

Exit code is 0 when clean and 1 when any reference names an unknown recipe.
"""

from __future__ import annotations

import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
JUSTFILE = ROOT / "justfile"
RECIPE_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_-]*")
RECIPE_LINE = re.compile(r"^@?([A-Za-z_][A-Za-z0-9_-]*)(?:\s+[^:]*)?:(?!=)")
ALIAS_LINE = re.compile(r"^alias\s+([A-Za-z_][A-Za-z0-9_-]*)\s*:=")
INLINE_CODE = re.compile(r"`([^`]+)`")
FENCE = re.compile(r"^\s*(`{3,}|~{3,})")
FENCED_JUST = re.compile(r"^(?:\$\s+)?(just\s+\S+.*)$")
NON_RECIPE_LINES = {"alias", "export", "import", "mod", "set"}
MARKDOWN_SUFFIXES = {".md", ".markdown"}


@dataclass(frozen=True)
class Reference:
    path: str
    line: int
    recipe: str
    text: str


def load_recipes(path: Path) -> set[str]:
    names: set[str] = set()
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line or line[0].isspace() or line.startswith("#"):
            continue
        alias = ALIAS_LINE.match(line)
        if alias:
            names.add(alias.group(1))
            continue
        match = RECIPE_LINE.match(line)
        if match and match.group(1) not in NON_RECIPE_LINES:
            names.add(match.group(1))
    return names


def recipe_from_command(text: str) -> str | None:
    parts = text.split()
    if not parts or parts[0] != "just":
        return None
    index = 1
    while index < len(parts) and parts[index].startswith("-"):
        index += 1
    if index >= len(parts):
        return None
    token = parts[index]
    if not RECIPE_NAME.fullmatch(token):
        return None
    return token


def tracked_files(root: Path) -> list[str]:
    result = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z"],
        capture_output=True,
        check=False,
    )
    if result.returncode != 0:
        detail = result.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(detail or "git ls-files failed")
    return [name for name in result.stdout.decode("utf-8", "surrogateescape").split("\0") if name]


def scan(root: Path, known: set[str]) -> tuple[int, list[Reference]]:
    total = 0
    stale: list[Reference] = []
    for relative in tracked_files(root):
        path = root / relative
        try:
            raw = path.read_bytes()
        except OSError:
            continue
        if b"\0" in raw:
            continue
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            continue
        markdown = path.suffix.lower() in MARKDOWN_SUFFIXES
        in_fence: tuple[str, int] | None = None
        for number, line in enumerate(text.splitlines(), 1):
            if markdown:
                fence = FENCE.match(line)
                if fence:
                    marker = fence.group(1)
                    if in_fence is None:
                        in_fence = (marker[0], len(marker))
                    elif (
                        in_fence[0] == marker[0]
                        and len(marker) >= in_fence[1]
                        and not line.strip()[len(marker) :].strip()
                    ):
                        in_fence = None
                    continue
            candidates: list[str] = []
            if in_fence is not None:
                candidate = FENCED_JUST.match(line.strip())
                if candidate:
                    candidates.append(candidate.group(1))
            else:
                source = line if markdown else line.replace("\\`", "`")
                for span in INLINE_CODE.findall(source):
                    stripped = span.strip()
                    if stripped == "just" or stripped.startswith("just "):
                        candidates.append(stripped)
            for candidate in candidates:
                recipe = recipe_from_command(candidate)
                if recipe is None:
                    continue
                total += 1
                if recipe not in known:
                    stale.append(Reference(relative, number, recipe, candidate))
    return total, stale


def main() -> int:
    try:
        known = load_recipes(JUSTFILE)
        if not known:
            raise RuntimeError(f"no recipes found in {JUSTFILE}")
        total, stale = scan(ROOT, known)
    except (OSError, RuntimeError) as error:
        print(f"recipe-refs: {error}", file=sys.stderr)
        return 1
    if stale:
        print("Unknown `just` recipe references:", file=sys.stderr)
        for reference in stale:
            print(
                f"  {reference.path}:{reference.line}: `{reference.text}` names "
                f"unknown recipe '{reference.recipe}'",
                file=sys.stderr,
            )
        print("\nUpdate the reference or the justfile recipe.", file=sys.stderr)
        return 1
    print(f"Just recipe references: {total} references name defined recipes.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
