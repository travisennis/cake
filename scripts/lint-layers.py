#!/usr/bin/env python3
"""Enforce the declared top-level module edge matrix.

The checker parses every Rust source file, ignores comments and string/char
literals, and records each `crate::<top>` reference as a source-to-target edge.
It rejects relative `use super::` and `use self::` imports, including grouped
imports, and relative paths that resolve across a top-level module boundary.
The matrix in `ci/layer-edges.json` is a ratchet: a new edge, a removed edge, or
a forbidden direction fails until the matrix is changed deliberately.

Known exceptions are explicit: `types` may import only `types`, and `cli` may be
imported only by `cli` itself or `exit_code` (the process-boundary classifier).
Other edges are allowed only when the matrix records them, including the cycles
that predate this gate.

Usage:
    scripts/lint-layers.py                 # check the current tree
    scripts/lint-layers.py --write-matrix  # rewrite the declared matrix

Exit codes: 0 clean, 1 violation or scan error, 2 bad usage.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_SRC = ROOT / "src"
DEFAULT_MATRIX = ROOT / "ci" / "layer-edges.json"
MATRIX_SCHEMA = 1

RELATIVE_PATH = re.compile(r"\b(?:super|self)\s*::")
RELATIVE_CHAIN = re.compile(
    r"\b(?:super|self)\b(?:\s*::\s*(?:super|self)\b)*\s*::\s*([A-Za-z_][A-Za-z0-9_]*)"
)
USE_KEYWORD = re.compile(r"\buse\b")
CRATE_PATH = re.compile(r"\bcrate\s*::\s*([A-Za-z_][A-Za-z0-9_]*)")
UNSUPPORTED_CRATE_PATH = re.compile(r"\bcrate\s*::\s*(?:\{|\*)")
RAW_STRING_START = re.compile(r"(?:br|cr|r)(#*)\"")
CLI_IMPORTERS = {"cli", "exit_code"}


def _skip_quoted(text: str, index: int) -> int:
    """Return the index just past a quoted string starting at `index`."""
    quote = text[index]
    index += 1
    while index < len(text):
        if text[index] == "\\":
            index += 2
        elif text[index] == quote:
            return index + 1
        else:
            index += 1
    return index


def _raw_string_end(text: str, index: int) -> int | None:
    """Return the index past a raw string at `index`, or None."""
    if index >= len(text) or text[index] not in "bcr":
        return None
    match = RAW_STRING_START.match(text, index)
    if match is None:
        return None
    hashes = match.group(1)
    start = match.end()
    end = text.find('"' + hashes, start)
    return len(text) if end < 0 else end + len(hashes) + 1


def _char_end(text: str, index: int) -> int | None:
    """Return the index past a char literal, or None for a lifetime."""
    cursor = index + 1
    if cursor >= len(text):
        return None
    if text[cursor] == "\\":
        cursor += 2
        if cursor < len(text) and text[cursor - 1] == "u" and text[cursor] == "{":
            close = text.find("}", cursor)
            cursor = len(text) if close < 0 else close + 1
    else:
        cursor += 1
    if cursor < len(text) and text[cursor] == "'":
        return cursor + 1
    return None


def mask_noise(text: str) -> str:
    """Blank comments and literals while preserving byte positions and lines."""
    masked = list(text)
    index = 0
    length = len(text)

    def blank(start: int, end: int) -> None:
        for position in range(start, min(end, length)):
            if masked[position] != "\n":
                masked[position] = " "

    while index < length:
        if text.startswith("//", index):
            end = text.find("\n", index)
            end = length if end < 0 else end
            blank(index, end)
            index = end
            continue

        if text.startswith("/*", index):
            depth = 1
            end = index + 2
            while end < length and depth:
                if text.startswith("/*", end):
                    depth += 1
                    end += 2
                elif text.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
            blank(index, end)
            index = end
            continue

        if text[index] == '"':
            end = _skip_quoted(text, index)
            blank(index, end)
            index = end
            continue

        raw_end = _raw_string_end(text, index)
        if raw_end is not None:
            blank(index, raw_end)
            index = raw_end
            continue

        if text[index] == "'":
            end = _char_end(text, index)
            if end is not None:
                blank(index, end)
                index = end
                continue

        index += 1

    return "".join(masked)


def top_level_modules(src_dir: Path) -> set[str]:
    """Return the top-level module names represented under `src/`."""
    modules = set()
    for path in src_dir.iterdir():
        if path.is_dir():
            modules.add(path.name)
        elif path.suffix == ".rs" and path.name != "main.rs":
            modules.add(path.stem)
    return modules


def source_module(path: Path, src_dir: Path) -> str | None:
    """Return the top-level module owning `path`, or None for `main.rs`."""
    relative = path.relative_to(src_dir)
    if relative.parts == ("main.rs",):
        return None
    return relative.parts[0] if len(relative.parts) > 1 else relative.stem


def module_path(path: Path, src_dir: Path) -> list[str] | None:
    """Return the module components of `path`, or None for `main.rs`."""
    relative = path.relative_to(src_dir)
    if relative.parts == ("main.rs",):
        return None
    parts = list(relative.parts)
    parts[-1] = parts[-1].removesuffix(".rs")
    if parts[-1] == "mod":
        parts.pop()
    return parts


def use_spans(masked: str) -> list[tuple[int, int]]:
    """Return the character span of each `use` item."""
    spans = []
    for match in USE_KEYWORD.finditer(masked):
        end = masked.find(";", match.end())
        spans.append((match.start(), len(masked) if end < 0 else end))
    return spans


def inside_spans(position: int, spans: list[tuple[int, int]]) -> bool:
    """Whether `position` falls inside any of `spans`."""
    return any(start <= position <= end for start, end in spans)


def scan_source(
    src_dir: Path,
    modules: set[str],
) -> tuple[
    dict[tuple[str, str], list[tuple[str, int]]],
    list[tuple[str, int, str]],
    list[tuple[str, int]],
]:
    """Return edges, relative-path violations, and unsupported crate paths."""
    edges: dict[tuple[str, str], list[tuple[str, int]]] = {}
    relative_violations: list[tuple[str, int, str]] = []
    unsupported_paths: list[tuple[str, int]] = []

    for path in sorted(src_dir.rglob("*.rs")):
        source = source_module(path, src_dir)
        module = module_path(path, src_dir)
        if source is None or module is None:
            continue
        try:
            relative = path.relative_to(ROOT).as_posix()
        except ValueError:
            relative = path.as_posix()
        text = path.read_text(encoding="utf-8")
        masked = mask_noise(text)
        imports = use_spans(masked)

        for start, end in imports:
            for match in RELATIVE_PATH.finditer(masked, start, end):
                line = masked.count("\n", 0, match.start()) + 1
                relative_violations.append(
                    (relative, line, "relative module import; use a crate:: path")
                )

        for match in RELATIVE_CHAIN.finditer(masked):
            if inside_spans(match.start(), imports):
                continue
            target = match.group(1)
            if target not in modules or target == source:
                continue
            prefix = masked[match.start() : match.start(1)]
            if len(re.findall(r"\bsuper\b", prefix)) != len(module):
                continue
            line = masked.count("\n", 0, match.start()) + 1
            relative_violations.append(
                (
                    relative,
                    line,
                    f"relative path crosses to top-level module '{target}'; "
                    f"use crate::{target}",
                )
            )

        for match in UNSUPPORTED_CRATE_PATH.finditer(masked):
            line = masked.count("\n", 0, match.start()) + 1
            unsupported_paths.append((relative, line))

        for match in CRATE_PATH.finditer(masked):
            target = match.group(1)
            if target not in modules or target == source:
                continue
            line = masked.count("\n", 0, match.start()) + 1
            edges.setdefault((source, target), []).append((relative, line))

    return edges, relative_violations, unsupported_paths


def load_matrix(path: Path, modules: set[str]) -> set[tuple[str, str]]:
    """Load and validate the declared edge matrix."""
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        raise SystemExit(
            f"ERROR: edge matrix not found: {path}\n"
            "Run scripts/lint-layers.py --write-matrix."
        ) from None
    except json.JSONDecodeError as error:
        raise SystemExit(f"ERROR: invalid edge matrix {path}: {error}") from None

    if document.get("schema") != MATRIX_SCHEMA:
        raise SystemExit(
            f"ERROR: {path} schema must be {MATRIX_SCHEMA}, "
            f"found {document.get('schema')!r}"
        )
    declared = document.get("edges")
    if not isinstance(declared, dict):
        raise SystemExit(f"ERROR: {path} must contain an 'edges' object")

    missing = modules - set(declared)
    if missing:
        raise SystemExit(
            "ERROR: edge matrix is missing modules: " + ", ".join(sorted(missing))
        )

    matrix: set[tuple[str, str]] = set()
    for source, targets in declared.items():
        if source not in modules:
            raise SystemExit(f"ERROR: matrix names unknown source module {source!r}")
        if not isinstance(targets, list) or any(
            not isinstance(target, str) for target in targets
        ):
            raise SystemExit(
                f"ERROR: matrix entry {source!r} must be a list of module names"
            )
        for target in targets:
            if target not in modules:
                raise SystemExit(
                    f"ERROR: matrix names unknown target module {target!r}"
                )
            if target == source:
                raise SystemExit(
                    f"ERROR: matrix entry {source!r} lists itself as an edge"
                )
            matrix.add((source, target))
    return matrix


def write_matrix(
    path: Path,
    modules: set[str],
    edges: dict[tuple[str, str], list[tuple[str, int]]],
) -> None:
    """Write the current edges as a sorted, complete matrix."""
    declared = {
        module: sorted(target for source, target in edges if source == module)
        for module in sorted(modules)
    }
    document = {
        "schema": MATRIX_SCHEMA,
        "note": (
            "Allowed top-level module edges for src/. This is a ratchet, not an "
            "acyclicity proof: existing cycles are recorded. Add an edge only "
            "with a deliberate architecture decision, and remove an edge when "
            "the code no longer has it. types may import only types; cli may be "
            "imported only by cli and exit_code."
        ),
        "edges": declared,
    }
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(document, indent=2) + "\n", encoding="utf-8")
    total = sum(len(targets) for targets in declared.values())
    try:
        shown = path.relative_to(ROOT)
    except ValueError:
        shown = path
    print(f"Wrote {shown} with {total} edges across {len(modules)} modules.")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--src", type=Path, default=DEFAULT_SRC)
    parser.add_argument("--matrix", type=Path, default=DEFAULT_MATRIX)
    parser.add_argument(
        "--write-matrix",
        action="store_true",
        help="rewrite the matrix from the current tree instead of checking it",
    )
    args = parser.parse_args()

    try:
        modules = top_level_modules(args.src)
    except FileNotFoundError:
        print(f"ERROR: source directory not found: {args.src}", file=sys.stderr)
        return 1

    edges, relative_violations, unsupported_paths = scan_source(args.src, modules)

    if relative_violations:
        print("ERROR: relative path gate failed:", file=sys.stderr)
        for path, line, message in relative_violations:
            print(f"  {path}:{line}: {message}", file=sys.stderr)
        return 1

    if unsupported_paths:
        print(
            "ERROR: grouped or wildcard crate paths are unsupported; "
            "write each module path explicitly.",
            file=sys.stderr,
        )
        for path, line in unsupported_paths:
            print(f"  {path}:{line}: crate::{{...}} or crate::*", file=sys.stderr)
        return 1

    if args.write_matrix:
        write_matrix(args.matrix, modules, edges)
        return 0

    expected = load_matrix(args.matrix, modules)
    actual = set(edges)
    new_edges = sorted(actual - expected)
    stale_edges = sorted(expected - actual)

    violations: list[str] = []
    for source, target in new_edges:
        violations.append(f"new edge {source} -> {target}")
    for source, target in stale_edges:
        violations.append(f"stale matrix edge {source} -> {target}")
    for source, target in actual:
        if source == "types" and target != "types":
            violations.append(f"types may import only types, found {source} -> {target}")
        if target == "cli" and source not in CLI_IMPORTERS:
            violations.append(f"cli may be imported only by cli/exit_code, found {source}")

    if violations:
        print("ERROR: module edge gate failed:", file=sys.stderr)
        for violation in violations:
            print(f"  {violation}", file=sys.stderr)
        if new_edges or stale_edges:
            print(
                "Update ci/layer-edges.json deliberately with "
                "scripts/lint-layers.py --write-matrix, then review the diff.",
                file=sys.stderr,
            )
        for edge in new_edges:
            for path, line in edges[edge][:5]:
                print(f"  evidence: {path}:{line}: crate::{edge[1]}", file=sys.stderr)
        return 1

    print(
        f"Layer gate passed: {len(actual)} edges across {len(modules)} modules; "
        f"0 new, 0 stale; absolute-import check passed."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
