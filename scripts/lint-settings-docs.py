#!/usr/bin/env python3
"""Cross-check settings keys in docs/configuration.md against Rust structs.

`docs/configuration.md` is the user authority for `settings.toml` keys, and
the TOML-facing structs under `src/config/` are the code authority. This gate
keeps the two key sets aligned without a build:

- every table header and key assignment, including dotted keys, in a TOML
  example under `docs/configuration.md` must resolve to a field of the mapped
  settings struct; multiline string bodies are not parsed as keys;
- prose key references such as `[sandbox].read_only`, `skills.path`,
  `[tools.bash.judge] model`, and `[profiles.<name>.skills]` must resolve the
  same way;
- every field of every covered settings struct must be mentioned in
  `docs/configuration.md`.

The check is mechanical: it matches field names, serde renames, and table
nesting. It cannot judge whether a key's prose meaning contradicts a sibling
key (for example `model` versus `default_model`); that remains a review
concern. JSON configuration files (`hooks.json` and `mcp.json`) use separate
schemas and are out of scope.

Usage:
    scripts/lint-settings-docs.py

Exit code is 0 when clean and 1 when any documented or Rust key fails.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

DOC_FILE = "docs/configuration.md"

STRUCT_SOURCES = {
    "BashJudgeSettings": "src/config/settings.rs",
    "BashToolSettings": "src/config/settings.rs",
    "CompactionSettingsOverlay": "src/config/settings.rs",
    "GateSettings": "src/config/gates.rs",
    "ImagesSettingsOverlay": "src/config/settings.rs",
    "LimitsSettingsOverlay": "src/config/settings.rs",
    "ModelConfig": "src/config/model.rs",
    "ModelDefinition": "src/config/settings.rs",
    "ProfileBashSettings": "src/config/settings.rs",
    "ProfileJudgeSettings": "src/config/settings.rs",
    "ProfileSettings": "src/config/settings.rs",
    "ProviderHeaders": "src/config/model.rs",
    "ProxySettings": "src/config/proxy.rs",
    "SandboxSettings": "src/config/settings.rs",
    "SessionSettings": "src/config/settings.rs",
    "Settings": "src/config/settings.rs",
    "SkillSettings": "src/config/settings.rs",
    "SkillSettingsOverlay": "src/config/settings.rs",
    "SubagentDefinition": "src/config/subagents.rs",
    "SubagentsSettings": "src/config/subagents.rs",
    "ToolsSettings": "src/config/settings.rs",
    "ToolsSettingsOverlay": "src/config/settings.rs",
    "TypeSafeSettingsOverlay": "src/config/settings.rs",
}

# Nested TOML structure: (parent struct, TOML key) -> (kind, child struct).
# "map" consumes the next table-path segment as an instance name, "list" is an
# array of tables (`[[models]]`), and "any" is a gate-owned config subtree with
# no Cake schema.
CHILDREN = {
    ("BashJudgeSettings", "typesafe"): ("struct", "TypeSafeSettingsOverlay"),
    ("BashToolSettings", "judge"): ("struct", "BashJudgeSettings"),
    ("GateSettings", "config"): ("any", None),
    ("ModelConfig", "provider_headers"): ("struct", "ProviderHeaders"),
    ("ModelDefinition", "provider_headers"): ("struct", "ProviderHeaders"),
    ("ProfileBashSettings", "judge"): ("struct", "ProfileJudgeSettings"),
    ("ProfileJudgeSettings", "typesafe"): ("struct", "TypeSafeSettingsOverlay"),
    ("ProfileSettings", "compaction"): ("struct", "CompactionSettingsOverlay"),
    ("ProfileSettings", "gates"): ("map", "GateSettings"),
    ("ProfileSettings", "images"): ("struct", "ImagesSettingsOverlay"),
    ("ProfileSettings", "limits"): ("struct", "LimitsSettingsOverlay"),
    ("ProfileSettings", "models"): ("list", "ModelDefinition"),
    ("ProfileSettings", "proxy"): ("struct", "ProxySettings"),
    ("ProfileSettings", "sandbox"): ("struct", "SandboxSettings"),
    ("ProfileSettings", "skills"): ("struct", "SkillSettingsOverlay"),
    ("ProfileSettings", "tools"): ("struct", "ToolsSettingsOverlay"),
    ("Settings", "compaction"): ("struct", "CompactionSettingsOverlay"),
    ("Settings", "gates"): ("map", "GateSettings"),
    ("Settings", "images"): ("struct", "ImagesSettingsOverlay"),
    ("Settings", "limits"): ("struct", "LimitsSettingsOverlay"),
    ("Settings", "models"): ("list", "ModelDefinition"),
    ("Settings", "profiles"): ("map", "ProfileSettings"),
    ("Settings", "proxy"): ("struct", "ProxySettings"),
    ("Settings", "sandbox"): ("struct", "SandboxSettings"),
    ("Settings", "sessions"): ("struct", "SessionSettings"),
    ("Settings", "skills"): ("struct", "SkillSettings"),
    ("Settings", "subagents"): ("struct", "SubagentsSettings"),
    ("Settings", "tools"): ("struct", "ToolsSettings"),
    ("ToolsSettings", "bash"): ("struct", "BashToolSettings"),
    ("ToolsSettingsOverlay", "bash"): ("struct", "ProfileBashSettings"),
}

# Flattened map fields: (parent struct) -> (Rust field, map value struct).
# A table key that is not a named field resolves as one map instance, so
# `[subagents.reviewer]` and `[subagents.<name>]` map to SubagentDefinition.
FLATTEN_MAPS = {
    "SubagentsSettings": ("definitions", "SubagentDefinition"),
}

SERDE_ATTR = re.compile(r"#\[\s*serde\s*\((.*?)\)\s*\]")
STRUCT_HEADER = re.compile(r"^\s*(?:pub\s+)?struct\s+([A-Za-z_][A-Za-z0-9_]*)\b[^{]*\{")
FIELD_LINE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*:")
RENAME_VALUE = re.compile(r'\brename\s*=\s*"([^"]+)"')
RENAME_ALL_VALUE = re.compile(r'\brename_all\s*=\s*"([^"]+)"')
SKIP_ITEM = re.compile(r"\b(?:skip|skip_deserializing)\b")

TOML_BLOCK = re.compile(r"^```toml[ \t]*\n(.*?)^```[ \t]*$", re.M | re.S)
FENCED_BLOCK = re.compile(r"^```[^\n]*\n.*?^```[ \t]*$", re.M | re.S)
INLINE_CODE = re.compile(r"`([^`\n]+)`")
IDENTIFIER = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
TOML_BARE_KEY = re.compile(r"[A-Za-z0-9_-]+")

INVALID = ("invalid", None)
ANY = (None, None)


class SettingsSchema:
    """Parsed Rust settings structs and their TOML nesting."""

    def __init__(self, root: Path) -> None:
        self.root = root
        self.fields: dict[str, list[str]] = {}
        self.children = CHILDREN
        self._load_structs()
        self._validate_schema()

    def _load_structs(self) -> None:
        for name, relative in STRUCT_SOURCES.items():
            path = self.root / relative
            try:
                text = path.read_text(encoding="utf-8")
            except OSError as error:
                raise SystemExit(f"cannot read {relative}: {error}") from error
            self.fields[name] = parse_struct_fields(text, name, relative)

    def _validate_schema(self) -> None:
        problems = []
        for (parent, key), (kind, target) in self.children.items():
            if parent not in self.fields:
                problems.append(f"schema map names unknown struct {parent}")
                continue
            if key not in self.fields[parent]:
                problems.append(
                    f"schema map key {parent}.{key} is not a field of {parent} in Rust"
                )
            if kind != "any" and target not in self.fields:
                problems.append(
                    f"schema map target {target} for {parent}.{key} is not a covered struct"
                )
        for parent, (field, target) in FLATTEN_MAPS.items():
            if parent not in self.fields:
                problems.append(f"flatten map names unknown struct {parent}")
                continue
            if field not in self.fields[parent]:
                problems.append(
                    f"flatten map field {parent}.{field} is not a field in Rust"
                )
            if target not in self.fields:
                problems.append(
                    f"flatten map target {target} for {parent} is not a covered struct"
                )
        if problems:
            raise SystemExit(
                "scripts/lint-settings-docs.py schema map is out of date:\n  "
                + "\n  ".join(problems)
            )


def apply_rename_all(name: str, rename_all: str | None) -> str:
    """Apply serde's rename_all casing to a Rust field name."""
    if rename_all is None or rename_all == "snake_case":
        return name
    words = name.split("_")
    if rename_all == "lowercase":
        return name.replace("_", "").lower()
    if rename_all == "UPPERCASE":
        return name.replace("_", "").upper()
    if rename_all == "PascalCase":
        return "".join(word[:1].upper() + word[1:] for word in words)
    if rename_all == "camelCase":
        head, *tail = words
        return head + "".join(word[:1].upper() + word[1:] for word in tail)
    if rename_all == "SCREAMING_SNAKE_CASE":
        return name.upper()
    if rename_all == "kebab-case":
        return name.replace("_", "-")
    if rename_all == "SCREAMING-KEBAB-CASE":
        return name.replace("_", "-").upper()
    raise SystemExit(f"unsupported serde rename_all casing: {rename_all}")


