#!/usr/bin/env python3
"""Deprecated thin compatibility shim for the Stop hook.

`rway install-hooks` now wires hosts directly to the static Rust binary
(`rway hook check --format <claude|agy|codex>`) with a POSIX Fail-Open wrapper
(no Python required). This shim is kept for legacy hook entries and tests.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path


def _requested_format(argv: list[str]) -> str | None:
    i = 0
    while i < len(argv):
        arg = argv[i]
        if arg == "--format" and i + 1 < len(argv):
            return argv[i + 1].strip().lower()
        if arg.startswith("--format="):
            return arg.split("=", 1)[1].strip().lower()
        i += 1
    return None


def find_delegate_bin() -> str | None:
    for env_key in ("RWAY_BIN", "DELEGATE_BIN"):
        override = os.environ.get(env_key, "").strip()
        if override and os.access(override, os.X_OK):
            return override
    skill_bin_dir = Path(__file__).resolve().parent.parent / "bin"
    for name in ("rway", "delegate"):
        local_bin = skill_bin_dir / name
        if local_bin.is_file() and os.access(local_bin, os.X_OK):
            return str(local_bin)
    home = Path.home()
    for rel in (
        Path(".local/bin/rway"),
        Path(".local/bin/delegate"),
        Path(".claude/skills/rway/bin/rway"),
        Path(".claude/skills/delegate/bin/delegate"),
    ):
        cand = home / rel
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    return shutil.which("rway") or shutil.which("delegate")


def _fail_open(argv: list[str]) -> int:
    try:
        sys.stdin.buffer.read()
    except OSError:
        pass
    if _requested_format(argv) == "agy":
        sys.stdout.write("{}\n")
    return 0


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    bin_path = find_delegate_bin()
    if not bin_path:
        return _fail_open(args)
    has_fmt = any(a == "--format" or a.startswith("--format=") for a in args)
    cmd = [bin_path, "hook", "check", *args] if has_fmt else [bin_path, "hook", "check", "--format", "claude", *args]
    try:
        res = subprocess.run(cmd, check=False)
        return 0 if res.returncode == 0 else _fail_open(args)
    except OSError:
        return _fail_open(args)


if __name__ == "__main__":
    sys.exit(main())
