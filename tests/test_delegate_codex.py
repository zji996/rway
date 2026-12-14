"""End-to-end tests for the first-class `codex/` colleague backend (`W856-A`)."""
import json
import os
import unittest
from pathlib import Path

import test_delegate as fixtures

REPO_ROOT = Path(__file__).resolve().parent.parent
CODEX_FIXTURES = REPO_ROOT / "tests" / "fixtures" / "codex-0.177.3"


class DelegateCodexTests(unittest.TestCase):
    fake_pi = fixtures.DelegateTests.fake_pi
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    repo = fixtures.DelegateTests.repo
    until = fixtures.DelegateTests.until
    user_config = fixtures.DelegateTests.user_config

    def setUp(self):
        fixtures.DelegateTests.setUp(self)
        self.fake_home = self.work / "home"
        self.fake_home.mkdir(mode=0o700, exist_ok=True)
        self.env["HOME"] = str(self.fake_home)
        self.env["XDG_CONFIG_HOME"] = str(self.fake_home / ".config")
        # Keep Pi present in PATH for tests that compare backends.
        self.fake_pi([fixtures.answer("pi ok"), fixtures.SETTLED])

    def _install_fake_codex(self, script_body: str) -> Path:
        fake_codex = self.work / "codex-bin" / "codex"
        fake_codex.parent.mkdir(parents=True, exist_ok=True)
        fake_codex.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "if sys.argv[1:] == ['--version']:\n"
            "    print('codex-cli 0.177.3')\n"
            "    sys.exit(0)\n"
            + script_body,
            encoding="utf-8",
        )
        fake_codex.chmod(0o755)
        self.env["DELEGATE_CODEX_BIN"] = str(fake_codex)
        return fake_codex

    def _configure_codex_aliases(self, extra_models=None):
        models = {
            **fixtures.REGISTERED_MODELS,
            "astra": "codex/gpt-6.3-astra",
            "neon": "agy/gemini-4-neon",
        }
        if extra_models:
            models.update(extra_models)
        self.user_config(
            {
                "models": models,
                "tiers": {
                    "scout": "astra",
                    "review": "astra",
                    "write": "astra",
                },
            }
        )
        for k in ("DELEGATE_SCOUT_MODEL", "DELEGATE_REVIEW_MODEL", "DELEGATE_WRITE_MODEL"):
            self.env.pop(k, None)

    def test_codex_start_scout_write_image_thinking_protocol_and_tiers(self):
        repo = self.repo({"a.txt": "hello\n"})
        img = self.work / "sample.png"
        img.write_bytes(b"\x89PNG\r\n\x1a\n")
        calls_log = self.work / "codex-calls.jsonl"
        exec_fixture = (CODEX_FIXTURES / "exec_tool.jsonl").read_text(encoding="utf-8")

        fake_codex = self._install_fake_codex(
            f"""
import json, os, sys
from pathlib import Path

calls_log = Path({str(calls_log)!r})
stdin_text = sys.stdin.read()
rec = {{
    "argv": sys.argv[1:],
    "stdin": stdin_text,
    "cwd": os.getcwd(),
    "shell": os.environ.get("SHELL"),
    "codex_version": os.environ.get("CODEX_VERSION"),
    "codex_thread_id": os.environ.get("CODEX_THREAD_ID"),
    "delegate_agent": os.environ.get("DELEGATE_AGENT"),
}}
with calls_log.open("a", encoding="utf-8") as f:
    f.write(json.dumps(rec) + "\\n")

if "WRITE_TASK" in stdin_text:
    Path("created.txt").write_text("written by codex\\n", encoding="utf-8")

sys.stdout.write({exec_fixture!r})
sys.stdout.flush()
"""
        )
        self._configure_codex_aliases()

        # 1. `rway protocol` exposes `codex` with DELEGATE_CODEX_BIN
        proto_res = self.cli("protocol")
        self.assertEqual(proto_res.returncode, 0, proto_res.stderr)
        proto = json.loads(proto_res.stdout)
        by_name = {a["name"]: a for a in proto["agents"]}
        self.assertIn("codex", by_name)
        self.assertTrue(by_name["codex"]["available"])
        self.assertEqual(by_name["codex"]["bin"], str(fake_codex.resolve()))
        self.assertEqual(by_name["codex"]["version"], "codex-cli 0.177.3")

        # 2. `rway tiers` reports `codex default` and `backend: "codex"`
        tiers_txt = self.cli("tiers")
        self.assertEqual(tiers_txt.returncode, 0, tiers_txt.stderr)
        self.assertIn("codex default", tiers_txt.stdout)
        tiers_json = json.loads(self.cli("tiers", "--json").stdout)
        self.assertEqual(tiers_json["aliases"]["astra"]["backend"], "codex")
        self.assertTrue(tiers_json["aliases"]["astra"]["images"])
        self.assertTrue(tiers_json["aliases"]["astra"]["thinking"])

        # 3. Read-only scout start with `codex/<alias>`, `--thinking minimal`, `--image`
        #    and controller `CODEX_VERSION` / `CODEX_THREAD_ID` in parent env.
        self.env["CODEX_VERSION"] = "0.177.3"
        self.env["CODEX_THREAD_ID"] = "parent-controller-thread"
        started = self.outcome(
            self.cli(
                "start",
                "--read-only",
                "--model",
                "codex/astra",
                "--thinking",
                "minimal",
                "--image",
                str(img),
                "inspect repo",
                cwd=repo,
            )
        )
        run_id = started["run"]
        waited = self.outcome(self.cli("wait", run_id))
        self.assertEqual(waited["state"], "answered", waited)

        run_dir = Path(started["dir"])
        self.assertEqual((run_dir / "result.md").read_text(encoding="utf-8").strip(), "DONE")
        summary = json.loads((run_dir / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual(summary["session"], "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c")
        self.assertEqual(summary["tokens"], {"input": 1211, "output": 48, "cacheRead": 19968})

        events = [
            json.loads(line)
            for line in (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        bash_ev = next(e for e in events if e.get("e") == "bash")
        self.assertEqual(bash_ev["cmd"], "echo CODEX_FIXTURE_OK")

        calls = [
            json.loads(line)
            for line in calls_log.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[:9], [
            "exec",
            "--json",
            "--color",
            "never",
            "--disable",
            "hooks",
            "--disable",
            "shell_snapshot",
            "--dangerously-bypass-approvals-and-sandbox",
        ])
        self.assertIn("-C", argv)
        self.assertIn("-m", argv)
        self.assertEqual(argv[argv.index("-m") + 1], "gpt-6.3-astra")
        self.assertIn('model_reasoning_effort="low"', argv)
        self.assertIn("-i", argv)
        self.assertLess(argv.index("-i"), argv.index("--skip-git-repo-check"))
        self.assertEqual(argv[-1], "-")
        self.assertEqual(calls[0]["delegate_agent"], "codex")
        self.assertIsNone(calls[0]["codex_version"])
        self.assertIsNone(calls[0]["codex_thread_id"])
        if Path("/bin/bash").is_file():
            self.assertEqual(calls[0]["shell"], "/bin/bash")
        self.assertIn("You are a delegated colleague", calls[0]["stdin"])

        # 4. Write mode with `--accept`
        written = self.outcome(
            self.cli(
                "start",
                "--model",
                "astra",
                "--thinking",
                "high",
                "--accept",
                "test -f created.txt",
                "WRITE_TASK create file",
                cwd=repo,
            )
        )
        waited_w = self.outcome(self.cli("wait", written["run"]))
        self.assertEqual(waited_w["state"], "delivered", waited_w)
        self.assertEqual(waited_w["accept"]["exitCode"], 0)

    def test_codex_reply_resume_and_three_turn_cumulative_usage_deltas(self):
        repo = self.repo({"a.txt": "v1\n"})
        calls_log = self.work / "codex-3turn-calls.jsonl"
        turn_counter = self.work / "codex-turn-count.txt"
        t1 = (CODEX_FIXTURES / "exec_tool.jsonl").read_text(encoding="utf-8")
        t2 = (CODEX_FIXTURES / "resume_turn2.jsonl").read_text(encoding="utf-8")
        t3 = (CODEX_FIXTURES / "resume_turn3.jsonl").read_text(encoding="utf-8")

        self._install_fake_codex(
            f"""
import json, sys
from pathlib import Path

calls_log = Path({str(calls_log)!r})
counter = Path({str(turn_counter)!r})
idx = int(counter.read_text()) + 1 if counter.exists() else 1
counter.write_text(str(idx))

stdin_text = sys.stdin.read()
with calls_log.open("a", encoding="utf-8") as f:
    f.write(json.dumps({{"turn": idx, "argv": sys.argv[1:], "stdin": stdin_text}}) + "\\n")

fixtures = [{t1!r}, {t2!r}, {t3!r}]
sys.stdout.write(fixtures[min(idx - 1, len(fixtures) - 1)])
sys.stdout.flush()
"""
        )
        self._configure_codex_aliases()

        # Turn 1
        r1 = self.outcome(self.cli("start", "--read-only", "--model", "astra", "turn one", cwd=repo))
        self.assertEqual(self.outcome(self.cli("wait", r1["run"]))["state"], "answered")
        s1 = json.loads((Path(r1["dir"]) / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual(s1["tokens"], {"input": 1211, "output": 48, "cacheRead": 19968})
        self.assertNotIn("tokensDelta", s1)
        self.assertEqual(s1["usage"]["author"], {"input": 1211, "output": 48, "cacheRead": 19968})
        self.assertNotIn("agyAccount", s1)

        # Turn 2 (`reply` continuing same thread_id)
        r2 = self.outcome(self.cli("reply", r1["run"], "turn two", cwd=repo))
        self.assertEqual(self.outcome(self.cli("wait", r2["run"]))["state"], "answered")
        s2 = json.loads((Path(r2["dir"]) / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual((Path(r2["dir"]) / "result.md").read_text(encoding="utf-8").strip(), "CODEX_FIXTURE_OK")
        self.assertEqual(s2["tokens"], {"input": 1253, "output": 57, "cacheRead": 30592})
        self.assertEqual(s2["tokensDelta"], {"input": 42, "output": 9, "cacheRead": 10624})
        self.assertEqual(s2["usage"]["author"], {"input": 42, "output": 9, "cacheRead": 10624})

        # Turn 3 (`reply` continuing same thread_id again)
        r3 = self.outcome(self.cli("reply", r2["run"], "turn three", cwd=repo))
        self.assertEqual(self.outcome(self.cli("wait", r3["run"]))["state"], "answered")
        s3 = json.loads((Path(r3["dir"]) / "summary.json").read_text(encoding="utf-8"))
        self.assertEqual((Path(r3["dir"]) / "result.md").read_text(encoding="utf-8").strip(), "/tmp")
        self.assertEqual(s3["tokens"], {"input": 2606, "output": 100, "cacheRead": 50688})
        self.assertEqual(s3["tokensDelta"], {"input": 1353, "output": 43, "cacheRead": 20096})
        self.assertEqual(s3["usage"]["author"], {"input": 1353, "output": 43, "cacheRead": 20096})

        # Verify resume CLI argument ordering & no repeated addendum on turns 2 and 3
        calls = [
            json.loads(line)
            for line in calls_log.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(calls), 3)
        for c in calls[1:]:
            argv = c["argv"]
            self.assertEqual(argv[:5], ["exec", "--color", "never", "resume", "--json"])
            self.assertNotIn("-C", argv)
            self.assertEqual(argv[-3:], ["--skip-git-repo-check", "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c", "-"])
            self.assertNotIn("You are a delegated colleague", c["stdin"])

        # Verify `live-usage.json` & `usage-rounds.jsonl` keep `isAgy == False` and `provider == "codex"`
        live3 = json.loads((Path(r3["dir"]) / "live-usage.json").read_text(encoding="utf-8"))
        self.assertFalse(live3["isAgy"])
        self.assertEqual(live3["provider"], "codex")
        self.assertIsNone(live3["agyAccount"])
        self.assertEqual(live3["tokens"], {"input": 1353, "output": 43, "cacheRead": 20096})

        # Verify `rway usage` default excludes codex, while `rway usage --all` sums exact deltas (no double count)
        usage_default = json.loads(self.cli("usage", "--json").stdout)
        self.assertEqual(usage_default["totals"]["total"]["total"], 0)
        usage_all = json.loads(self.cli("usage", "--all", "--json").stdout)
        self.assertEqual(usage_all["totals"]["total"]["input"], 1211 + 42 + 1353)
        self.assertEqual(usage_all["totals"]["total"]["output"], 48 + 9 + 43)
        self.assertEqual(usage_all["totals"]["total"]["cacheRead"], 19968 + 10624 + 20096)

    def test_codex_in_run_append_with_image_drains_via_resume(self):
        repo = self.repo({"a.txt": "v0\n"})
        round1_ready = self.work / "round1-ready"
        round1_go = self.work / "round1-go"
        calls_log = self.work / "codex-append-calls.jsonl"
        counter_file = self.work / "codex-append-count.txt"
        img2 = self.work / "followup.png"
        img2.write_bytes(b"\x89PNG\r\n\x1a\n")
        t1 = (CODEX_FIXTURES / "exec_tool.jsonl").read_text(encoding="utf-8")
        t2 = (CODEX_FIXTURES / "resume_turn2.jsonl").read_text(encoding="utf-8")

        self._install_fake_codex(
            f"""
import json, sys, time
from pathlib import Path

ready = Path({str(round1_ready)!r})
go = Path({str(round1_go)!r})
calls_log = Path({str(calls_log)!r})
counter = Path({str(counter_file)!r})
idx = int(counter.read_text()) + 1 if counter.exists() else 1
counter.write_text(str(idx))

stdin_text = sys.stdin.read()
with calls_log.open("a", encoding="utf-8") as f:
    f.write(json.dumps({{"call": idx, "argv": sys.argv[1:], "stdin": stdin_text}}) + "\\n")

if idx == 1:
    sys.stdout.write('{{"type":"thread.started","thread_id":"01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c"}}\\n')
    sys.stdout.flush()
    ready.touch()
    while not go.exists():
        time.sleep(0.02)
    Path("a.txt").write_text("round1\\n", encoding="utf-8")
    for line in {t1!r}.splitlines()[1:]:
        sys.stdout.write(line + "\\n")
    sys.stdout.flush()
else:
    Path("a.txt").write_text("round2\\n", encoding="utf-8")
    sys.stdout.write({t2!r})
    sys.stdout.flush()
"""
        )
        self._configure_codex_aliases()

        started = self.outcome(self.cli("start", "--model", "astra", "initial task", cwd=repo))
        run_id = started["run"]
        run_dir = Path(started["dir"])

        self.until(lambda: round1_ready.exists(), "round 1 ready", timeout=15)

        # Reply while active WITH `--image`: Codex must queue as `in_run` (not fallback).
        appended = self.cli("reply", run_id, "please also inspect screenshot", "--image", str(img2), cwd=repo)
        self.assertEqual(appended.returncode, 0, appended.stderr)
        mailbox = json.loads((run_dir / "appends.json").read_text(encoding="utf-8"))
        self.assertEqual(mailbox["items"][0]["delivery"], "in_run")

        round1_go.touch()
        waited = self.outcome(self.cli("wait", run_id))
        self.assertEqual(waited["state"], "answered", waited)

        self.assertEqual((run_dir / "round-1-result.md").read_text(encoding="utf-8").strip(), "DONE")
        self.assertEqual((run_dir / "result.md").read_text(encoding="utf-8").strip(), "CODEX_FIXTURE_OK")

        calls = [
            json.loads(line)
            for line in calls_log.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(calls), 2)
        argv2 = calls[1]["argv"]
        self.assertEqual(argv2[:5], ["exec", "--color", "never", "resume", "--json"])
        self.assertIn("-i", argv2)
        self.assertEqual(argv2[argv2.index("-i") + 1], str(img2))
        self.assertLess(argv2.index("-i"), argv2.index("--skip-git-repo-check"))
        self.assertEqual(argv2[-2:], ["01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c", "-"])
        self.assertIn("please also inspect screenshot", calls[1]["stdin"])

        events = [
            json.loads(line)
            for line in (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertTrue(
            any(e.get("e") == "append_delivered" and e.get("mode") == "in_run" for e in events),
            events,
        )

        rounds = [
            json.loads(line)
            for line in (run_dir / "usage-rounds.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(rounds), 2)
        self.assertEqual(rounds[0]["tokens"], {"input": 1211, "output": 48, "cacheRead": 19968})
        self.assertEqual(rounds[1]["tokens"], {"input": 42, "output": 9, "cacheRead": 10624})
        self.assertFalse(rounds[0]["isAgy"])
        self.assertFalse(rounds[1]["isAgy"])

    def test_codex_login_shell_bash_env_pins_agent_deny_ahead_of_local_bin(self):
        if not Path("/bin/bash").is_file():
            self.skipTest("/bin/bash not present")

        # Simulate real user ~/.profile prepending ~/.local/bin onto PATH on login shells.
        local_bin = self.fake_home / ".local" / "bin"
        local_bin.mkdir(parents=True, exist_ok=True)
        (self.fake_home / ".profile").write_text(
            'export PATH="$HOME/.local/bin:$PATH"\n',
            encoding="utf-8",
        )
        real_tool = local_bin / "secrettool"
        real_tool.write_text("#!/bin/sh\necho REAL_TOOL_RAN\nexit 0\n", encoding="utf-8")
        real_tool.chmod(0o755)

        repo = self.repo(
            {
                "a.txt": "v0\n",
                ".delegate.json": json.dumps(
                    {
                        "agentDeny": [
                            {"argv": ["secrettool"], "hint": "blocked for colleagues"},
                        ]
                    }
                ),
            }
        )
        probe_out = self.work / "bash-lc-probe.json"
        exec_fixture = (CODEX_FIXTURES / "exec_tool.jsonl").read_text(encoding="utf-8")

        self._install_fake_codex(
            f"""
import json, os, subprocess, sys
from pathlib import Path

sys.stdin.read()
proc = subprocess.run(
    ["/bin/bash", "-lc", "secrettool"],
    capture_output=True,
    text=True,
)
Path({str(probe_out)!r}).write_text(
    json.dumps({{
        "returncode": proc.returncode,
        "stdout": proc.stdout,
        "stderr": proc.stderr,
        "bash_env": os.environ.get("BASH_ENV"),
        "shell": os.environ.get("SHELL"),
    }}),
    encoding="utf-8",
)
sys.stdout.write({exec_fixture!r})
sys.stdout.flush()
"""
        )
        self._configure_codex_aliases()

        started = self.outcome(self.cli("start", "--read-only", "--model", "astra", "try tool", cwd=repo))
        waited = self.outcome(self.cli("wait", started["run"]))
        self.assertEqual(waited["state"], "answered", waited)

        probe = json.loads(probe_out.read_text(encoding="utf-8"))
        self.assertEqual(probe["returncode"], 77, probe)
        self.assertNotIn("REAL_TOOL_RAN", probe["stdout"])
        self.assertEqual(probe["shell"], "/bin/bash")
        self.assertTrue(probe["bash_env"] and Path(probe["bash_env"]).is_file(), probe)
        bash_env_lines = Path(probe["bash_env"]).read_text(encoding="utf-8").splitlines()
        self.assertTrue(
            any("export PATH=" in line and "agent-shims" in line for line in bash_env_lines),
            bash_env_lines,
        )
        denied_log = Path(started["dir"]) / "denied.log"
        self.assertTrue(denied_log.is_file())
        self.assertEqual(denied_log.read_text(encoding="utf-8").strip(), "1")
        self.assertIn("blocked for colleagues", probe["stderr"])

    def test_codex_error_model_fixture_fails_without_warning_false_positives(self):
        repo = self.repo({"a.txt": "v0\n"})
        err_fixture = (CODEX_FIXTURES / "error_model.jsonl").read_text(encoding="utf-8")

        self._install_fake_codex(
            f"""
import sys
sys.stdin.read()
sys.stdout.write({err_fixture!r})
sys.stdout.flush()
sys.exit(1)
"""
        )
        self._configure_codex_aliases()

        started = self.outcome(self.cli("start", "--read-only", "--model", "astra", "fail model", cwd=repo))
        waited = self.outcome(self.cli("wait", started["run"]))
        self.assertEqual(waited["state"], "failed", waited)

        events = [
            json.loads(line)
            for line in (Path(started["dir"]) / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        retries = [e for e in events if e.get("e") == "retry"]
        self.assertEqual(len(retries), 4)
        turn_errors = [e for e in events if e.get("e") == "turn_error"]
        self.assertGreaterEqual(len(turn_errors), 1)
        for te in turn_errors:
            self.assertNotIn("Model metadata for", te["detail"])
            self.assertNotIn("Falling back from WebSockets", te["detail"])
            self.assertIn("nonexistent-model-xyz", te["detail"])

    def test_codex_probe_ephemeral_args_reconnect_tolerance_and_turn_failed(self):
        probe_calls = self.work / "codex-probe-calls.jsonl"
        err_lines = (CODEX_FIXTURES / "error_model.jsonl").read_text(encoding="utf-8").splitlines()
        # Lines 0..8 are thread.started, item.completed(error), turn.started, 4x Reconnecting..., item.completed(error)
        reconnect_prefix = "\n".join(err_lines[:8]) + "\n"
        err_full = "\n".join(err_lines) + "\n"
        exec_last = (CODEX_FIXTURES / "exec_tool.jsonl").read_text(encoding="utf-8").splitlines()[-1] + "\n"

        self._install_fake_codex(
            f"""
import json, os, sys
from pathlib import Path

calls = Path({str(probe_calls)!r})
argv = sys.argv[1:]
sys.stdin.read()
with calls.open("a", encoding="utf-8") as f:
    f.write(json.dumps({{
        "argv": argv,
        "delegate_agent": os.environ.get("DELEGATE_AGENT"),
        "shell": os.environ.get("SHELL"),
    }}) + "\\n")

model = argv[argv.index("-m") + 1] if "-m" in argv else ""
if model == "nonexistent-model-xyz":
    sys.stdout.write({err_full!r})
    sys.stdout.flush()
    sys.exit(1)

# Non-fatal item.completed(error) + Reconnecting... followed by turn.completed must succeed.
sys.stdout.write({reconnect_prefix!r})
sys.stdout.write({exec_last!r})
sys.stdout.flush()
"""
        )
        self._configure_codex_aliases(
            extra_models={
                "okcodex": "codex/gpt-6.3-astra",
                "badcodex": "codex/nonexistent-model-xyz",
            }
        )

        # 1. Healthy probe (despite Reconnecting... and item.completed(error) warnings)
        ok_res = self.cli("probe", "--model", "okcodex")
        self.assertEqual(ok_res.returncode, 0, ok_res.stdout + ok_res.stderr)
        self.assertIn("ok", ok_res.stdout)
        self.assertIn("codex/gpt-6.3-astra", ok_res.stdout)

        # 2. Failing probe (`turn.failed`)
        bad_res = self.cli("probe", "--model", "badcodex")
        self.assertIn("FAIL", bad_res.stdout)
        self.assertIn("nonexistent-model-xyz", bad_res.stdout)

        calls = [
            json.loads(line)
            for line in probe_calls.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(calls), 2)
        for call in calls:
            argv = call["argv"]
            self.assertEqual(
                argv[:14],
                [
                    "exec",
                    "--json",
                    "--color",
                    "never",
                    "--ephemeral",
                    "--sandbox",
                    "read-only",
                    "-c",
                    'approval_policy="never"',
                    "--disable",
                    "hooks",
                    "--disable",
                    "shell_snapshot",
                    "--skip-git-repo-check",
                ],
            )
            self.assertEqual(argv[-3:], ["-c", 'model_reasoning_effort="low"', "-"])
            self.assertEqual(call["delegate_agent"], "codex")
            if Path("/bin/bash").is_file():
                self.assertEqual(call["shell"], "/bin/bash")

    def test_codex_reviewer_uses_ro_workspace_continues_on_same_dir_and_resets_across_reply(self):
        repo = self.repo(
            {
                "a.txt": "v0\n",
                ".delegate.json": json.dumps(
                    {
                        "scoutFirst": False,
                        "review": {
                            "enabled": True,
                            "model": "codexrev",
                            "skipSmallZeroRisk": False,
                        },
                    }
                ),
            }
        )
        # Author (Pi) makes distinct edits across initial run, rework round, and reply run.
        pi_counter = self.work / "pi-author-calls.txt"
        self.fake_pi(
            [fixtures.answer("author done"), fixtures.SETTLED],
            pre=(
                f'n=$(cat "{pi_counter}" 2>/dev/null || echo 0); '
                f'n=$((n + 1)); echo "$n" > "{pi_counter}"; '
                'printf "change-round-%s\\n" "$n" >> a.txt'
            ),
        )
        reviewer_calls = self.work / "codex-review-calls.jsonl"
        rev_counter = self.work / "codex-review-count.txt"
        self._install_fake_codex(
            f"""
import json, os, sys
from pathlib import Path

calls_log = Path({str(reviewer_calls)!r})
counter = Path({str(rev_counter)!r})
idx = int(counter.read_text()) + 1 if counter.exists() else 1
counter.write_text(str(idx))

stdin_text = sys.stdin.read()
argv = sys.argv[1:]
with calls_log.open("a", encoding="utf-8") as f:
    f.write(json.dumps({{
        "idx": idx,
        "argv": argv,
        "cwd": os.getcwd(),
        "stdin": stdin_text,
    }}) + "\\n")

if idx == 1:
    tid = "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c"
    verdict = "REWORK\\n请补充注释后再审"
    inp, cached, out = 21179, 19968, 48
elif idx == 2:
    tid = "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c"
    verdict = "PASS\\n返工修改已核实通过"
    inp, cached, out = 31845, 30592, 57
else:
    tid = "01a26b84-9999-7eb0-bce8-331ebf2f4f2c"
    verdict = "PASS\\n跨轮新会话增量审查通过"
    inp, cached, out = 18000, 15000, 40

for ev in [
    {{"type": "thread.started", "thread_id": tid}},
    {{"type": "turn.started"}},
    {{"type": "item.completed", "item": {{"id": "item_0", "type": "agent_message", "text": verdict, "phase": "final_answer"}}}},
    {{"type": "turn.completed", "usage": {{"input_tokens": inp, "cached_input_tokens": cached, "output_tokens": out}}}},
]:
    sys.stdout.write(json.dumps(ev) + "\\n")
sys.stdout.flush()
"""
        )
        self.user_config(
            {
                "models": {
                    **fixtures.REGISTERED_MODELS,
                    "codexrev": "codex/gpt-6.3-astra",
                },
                "tiers": {
                    "scout": "scout",
                    "review": "codexrev",
                    "write": "main",
                },
            }
        )
        for k in ("DELEGATE_SCOUT_MODEL", "DELEGATE_REVIEW_MODEL", "DELEGATE_WRITE_MODEL"):
            self.env.pop(k, None)

        # 1. Start write task -> round 1 review REWORK -> author rework -> round 2 review PASS (same ro_workspace)
        r1 = self.outcome(
            self.cli("start", "--worktree", "--accept", "test -s a.txt", "implement feature", cwd=repo)
        )
        w1 = self.outcome(self.cli("wait", r1["run"]))
        self.assertEqual(w1["state"], "delivered", w1)
        rev1 = json.loads((Path(r1["dir"]) / "review.json").read_text(encoding="utf-8"))
        self.assertEqual(rev1["verdict"], "PASS")
        self.assertEqual(rev1["round"], 2)
        self.assertEqual(rev1["reviewContinuation"], "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c")
        self.assertEqual(rev1["reviewContinuationAgent"], "codex")
        self.assertFalse(rev1["reviewContinuationIsAgy"])
        self.assertIn("review-ro", rev1["reviewWorkdir"])

        # 2. Reply run -> new `review-ro/<run2>` -> Codex reviewer MUST start fresh session (NOT resume stale cwd)
        r2 = self.outcome(self.cli("reply", r1["run"], "add another line", cwd=repo))
        w2 = self.outcome(self.cli("wait", r2["run"]))
        self.assertEqual(w2["state"], "delivered", w2)
        rev2 = json.loads((Path(r2["dir"]) / "review.json").read_text(encoding="utf-8"))
        self.assertEqual(rev2["verdict"], "PASS")
        self.assertEqual(rev2["reviewContinuationAgent"], "codex")
        self.assertFalse(rev2["reviewContinuationIsAgy"])
        self.assertNotEqual(rev1["reviewWorkdir"], rev2["reviewWorkdir"])

        calls = [
            json.loads(line)
            for line in reviewer_calls.read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        self.assertEqual(len(calls), 3)
        # Call 1: fresh session in ro_workspace
        self.assertIn("review-ro", calls[0]["cwd"])
        self.assertNotIn("resume", calls[0]["argv"])
        # Call 2: same ro_workspace -> resumed same thread_id!
        self.assertEqual(calls[1]["cwd"], calls[0]["cwd"])
        self.assertEqual(calls[1]["argv"][:5], ["exec", "--color", "never", "resume", "--json"])
        self.assertEqual(
            calls[1]["argv"][-3:],
            ["--skip-git-repo-check", "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c", "-"],
        )
        # Call 3: different ro_workspace -> fresh session (no `resume`)!
        self.assertIn("review-ro", calls[2]["cwd"])
        self.assertNotEqual(calls[2]["cwd"], calls[0]["cwd"])
        self.assertNotIn("resume", calls[2]["argv"])

    def test_cross_backend_reply_explicit_and_overflow_next_and_read_only_isolation(self):
        repo = self.repo({"a.txt": "v0\n"})
        exec_fixture = (CODEX_FIXTURES / "exec_tool.jsonl").read_text(encoding="utf-8")
        codex_calls = self.work / "codex-cross-calls.jsonl"
        gate = self.work / "codex-busy.gate"
        ready = self.work / "codex-busy.ready"

        self._install_fake_codex(
            f"""
import json, os, sys, time
prompt = sys.stdin.read()
with open({str(codex_calls)!r}, 'a', encoding='utf-8') as f:
    f.write(json.dumps({{"argv": sys.argv[1:], "prompt": prompt}}) + '\\n')
if "HOLD_CODEX_SLOT" in prompt:
    open({str(ready)!r}, 'w').close()
    while not os.path.exists({str(gate)!r}):
        time.sleep(0.05)
sys.stdout.write({exec_fixture!r})
sys.stdout.flush()
"""
        )
        self.user_config(
            {
                "models": {
                    **fixtures.REGISTERED_MODELS,
                    "astra": "codex/gpt-6.3-astra",
                },
                "tiers": {
                    "scout": "astra",
                    "review": "astra",
                    "write": [
                        {"model": "astra", "maxActive": 1, "overflow": "next"},
                        "main",
                    ],
                },
            }
        )
        for k in ("DELEGATE_SCOUT_MODEL", "DELEGATE_REVIEW_MODEL", "DELEGATE_WRITE_MODEL"):
            self.env.pop(k, None)

        # 1. P0 #2: Codex read-only with --in-place or non-git directory must be refused,
        #    while Pi --read-only --in-place stays allowed and still attaches Read-only prompt note.
        refused_ip = self.cli(
            "start", "--read-only", "--in-place", "--model", "astra", "check", cwd=repo
        )
        self.assertEqual(refused_ip.returncode, 2)
        self.assertIn("--in-place", refused_ip.stderr)

        non_git = self.work / "plain-dir"
        non_git.mkdir(exist_ok=True)
        refused_ng = self.cli("start", "--read-only", "--model", "astra", "check", cwd=non_git)
        self.assertEqual(refused_ng.returncode, 2)
        self.assertIn("Git", refused_ng.stderr)

        self.fake_pi([fixtures.answer("pi ro ok"), fixtures.SETTLED])
        pi_ip = self.outcome(
            self.cli("run", "--read-only", "--in-place", "--model", "main", "inspect live", cwd=repo)
        )
        self.assertEqual(pi_ip["state"], "answered")
        pi_ip_prompt = (Path(pi_ip["dir"]) / "prompt.md").read_text(encoding="utf-8")
        self.assertIn("Read-only task:", pi_ip_prompt)

        # 2. P1 #4: Explicit cross-backend reply (`codex` -> `pi`) preserves original task context,
        #    clears fork, uses Pi binary, and succeeds even when parent has no saved session.
        parent = self.outcome(
            self.cli(
                "start", "--read-only", "--model", "astra", "原任务详细规格 CROSS-BACKEND-BRIEF", cwd=repo
            )
        )
        self.assertEqual(self.outcome(self.cli("wait", parent["run"]))["state"], "answered")
        # Remove parent's saved session to prove explicit cross-backend reply doesn't fail early.
        p_sum_path = Path(parent["dir"]) / "summary.json"
        p_sum = json.loads(p_sum_path.read_text(encoding="utf-8"))
        p_sum.pop("session", None)
        p_sum_path.write_text(json.dumps(p_sum), encoding="utf-8")

        self.fake_pi([fixtures.answer("pi explicit cross ok"), fixtures.SETTLED])
        r_explicit = self.outcome(
            self.cli("reply", parent["run"], "--model", "main", "继续核对第二点", cwd=repo)
        )
        self.assertEqual(self.outcome(self.cli("wait", r_explicit["run"]))["state"], "answered")
        m_exp = json.loads((Path(r_explicit["dir"]) / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(m_exp["agent"], "pi")
        self.assertIsNone(m_exp["fork"])
        self.assertNotIn("codex", m_exp["agentBin"])
        exp_prompt = (Path(r_explicit["dir"]) / "prompt.md").read_text(encoding="utf-8")
        self.assertIn("原任务详细规格 CROSS-BACKEND-BRIEF", exp_prompt)
        self.assertIn("继续核对第二点", exp_prompt)
        self.assertIn("只读任务：", exp_prompt)

        # 3. P0 #1: Capacity overflow (`overflow: next`) during `reply --tier write` switching
        #    from Codex to Pi must clear fork, use Pi binary (NOT Codex binary), and preserve context.
        codex_root = self.outcome(
            self.cli("start", "--worktree", "--no-scout", "--model", "astra", "原写任务 OVERFLOW-BRIEF", cwd=repo)
        )
        self.assertEqual(self.outcome(self.cli("wait", codex_root["run"]))["state"], "answered")
        # Occupy Codex's `maxActive: 1` slot with an active run.
        blocker = self.outcome(
            self.cli("start", "--read-only", "--model", "astra", "HOLD_CODEX_SLOT", cwd=repo)
        )
        self.addCleanup(lambda: (gate.touch(), self.cli("stop", blocker["run"])))
        self.until(ready.exists, "codex blocker holding maxActive slot")

        calls_before = len(codex_calls.read_text(encoding="utf-8").splitlines())
        self.fake_pi([fixtures.answer("pi overflow ok"), fixtures.SETTLED])
        r_overflow = self.outcome(
            self.cli("reply", codex_root["run"], "--tier", "write", "满载改选后继续收尾", cwd=repo)
        )
        self.assertEqual(self.outcome(self.cli("wait", r_overflow["run"]))["state"], "answered")
        gate.touch()
        self.cli("wait", blocker["run"])

        m_ov = json.loads((Path(r_overflow["dir"]) / "meta.json").read_text(encoding="utf-8"))
        self.assertEqual(m_ov["agent"], "pi")
        self.assertIsNone(m_ov["fork"])
        self.assertNotIn("codex", m_ov["agentBin"])
        ov_prompt = (Path(r_overflow["dir"]) / "prompt.md").read_text(encoding="utf-8")
        self.assertIn("原写任务 OVERFLOW-BRIEF", ov_prompt)
        self.assertIn("满载改选后继续收尾", ov_prompt)
        # Codex binary must NOT have been invoked for the overflowed Pi reply.
        calls_after = len(codex_calls.read_text(encoding="utf-8").splitlines())
        self.assertEqual(calls_after, calls_before)


if __name__ == "__main__":
    unittest.main()
