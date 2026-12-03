import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

try:
    from test_delegate import DELEGATE, RWAY_BIN_PATH, settle_supervisors
except ImportError:
    from tests.test_delegate import DELEGATE, RWAY_BIN_PATH, settle_supervisors


def _make_fake_pi(bin_dir: Path) -> Path:
    script = """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
if args and args[0] == "--version":
    print("fake-pi 1.0")
    sys.exit(0)
if len(args) >= 2 and args[1] == "--list-models":
    print("provider model context max-out thinking images")
    print("p m 1M 1K yes yes")
    sys.exit(0)

session_dir = None
session_id = None
prev = ""
for a in args:
    if prev == "--session-dir":
        session_dir = a
    elif prev == "--session-id":
        session_id = a
    prev = a
if session_dir:
    sd = Path(session_dir)
    sd.mkdir(parents=True, exist_ok=True)
    (sd / f"t_{session_id or f'f{os.getpid()}'}.jsonl").write_text("", encoding="utf-8")

(Path.cwd() / "note.txt").write_text("updated\\n", encoding="utf-8")
ev = {
    "type": "message_end",
    "message": {
        "role": "assistant",
        "stopReason": "stop",
        "model": "p/m",
        "usage": {"input": 10, "output": 5, "cacheRead": 0},
        "content": [{"type": "text", "text": "done: updated note.txt"}],
    },
}
print(json.dumps(ev))
print(json.dumps({"type": "agent_settled"}))
"""
    pi_path = bin_dir / "pi"
    pi_path.write_text(script, encoding="utf-8")
    pi_path.chmod(0o755)
    return pi_path


class RwayBrandingTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="rway-brand-")
        self.work = Path(self._tmp.name)
        self.repo = self.work / "repo"
        self.bin_dir = self.work / "bin"
        self.home = self.work / "home"
        self.runs = self.work / "runs"
        self.state = self.work / "state"
        self.cache = self.work / "cache"
        self.config = self.work / "config"
        for d in (
            self.repo,
            self.bin_dir,
            self.home,
            self.runs,
            self.state,
            self.cache,
            self.config / "delegate",
        ):
            d.mkdir(parents=True, exist_ok=True)

        self.rway_bin = RWAY_BIN_PATH
        self.assertEqual(self.rway_bin.name, "rway")
        self.delegate_link = self.bin_dir / "delegate"
        os.symlink(self.rway_bin, self.delegate_link)
        _make_fake_pi(self.bin_dir)

        clean_path = os.pathsep.join(
            p
            for p in os.environ.get("PATH", "").split(os.pathsep)
            if Path(p).name not in {"agent-shims", "measure-shims", "resource-shims", "remote-shims"}
        )
        self.env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("DELEGATE_", "PI_DELEGATE_", "ANTIGRAVITY_", "RWAY_"))
            and k not in {"CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID", "CODEX_SESSION_ID", "PI_SESSION_ID", "RPI_SESSION_ID"}
        }
        self.env.update(
            HOME=str(self.home),
            PATH=f"{self.bin_dir}:{clean_path}",
            DELEGATE_POLL="0.1",
            DELEGATE_RUNS=str(self.runs),
            DELEGATE_CALLER="brand-test-session",
            XDG_STATE_HOME=str(self.state),
            XDG_CACHE_HOME=str(self.cache),
            XDG_CONFIG_HOME=str(self.config),
            DELEGATE_PREMERGE="0",
            DELEGATE_SCOUT_FIRST="0",
            DELEGATE_SESSION_HARNESS_PID="0",
            DELEGATE_SCOUT_MODEL="p/m",
            DELEGATE_REVIEW_MODEL="p/m",
            DELEGATE_WRITE_MODEL="p/m",
            GIT_AUTHOR_NAME="Brand Test",
            GIT_AUTHOR_EMAIL="brand@example.com",
            GIT_COMMITTER_NAME="Brand Test",
            GIT_COMMITTER_EMAIL="brand@example.com",
        )
        (self.config / "delegate" / "config.json").write_text(
            json.dumps({"models": {"main": "p/m"}}), encoding="utf-8"
        )
        subprocess.run(["git", "-C", str(self.repo), "init", "-q"], env=self.env, check=True)
        (self.repo / "note.txt").write_text("initial\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(self.repo), "add", "-A"], env=self.env, check=True)
        subprocess.run(["git", "-C", str(self.repo), "commit", "-q", "-m", "init"], env=self.env, check=True)

    def tearDown(self):
        settle_supervisors(self.runs)
        self._tmp.cleanup()

    def _run(self, binary: Path, *args: str, extra_env: dict[str, str] | None = None):
        env = dict(self.env)
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [str(binary), *args],
            cwd=self.repo,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def test_version_and_help_adapt_to_argv0_and_env_override(self):
        # 1. Invoked as `rway`
        r_ver = self._run(self.rway_bin, "--version")
        self.assertEqual(r_ver.returncode, 0, r_ver.stderr)
        self.assertTrue(r_ver.stdout.strip().startswith("rway "), r_ver.stdout)

        r_help = self._run(self.rway_bin, "--help")
        self.assertEqual(r_help.returncode, 0, r_help.stderr)
        self.assertIn("Usage: rway [-h] [--version] <command> [options]", r_help.stdout)
        self.assertIn("Background multi-agent delegation orchestrator", r_help.stdout)
        self.assertIn("rway-tui", r_help.stdout)
        self.assertIn("rway help --all", r_help.stdout)
        self.assertNotIn("Usage: delegate", r_help.stdout)

        r_help_all = self._run(self.rway_bin, "help", "--all")
        self.assertEqual(r_help_all.returncode, 0, r_help_all.stderr)
        self.assertIn("rway completion bash", r_help_all.stdout)

        r_sub_help = self._run(self.rway_bin, "work", "--help")
        self.assertEqual(r_sub_help.returncode, 0)
        self.assertIn("Usage: rway work ", r_sub_help.stdout)

        # 2. Invoked via `delegate` compat symlink
        d_ver = self._run(self.delegate_link, "--version")
        self.assertEqual(d_ver.returncode, 0, d_ver.stderr)
        self.assertTrue(d_ver.stdout.strip().startswith("delegate "), d_ver.stdout)

        d_help = self._run(self.delegate_link, "--help")
        self.assertEqual(d_help.returncode, 0, d_help.stderr)
        self.assertIn("Usage: delegate [-h] [--version] <command> [options]", d_help.stdout)
        self.assertIn("Background multi-agent delegation orchestrator", d_help.stdout)
        self.assertIn("delegate-tui", d_help.stdout)
        self.assertIn("delegate help --all", d_help.stdout)
        self.assertNotIn("Usage: rway", d_help.stdout)

        d_help_all = self._run(self.delegate_link, "help", "--all")
        self.assertEqual(d_help_all.returncode, 0, d_help_all.stderr)
        self.assertIn("delegate completion bash", d_help_all.stdout)

        d_sub_help = self._run(self.delegate_link, "work", "--help")
        self.assertEqual(d_sub_help.returncode, 0)
        self.assertIn("Usage: delegate work ", d_sub_help.stdout)

        # 3. Legacy test fixture DELEGATE symlink also runs in compat mode
        compat_ver = self._run(DELEGATE, "--version")
        self.assertEqual(compat_ver.returncode, 0)
        self.assertTrue(compat_ver.stdout.strip().startswith("delegate "), compat_ver.stdout)

        # 4. RWAY_CLI_NAME override (valid values only)
        ov_del = self._run(self.rway_bin, "--version", extra_env={"RWAY_CLI_NAME": "delegate"})
        self.assertTrue(ov_del.stdout.strip().startswith("delegate "), ov_del.stdout)
        ov_rway = self._run(self.delegate_link, "--version", extra_env={"RWAY_CLI_NAME": "rway"})
        self.assertTrue(ov_rway.stdout.strip().startswith("rway "), ov_rway.stdout)
        ov_bad = self._run(self.rway_bin, "--version", extra_env={"RWAY_CLI_NAME": "bogus"})
        self.assertTrue(ov_bad.stdout.strip().startswith("rway "), ov_bad.stdout)

    def test_status_work_card_and_hook_pending_use_matching_cli_name(self):
        # Create a work item and a delivered write run using `rway`
        add_res = self._run(self.rway_bin, "work", "add", "验证品牌提示", "--class", "feat")
        self.assertEqual(add_res.returncode, 0, add_res.stderr)
        self.assertIn("rway work show W001", add_res.stdout)
        self.assertNotIn("delegate work show", add_res.stdout)

        start_res = self._run(
            self.rway_bin,
            "start",
            "--worktree",
            "--work",
            "W001",
            "--accept",
            "true",
            "更新 note.txt",
        )
        self.assertEqual(start_res.returncode, 0, start_res.stderr)
        self.assertIn("rway:", start_res.stderr)
        self.assertNotIn("delegate:", start_res.stderr)

        wait_res = self._run(self.rway_bin, "wait")
        self.assertEqual(wait_res.returncode, 0, wait_res.stderr)

        # `rway` views: work, status, hook pending, invalid arg usage
        r_work = self._run(self.rway_bin, "work")
        self.assertEqual(r_work.returncode, 0, r_work.stderr)
        self.assertIn("rway work show", r_work.stdout)
        self.assertNotIn("delegate work", r_work.stdout)

        r_status = self._run(self.rway_bin, "status")
        self.assertEqual(r_status.returncode, 0, r_status.stderr)
        self.assertIn("rway card ", r_status.stdout)
        self.assertNotIn("delegate card ", r_status.stdout)

        r_pending = self._run(self.rway_bin, "hook", "pending")
        self.assertEqual(r_pending.returncode, 0, r_pending.stderr)
        self.assertIn("rway card ", r_pending.stdout)
        self.assertNotIn("delegate card ", r_pending.stdout)

        r_err = self._run(self.rway_bin, "work", "show", "--bogus")
        self.assertEqual(r_err.returncode, 2)
        self.assertIn("usage: rway work show", r_err.stderr)
        self.assertIn("rway:", r_err.stderr)

        r_ask_err = self._run(self.rway_bin, "work", "ask")
        self.assertEqual(r_ask_err.returncode, 2)
        self.assertIn("usage: rway work ask", r_ask_err.stderr)
        self.assertNotIn("delegate work ask", r_ask_err.stderr)

        # `delegate` compat symlink on the exact same repo & state
        d_work = self._run(self.delegate_link, "work")
        self.assertEqual(d_work.returncode, 0, d_work.stderr)
        self.assertIn("delegate work show", d_work.stdout)
        self.assertNotIn("rway work show", d_work.stdout)

        d_status = self._run(self.delegate_link, "status")
        self.assertEqual(d_status.returncode, 0, d_status.stderr)
        self.assertIn("delegate card ", d_status.stdout)
        self.assertNotIn("rway card ", d_status.stdout)

        d_pending = self._run(self.delegate_link, "hook", "pending")
        self.assertEqual(d_pending.returncode, 0, d_pending.stderr)
        self.assertIn("delegate card ", d_pending.stdout)
        self.assertNotIn("rway card ", d_pending.stdout)

        d_err = self._run(self.delegate_link, "work", "show", "--bogus")
        self.assertEqual(d_err.returncode, 2)
        self.assertIn("usage: delegate work show", d_err.stderr)
        self.assertIn("delegate:", d_err.stderr)

        d_ask_err = self._run(self.delegate_link, "work", "ask")
        self.assertEqual(d_ask_err.returncode, 2)
        self.assertIn("usage: delegate work ask", d_ask_err.stderr)
        self.assertNotIn("rway work ask", d_ask_err.stderr)

    def test_help_first_screen_compact_help_all_and_soft_retired_compat(self):
        # Default `--help` shows at most 15 core commands (exact 12) and hints `help --all`.
        top = self._run(self.rway_bin, "--help")
        self.assertEqual(top.returncode, 0, top.stderr)
        self.assertIn("Core commands (12):", top.stdout)
        self.assertIn("rway help --all", top.stdout)

        # Parse listed command names under `Core commands (12):` up to `More commands:`.
        lines = top.stdout.splitlines()
        start_idx = next(i for i, ln in enumerate(lines) if ln.startswith("Core commands (")) + 1
        core_cmds = []
        for ln in lines[start_idx:]:
            if not ln.strip():
                break
            if ln.startswith("  ") and not ln.startswith("   "):
                core_cmds.append(ln.strip().split()[0])
        self.assertEqual(len(core_cmds), 12, core_cmds)
        self.assertLessEqual(len(core_cmds), 15)
        for expected in ("start", "status", "wait", "result", "card", "diff", "land", "reply", "stop", "work", "board", "tui"):
            self.assertIn(expected, core_cmds)
        for retired in ("queue", "note", "handoff"):
            self.assertNotIn(retired, core_cmds, f"soft-retired {retired} must not appear in default --help")

        # `rway help --all` lists all commands including ops and soft-retired compatibility commands.
        full = self._run(self.rway_bin, "help", "--all")
        self.assertEqual(full.returncode, 0, full.stderr)
        self.assertIn("Additional & ops commands", full.stdout)
        self.assertIn("Compatibility / legacy commands", full.stdout)
        for cmd in ("queue", "note", "handoff", "completion", "apply", "lane", "gpu", "colab", "init"):
            self.assertRegex(full.stdout, rf"(?m)^  {cmd}\s+")

        # Soft-retired commands remain 100% parseable and executable via CLI.
        for cmd in ("queue", "note", "handoff"):
            h_res = self._run(self.rway_bin, "help", cmd)
            self.assertEqual(h_res.returncode, 0, (cmd, h_res.stderr))
            self.assertIn(f"Usage: rway {cmd} ", h_res.stdout)
        q_list = self._run(self.rway_bin, "queue", "list")
        self.assertEqual(q_list.returncode, 0, q_list.stderr)
        n_list = self._run(self.rway_bin, "note", "--all")
        self.assertEqual(n_list.returncode, 0, n_list.stderr)
        h_cmd = self._run(self.rway_bin, "handoff", "--help")
        self.assertEqual(h_cmd.returncode, 0, h_cmd.stderr)

    def test_hook_check_zero_subprocess_with_empty_path(self):
        # Run `rway hook check` with completely empty PATH (no git/ps/pgrep/sh) and verify exit 0.
        empty_path_env = dict(self.env)
        empty_path_env["PATH"] = ""
        payload = json.dumps({
            "cwd": str(self.repo),
            "session_id": "zero-subproc-session",
            "stop_hook_active": False,
        })
        for fmt in ("claude", "agy", "json"):
            proc = subprocess.run(
                [str(self.rway_bin), "hook", "check", "--format", fmt],
                cwd=self.repo,
                env=empty_path_env,
                input=payload,
                text=True,
                capture_output=True,
                timeout=15,
            )
            self.assertEqual(proc.returncode, 0, (fmt, proc.stdout, proc.stderr))
            if proc.stdout.strip():
                doc = json.loads(proc.stdout)
                self.assertIsInstance(doc, dict)


if __name__ == "__main__":
    unittest.main()
