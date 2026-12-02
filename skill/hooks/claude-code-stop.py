#!/usr/bin/env python3
"""Thin Claude Code Stop hook wrapper for delegate.

Keeps `~/.claude/settings.json` hook path stable while delegating all zero-lock,
zero-git Stop evaluation (W058 read-state/caller liveness, W060 progressive
single-item disclosure, stall-chain escalation, cross-repo penetration,
per-run deferrals, verbatim source HEAD detection, and fastest-ETA clock in
existing waiter reminders) to `delegate hook check --format claude`.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path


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
        Path(".claude") / "skills" / "rway" / "bin" / "rway",
        Path(".claude") / "skills" / "delegate" / "bin" / "delegate",
    ):
        cand = home / rel
        if cand.is_file() and os.access(cand, os.X_OK):
            return str(cand)
    return shutil.which("rway") or shutil.which("delegate")


def main() -> int:
    bin_path = find_delegate_bin()
    if not bin_path:
        return 0
    try:
        res = subprocess.run([bin_path, "hook", "check", "--format", "claude"], check=False)
        return res.returncode
    except OSError:
        return 0


if __name__ == "__main__":
    sys.exit(main())