def parse_struct_fields(text: str, name: str, relative: str) -> list[str]:
    """Return the TOML key names of a Rust settings struct."""
    lines = text.splitlines()
    header_index = None
    for index, line in enumerate(lines):
        match = STRUCT_HEADER.match(line)
        if match and match.group(1) == name:
            if header_index is not None:
                raise SystemExit(f"{relative}: struct {name} appears more than once")
            header_index = index
    if header_index is None:
        raise SystemExit(f"{relative}: struct {name} not found")

    struct_rename_all = None
    for line in lines[max(0, header_index - 8) : header_index]:
        attr = SERDE_ATTR.search(line)
        if attr:
            match = RENAME_ALL_VALUE.search(attr.group(1))
            if match:
                struct_rename_all = match.group(1)

    fields: list[str] = []
    pending_rename = None
    pending_skip = False
    pending_attr = ""
    for line in lines[header_index + 1 :]:
        stripped = line.strip()
        if stripped == "}":
            break
        if not stripped or stripped.startswith("//"):
            continue
        if stripped.startswith("#["):
            pending_attr += " " + stripped
            if not stripped.endswith("]"):
                continue
            attr = SERDE_ATTR.search(pending_attr)
            pending_attr = ""
            if attr is None:
                continue
            body = attr.group(1)
            rename = RENAME_VALUE.search(body)
            if rename:
                pending_rename = rename.group(1)
            if SKIP_ITEM.search(body):
                pending_skip = True
            continue
        if pending_attr:
            pending_attr = ""
        match = FIELD_LINE.match(line)
        if match is None:
            continue
        rust_name = match.group(1)
        if pending_skip:
            pending_rename = None
            pending_skip = False
            continue
        toml_name = pending_rename or apply_rename_all(rust_name, struct_rename_all)
        if toml_name in fields:
            raise SystemExit(
                f"{relative}: struct {name} has duplicate TOML key {toml_name!r}"
            )
        fields.append(toml_name)
        pending_rename = None
    if not fields:
        raise SystemExit(f"{relative}: struct {name} has no parsed fields")
    return fields


