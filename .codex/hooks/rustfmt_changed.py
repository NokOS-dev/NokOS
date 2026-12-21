#!/usr/bin/env python3
"""Format Rust files added or updated by a Codex apply_patch hook."""

import json
import os
import re
import subprocess
import sys
from pathlib import Path


def changed_rust_paths(command: str) -> set[str]:
    paths: set[str] = set()
    for line in command.splitlines():
        match = re.match(r"\*\*\* (?:Update|Add) File: (.+)$", line)
        if match:
            path = match.group(1)
            if path.endswith(".rs"):
                paths.add(path)
    return paths


def main() -> int:
    try:
        event = json.load(sys.stdin)
    except (json.JSONDecodeError, OSError):
        return 0

    tool_input = event.get("tool_input", {})
    if not isinstance(tool_input, dict):
        return 0
    command = tool_input.get("command", "")
    if not isinstance(command, str):
        return 0

    root = Path(event.get("cwd") or os.getcwd()).resolve()
    for raw_path in sorted(changed_rust_paths(command)):
        path = Path(raw_path)
        if not path.is_absolute():
            path = root / path
        path = path.resolve()
        if path.suffix != ".rs" or not path.is_relative_to(root) or not path.is_file():
            continue
        result = subprocess.run(
            ["rustfmt", "--edition", "2024", str(path)],
            check=False,
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            print(result.stderr, file=sys.stderr, end="")
            return result.returncode
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
