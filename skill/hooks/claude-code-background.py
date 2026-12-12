#!/usr/bin/env python3
"""Deprecated thin compatibility shim for the PreToolUse hook.

All PreToolUse hook logic now lives natively in the static Rust binary
(`rway hook pre-tool-use --format <claude|agy|codex|json>`), and
`rway install-hooks` wires hosts directly to `rway` with a POSIX Fail-Open
wrapper (no Python required).

This shim is kept only so legacy hook configurations and compatibility tests
that still invoke `claude-code-background.py` delegate cleanly to `rway` and
fail open (draining stdin, exit 0) if no binary is available.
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


def find_rway_bin() -> str | None:
    for env_key in ("RWAY_BIN", "DELEGATE_BIN"):
        override = os.environ.get(env_key, "").strip()
        if override and os.access(override, os.X_OK):
            return override
    skill_dir = Path(__file__).resolve().parent.parent
    for name in ("rway", "delegate"):
        cand = skill_dir / "bin" / name
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or (skill_dir.parent / "target"))
    for profile in ("release", "debug"):
        cand = target_dir / profile / "rway"
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    home = Path.home()
    for rel in (
        Path(".local/bin/rway"),
        Path(".local/bin/delegate"),
        Path(".claude/skills/rway/bin/rway"),
        Path(".gemini/config/skills/rway/bin/rway"),
        Path(".agents/skills/rway/bin/rway"),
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
        sys.stdout.write('{"decision":"allow"}\n')
    return 0


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    bin_path = find_rway_bin()
    if not bin_path:
        return _fail_open(args)
    # This file is the legacy Claude hook entry point.  Keep its protocol stable even
    # when the parent process also carries a Codex or Agy session marker.  Native
    # installs pass an explicit format themselves, while old hook configurations call
    # this shim without one.
    hook_args = list(args)
    if _requested_format(hook_args) is None:
        hook_args.extend(["--format", "claude"])
    try:
        res = subprocess.run([bin_path, "hook", "pre-tool-use", *hook_args], check=False)
        return 0 if res.returncode == 0 else _fail_open(args)
    except OSError:
        return _fail_open(args)


if __name__ == "__main__":
    sys.exit(main())