def scan_toml_line(
    line: str, multiline: str | None
) -> tuple[str, str | None]:
    """Strip comments and multiline string bodies while carrying delimiters."""
    output: list[str] = []
    quote = multiline
    escaped = False
    index = 0
    while index < len(line):
        char = line[index]
        if quote is None:
            if char == "#":
                break
            if line.startswith('"""', index):
                quote = '"""'
                index += 3
                continue
            if line.startswith("'''", index):
                quote = "'''"
                index += 3
                continue
            output.append(char)
            if char in "\"'":
                quote = char
            index += 1
            continue
        if quote in ('"""', "'''"):
            if quote == '"""' and char == "\\":
                index += 2
                continue
            if line.startswith(quote, index):
                quote = None
                index += 3
                continue
            index += 1
            continue
        output.append(char)
        if quote == '"' and escaped:
            escaped = False
        elif quote == '"' and char == "\\":
            escaped = True
        elif char == quote:
            quote = None
        index += 1
    if quote in ('"', "'"):
        quote = None
    return "".join(output), quote


def split_toml_path(title: str) -> list[str]:
    """Split a TOML table header into path segments."""
    segments = []
    current = []
    quote = None
    escaped = False
    for char in title:
        if quote:
            if quote == '"' and escaped:
                escaped = False
            elif quote == '"' and char == "\\":
                escaped = True
            elif char == quote:
                quote = None
            else:
                current.append(char)
        elif char in "\"'":
            quote = char
        elif char == ".":
            segment = "".join(current).strip()
            if segment:
                segments.append(segment)
            current = []
        else:
            current.append(char)
    segment = "".join(current).strip()
    if segment:
        segments.append(segment)
    return segments


