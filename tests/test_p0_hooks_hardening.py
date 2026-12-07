"""W540 P0 regression tests: native Rust PreToolUse hook (zero python3), Fail-Open dual-path
shell commands (incl. 128 KiB pipe buffer drain), atomic legacy hook migration, install.sh
uninstall ordering + binary-free fallback cleanup + UX guards, malformed stdin fail-open,
and source_guard git -C / global options handling.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

_TESTS_DIR = str(Path(__file__).resolve().parent)
if _TESTS_DIR not in sys.path:
    sys.path.insert(0, _TESTS_DIR)

import test_delegate as fixtures

ROOT = Path(__file__).resolve().parent.parent
INSTALL = ROOT / "scripts/install.sh"


def _strip_colleague_env(env: dict[str, str]) -> dict[str, str]:
    strip = {
        "PI_DELEGATE_ACTIVE",
        "DELEGATE_AGENT",
        "DELEGATE_RUN_DIR",
        "CURSOR_VERSION",
        "CURSOR_PROJECT_DIR",
        "CURSOR_TRACE_ID",
        "KILO_SESSION_ID",
        "KILOCODE_VERSION",
        "KILO_VERSION",
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CODEX_VERSION",
        "ANTIGRAVITY_AGENT",
        "ANTIGRAVITY_CONVERSATION_ID",
        "PI_SESSION_ID",
        "RPI_SESSION_ID",
        "DELEGATE_CALLER",
    }
    return {k: v for k, v in env.items() if k not in strip}


class P0HooksHardeningTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory(prefix="rway-p0-hooks-")
        self.addCleanup(self._tmp.cleanup)
        self.work = Path(self._tmp.name)
        self.rway_bin = fixtures.RWAY_BIN_PATH
        self.assertTrue(self.rway_bin.is_file(), f"missing compiled rway binary: {self.rway_bin}")

    def _make_isolated_repo(self, name: str, with_bin: bool = True) -> Path:
        iso = self.work / name
        (iso / "scripts").mkdir(parents=True)
        shutil.copy2(INSTALL, iso / "scripts/install.sh")
        (iso / "skill/hooks").mkdir(parents=True)
        (iso / "skill/SKILL.md").write_text(
            "---\nname: rway\ndescription: 测试时使用。Use when testing.\n"
            'metadata:\n  version: "7.0.0"\n  binary: rway\n---\n',
            encoding="utf-8",
        )
        if with_bin:
            (iso / "skill/bin").mkdir(parents=True)
            dst = iso / "skill/bin/rway"
            shutil.copy2(self.rway_bin, dst)
            dst.chmod(0o755)
        return iso

    def _base_install_env(self, home: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
        path_clean = ":".join(
            d
            for d in os.environ.get("PATH", "").split(":")
            if d
            and not (Path(d) / "agy").is_file()
            and not (Path(d) / "claude").is_file()
            and not (Path(d) / "codex").is_file()
            and not (Path(d) / "rway").is_file()
            and not (Path(d) / "delegate").is_file()
        )
        env = {
            k: v
            for k, v in _strip_colleague_env(dict(os.environ)).items()
            if k not in ("RWAY_BIN", "DELEGATE_BIN", "CARGO_TARGET_DIR")
        }
        env.update(
            HOME=str(home),
            PATH=path_clean,
            RWAY_SKIP_BINARIES="1",
            RWAY_SKIP_INIT="1",
            XDG_STATE_HOME=str(home / ".local/state"),
            XDG_CONFIG_HOME=str(home / ".config"),
            XDG_CACHE_HOME=str(home / ".cache"),
        )
        if extra:
            env.update(extra)
        return env

    # 1. Legacy delegate Python hooks migrate atomically across all 3 hosts without residue or double-fire
    def test_1_legacy_delegate_python_hooks_migrate_atomically_across_all_three_hosts(self):
        iso = self._make_isolated_repo("migrate-repo", with_bin=True)
        home = self.work / "home-legacy"

        claude_cfg = home / ".claude/settings.json"
        agy_cfg = home / ".gemini/config/hooks.json"
        codex_cfg = home / ".codex/hooks.json"
        for p in (claude_cfg, agy_cfg, codex_cfg):
            p.parent.mkdir(parents=True, exist_ok=True)

        claude_orig = json.dumps(
            {
                "theme": "dark",
                "hooks": {
                    "Stop": [
                        {"hooks": [{"type": "command", "command": 'python3 "$HOME/.claude/skills/delegate/hooks/claude-code-stop.py"'}]},
                        {"hooks": [{"type": "command", "command": "echo user-claude-stop"}]},
                    ],
                    "PreToolUse": [
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": 'python3 "$HOME/.claude/skills/delegate/hooks/claude-code-background.py"'}]},
                        {"matcher": "Write", "hooks": [{"type": "command", "command": "echo user-claude-pre"}]},
                    ],
                },
            },
            indent=2,
        ) + "\n"
        agy_orig = json.dumps(
            {
                "delegate": {
                    "Stop": [{"type": "command", "command": '"$HOME/.gemini/config/skills/delegate/bin/delegate" hook check --format agy'}],
                    "PreToolUse": [{"matcher": "run_command", "hooks": [{"type": "command", "command": 'python3 "$HOME/.gemini/config/skills/delegate/hooks/claude-code-background.py" --format agy'}]}],
                },
                "user-custom": {
                    "Stop": [{"type": "command", "command": "echo user-agy-stop"}],
                },
            },
            indent=2,
        ) + "\n"
        codex_orig = json.dumps(
            {
                "hooks": {
                    "Stop": [
                        {"hooks": [{"type": "command", "command": '"$HOME/.agents/skills/delegate/bin/delegate" hook check --format codex'}]},
                        {"hooks": [{"type": "command", "command": "echo user-codex-stop"}]},
                    ],
                    "PreToolUse": [
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": 'python3 "$HOME/.agents/skills/delegate/hooks/claude-code-background.py" --format codex'}]},
                    ],
                    "PostToolUse": [
                        {"hooks": [{"type": "command", "command": "echo user-codex-post"}]},
                    ],
                }
            },
            indent=2,
        ) + "\n"

        claude_cfg.write_text(claude_orig, encoding="utf-8")
        agy_cfg.write_text(agy_orig, encoding="utf-8")
        codex_cfg.write_text(codex_orig, encoding="utf-8")

        env = self._base_install_env(home)
        for run_idx in range(2):
            res = subprocess.run(
                [str(iso / "scripts/install.sh")],
                cwd=self.work,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(res.returncode, 0, f"run {run_idx}: {res.stdout}\n{res.stderr}")

        # Verify backups preserved original pre-migration content
        self.assertEqual(claude_cfg.with_name("settings.json.bak").read_text(encoding="utf-8"), claude_orig)
        self.assertEqual(agy_cfg.with_name("hooks.json.bak").read_text(encoding="utf-8"), agy_orig)
        self.assertEqual(codex_cfg.with_name("hooks.json.bak").read_text(encoding="utf-8"), codex_orig)

        # Verify Claude migrated cleanly
        cl = json.loads(claude_cfg.read_text(encoding="utf-8"))
        self.assertEqual(cl["theme"], "dark")
        cl_stops = [h["command"] for e in cl["hooks"]["Stop"] for h in e["hooks"]]
        cl_pres = [h["command"] for e in cl["hooks"]["PreToolUse"] for h in e["hooks"]]
        self.assertIn("echo user-claude-stop", cl_stops)
        self.assertIn("echo user-claude-pre", cl_pres)
        self.assertEqual(sum("hook check --format claude" in c for c in cl_stops), 1, cl_stops)
        self.assertEqual(sum("hook pre-tool-use --format claude" in c for c in cl_pres), 1, cl_pres)
        for c in cl_stops + cl_pres:
            self.assertNotIn("python3", c)
            self.assertNotIn("skills/delegate/", c)
            self.assertNotIn("claude-code-", c)

        # Verify Agy migrated cleanly ("delegate" removed, "rway" added, "user-custom" kept)
        ag = json.loads(agy_cfg.read_text(encoding="utf-8"))
        self.assertNotIn("delegate", ag)
        self.assertEqual(ag["user-custom"]["Stop"][0]["command"], "echo user-agy-stop")
        self.assertEqual(len(ag["rway"]["Stop"]), 1)
        self.assertEqual(len(ag["rway"]["PreToolUse"]), 1)
        ag_stop = ag["rway"]["Stop"][0]["command"]
        ag_pre = ag["rway"]["PreToolUse"][0]["hooks"][0]["command"]
        self.assertIn("hook check --format agy", ag_stop)
        self.assertIn("hook pre-tool-use --format agy", ag_pre)
        for c in (ag_stop, ag_pre):
            self.assertNotIn("python3", c)
            self.assertNotIn("skills/delegate/", c)
            self.assertNotIn("claude-code-", c)

        # Verify Codex migrated cleanly
        cx = json.loads(codex_cfg.read_text(encoding="utf-8"))
        cx_stops = [h["command"] for e in cx["hooks"]["Stop"] for h in e["hooks"]]
        cx_pres = [h["command"] for e in cx["hooks"]["PreToolUse"] for h in e["hooks"]]
        self.assertIn("echo user-codex-stop", cx_stops)
        self.assertEqual(cx["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "echo user-codex-post")
        self.assertEqual(sum("hook check --format codex" in c for c in cx_stops), 1, cx_stops)
        self.assertEqual(sum("hook pre-tool-use --format codex" in c for c in cx_pres), 1, cx_pres)
        for c in cx_stops + cx_pres:
            self.assertNotIn("python3", c)
            self.assertNotIn("skills/delegate/", c)
            self.assertNotIn("claude-code-", c)

    # 2. Violent rm -rf of all rway binaries & skill dirs: Fail-Open with normal & 128 KiB stdin (no EPIPE)
    def test_2_violent_rm_rf_fail_open_with_normal_and_128kib_payload(self):
        home = self.work / "home-rm-rf"
        env = self._base_install_env(home)
        for host in ("agy", "claude", "codex"):
            res = subprocess.run(
                [str(self.rway_bin), "install-hooks", "--host", host],
                cwd=self.work,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stderr)

        # Violently wipe every possible binary & skill directory!
        for wipe in (
            home / ".local/bin",
            home / ".gemini/config/skills",
            home / ".claude/skills",
            home / ".agents/skills",
        ):
            if wipe.exists():
                shutil.rmtree(wipe)

        agy_doc = json.loads((home / ".gemini/config/hooks.json").read_text(encoding="utf-8"))
        claude_doc = json.loads((home / ".claude/settings.json").read_text(encoding="utf-8"))
        codex_doc = json.loads((home / ".codex/hooks.json").read_text(encoding="utf-8"))

        cases = [
            ("agy-pre", agy_doc["rway"]["PreToolUse"][0]["hooks"][0]["command"], '{"decision":"allow"}'),
            ("agy-stop", agy_doc["rway"]["Stop"][0]["command"], "{}"),
            ("claude-pre", claude_doc["hooks"]["PreToolUse"][0]["hooks"][0]["command"], ""),
            ("claude-stop", claude_doc["hooks"]["Stop"][0]["hooks"][0]["command"], ""),
            ("codex-pre", codex_doc["hooks"]["PreToolUse"][0]["hooks"][0]["command"], ""),
            ("codex-stop", codex_doc["hooks"]["Stop"][0]["hooks"][0]["command"], ""),
        ]

        small_payload = json.dumps({"tool_name": "Bash", "tool_input": {"command": "echo ok"}}).encode("utf-8")
        # 128 KiB > 64 KiB Linux pipe buffer to guarantee EPIPE if stdin isn't drained!
        big_payload = json.dumps(
            {
                "toolCall": {
                    "name": "run_command",
                    "args": {"CommandLine": "echo " + ("A" * (128 * 1024))},
                }
            }
        ).encode("utf-8")
        self.assertGreater(len(big_payload), 128 * 1024)

        for label, cmd, expected_stdout in cases:
            for payload_name, payload in (("small", small_payload), ("128KiB", big_payload)):
                with self.subTest(case=label, payload=payload_name):
                    res = subprocess.run(
                        ["/bin/sh", "-c", cmd],
                        input=payload,
                        env={"HOME": str(home), "PATH": "/usr/bin:/bin"},
                        capture_output=True,
                        timeout=15,
                    )
                    self.assertEqual(res.returncode, 0, f"{label}/{payload_name} stderr={res.stderr!r}")
                    stdout = res.stdout.decode("utf-8").strip()
                    if expected_stdout:
                        self.assertEqual(json.loads(stdout), json.loads(expected_stdout), f"{label}/{payload_name}: {stdout!r}")
                    else:
                        self.assertEqual(stdout, "", f"{label}/{payload_name}: {stdout!r}")

    # 3. install.sh --copy -> delete build artifacts -> --uninstall leaves zero hooks & intact user hooks
    def test_3_copy_install_delete_build_artifacts_then_uninstall_cleans_all_hosts(self):
        iso = self._make_isolated_repo("copy-uninstall-repo", with_bin=True)
        home = self.work / "home-copy-un"

        claude_cfg = home / ".claude/settings.json"
        agy_cfg = home / ".gemini/config/hooks.json"
        codex_cfg = home / ".codex/hooks.json"
        for p in (claude_cfg, agy_cfg, codex_cfg):
            p.parent.mkdir(parents=True, exist_ok=True)
        claude_cfg.write_text(
            json.dumps({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo keep-cl"}]}]}}),
            encoding="utf-8",
        )
        agy_cfg.write_text(
            json.dumps({"custom": {"Stop": [{"type": "command", "command": "echo keep-ag"}]}}),
            encoding="utf-8",
        )
        codex_cfg.write_text(
            json.dumps({"hooks": {"PostToolUse": [{"hooks": [{"type": "command", "command": "echo keep-cx"}]}]}}),
            encoding="utf-8",
        )

        env = self._base_install_env(home)
        r_inst = subprocess.run(
            [str(iso / "scripts/install.sh"), "--copy"],
            cwd=self.work,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(r_inst.returncode, 0, r_inst.stdout + r_inst.stderr)
        self.assertIn("hook check --format claude", claude_cfg.read_text(encoding="utf-8"))
        self.assertIn("hook pre-tool-use --format agy", agy_cfg.read_text(encoding="utf-8"))
        self.assertIn("hook pre-tool-use --format codex", codex_cfg.read_text(encoding="utf-8"))

        # Delete source build artifacts completely before uninstalling!
        shutil.rmtree(iso / "skill/bin")

        r_un = subprocess.run(
            [str(iso / "scripts/install.sh"), "--uninstall"],
            cwd=self.work,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(r_un.returncode, 0, r_un.stdout + r_un.stderr)

        # Assert zero rway/delegate hooks across all 3 hosts, and user hooks preserved
        cl = json.loads(claude_cfg.read_text(encoding="utf-8"))
        self.assertEqual(cl["hooks"]["Stop"], [{"hooks": [{"type": "command", "command": "echo keep-cl"}]}])
        self.assertNotIn("PreToolUse", cl["hooks"])

        ag = json.loads(agy_cfg.read_text(encoding="utf-8"))
        self.assertNotIn("rway", ag)
        self.assertNotIn("delegate", ag)
        self.assertEqual(ag["custom"]["Stop"][0]["command"], "echo keep-ag")

        cx = json.loads(codex_cfg.read_text(encoding="utf-8"))
        self.assertNotIn("Stop", cx["hooks"])
        self.assertNotIn("PreToolUse", cx["hooks"])
        self.assertEqual(cx["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "echo keep-cx")

        self.assertFalse((home / ".local/bin/rway").exists() or (home / ".local/bin/rway").is_symlink())
        self.assertFalse((home / ".local/bin/delegate").exists() or (home / ".local/bin/delegate").is_symlink())
        self.assertFalse((home / ".agents/skills/rway").exists())

        # Also test binary-free fallback cleanup when EVERY rway binary is gone BEFORE --uninstall!
        iso2 = self._make_isolated_repo("fallback-uninstall-repo", with_bin=True)
        home2 = self.work / "home-fallback-un"
        for p, body in (
            (home2 / ".claude/settings.json", {"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo keep-cl2"}]}]}}),
            (home2 / ".gemini/config/hooks.json", {"custom": {"Stop": [{"type": "command", "command": "echo keep-ag2"}]}}),
            (home2 / ".codex/hooks.json", {"hooks": {"PostToolUse": [{"hooks": [{"type": "command", "command": "echo keep-cx2"}]}]}}),
        ):
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(json.dumps(body), encoding="utf-8")
        env2 = self._base_install_env(home2)
        self.assertEqual(
            subprocess.run([str(iso2 / "scripts/install.sh"), "--copy"], cwd=self.work, env=env2, capture_output=True, text=True).returncode,
            0,
        )
        # Wipe EVERY copy of rway binary before running --uninstall!
        shutil.rmtree(iso2 / "skill/bin")
        shutil.rmtree(home2 / ".local/bin")
        for sdir in (".agents/skills/rway/bin", ".claude/skills/rway/bin", ".gemini/config/skills/rway/bin"):
            p = home2 / sdir
            if p.exists():
                shutil.rmtree(p)
        r_un2 = subprocess.run(
            [str(iso2 / "scripts/install.sh"), "--uninstall"],
            cwd=self.work,
            env=env2,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(r_un2.returncode, 0, r_un2.stdout + r_un2.stderr)
        cl2 = json.loads((home2 / ".claude/settings.json").read_text(encoding="utf-8"))
        self.assertEqual(cl2["hooks"]["Stop"], [{"hooks": [{"type": "command", "command": "echo keep-cl2"}]}])
        self.assertNotIn("PreToolUse", cl2["hooks"])
        ag2 = json.loads((home2 / ".gemini/config/hooks.json").read_text(encoding="utf-8"))
        self.assertNotIn("rway", ag2)
        self.assertEqual(ag2["custom"]["Stop"][0]["command"], "echo keep-ag2")
        cx2 = json.loads((home2 / ".codex/hooks.json").read_text(encoding="utf-8"))
        self.assertNotIn("Stop", cx2["hooks"])
        self.assertNotIn("PreToolUse", cx2["hooks"])
        self.assertEqual(cx2["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "echo keep-cx2")

    # 4. Zero python3 on PATH: full `rway hook pre-tool-use` rule suite + DELEGATE_AGENT=1 allow
    def test_4_no_python3_path_pre_tool_use_full_rules_and_delegate_agent(self):
        no_py_bin = self.work / "no-python-bin"
        no_py_bin.mkdir()
        git_bin = shutil.which("git")
        self.assertIsNotNone(git_bin)
        (no_py_bin / "git").symlink_to(git_bin)
        no_py_path = str(no_py_bin)
        self.assertIsNone(shutil.which("python3", path=no_py_path))
        self.assertIsNone(shutil.which("python", path=no_py_path))

        repo = self.work / "nopy-repo"
        repo.mkdir()
        subprocess.run(["git", "-C", str(repo), "init", "-q"], check=True)
        (repo / ".local/run/delegate").mkdir(parents=True)

        base_env = _strip_colleague_env(dict(os.environ))
        base_env["PATH"] = no_py_path

        def invoke(args: list[str], payload: dict, extra_env: dict[str, str] | None = None):
            env = {**base_env, **(extra_env or {})}
            res = subprocess.run(
                [str(self.rway_bin), "hook", *args],
                input=json.dumps(payload),
                cwd=str(repo),
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            return res.stdout.strip()

        def claude_payload(cmd: str, bg: bool = False):
            return {
                "cwd": str(repo),
                "tool_name": "Bash",
                "tool_input": {"command": cmd, "run_in_background": bg},
            }

        def agy_payload(cmd: str, wait_ms: int = 5000, is_daemon: bool = False):
            return {
                "cwd": str(repo),
                "toolCall": {
                    "id": "tc1",
                    "name": "run_command",
                    "args": {
                        "CommandLine": cmd,
                        "WaitMsBeforeAsync": wait_ms,
                        "IsDaemon": is_daemon,
                    },
                },
            }

        # Rule 1: self-matching pgrep/pkill
        out1 = json.loads(invoke(["pre-tool-use", "--format", "agy"], agy_payload("pgrep -f worker", wait_ms=500)))
        self.assertEqual(out1["decision"], "deny")
        out1_ok = json.loads(invoke(["pre-tool-use", "--format", "agy"], agy_payload("pgrep -x cargo", wait_ms=500)))
        self.assertEqual(out1_ok["decision"], "allow")

        # Rule 2: dangerous git prune / gc --prune=now / repack -ad / reflog expire
        for bad_git in (
            "git prune",
            "git gc --prune=now",
            "git repack -ad",
            "git reflog expire --expire-unreachable=now --all",
        ):
            res = json.loads(invoke(["pre-tool", "--format", "claude"], claude_payload(bad_git, bg=True)))
            self.assertEqual(res["hookSpecificOutput"]["permissionDecision"], "deny", bad_git)
        self.assertEqual(invoke(["pre-tool-use", "--format", "claude"], claude_payload("git gc")), "")
        self.assertEqual(invoke(["pre-tool-use", "--format", "claude"], claude_payload("git prune --dry-run")), "")

        # Rule 3: foreground blocking rway wait / run / reply --wait (dynamic `rway` branding!)
        for bad_wait in ("rway wait --any", "rway run task", "rway reply --wait j 'fix'"):
            res = json.loads(invoke(["pre-tool-use", "--format", "claude"], claude_payload(bad_wait)))
            self.assertEqual(res["hookSpecificOutput"]["permissionDecision"], "deny", bad_wait)
            self.assertIn("rway wait/run/reply --wait", res["hookSpecificOutput"]["permissionDecisionReason"])
        # Allowed in background (Claude & Agy) and Codex foreground
        self.assertEqual(invoke(["pre-tool-use", "--format", "claude"], claude_payload("rway wait --any", bg=True)), "")
        self.assertEqual(
            json.loads(invoke(["pre-tool-use", "--format", "agy"], agy_payload("rway wait --any", wait_ms=500)))["decision"],
            "allow",
        )
        self.assertEqual(
            invoke(["pre-tool-use", "--format", "codex"], {**claude_payload("rway wait --any --max 5m"), "turn_id": "t1"}),
            "",
        )

        # Rule 4: foreground while/until + sleep poll & foreground timeout <build> (dynamic `rway` hint!)
        poll_res = json.loads(
            invoke(
                ["pre-tool-use", "--format", "agy"],
                agy_payload("until [ -f .local/run/delegate/r1/exit_code ]; do sleep 5; done", wait_ms=5000),
            )
        )
        self.assertEqual(poll_res["decision"], "deny")
        self.assertIn("rway wait --any", poll_res["reason"])
        self.assertNotIn("delegate wait --any", poll_res["reason"])

        cap_res = json.loads(
            invoke(["pre-tool-use", "--format", "agy"], agy_payload("timeout 60 cargo test", wait_ms=5000))
        )
        self.assertEqual(cap_res["decision"], "deny")
        self.assertIn("rway lane", cap_res["reason"])
        self.assertNotIn("delegate lane", cap_res["reason"])

        # Legitimate commands allowed
        for safe_cmd in (
            "ls -la",
            "cargo test",
            "git status",
            "cat > note.md <<'EOF'\nrway wait --any\ngit prune\nEOF",
        ):
            self.assertEqual(invoke(["pre-tool-use", "--format", "claude"], claude_payload(safe_cmd)), "", safe_cmd)
            self.assertEqual(
                json.loads(invoke(["pre-tool-use", "--format", "agy"], agy_payload(safe_cmd)))["decision"],
                "allow",
                safe_cmd,
            )

        # DELEGATE_AGENT=1 immediately allows all commands!
        for dangerous in ("pgrep -f worker", "git prune", "rway wait --any", "timeout 60 cargo test"):
            self.assertEqual(
                invoke(["pre-tool-use", "--format", "claude"], claude_payload(dangerous), extra_env={"DELEGATE_AGENT": "1"}),
                "",
                f"claude DELEGATE_AGENT=1: {dangerous}",
            )
            self.assertEqual(
                json.loads(
                    invoke(["pre-tool-use", "--format", "agy"], agy_payload(dangerous), extra_env={"DELEGATE_AGENT": "1"})
                )["decision"],
                "allow",
                f"agy DELEGATE_AGENT=1: {dangerous}",
            )

    # 5. Corrupt / truncated / empty / non-UTF8 stdin fails open with exit 0 for both pre-tool-use and check
    def test_5_malformed_truncated_and_empty_stdin_fail_open_for_pre_tool_and_stop(self):
        env = _strip_colleague_env(dict(os.environ))
        for k in list(env):
            if k.startswith(("DELEGATE_", "RWAY_")):
                env.pop(k, None)
        env["HOME"] = str(self.work / "home-malformed")
        env["XDG_CONFIG_HOME"] = str(self.work / "config-malformed")
        env["XDG_STATE_HOME"] = str(self.work / "state-malformed")
        env["XDG_CACHE_HOME"] = str(self.work / "cache-malformed")
        bad_inputs = [
            b"",
            b"   \n\t ",
            b"{truncated",
            b"not-json-at-all",
            b"[1, 2, 3]",
            b"null",
            b"\xff\xfe\xfd",
        ]
        for subcmd, agy_expected in (("pre-tool-use", {"decision": "allow"}), ("check", {})):
            for fmt in ("claude", "agy", "codex", "json"):
                for raw in bad_inputs:
                    with self.subTest(subcmd=subcmd, fmt=fmt, raw=raw):
                        res = subprocess.run(
                            [str(self.rway_bin), "hook", subcmd, "--format", fmt],
                            input=raw,
                            cwd=str(self.work),
                            env=env,
                            capture_output=True,
                            timeout=15,
                        )
                        self.assertEqual(res.returncode, 0, f"{subcmd}/{fmt}: stderr={res.stderr!r}")
                        stdout = res.stdout.decode("utf-8").strip()
                        if fmt == "agy":
                            self.assertEqual(json.loads(stdout), agy_expected)
                        elif fmt in ("claude", "codex"):
                            self.assertEqual(stdout, "")
                        else:
                            doc = json.loads(stdout)
                            self.assertEqual(doc["decision"], "allow")

    # 6. install.sh UX: never creates ~/.claude/settings.json without Claude (even on 2nd run), warns on foreign ~/.local/bin/rway
    def test_6_install_sh_no_spurious_claude_settings_and_warns_on_foreign_local_bin(self):
        iso = self._make_isolated_repo("ux-repo", with_bin=True)
        home = self.work / "home-no-claude"
        env = self._base_install_env(home)

        for run_idx in range(2):
            res = subprocess.run(
                [str(iso / "scripts/install.sh")],
                cwd=self.work,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(res.returncode, 0, f"run {run_idx}: {res.stdout}\n{res.stderr}")
            self.assertFalse(
                (home / ".claude/settings.json").exists(),
                f"run {run_idx} unexpectedly created ~/.claude/settings.json without Claude installed",
            )
            self.assertFalse(
                (home / ".gemini/config/hooks.json").exists(),
                f"run {run_idx} unexpectedly created ~/.gemini/config/hooks.json without agy installed",
            )

        # Foreign symlink at ~/.local/bin/rway -> explicit [WARN] instead of silent skip
        home_warn = self.work / "home-warn-bin"
        (home_warn / ".local/bin").mkdir(parents=True)
        foreign = self.work / "foreign-rway"
        foreign.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        foreign.chmod(0o755)
        (home_warn / ".local/bin/rway").symlink_to(foreign)
        env_warn = self._base_install_env(home_warn)
        res_warn = subprocess.run(
            [str(iso / "scripts/install.sh")],
            cwd=self.work,
            env=env_warn,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(res_warn.returncode, 0, res_warn.stdout + res_warn.stderr)
        self.assertIn("[WARN]", res_warn.stderr)
        self.assertIn(".local/bin/rway", res_warn.stderr)
        self.assertEqual(os.readlink(home_warn / ".local/bin/rway"), str(foreign))
        self.assertFalse(
            (home_warn / ".local/bin/delegate").exists() or (home_warn / ".local/bin/delegate").is_symlink(),
            "must not symlink ~/.local/bin/delegate to an unmanaged foreign ~/.local/bin/rway",
        )

    def test_8_copy_from_target_release_delete_target_uninstall_without_python_or_jq(self):
        iso = self._make_isolated_repo("copy-target-only-repo", with_bin=False)
        (iso / "target/release").mkdir(parents=True)
        shutil.copy2(self.rway_bin, iso / "target/release/rway")
        (iso / "target/release/rway").chmod(0o755)

        home = self.work / "home-copy-target-nopy"
        agy_cfg = home / ".gemini/config/hooks.json"
        agy_cfg.parent.mkdir(parents=True, exist_ok=True)
        agy_cfg.write_text(
            json.dumps({"user-keep": {"Stop": [{"type": "command", "command": "echo keep-me"}]}}),
            encoding="utf-8",
        )

        # Build a minimal PATH containing ONLY standard POSIX utilities (no python3, no jq!)
        no_py_dir = self.work / "posix-only-bin"
        no_py_dir.mkdir(exist_ok=True)
        for tool in ("sh", "bash", "echo", "awk", "sed", "grep", "xargs", "mktemp", "cp", "mv", "rm", "ln", "mkdir", "chmod", "dirname", "basename", "readlink", "head", "find", "cat", "cmp", "tr"):
            src = shutil.which(tool)
            if src and not (no_py_dir / tool).exists():
                (no_py_dir / tool).symlink_to(src)
        env = self._base_install_env(home, extra={"PATH": str(no_py_dir)})

        r_inst = subprocess.run(
            ["bash", str(iso / "scripts/install.sh"), "--copy"],
            cwd=self.work,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(r_inst.returncode, 0, r_inst.stdout + r_inst.stderr)
        self.assertTrue((home / ".agents/skills/rway/bin/rway").is_file())
        self.assertEqual(
            os.readlink(home / ".local/bin/rway"),
            str(home / ".agents/skills/rway/bin/rway"),
        )
        self.assertIn("hook pre-tool-use --format agy", agy_cfg.read_text(encoding="utf-8"))

        # Delete source target/release completely before uninstalling with zero python3/jq
        shutil.rmtree(iso / "target")
        r_un = subprocess.run(
            ["bash", str(iso / "scripts/install.sh"), "--uninstall"],
            cwd=self.work,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(r_un.returncode, 0, r_un.stdout + r_un.stderr)
        self.assertNotIn("[WARN]", r_un.stderr)
        ag = json.loads(agy_cfg.read_text(encoding="utf-8"))
        self.assertNotIn("rway", ag)
        self.assertEqual(ag["user-keep"]["Stop"][0]["command"], "echo keep-me")
        self.assertFalse((home / ".local/bin/rway").exists() or (home / ".local/bin/rway").is_symlink())
        self.assertFalse((home / ".local/bin/delegate").exists() or (home / ".local/bin/delegate").is_symlink())

    # 7. source_guard CLI end-to-end: allows git -C / --no-optional-locks / --no-pager / cat-file, refuses writes with 77
    def test_7_source_guard_cli_git_global_options_allow_and_write_refuse_77(self):
        source = self.work / "src-repo"
        tree = self.work / "wt-repo"
        run_dir = self.work / "run-guard"
        for d in (source, tree, run_dir):
            d.mkdir()
        (run_dir / "meta.json").write_text(
            json.dumps({"worktree": {"source": str(source), "path": str(tree)}}),
            encoding="utf-8",
        )

        def check(cmd: str, cwd: Path) -> int:
            res = subprocess.run(
                [str(self.rway_bin), "_source-check", str(run_dir), cmd, str(cwd)],
                cwd=str(cwd),
                capture_output=True,
                text=True,
                timeout=15,
            )
            return res.returncode

        for allow_cmd in (
            f"git -C {source} rev-parse HEAD",
            "git --no-optional-locks status",
            "git --no-pager log -n 3",
            f"git -C {source} cat-file -t HEAD",
        ):
            self.assertEqual(check(allow_cmd, tree), 0, allow_cmd)
            self.assertEqual(check(allow_cmd, source), 0, allow_cmd)

        for deny_cmd in (
            f"git -C {source} commit -m nope",
            f"git -C {source} checkout -- a.txt",
        ):
            self.assertEqual(check(deny_cmd, tree), 77, deny_cmd)
            self.assertEqual(check(deny_cmd, source), 77, deny_cmd)


if __name__ == "__main__":
    unittest.main()
