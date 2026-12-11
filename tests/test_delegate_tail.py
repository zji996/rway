import json
import shlex
import subprocess
import threading
import unittest
from pathlib import Path

import test_delegate as fixtures


class DelegateTailTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    start_gated = fixtures.DelegateTests.start_gated
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    until = fixtures.DelegateTests.until
    wait_text = fixtures.DelegateTests.wait_text

    def test_tail_and_log_help_exit_zero_cleanly(self):
        for args in (
            ("tail", "--help"),
            ("tail", "-h"),
            ("log", "--help"),
            ("log", "-h"),
            ("help", "tail"),
            ("help", "log"),
        ):
            res = self.cli(*args, human=True)
            self.assertEqual(res.returncode, 0, f"{args}: {res.stderr}")
            self.assertIn("Usage:", res.stdout)
            self.assertIn("events.jsonl", res.stdout)
            self.assertIn("log", res.stdout)
            self.assertNotIn("本会话", res.stdout)

    def test_tail_and_log_format_lines_raw_and_empty_safely(self):
        self.fake_pi([fixtures.answer("all good"), fixtures.SETTLED])
        state = self.outcome(self.cli("run", "--read-only", "--name", "demo", "task"))
        run_dir = Path(state["dir"])
        ev_path = run_dir / "events.jsonl"
        sample_events = [
            {"e": "read", "path": f"{self.work}/src/ui.ts", "at": "2026-12-11T05:33:20Z"},
            {"e": "bash", "cmd": "cargo test -p rway", "at": "2026-12-11T05:33:21Z"},
            {"e": "bash_done", "ok": True, "at": "2026-12-11T05:33:22Z"},
            {"e": "result", "text": "summary line\nsecond line", "at": "2026-12-11T05:33:23Z"},
        ]
        ev_path.write_text("\n".join(json.dumps(e) for e in sample_events) + "\n")

        # Default formatted output via `tail` and `log` alias (by run id and by slug).
        t_res = self.cli("tail", state["run"], human=True)
        self.assertEqual(t_res.returncode, 0, t_res.stderr)
        self.assertIn("read", t_res.stdout)
        self.assertIn("ui.ts", t_res.stdout)
        self.assertIn("bash cargo test -p rway", t_res.stdout)
        self.assertIn("bash_done ok", t_res.stdout)
        self.assertIn("result summary line second line", t_res.stdout)

        l_res = self.cli("log", "demo", "-n", "2", human=True)
        self.assertEqual(l_res.returncode, 0, l_res.stderr)
        lines = [ln for ln in l_res.stdout.splitlines() if ln.strip()]
        self.assertEqual(len(lines), 2, l_res.stdout)
        self.assertIn("bash_done ok", lines[0])
        self.assertIn("result summary line second line", lines[1])

        # `--raw` emits raw JSONL lines.
        raw_res = self.cli("tail", state["run"], "--raw", "--lines", "2", human=True)
        self.assertEqual(raw_res.returncode, 0, raw_res.stderr)
        raw_lines = [ln for ln in raw_res.stdout.splitlines() if ln.strip()]
        self.assertEqual(len(raw_lines), 2, raw_res.stdout)
        self.assertEqual(json.loads(raw_lines[0])["e"], "bash_done")
        self.assertEqual(json.loads(raw_lines[1])["e"], "result")

        # Empty events.jsonl gives a clear notice instead of crashing.
        ev_path.write_text("")
        empty_res = self.cli("tail", state["run"], human=True)
        self.assertEqual(empty_res.returncode, 0, empty_res.stderr)
        self.assertIn("暂无事件日志", empty_res.stdout)

        # Missing events.jsonl also exits 0 with a clear notice.
        ev_path.unlink()
        missing_res = self.cli("tail", state["run"], human=True)
        self.assertEqual(missing_res.returncode, 0, missing_res.stderr)
        self.assertIn("暂无 events.jsonl", missing_res.stdout)

    def test_tail_follow_streams_live_events_and_exits_when_run_finishes(self):
        ev1 = {"type": "tool_execution_start", "toolName": "bash", "args": {"command": "echo step-one"}}
        ev2 = {"type": "tool_execution_end", "toolName": "bash", "isError": False}
        state, gate = self.start_gated(
            "--read-only",
            "--name",
            "live-tail",
            "task",
            attempts=([ev2, fixtures.answer("live done"), fixtures.SETTLED],),
            pre=f"printf '%s\\n' {shlex.quote(json.dumps(ev1))}",
        )
        run_dir = Path(state["dir"])
        self.wait_text(run_dir / "events.jsonl", "echo step-one", "initial event recorded")

        # Release the gate shortly after `tail -f` starts following.
        timer = threading.Timer(0.25, gate.touch)
        timer.start()
        self.addCleanup(timer.cancel)

        proc = subprocess.run(
            [str(fixtures.DELEGATE), "log", state["run"], "-f"],
            cwd=self.work,
            env=self.env,
            text=True,
            capture_output=True,
            timeout=20,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertIn("bash echo step-one", proc.stdout)
        self.assertIn("bash_done ok", proc.stdout)
        self.assertIn("result live done", proc.stdout)


if __name__ == "__main__":
    unittest.main()