def parse_toml_key_path(line: str) -> list[str] | None:
    """Parse the dotted key path on the left of a TOML assignment."""
    segments: list[str] = []
    index = 0
    length = len(line)
    while True:
        while index < length and line[index] in " \t":
            index += 1
        if index >= length:
            return None
        if line[index] in "\"'":
            quote = line[index]
            index += 1
            chars: list[str] = []
            while index < length:
                char = line[index]
                if quote == '"' and char == "\\":
                    if index + 1 >= length:
                        return None
                    chars.append(line[index + 1])
                    index += 2
                    continue
                if char == quote:
                    break
                chars.append(char)
                index += 1
            if index >= length:
                return None
            segments.append("".join(chars))
            index += 1
        else:
            match = TOML_BARE_KEY.match(line, index)
            if match is None:
                return None
            segments.append(match.group(0))
            index = match.end()
        while index < length and line[index] in " \t":
            index += 1
        if index >= length:
            return None
        if line[index] == ".":
            index += 1
            continue
        if line[index] == "=":
            return segments
        return None


def prose_segments(span: str, root_fields: list[str]) -> tuple[list[str], str | None, bool] | None:
    """Parse a prose key reference into path segments and a trailing key.

    Returns `(segments, trailing_key, array_header)`. References that do not
    start from a top-level settings key are not settings references and return
    `None`.
    """
    text = span.strip()
    trailing = None
    bracket_ref = re.match(r"^(\[\[?[^\]]+\]\]?)\s+([A-Za-z_][A-Za-z0-9_]*)$", text)
    if bracket_ref:
        text = bracket_ref.group(1)
        trailing = bracket_ref.group(2)

    dotted_table = re.match(
        r"^(\[\[?[^\]]+\]\]?)\.([A-Za-z_][A-Za-z0-9_.]*)$", text
    )
    if dotted_table:
        table = dotted_table.group(1)
        array_header = table.startswith("[[")
        inner = table[2:-2] if array_header else table[1:-1]
        if not re.match(r"^[A-Za-z0-9_.<>*/-]+$", inner):
            return None
        segments = split_toml_path(inner) + dotted_table.group(2).split(".")
    elif (text.startswith("[[") and text.endswith("]]")) or (
        text.startswith("[") and text.endswith("]")
    ):
        array_header = text.startswith("[[")
        inner = text[2:-2] if array_header else text[1:-1]
        if not re.match(r"^[A-Za-z0-9_.<>*/-]+$", inner):
            return None
        segments = split_toml_path(inner)
    elif re.match(
        r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)+$", text
    ):
        array_header = False
        segments = text.split(".")
    else:
        return None

    if not segments or segments[0] not in root_fields:
        return None
    return segments, trailing, array_header


def diagnostic_check_ids(root: Path) -> set[str]:
    """Read diagnostic check ids so prose mentions of them are not keys."""
    path = root / "src/cli/diagnostic.rs"
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise SystemExit(f"cannot read {path.relative_to(root)}: {error}") from error
    return set(re.findall(r'const\s+CHECK_[A-Z0-9_]+\s*:\s*&str\s*=\s*"([^"]+)"\s*;', text))


