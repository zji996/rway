import json
import os
import signal
import subprocess
import unittest
from pathlib import Path

import test_delegate as fixtures


class DelegateCliErgonomicsTests(unittest.TestCase):
    setUp = fixtures.DelegateTests.setUp
    fake_pi = fixtures.DelegateTests.fake_pi
    start_gated = fixtures.DelegateTests.start_gated
    cli = fixtures.DelegateTests.cli
    outcome = fixtures.DelegateTests.outcome
    until = fixtures.DelegateTests.until
    repo = fixtures.DelegateTests.repo

    def test_work_close_accepts_reason_alias_and_writes_evidence(self):
        repo = self.repo({"a.txt": "v0\n"})
        added = self.cli("work", "add", "测试别名关闭", "--repo", repo, "--json")
        self.assertEqual(added.returncode, 0, added.stderr)
        wid = json.loads(added.stdout)["id"]

        closed = self.cli("work", "close", wid, "--reason", "已验证通过", "--json")
        self.assertEqual(closed.returncode, 0, closed.stderr)

        shown = self.cli("work", "show", wid, "--json")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        doc = json.loads(shown.stdout)
        self.assertEqual(doc["state"], "done")
        self.assertEqual(doc.get("close_evidence") or doc.get("closeEvidence"), "已验证通过")

    def test_unknown_arguments_suggest_nearest_flag_synonym_and_usage(self):
        cases = [
            (
                ("apply", "--comit"),
                "unrecognized argument '--comit'; did you mean '--commit'?",
                "usage: delegate apply ",
            ),
            (
                ("start", "--readonl", "hello"),
                "unrecognized argument '--readonl'; did you mean '--read-only'?",
                "usage: delegate start ",
            ),
            (
                ("work", "drop", "W001", "--evidence", "obsolete"),
                "unrecognized argument '--evidence'; did you mean '--reason'?",
                "usage: delegate work drop ",
            ),
            (
                ("queue", "list", "--al"),
                "unrecognized argument '--al'; did you mean '--all'?",
                "usage: delegate queue list ",
            ),
            (
                ("agy", "account", "use", "slot1", "--forc"),
                "unrecognized argument '--forc'; did you mean '--force'?",
                "usage: delegate agy account use ",
            ),
            (
                ("card", "--jso"),
                "unrecognized argument '--jso'; did you mean '--json'?",
                "usage: delegate card ",
            ),
            (
                ("reply", "--brief-file", "brief.md"),
                "unrecognized argument '--brief-file'; did you mean '--prompt-file'?",
                "usage: delegate reply ",
            ),
            (
                ("reply", "--brief", "brief.md"),
                "unrecognized argument '--brief'; did you mean '--prompt-file'?",
                "usage: delegate reply ",
            ),
            (
                ("reply", "--file", "brief.md"),
                "unrecognized argument '--file'; did you mean '--prompt-file'?",
                "usage: delegate reply ",
            ),
            (
                ("start", "--brief-file", "brief.md"),
                "unrecognized argument '--brief-file'; did you mean '--prompt-file'?",
                "usage: delegate start ",
            ),
            (
                ("reply", "--prom", "hello"),
                "unrecognized argument '--prom'; did you mean '--prompt' or '--prompt-file'?",
                "usage: delegate reply ",
            ),
            (
                ("reply", "--accept-", "echo ok"),
                "unrecognized argument '--accept-'; did you mean '--accept-also' or '--accept-timeout'?",
                "usage: delegate reply ",
            ),
        ]
        for argv, expected_msg, expected_usage in cases:
            with self.subTest(argv=argv):
                res = self.cli(*argv, human=True)
                self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
                self.assertIn(expected_msg, res.stderr)
                self.assertIn(expected_usage, res.stderr)

    def test_concurrent_wait_attaches_by_default_and_exclusive_returns_76(self):
        self.repo({"a.txt": "v0\n"})
        run, gate = self.start_gated(
            "--read-only",
            "--name",
            "shared-wait",
            "task",
            attempts=([fixtures.answer("shared wait result"), fixtures.SETTLED],),
        )
        run_id = run["run"]
        run_dir = Path(run["dir"])

        w1 = subprocess.Popen(
            [str(fixtures.DELEGATE), "wait", run_id],
            cwd=self.work,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=self.env,
        )
        self.addCleanup(lambda: (w1.terminate(), w1.wait(timeout=5)) if w1.poll() is None else None)
        self.until(lambda: (run_dir / "waiter.lock").is_file(), "waiter #1 claimed waiter.lock")

        # --exclusive preserves legacy exit 76 behavior.
        excl = self.cli("wait", "--exclusive", run_id, human=True)
        self.assertEqual(excl.returncode, 76, excl.stdout + excl.stderr)

        # Default second wait attaches to the same run instead of exiting 76.
        w2 = subprocess.Popen(
            [str(fixtures.DELEGATE), "wait", run_id],
            cwd=self.work,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=self.env,
        )
        self.addCleanup(lambda: (w2.terminate(), w2.wait(timeout=5)) if w2.poll() is None else None)
        self.until(
            lambda: (run_dir / "waiter-attach.lock").is_file(),
            "waiter #2 acquired waiter-attach.lock",
        )

        gate.touch()
        out1, err1 = w1.communicate(timeout=15)
        out2, err2 = w2.communicate(timeout=15)
        self.assertEqual(w1.returncode, 0, out1 + err1)
        self.assertEqual(w2.returncode, 0, out2 + err2)
        self.assertIn("shared wait result", out1)
        self.assertIn("shared wait result", out2)

    def test_attached_waiter_matches_nonzero_exit_code(self):
        repo = self.repo({"a.txt": "v0\n"})
        run, gate = self.start_gated(
            "--worktree",
            "--no-scout",
            "--accept",
            "false",
            "--name",
            "shared-fail",
            "task",
            attempts=([fixtures.answer("failing run"), fixtures.SETTLED],),
            cwd=repo,
        )
        run_id = run["run"]
        run_dir = Path(run["dir"])

        w1 = subprocess.Popen(
            [str(fixtures.DELEGATE), "wait", run_id],
            cwd=repo,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=self.env,
        )
        self.addCleanup(lambda: (w1.terminate(), w1.communicate(timeout=5)) if w1.poll() is None else None)
        self.until(lambda: (run_dir / "waiter.lock").is_file(), "waiter #1 claimed waiter.lock")

        w2 = subprocess.Popen(
            [str(fixtures.DELEGATE), "wait", run_id],
            cwd=repo,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=self.env,
        )
        self.addCleanup(lambda: (w2.terminate(), w2.communicate(timeout=5)) if w2.poll() is None else None)
        self.until(
            lambda: (run_dir / "waiter-attach.lock").is_file(),
            "waiter #2 acquired waiter-attach.lock",
        )

        gate.touch()
        out1, err1 = w1.communicate(timeout=15)
        out2, err2 = w2.communicate(timeout=15)
        self.assertEqual(w1.returncode, 1, out1 + err1)
        self.assertEqual(w2.returncode, w1.returncode, out2 + err2)

    def test_stop_hook_counts_attached_waiter_as_covered(self):
        repo = self.repo({"a.txt": "v0\n"})
        hook_env = dict(self.env)
        hook_env["DELEGATE_CALLER"] = "sess-attach"
        hook_env["DELEGATE_STOP_HOOK_WAITERS"] = ""
        hook_env["DELEGATE_STOP_HOOK_PROCS"] = ""
        self.env["DELEGATE_CALLER"] = "sess-attach"

        run, gate = self.start_gated(
            "--read-only",
            "--name",
            "hook-attach",
            "task",
            attempts=([fixtures.answer("ok"), fixtures.SETTLED],),
        )
        run_id = run["run"]
        run_dir = Path(run["dir"])

        def run_hook():
            proc = subprocess.run(
                [str(fixtures.DELEGATE), "hook", "check", "--format", "claude", "--cwd", str(repo)],
                input=json.dumps({"cwd": str(repo), "session_id": "sess-attach", "stop_hook_active": False}),
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                env=hook_env,
                timeout=10,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            return json.loads(proc.stdout) if proc.stdout.strip() else None

        w1 = subprocess.Popen(
            [str(fixtures.DELEGATE), "wait", run_id],
            cwd=repo,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=hook_env,
        )
        self.addCleanup(lambda: (w1.terminate(), w1.wait(timeout=5)) if w1.poll() is None else None)
        self.until(lambda: (run_dir / "waiter.lock").is_file(), "waiter #1 claimed waiter.lock")

        w2 = subprocess.Popen(
            [str(fixtures.DELEGATE), "wait", run_id],
            cwd=repo,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=hook_env,
        )
        self.addCleanup(lambda: (w2.terminate(), w2.wait(timeout=5)) if w2.poll() is None else None)
        self.until(
            lambda: (run_dir / "waiter-attach.lock").is_file(),
            "waiter #2 acquired waiter-attach.lock",
        )

        # Kill primary waiter so ONLY attached waiter #2 remains.
        w1.terminate()
        w1.communicate(timeout=5)
        self.assertIsNone(run_hook(), "attached waiter must keep run covered in Stop hook")

        # Once attached waiter #2 also exits, Stop hook blocks as uncovered.
        w2.terminate()
        w2.communicate(timeout=5)
        blocked = run_hook()
        self.assertIsNotNone(blocked)
        self.assertEqual(blocked["decision"], "block")
        gate.touch()

    def test_sigpipe_foreground_exits_cleanly_without_panic(self):
        repo = self.repo({"a.txt": "v0\n"})
        # Pipeline `status | head -n 1` exits 0 with zero Rust panic output on stderr.
        proc = subprocess.run(
            f'"{fixtures.DELEGATE}" status | head -n 1',
            shell=True,
            cwd=repo,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=self.env,
            timeout=15,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertNotIn("panicked at", proc.stderr)
        self.assertNotIn("Broken pipe", proc.stderr)

        # Deterministically close the pipe read end before spawning so the very first
        # stdout write hits EPIPE/SIGPIPE rather than fitting inside the kernel pipe buffer.
        for argv in (("status",), ("help",), ("wait", "--help")):
            r_fd, w_fd = os.pipe()
            os.close(r_fd)
            try:
                proc_broken = subprocess.run(
                    [str(fixtures.DELEGATE), *argv],
                    cwd=repo,
                    stdout=w_fd,
                    stderr=subprocess.PIPE,
                    text=True,
                    env=self.env,
                    timeout=15,
                )
            finally:
                os.close(w_fd)
            self.assertEqual(proc_broken.returncode, -signal.SIGPIPE, (argv, proc_broken.stderr))
            self.assertNotIn("panicked at", proc_broken.stderr)
            self.assertNotIn("Broken pipe", proc_broken.stderr)

        # TUI non-interactive entrypoints (`tui --help`/`--version` and `rway-tui --help`)
        # keep SIG_IGN for interactive pager/clipboard pipes, yet must still handle closed
        # stdout pipes cleanly without Rust println! panic / SIGABRT crash dumps.
        tui_link = repo / "rway-tui"
        tui_link.symlink_to(fixtures.DELEGATE)
        for cmd in (
            [str(fixtures.DELEGATE), "tui", "--help"],
            [str(fixtures.DELEGATE), "tui", "--version"],
            [str(tui_link), "--help"],
        ):
            r_fd, w_fd = os.pipe()
            os.close(r_fd)
            try:
                proc_tui = subprocess.run(
                    cmd,
                    cwd=repo,
                    stdout=w_fd,
                    stderr=subprocess.PIPE,
                    text=True,
                    env=self.env,
                    timeout=15,
                )
            finally:
                os.close(w_fd)
            self.assertEqual(proc_tui.returncode, 0, (cmd, proc_tui.stderr))
            self.assertNotIn("panicked at", proc_tui.stderr)
            self.assertNotIn("Broken pipe", proc_tui.stderr)

    def test_done_work_hides_cleaned_todo_from_status_and_note_wxx_and_amend_note_hint(self):
        repo = self.repo({"a.txt": "v0\n"})
        # 1. Create a work item and add/list/done notes directly by Wxx (even without runs).
        added = self.cli("work", "add", "直接备注测试", "--repo", repo, "--json")
        self.assertEqual(added.returncode, 0, added.stderr)
        wid = json.loads(added.stdout)["id"]

        n_add = self.cli("note", wid, "检查边界条件", "--json")
        self.assertEqual(n_add.returncode, 0, n_add.stderr)
        n_doc = json.loads(n_add.stdout)
        self.assertEqual(n_doc["pendingCount"], 1)

        n_show = self.cli("note", wid, human=True)
        self.assertEqual(n_show.returncode, 0, n_show.stderr)
        self.assertIn("检查边界条件", n_show.stdout)

        # Before closing, open work item's pending note appears in `status`.
        st_before = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st_before.returncode, 0, st_before.stderr)
        self.assertIn("直接备注测试", st_before.stdout)

        # 2. Close the work item while note is still unchecked: status must NOT show zombie todo,
        #    but `note --all` preserves history.
        closed = self.cli("work", "close", wid, "--reason", "已验证", "--json")
        self.assertEqual(closed.returncode, 0, closed.stderr)

        st = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st.returncode, 0, st.stderr)
        self.assertNotIn("直接备注测试", st.stdout)

        n_all = self.cli("note", "--all", cwd=repo, human=True)
        self.assertEqual(n_all.returncode, 0, n_all.stderr)
        self.assertIn("直接备注测试", n_all.stdout)
        self.assertIn("检查边界条件", n_all.stdout)

        # 3. `work amend --note` returns actionable guidance pointing to `note <Wxx>` / `--reason`.
        bad_amend = self.cli("work", "amend", wid, "--note", "oops", human=True)
        self.assertEqual(bad_amend.returncode, 2)
        self.assertIn('note <Wxx> "..."', bad_amend.stderr)
        self.assertIn("--reason", bad_amend.stderr)

        # 4. >3 open cleaned-note items fold tail in `status` with `note --all` hint.
        for i in range(1, 6):
            w_res = self.cli("work", "add", f"开放待办-{i}", "--repo", repo, "--json")
            self.assertEqual(w_res.returncode, 0, w_res.stderr)
            w_i = json.loads(w_res.stdout)["id"]
            self.assertEqual(self.cli("note", w_i, f"待办项 {i}").returncode, 0)

        st_folded = self.cli("status", cwd=repo, human=True)
        self.assertEqual(st_folded.returncode, 0, st_folded.stderr)
        self.assertIn("另有 2 条已清理待办", st_folded.stdout)
        self.assertIn("note --all", st_folded.stdout)

    def test_card_errors_work_naming_plus_time_spec_and_agent_deny_copy(self):
        repo = self.repo({"a.txt": "v0\n"})
        added = self.cli("work", "add", "命名与时间测试", "--repo", repo, "--json")
        self.assertEqual(added.returncode, 0, added.stderr)
        wid = json.loads(added.stdout)["id"]

        # 1. Three `--card` errors append `pass --name "<title>" to name the run`.
        for argv in (
            ("start", "--card", "t", "--work", wid, "--workdir", repo, "hi"),
            ("start", "--card", "t", "--read-only", "--workdir", repo, "hi"),
            ("start", "--card", "t", "--tier", "scout", "--workdir", repo, "hi"),
        ):
            res = self.cli(*argv, human=True)
            self.assertEqual(res.returncode, 2, argv)
            self.assertIn('pass --name "<title>" to name the run', res.stderr)

        # 2. `work defer --until "+24h"` succeeds, while `"+-24h"` is rejected.
        ok_defer = self.cli("work", "defer", wid, "--reason", "wait", "--until", "+24h", "--json")
        self.assertEqual(ok_defer.returncode, 0, ok_defer.stderr)
        bad_defer = self.cli("work", "defer", wid, "--reason", "wait", "--until", "+-24h")
        self.assertEqual(bad_defer.returncode, 2)

        # 3. `--work Wxx` without `--name` names run `Wxx-<title>`.
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED])
        started = self.cli("start", "--read-only", "--work", wid, "--workdir", repo, "随便一段长提示词")
        self.assertEqual(started.returncode, 0, started.stderr)
        run_info = json.loads(started.stdout.splitlines()[0])
        self.assertEqual(run_info["name"], f"{wid}-命名与时间测试")
        self.assertEqual(self.cli("wait", run_info["run"]).returncode, 0)

        # 4. `agentDeny` hitting `--accept` prints calibrated supervisor channel message.
        (repo / ".delegate.json").write_text(
            json.dumps({"agentDeny": [{"argv": ["true"], "hint": "isolated"}]}),
            encoding="utf-8",
        )
        self.fake_pi([fixtures.answer("done"), fixtures.SETTLED])
        deny_res = self.cli(
            "start", "--worktree", "--no-scout", "--no-card",
            "--accept", "true", "--workdir", repo, "改一下",
        )
        self.assertEqual(deny_res.returncode, 0, deny_res.stderr)
        self.assertIn("同事环境已隔离该命令，交付时由 supervisor 验收通道自动执行", deny_res.stderr)
        deny_run = json.loads(deny_res.stdout.splitlines()[0])["run"]
        self.assertEqual(self.cli("wait", deny_run).returncode, 0)


if __name__ == "__main__":
    unittest.main()