class Checker:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.schema = SettingsSchema(root)
        self.check_ids = diagnostic_check_ids(root)
        self.findings: list[str] = []
        self.mentioned: set[str] = set()

    def resolve_path(
        self,
        segments: list[str],
        *,
        array_header: bool,
        allow_scalar_end: bool,
        location: str,
    ) -> tuple[tuple[str | None, str | None], list[str]]:
        """Resolve a settings path, reporting findings on failure."""
        if not segments:
            self.findings.append(f"{location}: empty settings path")
            return INVALID, []
        current = "Settings"
        visited: list[str] = []
        index = 0
        while index < len(segments):
            segment = segments[index]
            if current is None:
                return ANY, visited
            fields = self.schema.fields[current]
            if segment not in fields:
                flattened = FLATTEN_MAPS.get(current)
                if flattened is not None:
                    flat_field, target = flattened
                    self.mentioned.add(flat_field)
                    index += 1
                    if array_header and index == len(segments):
                        self.findings.append(
                            f"{location}: '{segment}' is a definition table, "
                            f"not an array of tables"
                        )
                        return INVALID, visited
                    current = target
                    if index == len(segments):
                        return ("struct", current), visited
                    continue
                self.findings.append(
                    f"{location}: unknown settings key '{segment}' "
                    f"(not a field of {current})"
                )
                return INVALID, visited
            visited.append(segment)
            kind, target = self.schema.children.get((current, segment), ("scalar", None))
            last = index == len(segments) - 1
            if kind == "scalar":
                if not last:
                    self.findings.append(
                        f"{location}: '{segment}' is not a table; cannot nest "
                        f"'{segments[index + 1]}'"
                    )
                    return INVALID, visited
                if array_header:
                    self.findings.append(
                        f"{location}: '{segment}' is not an array of tables"
                    )
                    return INVALID, visited
                if not allow_scalar_end:
                    self.findings.append(
                        f"{location}: '{segment}' is a scalar setting, not a table"
                    )
                    return INVALID, visited
                return ("scalar", None), visited
            if kind == "struct":
                if array_header and last:
                    self.findings.append(
                        f"{location}: '{segment}' is a table, not an array of tables"
                    )
                    return INVALID, visited
                current = target
                index += 1
                if last:
                    return ("struct", current), visited
                continue
            if kind == "list":
                if last:
                    if not array_header:
                        self.findings.append(
                            f"{location}: '{segment}' is an array of tables; "
                            f"use [[{segment}]]"
                        )
                        return INVALID, visited
                    return ("struct", target), visited
                current = target
                index += 1
                continue
            if kind == "map":
                if last:
                    if array_header:
                        self.findings.append(
                            f"{location}: '{segment}' is a map of tables, "
                            f"not an array of tables"
                        )
                        return INVALID, visited
                    return ("map", target), visited
                index += 2
                current = target
                if index == len(segments):
                    if array_header:
                        self.findings.append(
                            f"{location}: '{segment}' is a map of tables, "
                            f"not an array of tables"
                        )
                        return INVALID, visited
                    return ("struct", current), visited
                continue
            if kind == "any":
                return ANY, visited
            self.findings.append(f"{location}: unsupported schema kind {kind!r}")
            return INVALID, visited
        return ("struct", current), visited

    def resolve_assignment(
        self,
        current: tuple[str | None, str | None],
        segments: list[str],
        location: str,
    ) -> list[str]:
        """Resolve a key assignment relative to the current table context."""
        kind, target = current
        if not segments or kind in (None, "invalid") or target is None:
            return []
        if kind == "map":
            if len(segments) == 1:
                return []
            segments = segments[1:]
        elif kind != "struct":
            return []
        struct = target
        visited: list[str] = []
        index = 0
        while index < len(segments):
            segment = segments[index]
            if segment not in self.schema.fields[struct]:
                flattened = FLATTEN_MAPS.get(struct)
                if flattened is not None:
                    flat_field, target = flattened
                    self.mentioned.add(flat_field)
                    struct = target
                    index += 1
                    if index == len(segments):
                        return visited
                    continue
                self.findings.append(
                    f"{location}: unknown settings key '{segment}' "
                    f"(not a field of {struct})"
                )
                return visited
            visited.append(segment)
            if index == len(segments) - 1:
                return visited
            child_kind, child = self.schema.children.get(
                (struct, segment), ("scalar", None)
            )
            if child_kind == "scalar":
                self.findings.append(
                    f"{location}: '{segment}' is not a table; cannot nest "
                    f"'{segments[index + 1]}'"
                )
                return visited
            if child_kind == "any":
                return visited
            if child_kind == "map":
                index += 2
                if index == len(segments):
                    return visited
                struct = child
                continue
            if child_kind in ("struct", "list"):
                struct = child
                index += 1
                continue
            self.findings.append(f"{location}: unsupported schema kind {child_kind!r}")
            return visited
        return visited

    def check_toml_blocks(self, text: str) -> int:
        blocks = 0
        for match in TOML_BLOCK.finditer(text):
            blocks += 1
            block = match.group(1)
            start_line = text.count("\n", 0, match.start(1)) + 1
            self.check_toml_block(block, start_line)
        return blocks

    def check_toml_block(self, block: str, start_line: int) -> None:
        current = ("struct", "Settings")
        multiline = None
        for offset, raw in enumerate(block.splitlines()):
            line_no = start_line + offset
            line, multiline = scan_toml_line(raw, multiline)
            line = line.strip()
            if not line:
                continue
            location = f"{DOC_FILE}:{line_no}"
            if line.startswith("[[") and line.endswith("]]"):
                segments = split_toml_path(line[2:-2])
                current, visited = self.resolve_path(
                    segments,
                    array_header=True,
                    allow_scalar_end=False,
                    location=location,
                )
                self.mentioned.update(visited)
                continue
            if line.startswith("[") and line.endswith("]"):
                segments = split_toml_path(line[1:-1])
                current, visited = self.resolve_path(
                    segments,
                    array_header=False,
                    allow_scalar_end=False,
                    location=location,
                )
                self.mentioned.update(visited)
                continue
            segments = parse_toml_key_path(line)
            if segments is None:
                continue
            visited = self.resolve_assignment(current, segments, location)
            self.mentioned.update(visited)

    def check_prose(self, text: str) -> None:
        masked = list(text)
        for match in FENCED_BLOCK.finditer(text):
            for index in range(match.start(), match.end()):
                if masked[index] != "\n":
                    masked[index] = " "
        masked_text = "".join(masked)
        root_fields = self.schema.fields["Settings"]
        for match in INLINE_CODE.finditer(masked_text):
            span = match.group(1)
            line_no = text.count("\n", 0, match.start(1)) + 1
            if IDENTIFIER.match(span):
                self.mentioned.add(span)
                continue
            if span in self.check_ids:
                continue
            parsed = prose_segments(span, root_fields)
            if parsed is None:
                continue
            segments, trailing, array_header = parsed
            location = f"{DOC_FILE}:{line_no}: `{span}`"
            resolved, visited = self.resolve_path(
                segments,
                array_header=array_header,
                allow_scalar_end=True,
                location=location,
            )
            self.mentioned.update(visited)
            if trailing is None:
                continue
            kind, target = resolved
            if kind is None or kind == "map":
                continue
            if kind == "invalid" or target is None:
                continue
            if trailing not in self.schema.fields[target]:
                self.findings.append(
                    f"{location}: unknown settings key '{trailing}' ({target})"
                )
            else:
                self.mentioned.add(trailing)

    def check_coverage(self) -> None:
        for struct_name in sorted(self.schema.fields):
            for field in self.schema.fields[struct_name]:
                if field not in self.mentioned:
                    self.findings.append(
                        f"{DOC_FILE}: missing documentation for "
                        f"{struct_name}.{field}"
                    )

    def run(self) -> int:
        doc_path = self.root / DOC_FILE
        try:
            text = doc_path.read_text(encoding="utf-8")
        except OSError as error:
            raise SystemExit(f"cannot read {DOC_FILE}: {error}") from error
        blocks = self.check_toml_blocks(text)
        self.check_prose(text)
        self.check_coverage()
        if self.findings:
            print("Settings documentation is out of sync with settings structs:", file=sys.stderr)
            for finding in self.findings:
                print(f"  {finding}", file=sys.stderr)
            print(
                "\nUpdate docs/configuration.md or the Rust settings struct so the "
                "documented keys and fields match.",
                file=sys.stderr,
            )
            return 1
        field_count = sum(len(fields) for fields in self.schema.fields.values())
        print(
            f"Settings docs: {len(self.schema.fields)} structs, {field_count} fields, "
            f"{blocks} TOML blocks checked."
        )
        return 0


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    return Checker(root).run()


if __name__ == "__main__":
    sys.exit(main())
